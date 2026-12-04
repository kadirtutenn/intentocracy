//! Port of taskgraph.py: development work as Intentocracy's own task graph: one root mission, tasks keyed by `plan_key`.
//!
//! Selection is deterministic (dependencies done, not blocked, retry budget left, highest value per scope cost); Laya may
//! only break ties through the shared plane. STATE.md stays the human checkpoint, this is the source of truth.
//!
//! Fixture-fed: `load_plan` builds a graph from a JSON plan (`[{key, description, deps, acceptance, risk, scope,
//! executor_class, verification, value}]`) and `run_to_idle` drives it through an injected runner, so an external benchmark
//! (SWE-bench style multi-step tasks, Terminal-Bench, GAIA planning) can be expressed as data and replayed offline.
use crate::error::{Error, Result};
use crate::plane::PlaneClient;
use crate::util::{char_slice, py_str};
use crate::{breakers, db, laya_operator, states};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const ROOT_TEXT: &str = "Complete Intentocracy end-to-end";
pub const MAX_ATTEMPTS: i64 = 2;
pub const OPEN: [&str; 1] = ["NEW"];

pub fn scope_cost(scope: &str) -> f64 {
    match scope {
        "S" => 1.0,
        "M" => 2.0,
        "L" => 4.0,
        _ => 2.0,
    }
}

/// The graph's mission (created once; kept in READY so the lifecycle never archives it).
pub fn root(conn: &Connection, project_id: Option<&str>) -> Result<String> {
    root_named(conn, project_id, ROOT_TEXT)
}

/// `root(..., text=)`: `text` names the graph (the system router keeps its own).
pub fn root_named(conn: &Connection, project_id: Option<&str>, text: &str) -> Result<String> {
    let row: Option<String> = conn
        .prepare_cached("SELECT m.mission_id FROM missions m JOIN intents i ON i.intent_id=m.intent_id WHERE i.raw_request=? ORDER BY m.created_at LIMIT 1")?
        .query_row([text], |r| r.get(0))
        .optional()?;
    if let Some(m) = row {
        return Ok(m);
    }
    let (t, iid, mid) = (db::now(), db::new_id("int"), db::new_id("mis"));
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, created_at) VALUES (?,?,?,?,?,?)",
                 rusqlite::params![iid, text, text, "medium", project_id, t])?;
    conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 rusqlite::params![mid, iid, project_id, "NEW", t, t])?;
    for s in ["CLASSIFIED", "PLANNED", "BUDGETED", "READY"] {
        states::transition(conn, &mid, s, "task graph root", None)?;
    }
    Ok(mid)
}

/// One planned task (the keyword arguments of `taskgraph.add`).
#[derive(Debug, Clone)]
pub struct Spec {
    pub key: String,
    pub description: String,
    pub deps: Vec<String>,
    pub acceptance: Vec<String>,
    pub risk: String,
    pub scope: String,
    pub executor_class: String,
    pub verification: Vec<String>,
    pub value: f64,
}

impl Spec {
    pub fn new(key: &str, description: &str) -> Spec {
        Spec { key: key.into(), description: description.into(), deps: vec![], acceptance: vec![], risk: "low".into(), scope: "M".into(), executor_class: "any".into(),
               verification: vec![], value: 5.0 }
    }

    pub fn deps(mut self, d: &[&str]) -> Spec {
        self.deps = d.iter().map(|x| x.to_string()).collect();
        self
    }

    pub fn scope(mut self, s: &str) -> Spec {
        self.scope = s.into();
        self
    }

    pub fn value(mut self, v: f64) -> Spec {
        self.value = v;
        self
    }

    pub fn verification(mut self, v: &[&str]) -> Spec {
        self.verification = v.iter().map(|x| x.to_string()).collect();
        self
    }

    /// From one plan entry (missing fields take the `add` defaults).
    pub fn from_value(v: &Value) -> Result<Spec> {
        let s = |k: &str, d: &str| v.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
        let list = |k: &str| -> Vec<String> { v.get(k).and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default() };
        let key = v.get("key").and_then(Value::as_str).ok_or_else(|| Error::Value("plan entry without key".into()))?;
        Ok(Spec { key: key.into(), description: s("description", key), deps: list("deps"), acceptance: list("acceptance"), risk: s("risk", "low"), scope: s("scope", "M"),
                  executor_class: s("executor_class", "any"), verification: list("verification"), value: v.get("value").and_then(Value::as_f64).unwrap_or(5.0) })
    }
}

/// Idempotent on (mission, key): re-adding updates the plan fields, never the execution state.
pub fn add(conn: &Connection, mid: &str, spec: &Spec) -> Result<String> {
    let mut ids: BTreeMap<&str, String> = BTreeMap::new();
    for d in &spec.deps {
        let r: Option<String> = conn.prepare_cached("SELECT task_id FROM tasks WHERE mission_id=? AND plan_key=?")?.query_row([mid, d], |r| r.get(0)).optional()?;
        ids.insert(d, r.ok_or_else(|| Error::Value(format!("{}: unknown dependency {d}", spec.key)))?);
    }
    let row: Option<String> = conn.prepare_cached("SELECT task_id FROM tasks WHERE mission_id=? AND plan_key=?")?.query_row([mid, &spec.key], |r| r.get(0)).optional()?;
    let tid = row.clone().unwrap_or_else(|| db::new_id("tsk"));
    for d in ids.values() {
        if *d == tid || reaches(conn, d, &tid)? {
            return Err(Error::Value(format!("{}: dependency cycle", spec.key)));
        }
    }
    let (acc, ver) = (db::dumps(&json!(spec.acceptance)), db::dumps(&json!(spec.verification)));
    db::in_txn(conn, || {
        if row.is_some() {
            conn.execute("UPDATE tasks SET description=?, acceptance=?, risk=?, scope=?, executor_class=?, verification=?, value=? WHERE task_id=?",
                         rusqlite::params![spec.description, acc, spec.risk, spec.scope, spec.executor_class, ver, spec.value, tid])?;
            conn.execute("DELETE FROM task_deps WHERE task_id=?", [&tid])?;
        } else {
            conn.execute("INSERT INTO tasks(task_id, mission_id, plan_key, description, acceptance, risk, scope, executor_class, verification, value, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
                         rusqlite::params![tid, mid, spec.key, spec.description, acc, spec.risk, spec.scope, spec.executor_class, ver, spec.value, db::now()])?;
        }
        for d in ids.values() {
            conn.execute("INSERT INTO task_deps VALUES (?,?)", [&tid, d])?;
        }
        Ok(())
    })?;
    Ok(tid)
}

/// True when `target` is a (transitive) dependency of `start`.
fn reaches(conn: &Connection, start: &str, target: &str) -> Result<bool> {
    let r: Option<i64> = conn
        .prepare_cached("WITH RECURSIVE up(id) AS (SELECT ? UNION SELECT depends_on FROM task_deps JOIN up ON task_id=id) SELECT 1 FROM up WHERE id=?")?
        .query_row([start, target], |r| r.get(0))
        .optional()?;
    Ok(r.is_some())
}

/// Build the graph from a fixture plan, in order (a task's dependencies must come before it). Returns the task ids.
pub fn load_plan(conn: &Connection, mid: &str, plan: &Value) -> Result<Vec<String>> {
    plan.as_array().ok_or_else(|| Error::Value("plan must be a list of tasks".into()))?.iter().map(|t| add(conn, mid, &Spec::from_value(t)?)).collect()
}

pub fn tasks(conn: &Connection, mid: &str) -> Result<Vec<Value>> {
    let mut rows = crate::util::query_maps(conn, "SELECT * FROM tasks WHERE mission_id=? AND plan_key IS NOT NULL ORDER BY created_at", [mid])?;
    let mut deps: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut st = conn.prepare_cached("SELECT x.task_id, p.plan_key FROM task_deps x JOIN tasks p ON p.task_id=x.depends_on WHERE p.mission_id=?")?;
    for r in st.query_map([mid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (t, d) = r?;
        deps.entry(t).or_default().push(d);
    }
    for r in &mut rows {
        let mut d = deps.remove(&py_str(&r["task_id"])).unwrap_or_default();
        d.sort();
        r.insert("deps".into(), json!(d));
        for f in ["acceptance", "verification"] {
            let v = db::loads(r[f].as_str())?.unwrap_or(Value::Null);
            r.insert(f.into(), v);
        }
    }
    Ok(rows.into_iter().map(Value::Object).collect())
}

fn ready_of(ts: &[Value]) -> Vec<Value> {
    let done: std::collections::HashSet<&str> = ts.iter().filter(|t| t["state"] == "DONE").filter_map(|t| t["plan_key"].as_str()).collect();
    let mut out: Vec<&Value> = ts.iter()
        .filter(|t| OPEN.contains(&t["state"].as_str().unwrap_or("")) && t["deps"].as_array().unwrap().iter().all(|d| done.contains(d.as_str().unwrap_or(""))) && t["attempts"].as_i64().unwrap_or(0) < MAX_ATTEMPTS)
        .collect();
    let rank = |t: &Value| -t["value"].as_f64().unwrap_or(0.0) / scope_cost(t["scope"].as_str().unwrap_or(""));
    out.sort_by(|a, b| rank(a).partial_cmp(&rank(b)).unwrap_or(std::cmp::Ordering::Equal).then_with(|| py_str(&a["plan_key"]).cmp(&py_str(&b["plan_key"]))));
    out.into_iter().cloned().collect()
}

/// Unblocked, dependency-compatible, retry budget left; best value per scope cost first, key as the stable tie-break.
pub fn ready(conn: &Connection, mid: &str) -> Result<Vec<Value>> {
    Ok(ready_of(&tasks(conn, mid)?))
}

pub fn mark(conn: &Connection, mid: &str, key: &str, state: &str, blocker: Option<&str>, executed_by: Option<&str>, runs: Option<&[String]>) -> Result<()> {
    if !["NEW", "RUNNING", "DONE", "BLOCKED", "FAILED"].contains(&state) {
        return Err(Error::Value(state.into()));
    }
    let n = conn.execute("UPDATE tasks SET state=?, blocker=?, executed_by=COALESCE(?, executed_by), attempts=attempts+? WHERE mission_id=? AND plan_key=?",
                         rusqlite::params![state, blocker, executed_by, (state == "RUNNING") as i64, mid, key])?;
    if n == 0 {
        return Err(Error::KeyNotFound(key.into()));
    }
    let mut p = json!({"key": key, "state": state, "blocker": blocker, "executed_by": executed_by});
    if let Some(r) = runs.filter(|r| !r.is_empty()) {
        p["runs"] = json!(r);
    }
    db::record_event(conn, "taskgraph.mark", Some(&p), &db::EventRefs { mission_id: Some(mid), ..Default::default() }, true)?;
    Ok(())
}

pub fn summary(conn: &Connection, mid: &str) -> Result<Value> {
    let ts = tasks(conn, mid)?;
    let mut by: BTreeMap<String, i64> = BTreeMap::new();
    for t in &ts {
        *by.entry(py_str(&t["state"])).or_default() += 1;
    }
    let nxt = ready_of(&ts);
    let blocked: Map<String, Value> = ts.iter().filter(|t| ["BLOCKED", "FAILED"].contains(&t["state"].as_str().unwrap_or(""))).map(|t| (py_str(&t["plan_key"]), t["blocker"].clone())).collect();
    Ok(json!({"mission_id": mid, "by_state": by, "next": nxt.iter().take(5).map(|t| t["plan_key"].clone()).collect::<Vec<_>>(), "blocked": blocked}))
}

/// Per graph task: the runs linked by its taskgraph.mark events and their summed tokens. A run without a recorded
/// total_tokens (or missing from `runs`) counts as unknown, never as zero.
pub fn costs(conn: &Connection, mid: &str) -> Result<Value> {
    let mut linked: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut st = conn.prepare_cached(
        "SELECT json_extract(e.payload,'$.key'), r.value FROM events e, json_each(e.payload,'$.runs') r WHERE e.mission_id=? AND e.kind='taskgraph.mark' ORDER BY e.ts, e.rowid")?;
    for r in st.query_map([mid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (k, rid) = r?;
        let v = linked.entry(k).or_default();
        if !v.contains(&rid) {
            v.push(rid);
        }
    }
    let mut out = Map::new();
    for t in tasks(conn, mid)? {
        let key = py_str(&t["plan_key"]);
        let runs = linked.get(&key).cloned().unwrap_or_default();
        let mut tokens: std::collections::HashMap<String, Option<f64>> = Default::default();
        if !runs.is_empty() {
            let mut st = conn.prepare_cached(&format!("SELECT run_id, json_extract(cost,'$.total_tokens') FROM runs WHERE run_id IN ({})", vec!["?"; runs.len()].join(",")))?;
            for r in st.query_map(rusqlite::params_from_iter(runs.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?)))? {
                let (rid, tok) = r?;
                tokens.insert(rid, tok);
            }
        }
        let known: Vec<f64> = runs.iter().filter_map(|r| tokens.get(r).copied().flatten()).collect();
        out.insert(key, json!({"attempts": t["attempts"], "runs": runs, "known_tokens": known.iter().sum::<f64>() as i64, "unknown_attempts": runs.len() - known.len()}));
    }
    Ok(Value::Object(out))
}

/// The graph task as an ordinary intent: the control plane classifies, routes, mandates and verifies it.
pub fn intent_body(t: &Value, project_path: &str) -> Value {
    // graph tasks are implementation work: say so, or words like "pipeline"/"plan" classify them as planning (read-only)
    let acc: Vec<String> = t["acceptance"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    let text = format!("Implement this code change in the repository and make the checks pass: {}{}", py_str(&t["description"]),
                       if acc.is_empty() { String::new() } else { format!("\nAcceptance: {}", acc.join("; ")) });
    json!({"text": text, "project": project_path, "allow_write": true, "read_only": false, "approve": false, "verify": t["verification"]})
}

/// `runner(body) -> Outcome`; Err = the transport failure Python catches (counts as an attempt, never crashes the loop).
pub type Runner<'a> = dyn FnMut(&Value) -> std::result::Result<Value, String> + 'a;

/// Run the best ready task through `runner`. Accepted => DONE; otherwise back to NEW until the retry budget is spent, then
/// BLOCKED with the blocker recorded, so independent tasks keep flowing.
pub fn step(conn: &Connection, mid: &str, project_path: &str, runner: &mut Runner, ollaya: Option<Arc<dyn PlaneClient>>) -> Result<Option<Value>> {
    let ready_ = ready(conn, mid)?;
    let Some(first) = ready_.first() else { return Ok(None) };
    let mut t = first.clone();
    let advisory = ollaya.is_some() && ready_.len() > 1;
    if advisory {
        // deterministic order wins unless Laya reliably prefers another
        if let Some(x) = laya_operator::next_task_tiebreak(conn, &ollaya, &ready_[..3.min(ready_.len())], Some(laya_operator::OpRef::Pair("graph", mid)), None, laya_operator::SUBSYSTEM)? {
            t = x;
        }
    }
    let key = py_str(&t["plan_key"]);
    mark(conn, mid, &key, "RUNNING", None, None, None)?;
    let out = match runner(&intent_body(&t, project_path)) {
        Ok(o) if crate::security::truthy(&o) => o,
        Ok(_) => json!({}),
        Err(msg) => json!({"accepted": false, "failure_type": "ENVIRONMENT", "message": char_slice(&msg, 0, 200)}),
    };
    let who = format!("{}/{}", py_str(&out["agent_id"]), py_str(&out["run_id"]));
    let runs: Vec<String> = out["attempts"].as_array().into_iter().flatten().filter_map(|a| a["run_id"].as_str().filter(|s| !s.is_empty()).map(String::from)).collect();
    let ok = crate::security::truthy(&out["accepted"]) || matches!(out["acceptance_state"].as_str(), Some("accepted" | "already_satisfied"));
    if advisory {
        laya_operator::mark_downstream_acceptance(conn, laya_operator::OpRef::Pair("graph", mid), ok, Some(&json!({"task": key, "run": out["run_id"]})), None)?;
    }
    if ok {
        mark(conn, mid, &key, "DONE", None, Some(&who), Some(&runs))?;
    } else {
        let head = if crate::security::truthy(&out["failure_type"]) { py_str(&out["failure_type"]) } else { py_str(&out["state"]) };
        let detail = [&out["rationale"], &out["message"]].iter().find(|v| crate::security::truthy(v)).map_or(String::new(), |v| py_str(v));
        let why = format!("{head}: {}", char_slice(&detail, 0, 160));
        // the executor already got its bounded repairs inside the run; an origin no executor can fix (unproven, host
        // environment, dependency, contract) does not earn the task a second whole attempt
        let attempts = t["attempts"].as_i64().unwrap_or(0);
        let origin = out["evidence"]["origin"].as_str();
        let spent = attempts + 1 >= MAX_ATTEMPTS || origin.is_some_and(|o| breakers::NO_RETRY_ORIGINS.iter().any(|(k, _)| *k == o));
        mark(conn, mid, &key, if spent { "BLOCKED" } else { "NEW" }, Some(&why), Some(&who), Some(&runs))?;
    }
    Ok(Some(json!({"key": key, "outcome": out})))
}

/// Drive the graph until nothing is ready (or `max_steps`): every step's `{key, outcome}`.
pub fn run_to_idle(conn: &Connection, mid: &str, project_path: &str, runner: &mut Runner, ollaya: Option<Arc<dyn PlaneClient>>, max_steps: usize) -> Result<Vec<Value>> {
    let mut out = vec![];
    while out.len() < max_steps {
        match step(conn, mid, project_path, runner, ollaya.clone())? {
            Some(s) => out.push(s),
            None => break,
        }
    }
    Ok(out)
}
