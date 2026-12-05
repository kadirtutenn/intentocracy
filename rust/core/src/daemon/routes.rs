//! Auth and dispatch of every route (daemon.py `Handler`). Responses are `(status, JSON)`; `Null` on a 200 is a 404,
//! errors are `{"error": ...}`: 400 for KeyError/ValueError, 500 otherwise.
use super::http::{parse_query, send_bytes, send_json, start_sse, Req};
use super::{err_text, reads, Plane, LOOPBACK, MAX_PAGE, TOKEN_HEADER};
use crate::error::{Error, Result};
use crate::memory::SearchOpts;
use crate::security::truthy;
use crate::util::{py_repr_str, py_str, query_maps};
use crate::{agentalerts, agentusage, archmap, autocompact, champions, classify, db, dbview, economics, feed, improve, ingress, memory, night,
            orchestrator, priors, registry, router, routerpolicy, routerstats, security, session, taskgraph, uiapi};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

/// attachments travel as paths (ingress caps them), so a request body is only JSON fields
const MAX_BODY: usize = 2_000_000;

type Q = HashMap<String, String>;

fn authorized(pl: &Plane, req: &Req, path: &str) -> Option<String> {
    let host = req.header("host").unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h).trim_matches(['[', ']']);
    if !LOOPBACK.contains(&host) {
        return Some(format!("host {} refused", py_repr_str(host)));
    }
    if req.method == "POST" && !req.header("content-type").unwrap_or("").starts_with("application/json") {
        return Some("POST requires application/json".into());
    }
    if path == "/health" {
        return None; // liveness only; carries no organizational data
    }
    if !ct_eq(req.header(&TOKEN_HEADER.to_ascii_lowercase()).unwrap_or("").as_bytes(), pl.token.as_bytes()) {
        return Some("missing or wrong control token".into());
    }
    None
}

/// `hmac.compare_digest`
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

fn int_of(s: &str) -> Result<i64> {
    s.trim().parse::<i64>().map_err(|_| Error::Value(format!("invalid literal for int() with base 10: {}", py_repr_str(s))))
}

/// paging params are clamped where they are parsed: SQLite reads LIMIT -1 as "everything". `hi=None`: a cursor/offset,
/// only floored at 0.
fn num(q: &Q, key: &str, default: i64, hi: Option<i64>) -> Result<i64> {
    let v = match q.get(key) {
        Some(s) => int_of(s)?,
        None => default,
    };
    Ok(match hi {
        None => v.max(0),
        Some(h) => v.clamp(1, h),
    })
}

fn rows(conn: &Connection, sql: &str) -> Result<Value> {
    Ok(Value::Array(query_maps(conn, sql, [])?.into_iter().map(Value::Object).collect()))
}

fn flag(q: &Q, k: &str) -> bool {
    matches!(q.get(k).map(String::as_str), Some("1" | "true"))
}

pub fn handle(pl: &Arc<Plane>, mut req: Req) {
    let target = req.target.clone();
    let (path, query) = target.split_once('?').map_or((target.as_str(), ""), |(p, q)| (p, q.split('#').next().unwrap_or("")));
    let path = path.split('#').next().unwrap_or("");
    let method = req.method.clone();
    if method != "GET" && method != "POST" {
        send_bytes(&mut req.stream, 501, "application/json", br#"{"error": "unsupported method"}"#);
        return;
    }
    if let Some(why) = authorized(pl, &req, path) {
        send_json(&mut req.stream, 403, &json!({"error": why}));
        return;
    }
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let q = parse_query(query);
    let conn = match pl.conn() {
        Ok(c) => c,
        Err(e) => return send_json(&mut req.stream, 500, &json!({"error": err_text(&e)})),
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Option<(u16, Value)>> {
        if method == "GET" && parts == ["events", "stream"] {
            let after = last_event_id(&req, &q)?;
            stream_events(pl, &mut req, &conn, after, q.get("mission").map(String::as_str));
            return Ok(None);
        }
        if method == "GET" && parts == ["logs", "stream"] {
            let after = last_event_id(&req, &q)?;
            stream_logs(pl, &mut req, &conn, after);
            return Ok(None);
        }
        let (code, obj) = if method == "GET" {
            get(pl, &conn, &parts, &q)?
        } else {
            let body = read_body(&mut req)?;
            post(pl, &conn, &parts, &body)?
        };
        Ok(Some(if code == 404 || (obj.is_null() && code == 200) { (404, json!({"error": "not found"})) } else { (code, obj) }))
    }));
    match result {
        Ok(Ok(Some((code, obj)))) => send_json(&mut req.stream, code, &obj),
        Ok(Ok(None)) => {}
        Ok(Err(e)) => {
            let (code, msg) = match &e {
                Error::KeyNotFound(k) => (400, py_repr_str(k)),
                Error::Value(_) | Error::Policy(_) => (400, e.to_string()),
                _ => (500, err_text(&e)),
            };
            send_json(&mut req.stream, code, &json!({"error": msg}));
        }
        Err(_) => send_json(&mut req.stream, 500, &json!({"error": "RuntimeError: handler panicked"})),
    }
}

fn last_event_id(req: &Req, q: &Q) -> Result<i64> {
    match req.header("last-event-id").filter(|s| !s.is_empty()).or_else(|| q.get("after").map(String::as_str)) {
        Some(s) => int_of(s),
        None => Ok(0),
    }
}

/// A JSON object, bounded: a bad length or non-object body is a 400, never a hang, an OOM or a 500.
fn read_body(req: &mut Req) -> Result<Value> {
    let n = match req.header("content-length").filter(|s| !s.is_empty()) {
        Some(s) => int_of(s)?,
        None => 0,
    };
    if !(0..=MAX_BODY as i64).contains(&n) {
        return Err(Error::Value(format!("Content-Length must be 0..{MAX_BODY}")));
    }
    let body: Value = if n == 0 {
        json!({})
    } else {
        let raw = req.body(n as usize)?;
        serde_json::from_slice(&raw).map_err(|e| Error::Value(e.to_string()))?
    };
    if !body.is_object() {
        return Err(Error::Value("request body must be a JSON object".into()));
    }
    Ok(body)
}

/// Server-sent events over the persisted feed. `id:` is the cursor, so a reconnecting client resumes with Last-Event-ID
/// and the replay is exactly the events it missed; heartbeats keep idle connections honest.
fn stream_events(pl: &Plane, req: &mut Req, conn: &Connection, mut cursor: i64, mission: Option<&str>) {
    if start_sse(&mut req.stream).is_err() {
        return;
    }
    let mut idle = 0.0;
    while !pl.is_stopping() {
        let batch = feed::read(conn, cursor, 100, mission, None).ok().and_then(|v| v["events"].as_array().cloned()).unwrap_or_default();
        for e in &batch {
            cursor = e["cursor"].as_i64().unwrap_or(cursor);
            let frame = format!("id: {cursor}\nevent: {}\ndata: {}\n\n", py_str(&e["kind"]), db::dumps(e));
            if req.stream.write_all(frame.as_bytes()).is_err() {
                return; // the client went away; it resumes from its last cursor
            }
        }
        if !batch.is_empty() {
            idle = 0.0;
        } else if idle >= *pl.heartbeat_s.lock().unwrap_or_else(|e| e.into_inner()) {
            if req.stream.write_all(b": heartbeat\n\n").is_err() {
                return;
            }
            idle = 0.0;
        }
        if req.stream.flush().is_err() {
            return;
        }
        if batch.is_empty() {
            if pl.wait_stop(Duration::from_millis(250)) {
                return;
            }
            idle += 0.25;
        }
    }
}

/// SSE of the human-readable log feed (uiapi::tail lines); `id:` = events cursor, resumable with Last-Event-ID.
fn stream_logs(pl: &Plane, req: &mut Req, conn: &Connection, mut cursor: i64) {
    if start_sse(&mut req.stream).is_err() {
        return;
    }
    let mut idle = 0.0;
    while !pl.is_stopping() {
        let got = uiapi::tail(conn, 100, cursor, false).unwrap_or(json!({"lines": [], "cursor": cursor}));
        let lines = got["lines"].as_array().cloned().unwrap_or_default();
        for l in &lines {
            if req.stream.write_all(&uiapi::sse_line(l)).is_err() {
                return;
            }
        }
        if !lines.is_empty() {
            cursor = got["cursor"].as_i64().unwrap_or(cursor);
            idle = 0.0;
        } else if idle >= *pl.heartbeat_s.lock().unwrap_or_else(|e| e.into_inner()) {
            if req.stream.write_all(b": heartbeat\n\n").is_err() {
                return;
            }
            idle = 0.0;
        }
        if req.stream.flush().is_err() {
            return;
        }
        if lines.is_empty() {
            if pl.wait_stop(Duration::from_millis(500)) {
                return;
            }
            idle += 0.5;
        }
    }
}

fn get(pl: &Arc<Plane>, conn: &Connection, parts: &[&str], q: &Q) -> Result<(u16, Value)> {
    let s = &pl.settings;
    let qs = |k: &str| q.get(k).map(String::as_str);
    let ok = |v: Value| Ok((200, v));
    let list = |v: Vec<Value>| Ok((200, Value::Array(v)));
    match parts {
        ["health"] => ok(pl.health()),
        ["status"] => {
            let mut st = pl.status(conn)?;
            st["context"] = autocompact::status(conn, 3)?;
            st["routers"] = routerstats::health(conn, &router::leaderboard(conn, &pl.pt(), None)?)?; // router state next to the queue state
            ok(st)
        }
        ["context"] => ok(autocompact::status(conn, num(q, "n", 20, Some(MAX_PAGE))?)?),
        ["approvals"] => list(reads::approvals(conn)?),
        ["missions"] => list(reads::missions(conn, qs("state"), num(q, "limit", 50, Some(MAX_PAGE))?, qs("origin").unwrap_or("user"), flag(q, "active"),
                                             num(q, "offset", 0, None)?)?),
        ["active"] => {
            let live: Vec<String> = pl.active_jobs().iter().filter_map(|j| j["mission_id"].as_str().map(String::from)).collect();
            ok(uiapi::active(conn, &live)?)
        }
        ["projects"] => ok(uiapi::projects(conn, qs("origin") == Some("all") || flag(q, "include_temp"), num(q, "limit", 100, Some(MAX_PAGE))? as usize)?),
        ["projects", pid, "diagram"] => match uiapi::project_row(conn, pid)? {
            Some(p) => ok(archmap::diagram(&Value::Object(p))),
            None => Ok((404, json!({"error": format!("unknown project {}", py_repr_str(pid))}))),
        },
        ["logs", "tail"] => ok(uiapi::tail(conn, num(q, "n", 50, Some(MAX_PAGE))?, num(q, "after", 0, None)?, qs("all") == Some("1"))?),
        ["missions", mid] => ok(reads::mission(conn, mid)?.unwrap_or(Value::Null)),
        ["events", "latest"] => ok(json!({"cursor": feed::latest_cursor(conn)?})),
        ["events"] => ok(feed::read(conn, num(q, "after", 0, None)?, num(q, "limit", 100, Some(MAX_PAGE))?, qs("mission"), qs("kind"))?),
        ["notifications"] => ok(feed::notifications(conn, num(q, "after", 0, None)?, num(q, "limit", 50, Some(MAX_PAGE))?)?),
        ["agent-alerts"] => ok(json!({"alerts": agentalerts::due(conn, None)?})),
        ["missions", mid, "thread"] => ok(feed::thread(conn, mid)?),
        ["missions", mid, "graph"] => ok(feed::graph(conn, mid)?),
        ["missions", mid, "next"] => ok(feed::next_steps(conn, mid)?),
        ["runs"] => list(reads::runs(conn, num(q, "limit", 20, Some(MAX_PAGE))?)?),
        ["runs", rid, "why"] | ["missions", rid, "why"] => ok(json!({"why": orchestrator::explain(conn, rid)?})),
        ["tree"] => ok(reads::tree(conn, qs("project"), qs("limit").map(int_of).transpose()?, flag(q, "include_temp"))?),
        ["tokens"] => ok(reads::tokens(conn, qs("since"))?),
        ["agents", "usage"] => ok(agentusage::view(conn, num(q, "days", 30, Some(366))?)?),
        ["agents"] => {
            let board = router::leaderboard(conn, &pl.pt(), None)?;
            let mut out = vec![];
            for a in registry::all_agents(conn)? {
                let mut m = a.as_object().cloned().unwrap_or_default();
                if let Value::Object(h) = registry::health(&a) {
                    m.extend(h);
                }
                m.insert("evidence".into(), json!(board.iter().filter(|b| b["agent_id"] == a["agent_id"]).collect::<Vec<_>>()));
                out.push(Value::Object(m));
            }
            list(out)
        }
        ["leaderboard"] => list(uiapi::leaderboard(conn, &pl.pt(), qs("bucket"), num(q, "limit", 200, Some(MAX_PAGE))?, num(q, "offset", 0, None)?)?),
        ["leaderboard", "buckets"] => ok(uiapi::leaderboard_buckets(conn, &pl.pt(), qs("bucket"), num(q, "limit", 10, Some(MAX_PAGE))?)?),
        ["leaderboard", "model"] => ok(uiapi::model_history(conn, qs("agent").unwrap_or(""), qs("model"), num(q, "limit", 50, Some(MAX_PAGE))?,
                                                            num(q, "offset", 0, None)?)?),
        ["routing"] => list(reads::routing(conn, num(q, "limit", 20, Some(MAX_PAGE))?)?),
        ["calibration"] => list(classify::calibration(conn)?),
        ["champions"] => list(champions::table(conn, &pl.pt())?),
        ["priors"] => ok(priors::view(&s.home, &registry::all_agents(conn)?)),
        ["db", "tables"] => ok(dbview::tables(&s.db_path(), qs("project"))?),
        ["db", "rows"] => match dbview::rows(&s.db_path(), qs("table").unwrap_or(""), qs("project"), num(q, "limit", 50, Some(MAX_PAGE))?, num(q, "offset", 0, None)?) {
            Ok(v) => ok(v),
            Err(Error::KeyNotFound(_)) => Ok((404, json!({"error": format!("unknown table {}", qs("table").map_or("None".into(), py_repr_str))}))),
            Err(e) => Err(e),
        },
        ["runs", rid, "audit"] => ok(security::audit(conn, rid)?),
        ["permissions"] => rows(conn, "SELECT * FROM permissions ORDER BY created_at DESC LIMIT 100").map(|v| (200, v)),
        ["session"] => ok(registry::Ctx::with_system(|ctx| session::start(conn, s, qs("project"), Some(&pl.ollaya), None, false, ctx, None))?),
        ["night"] => ok(json!({
            "idle_reason": pl.night_idle_reason(), "enabled": db::get_config(conn, "night.enabled")?.unwrap_or(json!(false)), "last": pl.night_last(),
            "queue": conn.query_row("SELECT count(*) FROM night_replay_queue WHERE status='queued'", [], |r| r.get::<_, i64>(0))?,
            "budgets": night::budget_usage(conn)?,
            "recent_jobs": query_maps(conn, "SELECT ts, payload FROM events WHERE kind='night.job' ORDER BY ts DESC LIMIT 10", [])?.iter().map(|e| {
                let mut o = Map::new();
                o.insert("ts".into(), e["ts"].clone());
                if let Value::Object(p) = reads::jl(e.get("payload")) {
                    o.extend(p);
                }
                Value::Object(o)
            }).collect::<Vec<_>>()})),
        ["router", "categories"] => ok(routerpolicy::categories(conn)?),
        ["router", "overview"] => ok(routerpolicy::overview(conn, &router::leaderboard(conn, &pl.pt(), None)?)?),
        ["policy"] => ok(json!({"router": router::policy(conn)?, "router_version": router::POLICY_VERSION, "night": night::budget_usage(conn)?,
                                "calibration": classify::calibration(conn)?})),
        ["economics", "shadow"] => ok(economics::shadow_report(conn)?),
        ["economics", "baseline"] => ok(economics::baseline_report(conn)?),
        ["models"] => ok(registry::model_inventory(&registry::codex_cache_path(), &registry::system_run, Duration::from_secs(300))),
        ["ollaya", "overview"] => {
            let mut patterns = vec![];
            for r in query_maps(conn, "SELECT spec FROM pattern_registry p WHERE created_at = (SELECT max(created_at) FROM pattern_registry WHERE pattern_id = p.pattern_id)", [])? {
                let spec = reads::jl(r.get("spec"));
                patterns.push(Value::Object(["id", "kind", "family", "default_mode", "advisory", "fallback"].iter()
                    .map(|k| (k.to_string(), spec.get(*k).cloned().unwrap_or(Value::Null))).collect()));
            }
            ok(json!({"patterns": patterns,
                      "layers": rows(conn, "SELECT subsystem, contract, mode, count(*) n, sum(cached) cached, round(avg(latency_ms)) avg_ms, max(created_at) last
                                            FROM ollaya_decisions GROUP BY subsystem, contract, mode ORDER BY n DESC")?,
                      "decisions": rows(conn, "SELECT decision_id, contract, subsystem, mode, decision, cached, latency_ms, verified_outcome, ref_type, ref_id, task_id, created_at
                                               FROM ollaya_decisions ORDER BY created_at DESC LIMIT 80")?}))
        }
        ["laya"] => ok(crate::plane::get_laya_metrics(conn)?),
        ["improvements"] => rows(conn, "SELECT * FROM improvements ORDER BY started_at DESC LIMIT 50").map(|v| (200, v)),
        ["workflows"] => rows(conn, "SELECT signature, exemplar, agent_id, hits, successes, failures, invalidated_at, invalid_reason, last_used FROM workflow_cache
                                     ORDER BY last_used DESC LIMIT 50").map(|v| (200, v)),
        ["replay"] => rows(conn, "SELECT * FROM night_replay_queue ORDER BY created_at DESC LIMIT 50").map(|v| (200, v)),
        ["skills"] => rows(conn, "SELECT skill_id, name, source, description, skill_lift, healthy FROM skills ORDER BY name").map(|v| (200, v)),
        ["memory", "health"] => ok(memory::health(conn, pl.embedder.as_deref())?),
        ["memory", "search"] => {
            let pid = match qs("project") { // name (or id) -> project_id; unknown -> matches only unscoped memories
                Some(p) => Some(query_maps(conn, "SELECT project_id FROM projects WHERE name=? OR project_id=?", [p, p])?.first()
                    .map_or("\0unknown".to_string(), |r| py_str(&r["project_id"]))),
                None => None,
            };
            let hits = memory::search(conn, qs("q").unwrap_or(""), &SearchOpts { embedder: pl.embedder.as_deref(), k: num(q, "k", 5, Some(50))? as usize,
                                                                                  project_id: pid.as_deref(), ..Default::default() })?;
            ok(json!({"items": hits.items, "degraded": hits.degraded}))
        }
        ["graph"] | ["graph", "summary"] => ok(pl.graph_summary(conn)?),
        ["graph", "next"] => {
            let default = match qs("limit") {
                Some(l) => int_of(l)?,
                None => 5,
            };
            list(pl.graph_next(conn, num(q, "n", default, Some(MAX_PAGE))?)?)
        }
        ["graph", "tasks"] | ["graph", "show"] => list(pl.graph_tasks(conn)?),
        ["graph", key] => {
            let mid = taskgraph::root(conn, None)?;
            match taskgraph::tasks(conn, &mid)?.into_iter().find(|t| t["plan_key"].as_str() == Some(key)) {
                Some(t) => ok(t),
                None => Ok((404, json!({"error": format!("task {key} not found")}))),
            }
        }
        ["jobs", jid] => {
            let mut obj = pl.result(jid).unwrap_or(Value::Null);
            if obj.is_object() && !truthy(&obj["mission_id"]) {
                if let Some(m) = pl.job_mission(jid) { // visible while still running
                    obj["mission_id"] = json!(m);
                }
            }
            ok(obj)
        }
        ["plane", "concurrency"] => ok(pl.concurrency(conn)?),
        _ => Ok((404, Value::Null)),
    }
}

fn need<'a>(body: &'a Value, k: &str) -> Result<&'a Value> {
    body.get(k).ok_or_else(|| Error::KeyNotFound(k.to_string()))
}

fn post(pl: &Arc<Plane>, conn: &Connection, parts: &[&str], body: &Value) -> Result<(u16, Value)> {
    let s = &pl.settings;
    let ok = |v: Value| Ok((200, v));
    let flag = |k: &str| body.get(k).is_some_and(truthy);
    let text = |k: &str| body.get(k).filter(|v| truthy(v)).map(py_str);
    let limit = |d: i64| match body.get("limit") {
        None => Ok(d),
        Some(v) => v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .ok_or_else(|| Error::Value("invalid literal for int()".into())),
    };
    match parts {
        ["projects"] => { // register a local folder as a project (idempotent per path); creates no intent
            let Some(path) = text("path") else { return Err(Error::Value("path is required".into())) };
            let proj = crate::intent::resolve_project(conn, &path)?;
            ok(uiapi::project_row(conn, proj["project_id"].as_str().unwrap_or_default())?.map_or(proj, Value::Object))
        }
        ["projects", pid, "delete"] => { // DB rows only; the repo folder is never touched
            let mids: Vec<String> = match uiapi::project_row(conn, pid)? {
                Some(row) => query_maps(conn, "SELECT mission_id FROM missions WHERE project_id=?", [row["project_id"].as_str()])?
                    .iter().map(|r| py_str(&r["mission_id"])).collect(),
                None => vec![],
            };
            if mids.iter().any(|m| pl.mission_is_running(m)) {
                Ok((409, json!({"error": "project has a running task"})))
            } else {
                ok(uiapi::delete_project(conn, pid)?.unwrap_or(Value::Null))
            }
        }
        ["intents"] => {
            if !flag("text") {
                return Err(Error::Value("text is required".into()));
            }
            let mut b = ingress::prepare(conn, &s.home, body)?;
            if b.get("allow_write").is_none() && !flag_of(&b, "read_only") && ingress::granted_write(conn, b["follow_up_of"].as_str())? {
                b["allow_write"] = json!(true); // continuing work a human already let write
            }
            if flag_of(&b, "duplicate") { // idempotent resend: the first mission, no second job
                return ok(json!({"intent_id": b["intent_id"], "mission_id": b["mission_id"], "duplicate": true}));
            }
            let wait = flag_of(&b, "wait");
            let timeout = b.get("timeout").filter(|t| truthy(t)).and_then(Value::as_f64).map(Duration::from_secs_f64);
            let jid = pl.submit(b);
            if wait {
                pl.wait_done(&jid, timeout);
            }
            Ok((if wait { 200 } else { 202 }, pl.result(&jid).unwrap_or(Value::Null)))
        }
        ["runs", rid, "verdict"] => ok(json!({"mission_state": orchestrator::human_verdict(
            conn, &pl.pt(), rid, flag("accepted"), &body.get("reason").map_or(String::new(), py_str),
            &body.get("failure_type").map_or("MODEL".into(), py_str), pl.embedder.as_deref())?})),
        ["missions", mid, "ack"] => {
            if query_maps(conn, "SELECT mission_id FROM missions WHERE mission_id=? AND state='BLOCKED'", [mid])?.is_empty() {
                return Err(Error::KeyNotFound(mid.to_string()));
            }
            db::record_event(conn, "approval.ack", Some(&json!({})), &db::EventRefs { mission_id: Some(mid), ..Default::default() }, true)?;
            ok(json!({"ok": true}))
        }
        ["missions", mid, "resolve"] => resolve(pl, conn, mid),
        ["missions", mid, "grant"] => Ok((202, json!({"job_id": pl.grant(conn, mid, body)?}))),
        ["missions", id, "cancel"] | ["jobs", id, "cancel"] => ok(pl.cancel(conn, id)?),
        ["memory", "reindex"] => match pl.embedder.as_deref() {
            None => Err(Error::Value("no embedding provider configured".into())),
            Some(e) => ok(json!({"reindexed": memory::reindex(conn, e, 64)?})),
        },
        ["replay", "enqueue"] => ok(json!({"queued": champions::enqueue_coverage_replays(conn, &pl.pt(), limit(5)?.max(0) as usize)?})),
        ["replay", "run"] => ok(json!(pl.run_replays(conn, limit(1)?)?)),
        ["permissions", "grant"] => {
            let ttl = match body.get("ttl_hours") {
                None => Some(24.0),
                Some(Value::Null) => None,
                Some(v) => v.as_f64(),
            };
            ok(json!({"permission_id": security::grant(conn, &py_str(need(body, "subject")?), &py_str(need(body, "capability")?),
                                                       &text("scope").unwrap_or_else(|| "*".into()), ttl, "sovereign")?}))
        }
        ["permissions", pid, "revoke"] => ok(pl.revoke(conn, pid)?),
        ["agents", aid, "unfiltered"] => {
            let on = flag("on");
            conn.execute("UPDATE agents SET unfiltered=? WHERE agent_id=?", rusqlite::params![on as i64, aid])?;
            db::record_event(conn, "security.unfiltered", Some(&json!({"agent_id": aid, "on": on})), &Default::default(), true)?;
            ok(json!({"agent_id": aid, "unfiltered": on}))
        }
        ["improvements", iid, "rollback"] => {
            improve::rollback(conn, iid, &text("reason").unwrap_or_else(|| "rolled back by the Sovereign".into())).map_err(|e| Error::Value(format!("{e:?}")))?;
            ok(json!({"rolled_back": iid}))
        }
        ["improvements", iid, verdict @ ("approve" | "reject")] => {
            conn.execute("UPDATE improvements SET status=?, decided_at=? WHERE improvement_id=? AND kind='proposal'",
                         rusqlite::params![if *verdict == "approve" { "approved" } else { "rejected" }, db::now(), iid])?;
            db::record_event(conn, &format!("improve.proposal_{verdict}d"), Some(&json!({"improvement_id": iid})), &Default::default(), true)?;
            ok(json!({ *iid: *verdict }))
        }
        ["router", "policy"] => { // top-level copy: clients that parse the reply like the overview's policy keep working
            let pol = routerpolicy::set_policy(conn, body)?;
            let mut out = pol.as_object().cloned().unwrap_or_default();
            out.insert("policy".into(), pol);
            ok(Value::Object(out))
        }
        ["plane", "concurrency"] => ok(pl.set_concurrency(conn, body)?),
        ["night", "tick"] => ok(match pl.night_tick(conn)? {
            Some(v) => v,
            None => json!({"idle_reason": pl.night_idle_reason()}),
        }),
        ["night", onoff @ ("enable" | "disable")] => {
            let on = *onoff == "enable";
            db::set_config(conn, "night.enabled", &json!(on), "set by the Sovereign", "active")?;
            ok(json!({"night.enabled": on, "note": "takes effect at next daemon start"}))
        }
        ["pause"] => {
            pl.paused.store(true, std::sync::atomic::Ordering::SeqCst);
            ok(json!({"paused": true}))
        }
        ["resume"] => {
            pl.paused.store(false, std::sync::atomic::Ordering::SeqCst);
            pl.wake();
            ok(json!({"paused": false}))
        }
        ["agent-alerts", group, "ack"] => ok(agentalerts::ack(conn, group, &body.get("action").map_or(String::new(), py_str))?),
        ["agent-alerts", group, "recheck"] => {
            let ids = agentalerts::agents_to_recheck(conn, group, agentalerts::default_recheck_limit())?;
            if !ids.is_empty() {
                orchestrator::probe(conn, Some(&ids), None, 240, 4)?;
            }
            let down = agentalerts::down_groups(conn)?.iter().any(|g| g.as_str() == Some(group) || g["group"].as_str() == Some(group));
            ok(json!({"group": group, "rechecked": ids, "down": down}))
        }
        ["agents", aid, "reprobe"] => {
            if !registry::all_agents(conn)?.iter().any(|a| a["agent_id"].as_str() == Some(aid)) {
                return Ok((404, json!({"error": format!("unknown agent {}", py_repr_str(aid))})));
            }
            orchestrator::probe(conn, Some(&[aid.to_string()]), None, 240, 4)?;
            let a = registry::all_agents(conn)?.into_iter().find(|a| a["agent_id"].as_str() == Some(aid)).unwrap_or(Value::Null);
            let mut m = a.as_object().cloned().unwrap_or_default();
            if let Value::Object(h) = registry::health(&a) {
                m.extend(h);
            }
            ok(Value::Object(m))
        }
        ["discover"] => {
            let mut found = Value::Array(registry::Ctx::with_system(|ctx| registry::discover(conn, ctx))?);
            if flag("probe") {
                let agents: Option<Vec<String>> = body.get("agents").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect());
                orchestrator::probe(conn, agents.as_deref(), None, 240, 4)?;
                found = Value::Array(registry::all_agents(conn)?);
            }
            ok(found)
        }
        ["graph", "add"] => ok(pl.graph_add(conn, body)?),
        ["graph", "mark"] => ok(pl.graph_mark(conn, body)?),
        ["graph", "next"] => ok(json!(pl.graph_next(conn, n_of(body)?)?)),
        ["graph", "step"] => ok(pl.graph_step(conn, body)?),
        ["graph"] => match body.get("action").and_then(Value::as_str) {
            Some("add") => ok(pl.graph_add(conn, body)?),
            Some("mark") => ok(pl.graph_mark(conn, body)?),
            Some("next") => ok(json!(pl.graph_next(conn, n_of(body)?)?)),
            Some("step") => ok(pl.graph_step(conn, body)?),
            _ => ok(pl.graph_summary(conn)?),
        },
        _ => Ok((404, Value::Null)),
    }
}

fn flag_of(b: &Value, k: &str) -> bool {
    b.get(k).is_some_and(truthy)
}

/// `int(body.get("n") or body.get("limit") or 5)`
fn n_of(body: &Value) -> Result<i64> {
    match ["n", "limit"].iter().find_map(|k| body.get(*k).filter(|v| truthy(v))) {
        None => Ok(5),
        Some(v) => v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .ok_or_else(|| Error::Value("invalid literal for int()".into())),
    }
}

/// Resolving answers the gate that stopped the mission: a follow-up with the blocker's reason attached; write authority
/// only when THAT gate was write authority (a read-only question blocked on budget/category must not come back able to edit).
fn resolve(pl: &Arc<Plane>, conn: &Connection, mid: &str) -> Result<(u16, Value)> {
    let Some(row) = query_maps(conn, "SELECT m.mission_id, m.state, i.raw_request FROM missions m JOIN intents i ON i.intent_id=m.intent_id WHERE m.mission_id=?", [mid])?
        .into_iter().next() else { return Err(Error::KeyNotFound(mid.to_string())) };
    if row["state"] != "BLOCKED" {
        return Err(Error::Value(format!("{mid} is not blocked")));
    }
    let reason = query_maps(conn, "SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition' ORDER BY ts DESC LIMIT 1", [mid])?.first()
        .and_then(|e| reads::jl(e.get("payload")).get("reason").cloned()).filter(truthy);
    db::record_event(conn, "approval.ack", Some(&json!({})), &db::EventRefs { mission_id: Some(mid), ..Default::default() }, true)?;
    let mut follow = row["raw_request"].as_str().unwrap_or_default().to_string();
    if let Some(r) = reason {
        follow = format!("{follow}\n\n[blocked_reason]\n{}", py_str(&r));
    }
    let mut b = ingress::prepare(conn, &pl.settings.home, &json!({"text": follow, "follow_up_of": mid, "origin": "dashboard"}))?;
    let gate = query_maps(conn, "SELECT json_extract(payload, '$.gate') AS gate FROM events WHERE mission_id=? AND kind='gate.raised' ORDER BY ts DESC LIMIT 1", [mid])?;
    b["allow_write"] = json!(gate.first().is_some_and(|g| g["gate"] == "write_authority"));
    let follow_mid = b["mission_id"].clone();
    let jid = pl.submit(b);
    Ok((202, json!({"job_id": jid, "follow_up_mission": follow_mid})))
}
