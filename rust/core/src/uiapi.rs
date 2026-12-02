//! Port of uiapi.py: read models for the Mac app (additive, docs/API_UI.md): origin-filtered missions with a workflow
//! summary, running work, deduplicated projects, a model leaderboard with both our own merit and the external prior,
//! per-model scoring history and a human-readable log feed. Pure reads of the ledger (except `delete_project`).
use crate::config::realpath;
use crate::error::Result;
use crate::router::{self, PriorTable};
use crate::util::{char_slice, iso_in, py_repr_str, py_str, query_map, query_maps, round_to};
use crate::{champions, db, priors, registry, routerpolicy, security};
use rusqlite::{params_from_iter, Connection};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const SYSTEM_ORIGINS: [&str; 7] = ["replay", "benchmark", "eval", "night", "graph", "swarm", "system"];
pub const TEMP_LIKE: [&str; 3] = ["/private/%", "/tmp/%", "/var/folders/%"];
pub const ACTIVE_STATES: [&str; 8] = ["NEW", "CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "LEARNING"];
/// an unfinished mission untouched this long is stale, not running
pub const ACTIVE_FRESH_H: f64 = 12.0;

fn quoted(xs: &[&str]) -> String {
    xs.iter().map(|x| py_repr_str(x)).collect::<Vec<_>>().join(",")
}

/// A SYSTEM mission: replay/benchmark/eval/night/graph work, a legacy mission with no project or a parent intent and no
/// declared origin, a task-graph node, or anything in a temp project (tests, scratch). Everything else is the Sovereign's.
pub fn system_sql() -> String {
    // no project: a NULL path would make NOT (...) hide the mission
    let tmp = TEMP_LIKE.iter().map(|t| format!("COALESCE(p.path, '') LIKE '{t}'")).collect::<Vec<_>>().join(" OR ");
    format!("(i.origin IN ({}) OR (i.origin IS NULL AND (m.project_id IS NULL OR i.parent_intent_id IS NOT NULL)) OR {tmp} \
             OR EXISTS (SELECT 1 FROM tasks gt WHERE gt.mission_id=m.mission_id AND gt.plan_key IS NOT NULL))", quoted(&SYSTEM_ORIGINS))
}

pub fn origin_sql(origin: Option<&str>) -> String {
    match origin.filter(|o| !o.is_empty()).unwrap_or("user") {
        "system" => system_sql(),
        "all" => "1".into(),
        _ => format!("NOT {}", system_sql()),
    }
}

pub fn active_sql() -> String {
    let cutoff = iso_in(-ACTIVE_FRESH_H * 60.0);
    format!("(m.state IN ({}) AND m.updated_at >= '{cutoff}')", quoted(&ACTIVE_STATES))
}

fn secs(since: Option<&str>) -> Value {
    let Some(s) = since else { return Value::Null };
    match chrono::DateTime::parse_from_rfc3339(&s.replace(' ', "T")) {
        Ok(d) => json!(round_to((chrono::Utc::now() - d.with_timezone(&chrono::Utc)).num_milliseconds() as f64 / 1000.0, 1)),
        Err(_) => Value::Null,
    }
}

fn qs(n: usize) -> String {
    vec!["?"; n].join(",")
}

fn sv<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// Per mission: stage, subtask counts and the first 12 subtasks (state/agent/elapsed). Two queries for any page size.
pub fn workflows(conn: &Connection, mission_ids: &[String]) -> Result<HashMap<String, Value>> {
    if mission_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let q = qs(mission_ids.len());
    let mut out: HashMap<String, Value> = mission_ids
        .iter()
        .map(|m| (m.clone(), json!({"subtasks": {"total": 0, "done": 0, "running": 0, "failed": 0, "queued": 0}, "steps": []})))
        .collect();
    let mut last: HashMap<String, Map<String, Value>> = HashMap::new();
    for r in query_maps(conn, &format!("SELECT task_id, agent_id, started_at, ended_at, accepted FROM runs WHERE mission_id IN ({q}) ORDER BY started_at"),
                        params_from_iter(mission_ids))? {
        last.insert(py_str(&r["task_id"]), r);
    }
    for t in query_maps(conn, &format!("SELECT task_id, mission_id, bucket, description, state FROM tasks \
                                        WHERE mission_id IN ({q}) AND parent_task_id IS NOT NULL ORDER BY created_at"), params_from_iter(mission_ids))? {
        let r = last.get(&py_str(&t["task_id"]));
        let accepted = r.and_then(|r| r["accepted"].as_i64());
        let st = if r.is_some_and(|r| r["ended_at"].is_null()) { "running" }
                 else if sv(&t, "state") == Some("DONE") || accepted == Some(1) { "done" }
                 else if accepted == Some(0) { "failed" }
                 else { "queued" };
        let w = out.get_mut(&py_str(&t["mission_id"])).unwrap();
        w["subtasks"]["total"] = json!(w["subtasks"]["total"].as_i64().unwrap_or(0) + 1);
        w["subtasks"][st] = json!(w["subtasks"][st].as_i64().unwrap_or(0) + 1);
        if w["steps"].as_array().unwrap().len() < 12 {
            w["steps"].as_array_mut().unwrap().push(json!({
                "task_id": t["task_id"], "bucket": t["bucket"], "description": char_slice(sv(&t, "description").unwrap_or(""), 0, 140),
                "state": st, "agent_id": r.map_or(Value::Null, |r| r["agent_id"].clone()),
                "elapsed_s": if st == "running" { secs(r.and_then(|r| sv(r, "started_at"))) } else { Value::Null }}));
        }
    }
    let kids: HashMap<String, i64> = query_maps(conn, &format!("SELECT parent_mission_id, count(*) AS n FROM missions WHERE parent_mission_id IN ({q}) GROUP BY 1"),
                                                params_from_iter(mission_ids))?
        .into_iter().map(|r| (py_str(&r["parent_mission_id"]), r["n"].as_i64().unwrap_or(0))).collect();
    for (m, w) in out.iter_mut() {
        w["children"] = json!(kids.get(m).copied().unwrap_or(0));
    }
    Ok(out)
}

/// Running work: user missions in an unfinished state (fresh), plus every mission the daemon holds a live job for.
pub fn active(conn: &Connection, live_mission_ids: &[String]) -> Result<Value> {
    let live: Vec<String> = live_mission_ids.iter().filter(|m| !m.is_empty()).cloned().collect();
    let in_live = if live.is_empty() { "''".to_string() } else { qs(live.len()) };
    let rows = query_maps(conn, &format!(
        "SELECT m.mission_id, m.state, m.created_at, m.updated_at, i.title, i.raw_request, p.name AS project
         FROM missions m JOIN intents i ON i.intent_id=m.intent_id LEFT JOIN projects p ON p.project_id=m.project_id
         WHERE ((({}) AND NOT {}) OR m.mission_id IN ({in_live}))
         ORDER BY m.created_at DESC LIMIT 50", active_sql(), system_sql()), params_from_iter(&live))?;
    let ids: Vec<String> = rows.iter().map(|r| py_str(&r["mission_id"])).collect();
    let wf = workflows(conn, &ids)?;
    let liveset: HashSet<&String> = live.iter().collect();
    let mut items = vec![];
    for r in &rows {
        let mid = py_str(&r["mission_id"]);
        let run = query_map(conn, "SELECT run_id, agent_id, started_at, mode FROM runs WHERE mission_id=? AND ended_at IS NULL ORDER BY started_at DESC LIMIT 1", [&mid])?;
        let title = match sv(r, "title").filter(|t| !t.is_empty()) {
            Some(t) => json!(t),
            None => json!(char_slice(sv(r, "raw_request").unwrap_or(""), 0, 100)),
        };
        let state = py_str(&r["state"]);
        items.push(json!({
            "mission_id": mid, "title": title, "project": r["project"], "state": state, "stage": state.to_lowercase(),
            "agent_id": run.as_ref().map_or(Value::Null, |r| r["agent_id"].clone()),
            "run_id": run.as_ref().map_or(Value::Null, |r| r["run_id"].clone()), "started_at": r["created_at"],
            "elapsed_s": secs(sv(r, "created_at")), "run_elapsed_s": run.as_ref().map_or(Value::Null, |r| secs(sv(r, "started_at"))),
            "live": liveset.contains(&mid), "workflow": wf[&mid]}));
    }
    Ok(json!({"count": items.len(), "active": items}))
}

// ---- projects -------------------------------------------------------------------------------------------------------

fn canon(path: &str) -> String {
    realpath(Path::new(path)).to_string_lossy().trim_end_matches('/').to_lowercase()
}

pub fn is_temp(path: &str) -> bool {
    let p = realpath(Path::new(path)).to_string_lossy().into_owned();
    ["/private/tmp/", "/private/var/", "/tmp/", "/var/folders/"].iter().any(|t| p.starts_with(t))
}

struct Proj {
    row: Map<String, Value>,
    temp: bool,
    act: String,
    last: String,
}

/// One entry per real project: duplicate ids (same canonical path, or the same name when the twin is a temp/vanished
/// path) merge into the most recently active one; scratch projects (temp dirs) are hidden unless include_system.
pub fn projects(conn: &Connection, include_system: bool, limit: usize) -> Result<Value> {
    let last: HashMap<String, String> = query_maps(conn, "SELECT project_id, max(ts) AS ts FROM (
          SELECT m.project_id, m.updated_at ts FROM missions m UNION ALL
          SELECT m.project_id, r.started_at FROM runs r JOIN missions m ON m.mission_id=r.mission_id) GROUP BY project_id", [])?
        .into_iter().filter_map(|r| Some((sv(&r, "project_id")?.to_string(), sv(&r, "ts")?.to_string()))).collect();
    let cnt: HashMap<String, (i64, i64)> = query_maps(conn, &format!("SELECT project_id, count(*) AS n, sum(state IN ({})) AS a FROM missions GROUP BY 1", quoted(&ACTIVE_STATES)), [])?
        .into_iter().filter_map(|r| Some((sv(&r, "project_id")?.to_string(), (r["n"].as_i64()?, r["a"].as_i64().unwrap_or(0))))).collect();
    let mut order: Vec<String> = vec![];
    let mut merged: HashMap<String, Vec<Proj>> = HashMap::new();
    for p in query_maps(conn, "SELECT * FROM projects", [])? {
        let path = py_str(&p["path"]);
        let temp = is_temp(&path);
        let act = sv(&p, "project_id").and_then(|id| last.get(id)).cloned().unwrap_or_default();
        let lastv = if act.is_empty() { sv(&p, "updated_at").unwrap_or("").to_string() } else { act.clone() };
        // path variants collapse by canonical path; real projects of the same name collapse too (one repo, two ids)
        let key = if temp { canon(&path) } else { format!("name:{}", py_str(&p["name"]).to_lowercase()) };
        if !merged.contains_key(&key) {
            order.push(key.clone());
        }
        merged.entry(key).or_default().push(Proj { row: p, temp, act, last: lastv });
    }
    let mut out: Vec<(String, Value)> = vec![];
    for key in order {
        let mut g = merged.remove(&key).unwrap();
        g.sort_by(|a, b| (&b.act, &b.last).cmp(&(&a.act, &a.last))); // the id that did the work represents the project
        let rep_i = g.iter().position(|x| !x.temp);
        if rep_i.is_none() && !include_system {
            continue;
        }
        let rep_i = rep_i.unwrap_or(0);
        let rep = &g[rep_i];
        let id_of = |x: &Proj| py_str(&x.row["project_id"]);
        let mx = g.iter().map(|x| x.last.as_str()).max().unwrap_or("").to_string();
        let c = |x: &Proj| cnt.get(&id_of(x)).copied().unwrap_or((0, 0));
        out.push((mx.clone(), json!({
            "project_id": rep.row["project_id"], "name": rep.row["name"], "path": rep.row["path"], "stage": rep.row["stage"],
            "language": rep.row["dominant_language"], "last_activity": mx, "temp": rep.temp,
            "missions": g.iter().map(|x| c(x).0).sum::<i64>(), "active": g.iter().map(|x| c(x).1).sum::<i64>(),
            "aliases": g.iter().enumerate().filter(|(i, _)| *i != rep_i).map(|(_, x)| json!({"project_id": x.row["project_id"], "path": x.row["path"]})).collect::<Vec<_>>()})));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.truncate(limit);
    let recent: Vec<Value> = out.iter().take(5).map(|(_, p)| p["project_id"].clone()).collect();
    Ok(json!({"projects": out.into_iter().map(|(_, p)| p).collect::<Vec<_>>(), "recent": recent}))
}

/// A project by id, name or path (an alias id resolves to its merged project).
pub fn project_row(conn: &Connection, ident: &str) -> Result<Option<Map<String, Value>>> {
    query_map(conn, "SELECT * FROM projects WHERE project_id=? OR name=? OR path=? ORDER BY updated_at DESC LIMIT 1", [ident, ident, ident])
}

fn ids_of(conn: &Connection, sql: &str, vals: &[String]) -> Result<Vec<String>> {
    if vals.is_empty() {
        return Ok(vec![]);
    }
    let mut st = conn.prepare(&sql.replace("{qs}", &qs(vals.len())))?;
    let rows = st.query_map(params_from_iter(vals), |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Delete a project and every DB row hanging off it (DB only; the repo folder is never touched). One transaction.
pub fn delete_project(conn: &Connection, ident: &str) -> Result<Option<Value>> {
    let Some(proj) = project_row(conn, ident)? else { return Ok(None) };
    let pid = py_str(&proj["project_id"]);
    let col = |sql: &str, p: &str| -> Result<Vec<String>> {
        let mut st = conn.prepare(sql)?;
        let rows = st.query_map([p], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    };
    let mut ids: HashMap<&str, Vec<String>> = HashMap::new();
    ids.insert("project_id", vec![pid.clone()]);
    ids.insert("intent_id", col("SELECT intent_id FROM intents WHERE project_id=?", &pid)?);
    ids.insert("mission_id", col("SELECT mission_id FROM missions WHERE project_id=?", &pid)?);
    let tasks = ids_of(conn, "SELECT task_id FROM tasks WHERE mission_id IN ({qs})", &ids["mission_id"])?;
    let mut runs = ids_of(conn, "SELECT run_id FROM runs WHERE mission_id IN ({qs})", &ids["mission_id"])?;
    runs.extend(ids_of(conn, "SELECT run_id FROM runs WHERE task_id IN ({qs})", &tasks)?);
    ids.insert("task_id", tasks);
    ids.insert("run_id", runs);
    ids.insert("memory_id", col("SELECT memory_id FROM memory_documents WHERE project_id=?", &pid)?);
    let tables: Vec<String> = {
        let mut st = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE '%fts%' AND name NOT LIKE 'sqlite_%'")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut cols: HashMap<&str, HashSet<String>> = HashMap::new();
    for t in &tables {
        let mut st = conn.prepare(&format!("PRAGMA table_info({t})"))?;
        let rows = st.query_map([], |r| r.get::<_, String>(1))?;
        cols.insert(t.as_str(), rows.collect::<std::result::Result<_, _>>()?);
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let body = || -> Result<()> {
        // children first: finest-grained key to coarsest; a table is cleared by every key column it carries
        for key in ["run_id", "task_id", "memory_id", "mission_id", "intent_id", "project_id"] {
            let vals = &ids[key];
            if vals.is_empty() {
                continue;
            }
            for t in &tables {
                if ["projects", "intents", "missions", "tasks", "runs", "memory_documents"].contains(&t.as_str()) {
                    continue;
                }
                if cols[t.as_str()].contains(key) {
                    conn.execute(&format!("DELETE FROM {t} WHERE {key} IN ({})", qs(vals.len())), params_from_iter(vals))?;
                }
            }
        }
        for (t, key) in [("runs", "run_id"), ("tasks", "task_id"), ("memory_documents", "memory_id"), ("missions", "mission_id"),
                         ("intents", "intent_id"), ("projects", "project_id")] {
            if !ids[key].is_empty() {
                conn.execute(&format!("DELETE FROM {t} WHERE {key} IN ({})", qs(ids[key].len())), params_from_iter(&ids[key]))?;
            }
        }
        Ok(())
    };
    match body() {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(Some(json!({"deleted": pid, "missions": ids["mission_id"].len()})))
}

// ---- leaderboard ----------------------------------------------------------------------------------------------------

/// Where the router sends `bucket` now: an operator pin if still healthy, else the champion, else the best verified
/// p_accept. `pins` = `routerpolicy::pin_status` over the full leaderboard (computed once by the caller).
fn routed_with(conn: &Connection, bucket: &str, board: &[Value], healthy: &HashSet<String>, op: &Value, pins: &[Value]) -> Result<Vec<Value>> {
    let (pin, _locked) = routerpolicy::pin_for(op, bucket);
    let stale = pin.as_ref().is_some_and(|p| pins.iter().any(|s| s["agent_id"].as_str() == Some(p) && s["state"] == "stale"));
    if let Some(p) = pin.filter(|_| !stale) {
        let why = if healthy.contains(&p) { "pinned" } else { "pinned (not healthy: router falls back)" };
        return Ok(vec![json!({"agent_id": p, "why": why})]);
    }
    let champ = champions::champion(conn, bucket)?;
    let lead: Vec<&str> = board.iter().filter(|b| b["bucket"].as_str() == Some(bucket)).filter_map(|b| b["agent_id"].as_str())
        .filter(|a| healthy.contains(*a)).take(3).collect();
    let mut out: Vec<Value> = champ.iter().map(|c| json!({"agent_id": c, "why": "champion"})).collect();
    out.extend(lead.iter().filter(|a| Some(**a) != champ.as_deref()).map(|a| json!({"agent_id": a, "why": "leader"})));
    Ok(out)
}

pub fn routed_to(conn: &Connection, bucket: &str, board: &[Value]) -> Result<Vec<Value>> {
    let healthy: HashSet<String> = registry::healthy_agents(conn)?.iter().map(|a| py_str(&a["agent_id"])).collect();
    let op = routerpolicy::get(conn)?;
    let pins = routerpolicy::pin_status(conn, board)?;
    routed_with(conn, bucket, board, &healthy, &op, &pins)
}

/// (bucket, agent) -> tokens per accepted run, from the cost vectors of finished runs.
fn own(conn: &Connection) -> Result<HashMap<(String, String), Option<i64>>> {
    let mut out = HashMap::new();
    for r in query_maps(conn, "SELECT t.bucket, r.agent_id, SUM(COALESCE(json_extract(r.cost,'$.total_tokens'),0)) tk,
                                    COUNT(DISTINCT CASE WHEN r.accepted=1 THEN r.run_id END) acc
                             FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.ended_at IS NOT NULL GROUP BY 1,2", [])? {
        let acc = r["acc"].as_i64().unwrap_or(0);
        let tk = r["tk"].as_f64().unwrap_or(0.0);
        out.insert((py_str(&r["bucket"]), py_str(&r["agent_id"])), (acc != 0).then(|| (tk / acc as f64) as i64));
    }
    Ok(out)
}

fn with_rows(conn: &Connection, pt: &PriorTable, rows: &[Value], limit: i64, offset: i64) -> Result<Vec<Value>> {
    let (per, hm) = (own(conn)?, registry::health_map(conn)?);
    let (limit, offset) = (limit.clamp(1, 500) as usize, offset.max(0) as usize);
    let mut out = vec![];
    for r in rows.iter().skip(offset).take(limit) {
        let (agent, bucket) = (py_str(&r["agent_id"]), py_str(&r["bucket"]));
        let ext = pt.score(&agent, &bucket);
        let mut o = r.as_object().cloned().unwrap_or_default();
        o.insert("external_score".into(), ext.map_or(Value::Null, |e| json!(round_to(e, 3))));
        o.insert("external_metric".into(), json!(priors::bucket_metric(&bucket)));
        o.insert("external_source".into(), json!(priors::SOURCE));
        o.insert("tokens_per_accepted".into(), per.get(&(bucket, agent.clone())).copied().flatten().map_or(Value::Null, |v| json!(v)));
        if let Some(h) = hm.get(&agent).and_then(Value::as_object) {
            for (k, v) in h.iter().filter(|(k, _)| *k != "status_reason_raw") {
                o.insert(k.clone(), v.clone());
            }
        }
        out.push(Value::Object(o));
    }
    Ok(out)
}

/// router.leaderboard rows, plus the external prior and tokens per accepted run; capped (default 200, max 500).
pub fn leaderboard(conn: &Connection, pt: &PriorTable, bucket: Option<&str>, limit: i64, offset: i64) -> Result<Vec<Value>> {
    let rows = router::leaderboard(conn, pt, bucket)?;
    with_rows(conn, pt, &rows, limit, offset)
}

/// Grouped for the Agents screen: per bucket the top `limit` models (own merit + external score) and routed_to.
pub fn leaderboard_buckets(conn: &Connection, pt: &PriorTable, bucket: Option<&str>, limit: i64) -> Result<Value> {
    let board = router::leaderboard(conn, pt, bucket)?;
    let limit = limit.clamp(1, 50) as usize;
    let mut full: Vec<String> = board.iter().map(|b| py_str(&b["bucket"])).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    full.sort();
    let rows = with_rows(conn, pt, &board, 500, 0)?;
    // the pin state is judged against the whole board whatever bucket was asked for; read once for every bucket
    let all = if bucket.is_some() { router::leaderboard(conn, pt, None)? } else { board.clone() };
    let healthy: HashSet<String> = registry::healthy_agents(conn)?.iter().map(|a| py_str(&a["agent_id"])).collect();
    let op = routerpolicy::get(conn)?;
    let pins = routerpolicy::pin_status_with(&op, &registry::all_agents(conn)?, &all)?;
    let mut buckets = vec![];
    for b in full {
        let models: Vec<&Value> = rows.iter().filter(|x| x["bucket"].as_str() == Some(&b)).take(limit).collect();
        buckets.push(json!({"bucket": b, "metric": priors::bucket_metric(&b), "models_total": board.iter().filter(|x| x["bucket"].as_str() == Some(&b)).count(),
                            "routed_to": routed_with(conn, &b, &board, &healthy, &op, &pins)?, "models": models}));
    }
    Ok(json!({"buckets": buckets}))
}

pub fn resolve_agent(conn: &Connection, agent: &str, model: Option<&str>) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached("SELECT agent_id FROM agents WHERE agent_id=? OR (adapter=? AND (? IS NULL OR model=?))")?;
    let rows = st.query_map(rusqlite::params![agent, agent, model, model], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub fn model_history(conn: &Connection, agent: &str, model: Option<&str>, limit: i64, offset: i64) -> Result<Value> {
    let ids = resolve_agent(conn, agent, model)?;
    if ids.is_empty() {
        return Ok(json!({"agent_id": null, "history": [], "total": 0}));
    }
    let (limit, offset) = (limit.clamp(1, 200), offset.max(0));
    let q = qs(ids.len());
    let total: i64 = conn.query_row(&format!("SELECT count(*) FROM runs WHERE agent_id IN ({q})"), params_from_iter(&ids), |r| r.get(0))?;
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = ids.iter().map(|i| Box::new(i.clone()) as Box<dyn rusqlite::ToSql>).collect();
    params.push(Box::new(limit));
    params.push(Box::new(offset));
    let rows = query_maps(conn, &format!(
        "SELECT r.run_id, r.mission_id, r.agent_id, r.started_at, r.status, r.accepted, r.failure_type, r.mode,
                t.bucket, t.description, json_extract(r.cost,'$.total_tokens') tokens,
                (SELECT passed FROM evaluations e WHERE e.run_id=r.run_id AND e.counts_for_merit=1
                 ORDER BY created_at DESC LIMIT 1) merit_passed
         FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.agent_id IN ({q})
         ORDER BY r.started_at DESC LIMIT ? OFFSET ?"), params_from_iter(params.iter().map(|b| b.as_ref())))?;
    let history: Vec<Value> = rows.iter().map(|r| json!({
        "run_id": r["run_id"], "mission_id": r["mission_id"], "agent_id": r["agent_id"],
        "task": char_slice(sv(r, "description").unwrap_or(""), 0, 160), "bucket": r["bucket"],
        "outcome": r["failure_type"].as_str().filter(|f| !f.is_empty()).map_or_else(|| r["status"].clone(), |f| json!(f)),
        "accepted": r["accepted"].as_i64().map(|a| a != 0), "counts_for_merit": !r["merit_passed"].is_null(),
        "tokens": r["tokens"], "mode": r["mode"], "at": r["started_at"]})).collect();
    Ok(json!({"agent_id": if ids.len() == 1 { json!(ids[0]) } else { json!(ids) }, "total": total, "history": history}))
}

// ---- logs -----------------------------------------------------------------------------------------------------------

pub const QUIET: [&str; 11] = ["skills.discovery", "registry.", "plane.", "session.start", "daemon.start", "config.change", "backfill.", "priors.",
                               "titles.", "pattern.", "context_sample"];

fn stage(s: &str) -> Option<&'static str> {
    Some(match s {
        "CLASSIFIED" => "classified", "PLANNED" => "planned (context compiled)", "BUDGETED" => "budget approved", "READY" => "ready",
        "RUNNING" => "executing", "VERIFYING" => "verifying", "ACCEPTED" => "accepted", "LEARNING" => "learning from the outcome",
        "ARCHIVED" => "archived", "FAILED" => "rejected / failed", "BLOCKED" => "blocked: needs your authority",
        "CANCELLED" => "cancelled", "QUARANTINED" => "quarantined",
        _ => return None,
    })
}

pub fn humanize(kind: &str, p: &Value) -> String {
    let get = |k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let has = |k: &str| p.get(k).is_some();
    match kind {
        "intent.created" => format!("intent received: {}", char_slice(&if has("text") { py_str(&get("text")) } else { String::new() }, 0, 140)),
        "mission.transition" => {
            let to = if has("to") { py_str(&get("to")) } else { String::new() };
            let s = stage(&to).map_or_else(|| to.to_lowercase(), str::to_string);
            let reason = p.get("reason").filter(|r| crate::security::truthy(r));
            s + &reason.map_or(String::new(), |r| format!(" ({})", char_slice(&py_str(r), 0, 100)))
        }
        "routing" => format!("routed to {}: {}", py_str(&get("agent_id")), char_slice(&if has("why") { py_str(&get("why")) } else { String::new() }, 0, 120)),
        "context.autocompact" => format!("context compacted: {} -> {} tokens (cap {})", py_str(&get("before_tokens")), py_str(&get("after_tokens")), py_str(&get("cap"))),
        _ => {
            let brief: Vec<String> = p.as_object().map(|m| m.iter().take(3).filter(|(_, v)| !v.is_object() && !v.is_array())
                .map(|(k, v)| format!("{k}={}", char_slice(&py_str(v), 0, 50))).collect()).unwrap_or_default();
            char_slice(&format!("{kind}: {}", brief.join(", ")), 0, 200)
        }
    }
}

/// The last `n` human-readable lines (oldest first), redacted. `cursor` = events rowid to resume from.
pub fn tail(conn: &Connection, n: i64, after: i64, everything: bool) -> Result<Value> {
    let n = n.clamp(1, 500);
    let skip = if everything { String::new() } else {
        format!(" AND NOT ({})", QUIET.iter().map(|q| format!("kind LIKE '{q}%'")).collect::<Vec<_>>().join(" OR "))
    };
    let rows = query_maps(conn, &format!("SELECT rowid, * FROM events WHERE rowid > ? {skip} ORDER BY rowid DESC LIMIT ?"), rusqlite::params![after, n])?;
    let mut lines: Vec<Value> = rows.iter().rev().map(|r| {
        let payload = db::loads(sv(r, "payload")).ok().flatten().filter(crate::security::truthy).unwrap_or_else(|| json!({}));
        json!({"cursor": r["rowid"], "ts": r["ts"], "kind": r["kind"], "mission_id": r["mission_id"], "agent_id": r["agent_id"],
               "message": security::redact(&humanize(&py_str(&r["kind"]), &payload))})
    }).collect();
    if !lines.is_empty() && after == 0 {
        // routing decisions have no event of their own: interleave the latest ones
        let first_ts = py_str(&lines[0]["ts"]);
        for r in query_maps(conn, "SELECT t.mission_id, rd.selected_agent_id, rd.rationale, rd.created_at FROM routing_decisions rd
                                   JOIN tasks t ON t.task_id=rd.task_id WHERE rd.created_at >= ? ORDER BY rd.created_at DESC LIMIT 20", [&first_ts])? {
            lines.push(json!({"cursor": null, "ts": r["created_at"], "kind": "routing", "mission_id": r["mission_id"], "agent_id": r["selected_agent_id"],
                              "message": security::redact(&humanize("routing", &json!({"agent_id": r["selected_agent_id"], "why": r["rationale"]})))}));
        }
        lines.sort_by(|a, b| py_str(&a["ts"]).cmp(&py_str(&b["ts"])));
    }
    let cur = lines.iter().filter_map(|l| l["cursor"].as_i64()).filter(|c| *c != 0).max().unwrap_or(after);
    let keep = lines.len().saturating_sub(n as usize);
    Ok(json!({"lines": lines.split_off(keep), "cursor": cur}))
}

/// `id: .. / event: log / data: json.dumps(line)` in Python's insertion order of the line's keys.
pub fn sse_line(line: &Value) -> Vec<u8> {
    let f = |k: &str| db::dumps(&line[k]);
    let data = format!("{{\"cursor\": {}, \"ts\": {}, \"kind\": {}, \"mission_id\": {}, \"agent_id\": {}, \"message\": {}}}",
                       f("cursor"), f("ts"), f("kind"), f("mission_id"), f("agent_id"), f("message"));
    format!("id: {}\nevent: log\ndata: {data}\n\n", py_str(&line["cursor"])).into_bytes()
}
