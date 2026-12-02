//! Supervision reads of daemon.py (ControlPlane.approvals/missions/mission/runs/routing/tree/tokens, chains,
//! run_rejection, run_outcome). Pure functions over a connection: the HTTP layer and the tests share them.
use crate::error::Result;
use crate::security::truthy;
use crate::util::{prefix, py_add, py_str, py_sum, query_map, query_maps, suffix};
use crate::{breakers, uiapi};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// `db.loads(x) or {}` over a JSON text column held as a string value.
pub fn jl(v: Option<&Value>) -> Value {
    v.and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok()).filter(truthy).unwrap_or_else(|| json!({}))
}

fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&Value::Null)
}

/// mission_id -> (1-based attempt, root mission id) over parent_mission_id links, in creation order.
pub struct Chains {
    pub order: Vec<String>,
    pub map: HashMap<String, (i64, String)>,
}

pub fn chains(conn: &Connection) -> Result<Chains> {
    let mut st = conn.prepare_cached("SELECT mission_id, parent_mission_id FROM missions ORDER BY created_at, rowid")?;
    let rows: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    let parent: HashMap<&str, Option<&str>> = rows.iter().map(|(m, p)| (m.as_str(), p.as_deref())).collect();
    let mut seen: HashMap<String, i64> = HashMap::new();
    let (mut order, mut map) = (vec![], HashMap::new());
    for (mid, _) in &rows {
        let mut root = mid.as_str();
        let mut hops = 0;
        while let Some(Some(p)) = parent.get(root).copied().map(|p| p.filter(|p| parent.contains_key(p))) {
            root = p;
            hops += 1;
            if hops > rows.len() {
                break; // a cycle cannot occur; never loop forever on corrupt data
            }
        }
        let n = seen.entry(root.to_string()).or_insert(0);
        *n += 1;
        map.insert(mid.clone(), (*n, root.to_string()));
        order.push(mid.clone());
    }
    Ok(Chains { order, map })
}

fn strs(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.iter().map(|x| json!(prefix(&py_str(x), 500))).collect(),
        _ => vec![],
    }
}

/// Plain-text reason a run was not accepted, from stored facts only. None if not rejected.
pub fn run_rejection(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    let Some(r) = query_map(conn, "SELECT accepted, failure_type, worker_return FROM runs WHERE run_id=?", [run_id])? else { return Ok(None) };
    if r["accepted"].as_i64() != Some(0) {
        return Ok(None);
    }
    let mut ev: HashMap<String, (bool, Value)> = HashMap::new();
    for e in query_maps(conn, "SELECT evaluator_type, passed, evidence FROM evaluations WHERE run_id=? ORDER BY created_at, rowid", [run_id])? {
        ev.insert(py_str(&e["evaluator_type"]), (truthy(&e["passed"]), jl(e.get("evidence"))));
    }
    let mut parts: Vec<String> = vec![];
    if let Some((false, e)) = ev.get("human") {
        if truthy(get(e, "reason")) {
            parts.push(format!("rejected by the Sovereign: {}", py_str(&e["reason"])));
        }
    }
    for kind in ["deterministic", "runtime"] {
        let Some((_, e)) = ev.get(kind) else { continue };
        let results = e.get("checks").filter(|c| truthy(c)).and_then(|c| c.get("results")).and_then(Value::as_array).cloned().unwrap_or_default();
        for c in results {
            if c.get("exit_code").and_then(Value::as_i64) != Some(0) {
                let raw = [get(&c, "brief"), get(&c, "tail")].into_iter().find(|v| truthy(v)).map(py_str).unwrap_or_default();
                let tail = suffix(&raw.split_whitespace().collect::<Vec<_>>().join(" "), 300);
                let code = match c.get("exit_code") {
                    Some(v) if !v.is_null() => py_str(v),
                    _ => "timeout".into(),
                };
                parts.push(format!("check failed: {} (exit {code})", py_str(get(&c, "cmd"))) + &if tail.is_empty() { String::new() } else { format!(": {tail}") });
            }
        }
    }
    if let Some((false, e)) = ev.get("independent_verifier") {
        parts.push(format!("verifier: {}", if truthy(get(e, "reason")) { py_str(&e["reason"]) } else { "rejected".into() }));
    }
    if let Some((false, e)) = ev.get("grounding") {
        let un: Vec<String> = get(e, "unresolved").as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
        parts.push(format!("cited evidence does not resolve: {}", un.join(", ")));
    }
    if parts.is_empty() {
        if let Some(rej) = query_map(conn, "SELECT payload FROM events WHERE run_id=? AND kind='run.autonomous_reject' ORDER BY ts DESC LIMIT 1", [run_id])? {
            parts.extend(strs(get(&jl(rej.get("payload")), "unmet")).iter().map(py_str));
        }
    }
    if parts.is_empty() {
        let wr = jl(r.get("worker_return"));
        if let Some(st) = wr.get("STATUS").filter(|s| !s.is_null() && s.as_str() != Some("DONE")) {
            let mut s = format!("worker reported {}", py_str(st));
            if truthy(get(&wr, "NEXT_ACTION")) {
                s += &format!(": {}", py_str(&wr["NEXT_ACTION"]));
            }
            parts.push(s);
        }
    }
    if parts.is_empty() && truthy(&r["failure_type"]) {
        parts.push(format!("failed: {}", py_str(&r["failure_type"])));
    }
    let joined = prefix(&parts.join("; "), 1500);
    Ok((!joined.is_empty()).then_some(joined))
}

/// What the final run reported and what verification found; null fields when unknown.
pub fn run_outcome(conn: &Connection, run_id: Option<&str>) -> Result<Value> {
    let mut out = json!({"result": null, "evidence": [], "tests": [], "risks": [], "verification": {"status": null, "detail": null},
                         "rejection_reason": null});
    let Some(run_id) = run_id else { return Ok(out) };
    let Some(r) = query_map(conn, "SELECT worker_return, verification_status FROM runs WHERE run_id=?", [run_id])? else { return Ok(out) };
    let wr = jl(r.get("worker_return"));
    out["result"] = match wr.get("RESULT") {
        Some(v) if !v.is_null() => json!(prefix(&py_str(v), 2048)),
        _ => Value::Null,
    };
    out["evidence"] = json!(strs(get(&wr, "EVIDENCE")));
    out["tests"] = json!(strs(get(&wr, "TESTS")));
    out["risks"] = json!(strs(get(&wr, "RISKS")));
    out["rejection_reason"] = json!(run_rejection(conn, run_id)?);
    let mut detail = Value::Null;
    for e in query_maps(conn, "SELECT evidence FROM evaluations WHERE run_id=? ORDER BY created_at DESC, rowid DESC", [run_id])? {
        let res = jl(e.get("evidence")).get("checks").filter(|c| truthy(c)).and_then(|c| c.get("results")).and_then(Value::as_array).cloned();
        if let Some(res) = res.filter(|r| !r.is_empty()) {
            let bad: Vec<String> = res.iter().filter(|c| c.get("exit_code").and_then(Value::as_i64) != Some(0))
                .map(|c| format!("{} (exit {})", py_str(get(c, "cmd")), py_str(get(c, "exit_code")))).collect();
            detail = json!(if bad.is_empty() { format!("{} check(s) passed", res.len()) } else { format!("failed: {}", bad.join("; ")) });
            break;
        }
    }
    out["verification"] = json!({"status": r["verification_status"], "detail": detail});
    Ok(out)
}

pub fn approvals(conn: &Connection) -> Result<Vec<Value>> {
    let mut out = vec![];
    for m in query_maps(conn, "SELECT m.mission_id, i.raw_request, m.updated_at FROM missions m
                               JOIN intents i ON i.intent_id=m.intent_id WHERE m.state='BLOCKED' ORDER BY m.updated_at DESC", [])? {
        let mid = py_str(&m["mission_id"]);
        if query_map(conn, "SELECT 1 FROM events WHERE mission_id=? AND kind='approval.ack' LIMIT 1", [&mid])?.is_some() {
            continue;
        }
        let ev = query_map(conn, "SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition' ORDER BY ts DESC LIMIT 1", [&mid])?;
        out.push(json!({"kind": "blocked_mission", "mission_id": mid, "intent": m["raw_request"],
                        "reason": ev.map(|e| jl(e.get("payload")).get("reason").cloned().unwrap_or(Value::Null)).unwrap_or(Value::Null), "since": m["updated_at"]}));
    }
    for r in query_maps(conn, "SELECT r.run_id, r.agent_id, i.raw_request, r.ended_at FROM runs r
                               JOIN missions m ON m.mission_id=r.mission_id JOIN intents i ON i.intent_id=m.intent_id
                               WHERE r.accepted IS NULL AND r.ended_at IS NOT NULL AND r.mode='primary'
                                 AND (m.state='VERIFYING' OR json_extract(r.metadata, '$.acceptance_correction') IS NOT NULL)
                                 AND NOT EXISTS (SELECT 1 FROM evaluations e WHERE e.run_id=r.run_id AND e.evaluator_type='human')", [])? {
        out.push(json!({"kind": "awaiting_verdict", "run_id": r["run_id"], "agent_id": r["agent_id"], "intent": r["raw_request"], "since": r["ended_at"]}));
    }
    Ok(out)
}

/// Supervision summary: intent, state, selected agent, verification, duration, CostVector summary, why.
pub fn missions(conn: &Connection, state: Option<&str>, limit: i64, origin: &str, active: bool, offset: i64) -> Result<Vec<Value>> {
    let sql = format!("SELECT m.mission_id, m.state, m.updated_at, m.created_at, m.parent_mission_id, i.raw_request,
                              CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk, i.title, i.summary, p.name AS project
                       FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                       LEFT JOIN projects p ON p.project_id=m.project_id
                       WHERE (? IS NULL OR m.state=?) AND {} AND {} ORDER BY m.updated_at DESC LIMIT ? OFFSET ?",
                      uiapi::origin_sql(Some(origin)), if active { uiapi::active_sql() } else { "1".into() });
    let rows = query_maps(conn, &sql, rusqlite::params![state, state, limit.clamp(1, 500), offset.max(0)])?;
    let ch = chains(conn)?;
    let ids: Vec<String> = rows.iter().map(|m| py_str(&m["mission_id"])).collect();
    let wf = uiapi::workflows(conn, &ids)?;
    let mut out = vec![];
    for m in rows {
        let mid = py_str(&m["mission_id"]);
        let r = query_map(conn, "SELECT r.run_id, r.agent_id, r.mode, r.execution_status, r.verification_status, r.accepted,
                                        r.acceptance_source, r.failure_type, r.started_at, r.ended_at, r.cost, t.bucket,
                                        rd.rationale, rd.exploration
                                 FROM runs r JOIN tasks t ON t.task_id=r.task_id
                                 LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
                                 WHERE r.mission_id=? AND r.mode='primary' ORDER BY r.started_at DESC LIMIT 1", [&mid])?;
        let (attempt, root) = ch.map.get(&mid).cloned().unwrap_or((1, mid.clone()));
        let mut item = m.clone();
        item.insert("attempt".into(), json!(attempt));
        item.insert("root_mission_id".into(), json!(root));
        let mut w = Map::new();
        w.insert("stage".into(), json!(py_str(&m["state"]).to_lowercase()));
        if let Some(Value::Object(x)) = wf.get(&mid) {
            w.extend(x.clone());
        }
        item.insert("workflow".into(), Value::Object(w));
        if let Some(r) = r {
            let c = jl(r.get("cost"));
            let cost: Map<String, Value> = ["total_tokens", "input_fresh_tokens", "cache_read_tokens", "output_tokens", "reasoning_tokens", "monetary_known_usd",
                "monetary_estimated_usd", "verification_cost_s", "human_attention", "telemetry"].iter()
                .map(|k| (k.to_string(), c.get(*k).cloned().unwrap_or(Value::Null))).collect();
            for (k, v) in [("run_id", r["run_id"].clone()), ("agent_id", r["agent_id"].clone()), ("bucket", r["bucket"].clone()),
                           ("execution", r["execution_status"].clone()), ("verification", r["verification_status"].clone()),
                           ("accepted", r["accepted"].clone()), ("acceptance_source", r["acceptance_source"].clone()),
                           ("failure_type", r["failure_type"].clone()), ("duration_s", get(&c, "wall_time_s").clone()),
                           ("cost", Value::Object(cost)), ("why", r["rationale"].clone()), ("exploration", json!(truthy(&r["exploration"])))] {
                item.insert(k.into(), v);
            }
        }
        out.push(Value::Object(item));
    }
    Ok(out)
}

pub fn mission(conn: &Connection, mission_id: &str) -> Result<Option<Value>> {
    let Some(m) = query_map(conn, "SELECT m.*, i.title, i.summary, i.raw_request, p.name AS project FROM missions m
                                   JOIN intents i ON i.intent_id=m.intent_id LEFT JOIN projects p ON p.project_id=m.project_id
                                   WHERE m.mission_id=?", [mission_id])? else { return Ok(None) };
    let tasks: Vec<Value> = query_maps(conn, "SELECT task_id, bucket, description, state FROM tasks WHERE mission_id=?", [mission_id])?
        .into_iter().map(Value::Object).collect();
    let mut runs: Vec<Value> = vec![];
    for r in query_maps(conn, "SELECT run_id, agent_id, status, accepted, failure_type, started_at, ended_at, cost, worker_return, mode
                               FROM runs WHERE mission_id=? ORDER BY started_at", [mission_id])? {
        let mut d = r.clone();
        let wr = jl(d.remove("worker_return").as_ref());
        d.remove("mode");
        let result = match wr.get("RESULT") {
            Some(v) if !v.is_null() => json!(prefix(&py_str(v), 2048)),
            _ => Value::Null,
        };
        d.insert("result".into(), result);
        d.insert("rejection_reason".into(), json!(run_rejection(conn, &py_str(&r["run_id"]))?));
        runs.push(Value::Object(d));
    }
    let mut events: Vec<Value> = vec![];
    for e in query_maps(conn, "SELECT ts, kind, payload FROM events WHERE mission_id=? ORDER BY ts", [mission_id])? {
        let mut o = Map::new();
        o.insert("ts".into(), e["ts"].clone());
        o.insert("kind".into(), e["kind"].clone());
        if let Value::Object(p) = jl(e.get("payload")) {
            o.extend(p);
        }
        events.push(Value::Object(o));
    }
    let ch = chains(conn)?;
    let (attempt, root) = ch.map.get(mission_id).cloned().unwrap_or((1, mission_id.to_string()));
    let mut attempts = vec![];
    for mid in ch.order.iter().filter(|k| ch.map[*k].1 == root) {
        let a = query_map(conn, "SELECT m.state, r.agent_id, r.failure_type, r.accepted FROM missions m LEFT JOIN runs r
                                 ON r.run_id=(SELECT run_id FROM runs WHERE mission_id=m.mission_id AND mode='primary'
                                              ORDER BY started_at DESC LIMIT 1) WHERE m.mission_id=?", [mid])?;
        if let Some(a) = a {
            attempts.push(json!({"mission_id": mid, "state": a["state"], "agent_id": a["agent_id"], "failure_type": a["failure_type"],
                                 "accepted": if a["accepted"].is_null() { Value::Null } else { json!(truthy(&a["accepted"])) }}));
        }
    }
    let final_run = runs.last().map(|r| py_str(&r["run_id"]));
    let prim = query_map(conn, "SELECT run_id FROM runs WHERE mission_id=? AND mode='primary' ORDER BY started_at DESC LIMIT 1", [mission_id])?
        .map(|r| py_str(&r["run_id"]));
    // one brief per run: the latest run.brief event for that run (first-seen position, latest value, like a Python dict)
    let (mut order, mut by_run): (Vec<String>, HashMap<String, Value>) = (vec![], HashMap::new());
    for e in events.iter().filter(|e| e["kind"] == "run.brief") {
        let rid = py_str(get(e, "run_id"));
        if !by_run.contains_key(&rid) {
            order.push(rid.clone());
        }
        by_run.insert(rid, e.clone());
    }
    let briefs: Vec<Value> = order.iter().map(|k| by_run[k].clone()).collect();
    let mut out = m;
    out.insert("tasks".into(), json!(tasks));
    out.insert("runs".into(), json!(runs));
    out.insert("events".into(), json!(events));
    out.insert("attempt".into(), json!(attempt));
    out.insert("root_mission_id".into(), json!(root));
    out.insert("attempts".into(), json!(attempts));
    out.insert("outcome".into(), run_outcome(conn, prim.as_deref().or(final_run.as_deref()))?);
    out.insert("briefs".into(), json!(briefs));
    Ok(Some(Value::Object(out)))
}

pub fn runs(conn: &Connection, limit: i64) -> Result<Vec<Value>> {
    Ok(query_maps(conn, "SELECT r.run_id, r.mission_id, r.agent_id, r.status, r.accepted, r.failure_type, r.started_at, r.ended_at, r.cost, t.bucket
                         FROM runs r JOIN tasks t ON t.task_id=r.task_id ORDER BY r.started_at DESC LIMIT ?", [limit])?
        .into_iter().map(|mut r| {
            let c = r.get("cost").and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null);
            r.insert("cost".into(), c);
            Value::Object(r)
        }).collect())
}

pub fn routing(conn: &Connection, limit: i64) -> Result<Vec<Value>> {
    Ok(query_maps(conn, "SELECT routing_id, task_id, selected_agent_id, exploration, rationale, created_at FROM routing_decisions
                         ORDER BY created_at DESC LIMIT ?", [limit])?.into_iter().map(Value::Object).collect())
}

fn duration(started: &Value, ended: &Value, cost: &Value) -> Value {
    if let Some(w) = cost.get("wall_time_s").filter(|w| !w.is_null()) {
        if let Some(f) = w.as_f64().or_else(|| w.as_str().and_then(|s| s.trim().parse().ok())) {
            return json!(f);
        }
    }
    if let (Some(s), Some(e)) = (started.as_str().filter(|s| !s.is_empty()), ended.as_str().filter(|s| !s.is_empty())) {
        if let (Ok(s), Ok(e)) = (chrono::DateTime::parse_from_rfc3339(s), chrono::DateTime::parse_from_rfc3339(e)) {
            return json!(((e - s).num_microseconds().unwrap_or(0) as f64 / 1e6).max(0.0));
        }
    }
    Value::Null
}

/// Sum of the non-null numeric fields (`sum(x[k] for x in xs if x[k] is not None)`).
fn sum_of(items: &[Value], k: &str) -> Value {
    py_sum(items.iter().map(|x| get(x, k)).filter(|v| !v.is_null()))
}

fn agg(items: &[Value]) -> (Value, Value, Value) {
    let agent = items.iter().rev().map(|x| get(x, "agent_id")).find(|a| truthy(a)).cloned().unwrap_or(Value::Null);
    (sum_of(items, "duration_s"), sum_of(items, "tokens"), agent)
}

/// Project > mission > task > run hierarchy with state, agent, duration, normalized tokens.
pub fn tree(conn: &Connection, project: Option<&str>, limit: Option<i64>, include_temp: bool) -> Result<Value> {
    const PCOLS: &str = "project_id, name, path, stage, dominant_language, git_sha, created_at, updated_at";
    const MCOLS: &str = "m.mission_id, m.project_id, m.state, m.parent_mission_id, m.created_at, m.updated_at, i.intent_id, i.raw_request, \
                         CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk, i.title, i.summary FROM missions m \
                         JOIN intents i ON i.intent_id=m.intent_id";
    let lim = limit.map(|l| format!(" LIMIT {l}")).unwrap_or_default();
    let scoped = "m.project_id=?1 OR m.project_id IN (SELECT project_id FROM projects WHERE name=?1)";
    let (proj_rows, missions_rows, tasks_rows, runs_rows) = if let Some(p) = project.filter(|p| !p.is_empty()) {
        (query_maps(conn, &format!("SELECT {PCOLS} FROM projects WHERE project_id=?1 OR name=?1 ORDER BY name ASC"), [p])?,
         query_maps(conn, &format!("SELECT {MCOLS} WHERE {scoped} ORDER BY m.created_at DESC{lim}"), [p])?,
         query_maps(conn, &format!("SELECT t.task_id, t.mission_id, t.parent_task_id, t.bucket, t.description, t.state, t.created_at \
                                    FROM tasks t JOIN missions m ON m.mission_id=t.mission_id WHERE {scoped} ORDER BY t.created_at ASC"), [p])?,
         query_maps(conn, &format!("SELECT r.run_id, r.mission_id, r.task_id, r.agent_id, r.status, r.started_at, r.ended_at, r.cost, r.usage \
                                    FROM runs r JOIN missions m ON m.mission_id=r.mission_id WHERE {scoped} ORDER BY r.started_at ASC"), [p])?)
    } else {
        (query_maps(conn, &format!("SELECT {PCOLS} FROM projects ORDER BY name ASC"), [])?,
         query_maps(conn, &format!("SELECT {MCOLS} ORDER BY m.created_at DESC{lim}"), [])?,
         query_maps(conn, "SELECT task_id, mission_id, parent_task_id, bucket, description, state, created_at FROM tasks ORDER BY created_at ASC", [])?,
         query_maps(conn, "SELECT run_id, mission_id, task_id, agent_id, status, started_at, ended_at, cost, usage FROM runs ORDER BY started_at ASC", [])?)
    };
    let ch = chains(conn)?;
    let mut runs_by_task: HashMap<String, Vec<Value>> = HashMap::new();
    for r in &runs_rows {
        let (c, u) = (jl(r.get("cost")), jl(r.get("usage")));
        let dur = duration(&r["started_at"], &r["ended_at"], &c);
        let tok = get(&c, "total_tokens").clone();
        runs_by_task.entry(py_str(&r["task_id"])).or_default().push(json!({
            "run_id": r["run_id"], "task_id": r["task_id"], "mission_id": r["mission_id"], "agent_id": r["agent_id"], "agent": r["agent_id"],
            "status": r["status"], "state": r["status"], "started_at": r["started_at"], "ended_at": r["ended_at"],
            "duration_s": dur, "duration": dur, "tokens": tok, "normalized_tokens": tok, "cost": c, "usage": u}));
    }
    let mut tasks_by_mission: HashMap<String, Vec<Value>> = HashMap::new();
    for t in &tasks_rows {
        let truns = runs_by_task.remove(&py_str(&t["task_id"])).unwrap_or_default();
        let (tdur, ttok) = (sum_of(&truns, "duration_s"), sum_of(&truns, "tokens"));
        let tagent = truns.last().map(|r| r["agent_id"].clone()).unwrap_or(Value::Null);
        tasks_by_mission.entry(py_str(&t["mission_id"])).or_default().push(json!({
            "task_id": t["task_id"], "mission_id": t["mission_id"], "parent_task_id": t["parent_task_id"], "bucket": t["bucket"],
            "description": t["description"], "state": t["state"], "status": t["state"], "created_at": t["created_at"],
            "agent_id": tagent, "agent": tagent, "duration_s": tdur, "duration": tdur, "tokens": ttok, "normalized_tokens": ttok, "runs": truns}));
    }
    // project_id (None = no project) -> missions, in first-seen order
    let mut missions_by_proj: Vec<(Option<String>, Vec<Value>)> = vec![];
    for m in &missions_rows {
        let mid = py_str(&m["mission_id"]);
        let mtasks = tasks_by_mission.remove(&mid).unwrap_or_default();
        let (mdur, mtok, magent) = agg(&mtasks);
        let (attempt, root) = ch.map.get(&mid).cloned().unwrap_or((1, mid.clone()));
        let item = json!({
            "mission_id": mid, "project_id": m["project_id"], "parent_mission_id": m["parent_mission_id"], "intent_id": m["intent_id"],
            "raw_request": m["raw_request"], "title": m["title"], "summary": m["summary"], "attempt": attempt, "root_mission_id": root,
            "risk": m["risk"], "state": m["state"], "status": m["state"], "created_at": m["created_at"], "updated_at": m["updated_at"],
            "agent_id": magent, "agent": magent, "duration_s": mdur, "duration": mdur, "tokens": mtok, "normalized_tokens": mtok, "tasks": mtasks});
        let key = m["project_id"].as_str().map(str::to_string);
        match missions_by_proj.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(item),
            None => missions_by_proj.push((key, vec![item])),
        }
    }
    let mut hidden: Vec<String> = vec![];
    let mut proj_rows = proj_rows;
    if project.is_none_or(str::is_empty) && !include_temp {
        hidden = proj_rows.iter().filter(|p| uiapi::is_temp(&py_str(&p["path"]))).map(|p| py_str(&p["project_id"])).collect();
        proj_rows.retain(|p| !hidden.contains(&py_str(&p["project_id"])));
    }
    let mut out = vec![];
    for p in &proj_rows {
        let pid = p["project_id"].as_str().map(str::to_string);
        let pm = missions_by_proj.iter_mut().find(|(k, _)| *k == pid).map(|(_, v)| std::mem::take(v)).unwrap_or_default();
        let (pdur, ptok, pagent) = agg(&pm);
        out.push(json!({
            "project_id": p["project_id"], "name": p["name"], "path": p["path"], "stage": p["stage"],
            "state": if truthy(&p["stage"]) { p["stage"].clone() } else { json!("active") },
            "status": if truthy(&p["stage"]) { p["stage"].clone() } else { json!("active") },
            "dominant_language": p["dominant_language"], "git_sha": p["git_sha"], "created_at": p["created_at"], "updated_at": p["updated_at"],
            "agent_id": pagent, "agent": pagent, "duration_s": pdur, "duration": pdur, "tokens": ptok, "normalized_tokens": ptok, "missions": pm}));
    }
    let known: Vec<String> = proj_rows.iter().map(|p| py_str(&p["project_id"])).collect();
    for (opid, om) in &missions_by_proj {
        if opid.as_ref().is_none_or(|o| !known.contains(o) && !hidden.contains(o)) {
            let (odur, otok, oagent) = agg(om);
            out.push(json!({
                "project_id": opid.clone().unwrap_or_else(|| "unassigned".into()), "name": "unassigned", "path": "", "stage": null,
                "state": "active", "status": "active", "dominant_language": null, "git_sha": null, "created_at": null, "updated_at": null,
                "agent_id": oagent, "agent": oagent, "duration_s": odur, "duration": odur, "tokens": otok, "normalized_tokens": otok,
                "missions": om}));
        }
    }
    Ok(json!({"projects": out}))
}

/// Token spend accounting: today total, per project, per agent; unknown usage estimated, never zero.
pub fn tokens(conn: &Connection, since: Option<&str>) -> Result<Value> {
    let today_start = chrono::Utc::now().format("%Y-%m-%dT00:00:00.000000Z").to_string();
    let since_ts = since.filter(|s| !s.is_empty()).unwrap_or(&today_start).to_string();
    let today = breakers::tokens_spent(conn, &since_ts, "1=1")?;
    let blank = |k: &str, id: &Value, name: Option<&Value>| {
        let mut m = Map::new();
        m.insert(k.into(), id.clone());
        if let Some(n) = name {
            m.insert("name".into(), n.clone());
        }
        for f in ["known", "estimated_unknown", "unknown_runs", "total"] {
            m.insert(f.into(), json!(0));
        }
        m
    };
    let mut projects: Vec<Map<String, Value>> = vec![];
    for r in query_maps(conn, "SELECT project_id, name FROM projects", [])? {
        projects.push(blank("project_id", &r["project_id"], Some(&r["name"])));
    }
    let mut agents: Vec<Map<String, Value>> = vec![];
    for r in query_maps(conn, "SELECT agent_id FROM agents", [])? {
        agents.push(blank("agent_id", &r["agent_id"], None));
    }
    let rows = query_maps(conn, "SELECT r.agent_id, r.cost, m.project_id, COALESCE(p.name, m.project_id, 'unassigned') AS project_name FROM runs r
                                 LEFT JOIN missions m ON m.mission_id=r.mission_id LEFT JOIN projects p ON p.project_id=m.project_id
                                 WHERE r.started_at >= ? AND r.ended_at IS NOT NULL", [&since_ts])?;
    let bump = |list: &mut Vec<Map<String, Value>>, key: &str, id: Value, name: Option<Value>, k: &Value, eu: &Value, ur: i64| {
        let at = match list.iter().position(|m| m.get(key) == Some(&id)) {
            Some(i) => i,
            None => {
                list.push(blank(key, &id, name.as_ref()));
                list.len() - 1
            }
        };
        let m = &mut list[at];
        m.insert("known".into(), py_add(&m["known"], k));
        m.insert("estimated_unknown".into(), py_add(&m["estimated_unknown"], eu));
        m.insert("unknown_runs".into(), py_add(&m["unknown_runs"], &json!(ur)));
        m.insert("total".into(), py_add(&m["total"], &py_add(k, eu)));
    };
    for r in &rows {
        let c = jl(r.get("cost"));
        let (k, eu, ur) = match c.get("total_tokens").filter(|t| !t.is_null()) {
            Some(t) => (t.clone(), json!(0), 0),
            None => {
                let legacy = c.get("legacy_tokens").filter(|l| truthy(l)).and_then(|l| l.get("tokens")).filter(|t| truthy(t)).cloned();
                (json!(0), legacy.unwrap_or(json!(breakers::UNKNOWN_USAGE_ESTIMATE)), 1)
            }
        };
        let pid = if r["project_id"].is_null() { json!("unassigned") } else { r["project_id"].clone() };
        bump(&mut projects, "project_id", pid, Some(r["project_name"].clone()), &k, &eu, ur);
        bump(&mut agents, "agent_id", r["agent_id"].clone(), None, &k, &eu, ur);
    }
    let sorted = |mut v: Vec<Map<String, Value>>| {
        v.sort_by(|a, b| b["total"].as_f64().partial_cmp(&a["total"].as_f64()).unwrap_or(std::cmp::Ordering::Equal)); // stable, like Python sorted(reverse=True)
        v.into_iter().map(Value::Object).collect::<Vec<_>>()
    };
    let mut by_mode = Map::new();
    for m in ["primary", "shadow", "replay", "verification"] {
        by_mode.insert(m.into(), breakers::tokens_spent(conn, &since_ts, &format!("mode='{m}'"))?);
    }
    Ok(json!({"today": today, "by_project": sorted(projects), "by_agent": sorted(agents), "by_mode": by_mode}))
}
