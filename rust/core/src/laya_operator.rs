//! Laya Operator over the graph: next-task tie-break, decomposition need, challenger value (port of laya_operator.py).
//!
//! Advisory plane decisions (deterministic first, abstain when unreliable), recorded with downstream acceptance.
//! Acceptance is advisory only: deterministic order wins when Laya abstains or is unavailable.
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::plane::{self, choice, noul, AskOpts, DecisionPlane, Finding, Local, PlaneClient, Preset};
use crate::util::{char_slice, py_repr, py_str};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::sync::{Arc, LazyLock};

pub const SUBSYSTEM: &str = "operator";

/// Python's `ref` argument: a bare id string or a `(type, id)` pair.
#[derive(Debug, Clone, Copy)]
pub enum OpRef<'a> {
    Id(&'a str),
    Pair(&'a str, &'a str),
}

/// `_norm_ref`: run_/mis_ prefixes name runs/missions, any other bare id is a task.
pub fn norm_ref(r: Option<OpRef>, default_id: Option<&str>) -> Option<(String, String)> {
    match r {
        None => default_id.filter(|d| !d.is_empty()).map(|d| ("task".to_string(), d.to_string())),
        Some(OpRef::Id(s)) if s.starts_with("run_") => Some(("run".into(), s.into())),
        Some(OpRef::Id(s)) if s.starts_with("mis_") => Some(("mission".into(), s.into())),
        Some(OpRef::Id(s)) => Some(("task".into(), s.into())),
        Some(OpRef::Pair(a, b)) => Some((a.into(), b.into())),
    }
}

fn desc_of(t: &Value) -> Option<String> {
    t.get("description").map(py_str)
}

fn tiebreak_preset(tasks: &[Value]) -> Preset {
    let crit: Map<String, Value> = tasks.iter().enumerate().map(|(i, t)| {
        let d = t.get("description").map(py_str).or_else(|| t.get("task_id").map(py_str)).unwrap_or_else(|| format!("task_{i}"));
        (format!("t{i}"), json!(char_slice(&d, 0, 120)))
    }).collect();
    Preset::new("operator-next-task", "1", json!({"task": choice("Which task from the graph should execute next? Graph state and dependencies consider priority.", Value::Object(crit))}))
}

pub static DECOMPOSITION_PRESET: LazyLock<Preset> = LazyLock::new(|| {
    Preset::new("operator-decomposition-need", "1", json!({"needs_decomposition": noul("Does this task need decomposition into smaller atomic sub-tasks?", "decompose", "atomic")}))
});
pub static CHALLENGER_PRESET: LazyLock<Preset> = LazyLock::new(|| {
    Preset::new("operator-challenger-value", "1", json!({"valuable": noul("Does running a challenger agent for this task add expected value or learning?", "valuable", "redundant")}))
});

type Client = Option<Arc<dyn PlaneClient>>;

fn ask(conn: &Connection, ollaya: &Client, preset: &Preset, state: &Value, subsystem: &str, ref_: &Option<(String, String)>, intent_id: Option<&str>, mode: &str)
       -> Result<Option<plane::Decision>> {
    let Some(client) = ollaya else { return Ok(None) };
    let pl = DecisionPlane::new(Local(conn), Some(client.clone()), true);
    let mut o = AskOpts::new(subsystem);
    o.ref_ = ref_.clone();
    o.intent_id = intent_id.map(String::from);
    o.mode = if mode == "enforce" { "live" } else { "shadow" }.into();
    pl.try_ask(preset, state, &o)
}

fn fit200(s: &str) -> Value {
    json!(plane::fit(s, 200, plane::Keep::Head, false))
}

fn probs_of(a: &plane::Answer, fallback: Map<String, Value>) -> Map<String, Value> {
    if a.probabilities.is_empty() { fallback } else { a.probabilities.clone() }
}

/// Select next task from a candidate set of ready tasks on the graph. Deterministic first: `tasks[0]` is the
/// deterministic leader. Advisory only: deterministic order wins when Laya abstains, is unavailable, or mode is shadow.
pub fn next_task_tiebreak(conn: &Connection, ollaya: &Client, tasks: &[Value], ref_: Option<OpRef>, intent_id: Option<&str>, subsystem: &str) -> Result<Option<Value>> {
    if tasks.is_empty() {
        return Ok(None);
    }
    if tasks.len() == 1 {
        return Ok(Some(tasks[0].clone()));
    }
    let pick = &tasks[0];
    let task_ref = norm_ref(ref_, pick.get("task_id").and_then(Value::as_str));
    let mode = plane::mode(conn, subsystem)?;
    if mode == "off" {
        return Ok(Some(pick.clone()));
    }
    let (mut verdict, mut probs, mut did, mut chosen, mut would_block) = ("no_decision", Map::new(), None::<String>, None::<&Value>, false);
    let first5 = &tasks[..tasks.len().min(5)];
    let preset = tiebreak_preset(first5);
    if ollaya.is_some() {
        let summary = format!("Graph ready tasks: {}", first5.iter().enumerate().map(|(i, t)| {
            format!("{}: {}", t.get("task_id").map_or(i.to_string(), py_str), char_slice(&desc_of(t).unwrap_or_default(), 0, 80))
        }).collect::<Vec<_>>().join("; "));
        if let Some(d) = ask(conn, ollaya, &preset, &fit200(&summary), subsystem, &task_ref, intent_id, &mode)? {
            let a = &d["task"];
            let val = py_str(&a.value);
            probs = probs_of(a, Map::from_iter([(val.clone(), json!(a.p))]));
            did = Some(d.decision_id.clone());
            let idx: usize = if val.starts_with('t') && !val[1..].is_empty() && val[1..].chars().all(|c| c.is_ascii_digit()) { val[1..].parse().unwrap_or(0) } else { 0 };
            // abstain logic: must beat the deterministic pick (t0) by at least 0.15 margin
            let p_pick = probs.get(&format!("t{idx}")).and_then(Value::as_f64).unwrap_or(a.p);
            let p_det = probs.get("t0").and_then(Value::as_f64).unwrap_or(0.0);
            if idx != 0 && idx < tasks.len() && p_pick >= p_det + 0.15 {
                chosen = Some(&tasks[idx]);
                verdict = "differ";
                would_block = true;
            } else {
                verdict = "agree";
            }
        }
    }
    let det = json!({"pick": pick.get("task_id").cloned().unwrap_or(json!(0)), "tasks": tasks.iter().map(|t| t.get("task_id").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()});
    let sem = json!({"probs": probs, "chosen": chosen.and_then(|c| c.get("task_id").cloned())});
    let decisions: Vec<String> = did.into_iter().collect();
    plane::record_finding(conn, subsystem, task_ref.as_ref().map(|(a, b)| (a.as_str(), b.as_str())), &Finding {
        verdict, would_block, enforced: chosen.is_some() && mode == "enforce", deterministic: Some(&det), semantic: Some(&sem), decisions: Some(&decisions),
        preset: Some(&preset), mode: Some(&mode),
    })?;
    Ok(Some(match (mode == "enforce", chosen) {
        (true, Some(c)) => c.clone(),
        _ => pick.clone(),
    }))
}

fn task_desc(task: &Value) -> String {
    if task.is_object() { task.get("description").map_or_else(|| py_repr(task), py_str) } else { py_str(task) }
}

/// The shared tail of `decomposition_need` / `challenger_value`: a noul question with a 0.4..0.6 abstain band.
#[allow(clippy::too_many_arguments)]
fn advisory_bool(conn: &Connection, ollaya: &Client, preset: &Preset, q: &str, state: String, task_ref: Option<(String, String)>, intent_id: Option<&str>, subsystem: &str,
                 deterministic_key: &str, deterministic: bool, prob_names: (&str, &str)) -> Result<bool> {
    let mode = plane::mode(conn, subsystem)?;
    if mode == "off" {
        return Ok(deterministic);
    }
    let (mut verdict, mut probs, mut did, mut rec, mut would_block) = ("no_decision", Map::new(), None::<String>, None::<bool>, false);
    if let Some(d) = ask(conn, ollaya, preset, &fit200(&state), subsystem, &task_ref, intent_id, &mode)? {
        let a = &d[q];
        probs = probs_of(a, Map::from_iter([(prob_names.0.to_string(), json!(a.p)), (prob_names.1.to_string(), json!(1.0 - a.p))]));
        did = Some(d.decision_id.clone());
        if (0.4..=0.6).contains(&a.p) {
            verdict = "abstain";
        } else {
            let r = a.p > 0.6;
            rec = Some(r);
            verdict = if r != deterministic { "differ" } else { "agree" };
            would_block = r != deterministic;
        }
    }
    let det = json!({ deterministic_key: deterministic });
    let sem = json!({"probs": probs, "recommendation": rec});
    let decisions: Vec<String> = did.into_iter().collect();
    plane::record_finding(conn, subsystem, task_ref.as_ref().map(|(a, b)| (a.as_str(), b.as_str())), &Finding {
        verdict, would_block, enforced: rec.is_some() && mode == "enforce", deterministic: Some(&det), semantic: Some(&sem), decisions: Some(&decisions),
        preset: Some(preset), mode: Some(&mode),
    })?;
    Ok(match (mode == "enforce", rec) {
        (true, Some(r)) => r,
        _ => deterministic,
    })
}

/// Advisory decision on whether a task needs decomposition into atomic sub-tasks. Deterministic first: complexity
/// heuristic or false. Deterministic wins when Laya abstains or is unavailable.
pub fn decomposition_need(conn: &Connection, ollaya: &Client, task: &Value, ref_: Option<OpRef>, intent_id: Option<&str>, subsystem: &str) -> Result<bool> {
    let desc = task_desc(task);
    let need = task.is_object() && task.get("complexity").map_or(1.0, |c| c.as_f64().unwrap_or(1.0)) >= 3.0;
    let task_ref = norm_ref(ref_, task.get("task_id").and_then(Value::as_str));
    advisory_bool(conn, ollaya, &DECOMPOSITION_PRESET, "needs_decomposition", desc, task_ref, intent_id, subsystem, "need", need, ("decompose", "atomic"))
}

/// Advisory decision on whether running a challenger agent adds expected value. Deterministic first: default false.
pub fn challenger_value(conn: &Connection, ollaya: &Client, task: &Value, champion_id: Option<&str>, challenger_id: Option<&str>, ref_: Option<OpRef>, intent_id: Option<&str>,
                        subsystem: &str) -> Result<bool> {
    let desc = task_desc(task);
    let task_ref = norm_ref(ref_, task.get("task_id").and_then(Value::as_str));
    let state = format!("Task: {}. Champion: {}, Challenger: {}", char_slice(&desc, 0, 150), champion_id.filter(|c| !c.is_empty()).unwrap_or("none"), challenger_id.filter(|c| !c.is_empty()).unwrap_or("none"));
    advisory_bool(conn, ollaya, &CHALLENGER_PRESET, "valuable", state, task_ref, intent_id, subsystem, "valuable", false, ("valuable", "redundant"))
}

/// Record downstream verification / execution outcome against the operator decision ref. Binds verified outcome to
/// gate_findings and ollaya_decisions.
pub fn mark_downstream_acceptance(conn: &Connection, ref_: OpRef, accepted: bool, evidence: Option<&Value>, subsystem: Option<&str>) -> Result<Value> {
    let (rt, rid) = norm_ref(Some(ref_), None).filter(|(a, b)| !a.is_empty() && !b.is_empty()).ok_or_else(|| Error::Value("ref must specify a valid target".into()))?;
    let outcome = json!({"accepted": accepted, "bad": !accepted, "evidence": evidence.filter(|e| crate::security::truthy(e)).cloned().unwrap_or_else(|| json!({})), "marked_at": db::now()});
    let updated = plane::record_outcome(conn, (&rt, &rid), &outcome, subsystem)?;
    db::in_txn(conn, || {
        match rt.as_str() {
            "task" => {
                conn.execute("UPDATE tasks SET state=? WHERE task_id=?", rusqlite::params![if accepted { "DONE" } else { "FAILED" }, rid])?;
            }
            "run" => {
                conn.execute("UPDATE runs SET accepted=?, verified=1 WHERE run_id=?", rusqlite::params![accepted as i64, rid])?;
            }
            _ => {}
        }
        db::insert_event(conn, "operator.downstream_acceptance", Some(&json!({"ref_type": rt, "ref_id": rid, "accepted": accepted, "updated_findings": updated})), &EventRefs::default())?;
        Ok(())
    })?;
    Ok(json!({"ref": [rt, rid], "accepted": accepted, "updated_findings": updated, "outcome": outcome}))
}

/// Laya Operator over the graph (the class form of the free functions above).
pub struct LayaOperator<'a> {
    pub conn: &'a Connection,
    pub ollaya: Client,
    pub subsystem: String,
}

impl<'a> LayaOperator<'a> {
    pub fn new(conn: &'a Connection, ollaya: Client) -> Self {
        LayaOperator { conn, ollaya, subsystem: SUBSYSTEM.into() }
    }

    pub fn next_task_tiebreak(&self, tasks: &[Value], ref_: Option<OpRef>, intent_id: Option<&str>) -> Result<Option<Value>> {
        next_task_tiebreak(self.conn, &self.ollaya, tasks, ref_, intent_id, &self.subsystem)
    }

    pub fn decomposition_need(&self, task: &Value, ref_: Option<OpRef>, intent_id: Option<&str>) -> Result<bool> {
        decomposition_need(self.conn, &self.ollaya, task, ref_, intent_id, &self.subsystem)
    }

    pub fn challenger_value(&self, task: &Value, ref_: Option<OpRef>, intent_id: Option<&str>) -> Result<bool> {
        challenger_value(self.conn, &self.ollaya, task, None, None, ref_, intent_id, &self.subsystem)
    }

    pub fn mark_downstream_acceptance(&self, ref_: OpRef, accepted: bool, evidence: Option<&Value>) -> Result<Value> {
        mark_downstream_acceptance(self.conn, ref_, accepted, evidence, Some(&self.subsystem))
    }

    /// Alias of `mark_downstream_acceptance` (Python `record_downstream_acceptance`).
    pub fn record_downstream_acceptance(&self, ref_: OpRef, accepted: bool, evidence: Option<&Value>) -> Result<Value> {
        self.mark_downstream_acceptance(ref_, accepted, evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{mem, scripted::*};

    fn finding(c: &Connection, ref_id: &str) -> (String, i64, i64, String) {
        c.query_row("SELECT verdict, would_block, enforced, mode FROM gate_findings WHERE ref_id=?", [ref_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
    }
    fn client(s: &Arc<Scripted>) -> Client {
        Some(s.clone())
    }
    fn two() -> Vec<Value> {
        vec![json!({"task_id": "t_0", "description": "first task"}), json!({"task_id": "t_1", "description": "second task"})]
    }
    fn prefers_t1(a: f64, b: f64) -> Arc<Scripted> {
        Scripted::new(move |_, _| json!({"task": choice_ans("t1", json!({"t1": a, "t0": b}))}))
    }

    #[test]
    fn downstream_acceptance_marked() {
        let c = mem();
        let op = LayaOperator::new(&c, None);
        let id = "tsk_acceptance_1";
        op.decomposition_need(&json!({"task_id": id, "description": "break down monolith"}), Some(OpRef::Pair("task", id)), None).unwrap();
        let outcome: Option<String> = c.query_row("SELECT outcome FROM gate_findings WHERE ref_id=?", [id], |r| r.get(0)).unwrap();
        assert!(outcome.is_none());
        let res = op.mark_downstream_acceptance(OpRef::Pair("task", id), true, Some(&json!({"passed": true}))).unwrap();
        assert!(res["accepted"] == true && res["ref"] == json!(["task", id]) && res["updated_findings"] == 1);
        let o: String = c.query_row("SELECT outcome FROM gate_findings WHERE ref_id=?", [id], |r| r.get(0)).unwrap();
        let o = db::loads(Some(&o)).unwrap().unwrap();
        assert!(o["accepted"] == true && o["bad"] == false && o["evidence"] == json!({"passed": true}));
    }

    #[test]
    fn downstream_acceptance_string_ref() {
        let c = mem();
        let op = LayaOperator::new(&c, None);
        let id = "tsk_acceptance_str";
        op.decomposition_need(&json!({"task_id": id, "description": "simple step"}), Some(OpRef::Id(id)), None).unwrap();
        let res = op.record_downstream_acceptance(OpRef::Id(id), false, Some(&json!({"reason": "failed tests"}))).unwrap();
        assert_eq!(res["accepted"], false);
        let o: String = c.query_row("SELECT outcome FROM gate_findings WHERE ref_id=?", [id], |r| r.get(0)).unwrap();
        let o = db::loads(Some(&o)).unwrap().unwrap();
        assert!(o["accepted"] == false && o["bad"] == true);
    }

    #[test]
    fn acceptance_updates_task_and_run_rows_and_rejects_empty_refs() {
        let c = mem();
        let (_, tid) = crate::testutil::task(&c, "research");
        mark_downstream_acceptance(&c, OpRef::Id(&tid), true, None, Some(SUBSYSTEM)).unwrap();
        let st: String = c.query_row("SELECT state FROM tasks WHERE task_id=?", [&tid], |r| r.get(0)).unwrap();
        assert_eq!(st, "DONE");
        assert!(matches!(mark_downstream_acceptance(&c, OpRef::Pair("", ""), true, None, None), Err(Error::Value(_))));
        assert_eq!(norm_ref(Some(OpRef::Id("run_1")), None), Some(("run".into(), "run_1".into())));
        assert_eq!(norm_ref(Some(OpRef::Id("mis_1")), None), Some(("mission".into(), "mis_1".into())));
        assert_eq!(norm_ref(None, None), None);
    }

    #[test]
    fn operator_decision_recorded() {
        let c = mem();
        let j = Scripted::new(|_, _| json!({"needs_decomposition": noul_ans(0.85)}));
        let id = "tsk_rec_1";
        let res = decomposition_need(&c, &client(&j), &json!({"task_id": id, "description": "large feature"}), Some(OpRef::Pair("task", id)), None, SUBSYSTEM).unwrap();
        assert!(!res); // shadow by default, so deterministic (false) is returned, but the finding is recorded
        assert_eq!(finding(&c, id), ("differ".into(), 1, 0, "shadow".into()));
        let d: (String, String) = c.query_row("SELECT contract, subsystem FROM ollaya_decisions WHERE ref_id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(d, ("operator-decomposition-need".into(), "operator".into()));
    }

    #[test]
    fn next_task_tiebreak_deterministic_wins_when_unavailable() {
        let c = mem();
        let pick = next_task_tiebreak(&c, &None, &two(), None, None, SUBSYSTEM).unwrap().unwrap();
        assert_eq!(pick["task_id"], "t_0");
        let f: (String, i64) = c.query_row("SELECT verdict, would_block FROM gate_findings WHERE subsystem='operator'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(f, ("no_decision".into(), 0));
        assert!(next_task_tiebreak(&c, &None, &[], None, None, SUBSYSTEM).unwrap().is_none());
        assert_eq!(next_task_tiebreak(&c, &None, &two()[..1], None, None, SUBSYSTEM).unwrap().unwrap()["task_id"], "t_0");
    }

    #[test]
    fn next_task_tiebreak_advisory_shadow_vs_enforce() {
        let c = mem();
        let cl = client(&prefers_t1(0.85, 0.15));
        assert_eq!(next_task_tiebreak(&c, &cl, &two(), None, None, SUBSYSTEM).unwrap().unwrap()["task_id"], "t_0"); // shadow: advisory only
        plane::set_mode(&c, "operator", "enforce", "testing").unwrap();
        assert_eq!(next_task_tiebreak(&c, &cl, &two(), None, None, SUBSYSTEM).unwrap().unwrap()["task_id"], "t_1");
    }

    #[test]
    fn next_task_tiebreak_abstain_keeps_deterministic() {
        let c = mem();
        plane::set_mode(&c, "operator", "enforce", "testing").unwrap();
        let cl = client(&prefers_t1(0.52, 0.48)); // no clear margin (< 0.15)
        assert_eq!(next_task_tiebreak(&c, &cl, &two(), None, None, SUBSYSTEM).unwrap().unwrap()["task_id"], "t_0");
    }

    #[test]
    fn decomposition_need_advisory() {
        let c = mem();
        let task = json!({"task_id": "t_decomp", "description": "refactor entire system", "complexity": 1});
        assert!(!decomposition_need(&c, &None, &task, None, None, SUBSYSTEM).unwrap());
        plane::set_mode(&c, "operator", "enforce", "testing").unwrap();
        let abstain = Scripted::new(|_, _| json!({"needs_decomposition": noul_ans(0.50)}));
        assert!(!decomposition_need(&c, &client(&abstain), &task, None, None, SUBSYSTEM).unwrap());
        let confident = Scripted::new(|_, _| json!({"needs_decomposition": noul_ans(0.85)}));
        assert!(decomposition_need(&c, &client(&confident), &task, None, None, SUBSYSTEM).unwrap());
        assert!(decomposition_need(&c, &None, &json!({"complexity": 3}), None, None, SUBSYSTEM).unwrap()); // the complexity heuristic
    }

    #[test]
    fn challenger_value_advisory() {
        let c = mem();
        let task = json!({"task_id": "t_challenger", "description": "run benchmark"});
        assert!(!challenger_value(&c, &None, &task, None, None, None, None, SUBSYSTEM).unwrap());
        plane::set_mode(&c, "operator", "enforce", "testing").unwrap();
        let abstain = Scripted::new(|_, _| json!({"valuable": noul_ans(0.45)}));
        assert!(!challenger_value(&c, &client(&abstain), &task, None, None, None, None, SUBSYSTEM).unwrap());
        let confident = Scripted::new(|_, _| json!({"valuable": noul_ans(0.90)}));
        assert!(challenger_value(&c, &client(&confident), &task, Some("a:x"), Some("a:y"), None, None, SUBSYSTEM).unwrap());
    }

    #[test]
    fn class_interface_parity() {
        let c = mem();
        let op = LayaOperator::new(&c, None);
        let tasks = vec![json!({"task_id": "t_1", "description": "a"}), json!({"task_id": "t_2", "description": "b"})];
        assert_eq!(op.next_task_tiebreak(&tasks, None, None).unwrap().unwrap()["task_id"], "t_1");
        assert!(!op.decomposition_need(&json!("simple task"), None, None).unwrap());
        assert!(!op.challenger_value(&json!("simple task"), None, None).unwrap());
    }
}
