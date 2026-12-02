//! Port of metrics.py: what the routers and gates cost and what they buy (executor tokens, decision calls, cost per
//! ACCEPTED outcome). See the Python module docstring for the accounting vocabulary; `reconcile` proves the aggregates
//! add up to the runs. Unknown telemetry stays unknown (Null), never 0.
use crate::breakers;
use crate::db;
use crate::error::{Error, Result};
use crate::security::{col_value, truthy};
use crate::util::{or_zero, py_add, py_sum, round_int, round_to};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const ACCEPTED_STATES: [&str; 3] = ["ACCEPTED", "LEARNING", "ARCHIVED"];
const ROOTS: &str = "WITH RECURSIVE chain(intent_id, root) AS (
             SELECT intent_id, intent_id FROM intents WHERE parent_intent_id IS NULL
             UNION ALL SELECT i.intent_id, c.root FROM intents i JOIN chain c ON i.parent_intent_id=c.intent_id)";

type Row = Vec<Value>;

fn rows(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Row>> {
    let mut st = conn.prepare(sql)?;
    let n = st.column_count();
    let r = st.query_map(params, |r| (0..n).map(|i| col_value(r, i)).collect::<rusqlite::Result<Row>>())?;
    Ok(r.collect::<std::result::Result<_, _>>()?)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn obj(v: Option<Value>) -> Value {
    match v {
        Some(x) if truthy(&x) => x,
        _ => json!({}),
    }
}

fn nn<'a>(c: &'a Value, k: &str) -> Option<&'a Value> {
    c.get(k).filter(|v| !v.is_null())
}

/// `sum(c[k] for c in costs if c.get(k) is not None)`
fn known(costs: &[Value], k: &str) -> Value {
    py_sum(costs.iter().filter_map(|c| nn(c, k)))
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

pub fn outcomes(conn: &Connection, since: Option<&str>) -> Result<Vec<Value>> {
    let runs = rows(conn, &format!("{ROOTS}
        SELECT c.root, r.run_id, r.agent_id, r.accepted, r.started_at, r.cost, r.metadata, t.bucket
        FROM runs r JOIN missions m ON m.mission_id=r.mission_id JOIN chain c ON c.intent_id=m.intent_id
        JOIN tasks t ON t.task_id=r.task_id
        WHERE r.mode='primary' AND r.ended_at IS NOT NULL AND (? IS NULL OR r.started_at>=?)
        ORDER BY c.root, r.started_at"), rusqlite::params![since, since])?;
    let calls: BTreeMap<String, i64> = rows(conn, &format!("{ROOTS}
        SELECT c.root, count(*) FROM ollaya_decisions d JOIN chain c ON c.intent_id=d.intent_id
        WHERE d.cached=0 GROUP BY c.root"), [])?.into_iter().map(|r| (s(&r[0]), r[1].as_i64().unwrap_or(0))).collect();
    let ver: BTreeMap<String, (Value, Value)> = rows(conn, &format!("{ROOTS}
        SELECT c.root, sum(json_extract(r.cost,'$.total_tokens')), sum(json_extract(r.cost,'$.total_tokens') IS NULL)
        FROM runs r JOIN missions m ON m.mission_id=r.mission_id JOIN chain c ON c.intent_id=m.intent_id
        WHERE r.mode='verification' AND r.ended_at IS NOT NULL AND (? IS NULL OR r.started_at>=?) GROUP BY c.root"),
        rusqlite::params![since, since])?.into_iter().map(|r| (s(&r[0]), (r[1].clone(), r[2].clone()))).collect();

    let mut by: Vec<(String, Vec<Row>)> = Vec::new(); // insertion order = SQL order
    for r in runs {
        let root = s(&r[0]);
        match by.last_mut().filter(|(k, _)| *k == root) {
            Some((_, v)) => v.push(r),
            None => by.push((root, vec![r])),
        }
    }
    let mut out = Vec::new();
    for (root, rs) in by {
        let loads = |v: &Value| -> Result<Value> { Ok(obj(db::loads(v.as_str())?)) };
        let costs: Vec<Value> = rs.iter().map(|r| loads(&r[5])).collect::<Result<_>>()?;
        let toks: Vec<Value> = costs.iter().map(|c| c.get("total_tokens").cloned().unwrap_or(Value::Null)).collect();
        let work: Vec<Value> = costs.iter().map(|c| match (nn(c, "input_fresh_tokens"), nn(c, "output_tokens")) {
            (Some(a), Some(b)) => py_add(a, b),
            _ => Value::Null,
        }).collect();
        let first = loads(&rs[0][6])?;
        let decomposed = first.get("role").and_then(Value::as_str) == Some("planner");
        let state: String = conn.query_row("SELECT state FROM missions WHERE intent_id=?", [&root], |r| r.get(0))
            .map_err(|e| match e { rusqlite::Error::QueryReturnedNoRows => Error::KeyNotFound(root.clone()), e => e.into() })?;
        let mut eff = Vec::new();
        for r in &rs {
            let m = loads(&r[6])?;
            eff.push(m.get("effort").filter(|v| truthy(v)).and_then(|e| e.get("applied")).cloned().unwrap_or(Value::Null));
        }
        let last_acc = rs.last().map(|r| r[3].clone()).unwrap_or(Value::Null);
        let accepted = if decomposed { ACCEPTED_STATES.contains(&state.as_str()) } else { last_acc.as_i64() == Some(1) };
        let resolved = if decomposed {
            ACCEPTED_STATES.contains(&state.as_str()) || state == "FAILED" || state == "CANCELLED"
        } else {
            !last_acc.is_null()
        };
        let any_null = |v: &[Value]| v.iter().any(Value::is_null);
        let (vtok, vunk) = ver.get(&root).cloned().unwrap_or((Value::Null, Value::Null));
        let eff_dict = first.get("effort").filter(|v| truthy(v));
        out.push(json!({
            "root": root, "bucket": rs[0][7], "attempts": rs.len(), "run_ids": rs.iter().map(|r| r[1].clone()).collect::<Vec<_>>(),
            "decomposed": decomposed, "accepted": accepted, "resolved": resolved,
            "tokens": if any_null(&toks) { Value::Null } else { py_sum(&toks) },
            "work_tokens": if any_null(&work) { Value::Null } else { py_sum(&work) },
            "known_tokens": py_sum(toks.iter().filter(|t| !t.is_null())),
            "fresh_tokens": known(&costs, "input_fresh_tokens"), "cache_read_tokens": known(&costs, "cache_read_tokens"),
            "output_tokens": known(&costs, "output_tokens"), "reasoning_tokens": known(&costs, "reasoning_tokens"),
            "component_unknown_attempts": costs.iter().filter(|c| ["input_fresh_tokens", "cache_read_tokens", "output_tokens"].iter().any(|k| nn(c, k).is_none())).count(),
            "money_known_usd": known(&costs, "monetary_known_usd"), "money_estimated_usd": known(&costs, "monetary_estimated_usd"),
            "money_unknown_attempts": costs.iter().filter(|c| nn(c, "monetary_known_usd").is_none() && nn(c, "monetary_estimated_usd").is_none()).count(),
            "verification_tokens": or_zero(Some(&vtok)), "verification_unknown_runs": or_zero(Some(&vunk)),
            "human_attention": py_sum(costs.iter().map(|c| or_zero(c.get("human_attention"))).collect::<Vec<_>>().iter()),
            "unknown_attempts": toks.iter().filter(|t| t.is_null()).count(),
            "wall_s": round_val(&py_sum(costs.iter().map(|c| or_zero(c.get("wall_time_s"))).collect::<Vec<_>>().iter()), 2),
            "decision_calls": calls.get(&root).copied().unwrap_or(0), "agents": rs.iter().map(|r| r[2].clone()).collect::<Vec<_>>(),
            "effort_path": eff,
            "arm": eff_dict.map(|e| e.get("arm").cloned().unwrap_or(json!("none"))).unwrap_or(json!("none")),
        }));
    }
    Ok(out)
}

/// Python `round(x, nd)`: int stays int, float rounds to float.
fn round_val(v: &Value, nd: usize) -> Value {
    if v.as_i64().is_some() { v.clone() } else { json!(round_to(f(v), nd)) }
}

fn sumf(os: &[&Value], k: &str) -> Value {
    py_sum(os.iter().map(|o| &o[k]).collect::<Vec<_>>())
}

/// Group resolved outcomes by arm | bucket | agent (first attempt's agent) and report cost per accepted outcome.
pub fn summary(conn: &Connection, by: &str, since: Option<&str>) -> Result<Vec<Value>> {
    let all = outcomes(conn, since)?;
    let mut groups: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for o in all.iter().filter(|o| o["resolved"] == true) {
        let key = match by {
            "arm" => crate::util::py_str(&o["arm"]),
            "bucket" => crate::util::py_str(&o["bucket"]),
            "agent" => crate::util::py_str(&o["agents"][0]),
            _ => return Err(Error::KeyNotFound(by.into())),
        };
        groups.entry(key).or_default().push(o);
    }
    let mut out = Vec::new();
    for (key, os) in groups {
        let acc: Vec<&Value> = os.iter().copied().filter(|o| o["accepted"] == true).collect();
        let measurable: Vec<&Value> = os.iter().copied().filter(|o| !o["tokens"].is_null()).collect();
        let m_acc = measurable.iter().filter(|o| o["accepted"] == true).count();
        let worked: Vec<&Value> = os.iter().copied().filter(|o| !o["work_tokens"].is_null()).collect(); // what cache reads (~90%) hide
        let w_acc = worked.iter().filter(|o| o["accepted"] == true).count();
        let (n, na) = (os.len() as f64, acc.len() as f64);
        let per_acc = |v: Value| if acc.is_empty() { Value::Null } else { json!(round_int(f(&v) / na)) };
        let fo = py_sum(os.iter().map(|o| py_add(&o["fresh_tokens"], &o["output_tokens"])).collect::<Vec<_>>().iter());
        let mut m = Map::new();
        m.insert(by.to_string(), json!(key));
        let rest = json!({
            "outcomes": os.len(), "accepted": acc.len(), "accept_rate": round_to(na / n, 3),
            "attempts_per_outcome": round_to(f(&sumf(&os, "attempts")) / n, 2),
            "tokens_per_accepted": if m_acc > 0 { json!(round_int(f(&sumf(&measurable, "tokens")) / m_acc as f64)) } else { Value::Null },
            "work_tokens_per_accepted": if w_acc > 0 { json!(round_int(f(&sumf(&worked, "work_tokens")) / w_acc as f64)) } else { Value::Null },
            "cache_read_per_accepted": per_acc(sumf(&os, "cache_read_tokens")),
            "fresh_plus_output_per_accepted": per_acc(fo),
            "verification_tokens_per_accepted": per_acc(sumf(&os, "verification_tokens")),
            "money_unknown_attempts": f(&sumf(&os, "money_unknown_attempts")) as i64,
            "token_coverage": round_to(measurable.len() as f64 / n, 2),
            "wall_s_per_accepted": if acc.is_empty() { Value::Null } else { json!(round_to(f(&sumf(&os, "wall_s")) / na, 1)) },
            "decision_calls_per_outcome": round_to(f(&sumf(&os, "decision_calls")) / n, 2),
        });
        if let Value::Object(r) = rest {
            m.extend(r);
        }
        out.push(Value::Object(m));
    }
    Ok(out)
}

/// Per-agent view at ATTEMPT level (what each executor itself did), unlike `summary("agent")` which groups outcomes by
/// the first attempt's agent and so charges a retry chain to whoever started it.
pub fn attempts_by_agent(conn: &Connection, since: Option<&str>) -> Result<Vec<Value>> {
    let rs = rows(conn, "SELECT agent_id, accepted, cost FROM runs WHERE mode='primary' AND ended_at IS NOT NULL
                         AND (? IS NULL OR started_at>=?)", rusqlite::params![since, since])?;
    let mut agents: BTreeMap<String, [Value; 6]> = BTreeMap::new(); // attempts accepted rejected pending known unknown
    for r in rs {
        let a = agents.entry(s(&r[0])).or_insert_with(|| std::array::from_fn(|_| json!(0)));
        a[0] = py_add(&a[0], &json!(1));
        let i = match r[1].as_i64() { Some(1) => 1, Some(0) => 2, _ => 3 };
        a[i] = py_add(&a[i], &json!(1));
        let c = obj(db::loads(r[2].as_str())?);
        match nn(&c, "total_tokens") {
            None => a[5] = py_add(&a[5], &json!(1)),
            Some(t) => a[4] = py_add(&a[4], t),
        }
    }
    Ok(agents.into_iter().map(|(k, a)| json!({"agent": k, "attempts": a[0], "accepted": a[1], "rejected": a[2], "pending": a[3],
                                              "known_tokens": a[4], "unknown_attempts": a[5]})).collect())
}

fn num_eq(a: &Value, b: &Value) -> bool {
    f(a) == f(b)
}

fn count(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<i64> {
    Ok(conn.query_row(sql, p, |r| r.get(0))?)
}

/// Deterministic invariants tying every aggregate to the runs underneath it. `ok` is false when any fails; routing must
/// not be tuned from numbers that do not reconcile.
pub fn reconcile(conn: &Connection, since: Option<&str>) -> Result<Value> {
    let since = since.filter(|s| !s.is_empty()).unwrap_or("0");
    let os = outcomes(conn, Some(since))?;
    let per_agent = attempts_by_agent(conn, Some(since))?;
    let modes = ["primary", "shadow", "replay", "verification"];
    let mut spent: BTreeMap<&str, Value> = BTreeMap::new();
    for m in modes {
        spent.insert(m, breakers::tokens_spent(conn, since, &format!("mode='{m}'"))?);
    }
    let overall = breakers::tokens_spent(conn, since, "1=1")?;
    let prim_runs = count(conn, "SELECT count(*) FROM runs WHERE mode='primary' AND ended_at IS NOT NULL AND started_at>=?", [since])?;
    let all_runs = count(conn, "SELECT count(*) FROM runs WHERE ended_at IS NOT NULL AND started_at>=?", [since])?;
    let grouped: i64 = summary(conn, "bucket", Some(since))?.iter().map(|r| r["outcomes"].as_i64().unwrap_or(0)).sum();
    // an accepted attempt ends its chain: nothing may run after one
    let mut after_accept = 0;
    for o in os.iter().filter(|o| o["decomposed"] == false) {
        let ids = o["run_ids"].as_array().cloned().unwrap_or_default();
        for rid in ids.iter().take(ids.len().saturating_sub(1)) {
            let acc: Option<i64> = conn.query_row("SELECT accepted FROM runs WHERE run_id=?", [rid.as_str()], |r| r.get(0))?;
            if acc == Some(1) {
                after_accept += 1;
                break;
            }
        }
    }
    let comp = rows(conn, "SELECT sum(json_extract(cost,'$.input_fresh_tokens')), sum(json_extract(cost,'$.cache_read_tokens')),
                           sum(json_extract(cost,'$.output_tokens')), sum(json_extract(cost,'$.monetary_known_usd')),
                           sum(json_extract(cost,'$.monetary_known_usd') IS NULL AND json_extract(cost,'$.monetary_estimated_usd') IS NULL)
                           FROM runs WHERE mode='primary' AND ended_at IS NOT NULL AND started_at>=?", [since])?.remove(0);
    let osr: Vec<&Value> = os.iter().collect();
    let sum_i = |v: &[Value], k: &str| v.iter().map(|x| x[k].as_i64().unwrap_or(0)).sum::<i64>();
    let spent_known = |m: &str| spent[m]["known"].clone();
    let spent_unknown = |m: &str| spent[m]["unknown_runs"].as_i64().unwrap_or(0);
    let mode_runs: i64 = modes.iter().map(|m| count(conn, "SELECT count(*) FROM runs WHERE mode=? AND ended_at IS NOT NULL AND started_at>=?", rusqlite::params![m, since])).sum::<Result<i64>>()?;
    let unk_attempts = sum_i(&os, "unknown_attempts");
    let money = round_to(f(&sumf(&osr, "money_known_usd")), 9) == round_to(f(&or_zero(Some(&comp[3]))), 9);
    let mut checks = Map::new();
    let mut put = |k: &str, v: bool| { checks.insert(k.to_string(), json!(v)); };
    put("components_equal_primary_runs",
        num_eq(&sumf(&osr, "fresh_tokens"), &or_zero(Some(&comp[0]))) && num_eq(&sumf(&osr, "cache_read_tokens"), &or_zero(Some(&comp[1])))
        && num_eq(&sumf(&osr, "output_tokens"), &or_zero(Some(&comp[2]))));
    put("money_known_equals_runs_and_unknown_is_counted", money && sum_i(&os, "money_unknown_attempts") == or_zero(Some(&comp[4])).as_i64().unwrap_or(0));
    put("every_primary_attempt_belongs_to_an_outcome", sum_i(&os, "attempts") == prim_runs);
    put("agent_attempts_equal_outcome_attempts", sum_i(&per_agent, "attempts") == prim_runs);
    put("outcome_known_tokens_equal_primary_known", num_eq(&sumf(&osr, "known_tokens"), &spent_known("primary")));
    put("agent_known_tokens_equal_primary_known", num_eq(&py_sum(per_agent.iter().map(|a| &a["known_tokens"])), &spent_known("primary")));
    put("unknown_attempts_equal_unknown_runs", unk_attempts == spent_unknown("primary") && spent_unknown("primary") == sum_i(&per_agent, "unknown_attempts"));
    put("modes_partition_total",
        num_eq(&py_sum(modes.iter().map(|m| &spent[m]["known"])), &overall["known"])
        && modes.iter().map(|m| spent_unknown(m)).sum::<i64>() == overall["unknown_runs"].as_i64().unwrap_or(0));
    put("modes_partition_runs", mode_runs == all_runs);
    put("exact_tokens_imply_no_unknown", os.iter().all(|o| o["tokens"].is_null() == (o["unknown_attempts"].as_i64().unwrap_or(0) != 0)));
    put("bucket_groups_cover_resolved_outcomes", grouped == os.iter().filter(|o| o["resolved"] == true).count() as i64);
    put("accepted_attempt_ends_the_chain", after_accept == 0);
    let ok = checks.values().all(|v| v == true);
    Ok(json!({"ok": ok, "checks": checks, "outcomes": os.len(), "attempts": prim_runs,
              "accepted_outcomes": os.iter().filter(|o| o["accepted"] == true).count(), "primary": spent["primary"],
              "overhead": {"shadow": spent["shadow"], "replay": spent["replay"], "verification": spent["verification"]},
              "overall": overall}))
}

/// Read-only view over runs/evaluations: how work was accepted (answer_evidence vs independent_verifier), what that
/// cost, and how often a later human verdict overturned it. False acceptance is reported next to cost, over audited
/// runs only (a run without a human verdict is unaudited, not correct).
pub fn verification_economy(conn: &Connection, since: Option<&str>) -> Result<Value> {
    let runs = rows(conn, "SELECT run_id, mission_id, cost FROM runs WHERE mode='primary' AND ended_at IS NOT NULL
                           AND (? IS NULL OR started_at>=?)", rusqlite::params![since, since])?;
    let mut evs: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for e in rows(conn, "SELECT run_id, evaluator_type, passed, evidence FROM evaluations", [])? {
        let d = evs.entry(s(&e[0])).or_default();
        let passed = truthy(&e[2]);
        let ty = s(&e[1]);
        if ty == "grounding" && db::loads(e[3].as_str())?.and_then(|v| v.get("gate").cloned()).is_some_and(|g| g == "answer_evidence") {
            d.insert("answer_evidence".into(), passed);
        } else if ty == "independent_verifier" || ty == "human" {
            d.insert(ty, passed);
        }
    }
    let mut review_cost: BTreeMap<String, Value> = BTreeMap::new();
    for r in rows(conn, "SELECT mission_id, cost FROM runs WHERE mode='verification' AND ended_at IS NOT NULL", [])? {
        review_cost.insert(s(&r[0]), r[1].clone());
    }
    struct P { accepted: i64, audited: i64, false_accepted: i64, tokens: Value, usd: f64 }
    let mut paths: BTreeMap<&str, P> = ["answer_evidence", "independent_verifier"].into_iter()
        .map(|k| (k, P { accepted: 0, audited: 0, false_accepted: 0, tokens: json!(0), usd: 0.0 })).collect();
    let mut escalated = 0;
    for r in &runs {
        let empty = BTreeMap::new();
        let d = evs.get(&s(&r[0])).unwrap_or(&empty);
        escalated += i64::from(d.contains_key("independent_verifier"));
        let path = if d.get("answer_evidence") == Some(&true) { "answer_evidence" }
            else if d.get("independent_verifier") == Some(&true) { "independent_verifier" } else { continue };
        let p = paths.get_mut(path).unwrap();
        let c = obj(db::loads(r[2].as_str())?);
        p.accepted += 1;
        p.tokens = py_add(&p.tokens, &or_zero(c.get("total_tokens")));
        p.usd += f(&or_zero(c.get("monetary_known_usd")));
        if let Some(vc) = review_cost.get(&s(&r[1])) {
            let vc = obj(db::loads(vc.as_str())?);
            p.tokens = py_add(&p.tokens, &or_zero(vc.get("total_tokens")));
            p.usd += f(&or_zero(vc.get("monetary_known_usd")));
        }
        if let Some(h) = d.get("human") {
            p.audited += 1;
            p.false_accepted += i64::from(!h);
        }
    }
    let total = runs.len() as f64;
    let aa = paths["answer_evidence"].accepted as f64;
    let mut out_paths = Map::new();
    for (k, p) in &paths {
        let a = p.accepted as f64;
        out_paths.insert(k.to_string(), json!({
            "accepted": p.accepted, "audited": p.audited, "false_accepted": p.false_accepted, "tokens": p.tokens, "usd_known": p.usd,
            "cost_tokens_per_accepted": if p.accepted > 0 { json!(round_int(f(&p.tokens) / a)) } else { Value::Null },
            "cost_usd_known_per_accepted": if p.accepted > 0 { json!(round_to(p.usd / a, 4)) } else { Value::Null },
            "false_acceptance_rate": if p.audited > 0 { json!(round_to(p.false_accepted as f64 / p.audited as f64, 3)) } else { Value::Null },
        }));
    }
    Ok(json!({"primary_runs": runs.len(), "auto_accept_rate": if total > 0.0 { json!(round_to(aa / total, 3)) } else { Value::Null },
              "reviewer_escalation_rate": if total > 0.0 { json!(round_to(escalated as f64 / total, 3)) } else { Value::Null },
              "paths": out_paths}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::testutil::{agent, mem};
    use rusqlite::params;

    fn mk(c: &Connection, parent: Option<&str>, accepted: i64, tokens: Option<i64>, arm: &str, calls: i64) -> String {
        let t = db::now();
        let (iid, mid, tid, rid) = (db::new_id("int"), db::new_id("mis"), db::new_id("tsk"), db::new_id("run"));
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, parent_intent_id, created_at) VALUES (?,?,?,?,?,?)", params![iid, "x", "x", "low", parent, t]).unwrap();
        c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", params![mid, iid, "NEW", t, t]).unwrap();
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", params![tid, mid, "debugging", "x", t]).unwrap();
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, mode, cost, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
                  params![rid, mid, tid, "claude:default@haiku", t, t, "done", accepted, "primary",
                          db::dumps(&json!({"total_tokens": tokens, "wall_time_s": 2.0})), db::dumps(&json!({"effort": {"arm": arm, "applied": "low"}}))]).unwrap();
        for _ in 0..calls {
            c.execute("INSERT INTO ollaya_decisions(decision_id, contract, contract_version, input_digest, intent_id, cached, created_at) VALUES (?,?,?,?,?,0,?)",
                      params![db::new_id("oll"), "c", "1", "d", iid, t]).unwrap();
        }
        iid
    }
    fn by_arm(c: &Connection) -> BTreeMap<String, Value> {
        summary(c, "arm", None).unwrap().into_iter().map(|r| (r["arm"].as_str().unwrap().to_string(), r)).collect()
    }

    #[test]
    fn cost_per_accepted_counts_retries_as_cost() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        let a1 = mk(&c, None, 0, Some(1000), "treatment", 2);
        mk(&c, Some(&a1), 1, Some(500), "treatment", 1); // retry under the same root, accepted
        mk(&c, None, 1, Some(400), "control", 0);
        mk(&c, None, 0, Some(900), "control", 0); // never accepted: its tokens still count
        let s = by_arm(&c);
        assert_eq!((&s["treatment"]["outcomes"], &s["treatment"]["accepted"]), (&json!(1), &json!(1)));
        assert_eq!((&s["treatment"]["tokens_per_accepted"], &s["treatment"]["attempts_per_outcome"]), (&json!(1500), &json!(2.0)));
        assert_eq!(s["treatment"]["decision_calls_per_outcome"], json!(3.0));
        assert_eq!((&s["control"]["outcomes"], &s["control"]["accept_rate"], &s["control"]["tokens_per_accepted"]), (&json!(2), &json!(0.5), &json!(1300)));
    }

    #[test]
    fn unknown_tokens_stay_unknown() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        mk(&c, None, 1, None, "control", 0);
        mk(&c, None, 1, Some(100), "control", 0);
        let r = &summary(&c, "arm", None).unwrap()[0];
        assert_eq!((&r["token_coverage"], &r["tokens_per_accepted"]), (&json!(0.5), &json!(100)));
    }

    fn overhead(c: &Connection, mode: &str, tokens: Option<i64>) {
        let iid = mk(c, None, 0, tokens, "control", 0);
        c.execute("UPDATE runs SET accepted=NULL, mode=? WHERE mission_id IN (SELECT mission_id FROM missions WHERE intent_id=?)", params![mode, iid]).unwrap();
    }

    #[test]
    fn aggregates_reconcile_with_runs() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        let a1 = mk(&c, None, 0, Some(1000), "control", 0);
        mk(&c, Some(&a1), 1, Some(500), "control", 0); // retry, accepted
        mk(&c, None, 1, None, "control", 0); // unknown usage stays unknown
        mk(&c, None, 0, Some(300), "control", 0);
        overhead(&c, "shadow", Some(700)); // measurement overhead is never part of an outcome
        overhead(&c, "replay", None);
        let r = reconcile(&c, None).unwrap();
        assert_eq!(r["ok"], true, "{}", r["checks"]);
        assert_eq!((&r["outcomes"], &r["attempts"], &r["accepted_outcomes"]), (&json!(3), &json!(4), &json!(2)));
        assert_eq!((&r["primary"]["known"], &r["primary"]["unknown_runs"]), (&json!(1800), &json!(1)));
        assert_eq!((&r["overhead"]["shadow"]["known"], &r["overhead"]["replay"]["unknown_runs"]), (&json!(700), &json!(1)));
        assert_eq!(r["overall"]["known"], json!(2500));
        let o = outcomes(&c, None).unwrap().into_iter().find(|x| x["root"] == a1.as_str()).unwrap();
        assert_eq!((&o["known_tokens"], &o["unknown_attempts"], &o["tokens"]), (&json!(1500), &json!(0), &json!(1500)));
        let ag = &attempts_by_agent(&c, None).unwrap()[0];
        assert_eq!((&ag["attempts"], &ag["accepted"], &ag["rejected"], &ag["unknown_attempts"]), (&json!(4), &json!(2), &json!(2), &json!(1)));
    }

    #[test]
    fn reconcile_detects_work_after_acceptance() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        let a1 = mk(&c, None, 1, Some(100), "control", 0);
        mk(&c, Some(&a1), 0, Some(100), "control", 0); // a retry after an accepted attempt is an accounting bug
        let r = reconcile(&c, None).unwrap();
        assert!(r["ok"] == false && r["checks"]["accepted_attempt_ends_the_chain"] == false);
    }

    #[test]
    fn components_stay_distinct_and_unknown_money_is_never_zero() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        let iid = mk(&c, None, 1, Some(1100), "control", 0);
        c.execute("UPDATE runs SET cost=? WHERE mission_id IN (SELECT mission_id FROM missions WHERE intent_id=?)",
                  params![db::dumps(&json!({"total_tokens": 1100, "input_fresh_tokens": 100, "cache_read_tokens": 900, "output_tokens": 100, "monetary_estimated_usd": 0.02})), iid]).unwrap();
        let iid2 = mk(&c, None, 1, Some(500), "control", 0); // runtime reports neither components nor money
        let o: BTreeMap<String, Value> = outcomes(&c, None).unwrap().into_iter().map(|x| (x["root"].as_str().unwrap().to_string(), x)).collect();
        let (a, b) = (&o[&iid], &o[&iid2]);
        assert_eq!((&a["fresh_tokens"], &a["cache_read_tokens"], &a["output_tokens"]), (&json!(100), &json!(900), &json!(100)));
        assert_eq!((&a["money_estimated_usd"], &a["money_known_usd"], &a["money_unknown_attempts"]), (&json!(0.02), &json!(0), &json!(0)));
        assert_eq!((&b["money_unknown_attempts"], &b["component_unknown_attempts"]), (&json!(1), &json!(1)));
        let r = reconcile(&c, None).unwrap();
        assert_eq!(r["ok"], true, "{}", r["checks"]);
        let row = &summary(&c, "bucket", None).unwrap()[0];
        assert_eq!((&row["cache_read_per_accepted"], &row["money_unknown_attempts"]), (&json!(450), &json!(1)));
    }
}
