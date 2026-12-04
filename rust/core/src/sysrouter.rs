//! Port of sysrouter.py: the control plane audits itself in the background and opens a task per problem.
//!
//! Checks are cheap SQL over state the plane already keeps: a subsystem enforcing below its readiness thresholds, an agent
//! group with no healthy agent, error events, missions stuck mid-run. `scan` logs a problem once when it appears
//! (`system.problem`), opens it as a task in the system graph (its own taskgraph root, so `graph step` never picks it up),
//! reopens it if it recurs, and closes it when it clears (`system.resolved`). Nothing is fixed without the Sovereign:
//! `fix` applies the check's own remedy, or hands the problem to a chosen agent (or the router's pick) as an ordinary intent.
use crate::error::{Error, Result};
use crate::security::truthy;
use crate::taskgraph::{self, Runner, Spec};
use crate::util::{char_slice, py_str};
use crate::{agentalerts, db, orchestrator, plane};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const ROOT_TEXT: &str = "Keep Intentocracy healthy";
pub const OPEN: [&str; 3] = ["NEW", "RUNNING", "BLOCKED"];
pub const ERROR_WINDOW_H: i64 = 24;
pub const SCAN_EVERY_S: u64 = 60;
pub const STUCK_S: f64 = 2700.0;
const REMEDIES: [&str; 2] = ["threshold", "agents"];

fn ago(seconds: f64) -> String {
    crate::util::iso_in(-seconds / 60.0)
}

fn p(check: &str, subject: &str, title: String, detail: String) -> Value {
    json!({"key": format!("sys:{check}:{subject}"), "check": check, "subject": subject, "title": title, "detail": detail})
}

fn root(conn: &Connection) -> Result<String> {
    taskgraph::root_named(conn, None, ROOT_TEXT)
}

/// Subsystems the Sovereign promoted to enforce whose measured readiness does not hold (the defaults are not audited:
/// code_security binds on deterministic findings by design).
pub fn thresholds(conn: &Connection) -> Result<Vec<Value>> {
    let subs: Vec<String> = conn
        .prepare("SELECT DISTINCT key FROM config_versions WHERE key LIKE 'plane.mode.%' AND status='active'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = vec![];
    for s in subs.iter().map(|k| k.trim_start_matches("plane.mode.")) {
        if plane::mode(conn, s)? == "enforce" {
            let r = plane::readiness(conn, s, None)?;
            if !truthy(&r["ready"]) {
                let reasons: Vec<String> = r["reasons"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
                out.push(p("threshold", s, format!("{s} enforces below its readiness thresholds"), reasons.join("; ")));
            }
        }
    }
    Ok(out)
}

pub fn agents(conn: &Connection) -> Result<Vec<Value>> {
    Ok(agentalerts::down_groups(conn)?
        .iter()
        .map(|d| {
            let g = py_str(&d["group"]);
            let ids: Vec<String> = d["agents"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
            let fix = if truthy(&d["fix_command"]) { format!("; fix: `{}`", py_str(&d["fix_command"])) } else { String::new() };
            p("agents", &g, format!("agent group {g} is down ({})", py_str(&d["kind"])), format!("{}; agents {}{fix}", py_str(&d["reason"]), ids.join(", ")))
        })
        .collect())
}

pub fn errors(conn: &Connection) -> Result<Vec<Value>> {
    let mut st = conn.prepare(
        "SELECT kind, count(*), max(ts), (SELECT payload FROM events x WHERE x.kind=e.kind ORDER BY ts DESC LIMIT 1)
         FROM events e WHERE kind LIKE '%error%' AND ts >= ?
           AND ts > COALESCE((SELECT max(ts) FROM events f WHERE f.kind='system.fix'   -- fixed: count anew
                             AND json_extract(f.payload, '$.ok') AND json_extract(f.payload, '$.key')='sys:errors:' || e.kind), '')
         GROUP BY kind",
    )?;
    let rows = st.query_map([ago((ERROR_WINDOW_H * 3600) as f64)], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))
    })?;
    let mut out = vec![];
    for r in rows {
        let (k, n, last, payload) = r?;
        out.push(p("errors", &k, format!("{k} x{n} in {ERROR_WINDOW_H}h"), format!("last {last}: {}", char_slice(&payload.unwrap_or_default(), 0, 300))));
    }
    Ok(out)
}

pub fn stuck(conn: &Connection, stuck_s: f64) -> Result<Vec<Value>> {
    let mut st = conn.prepare("SELECT mission_id, state, updated_at FROM missions WHERE state IN ('RUNNING','VERIFYING') AND updated_at < ?")?;
    let rows = st.query_map([ago(stuck_s)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    let mut out = vec![];
    for r in rows {
        let (m, s, t) = r?;
        out.push(p("stuck", &m, format!("mission {m} stuck in {s}"), format!("no transition since {t}; `intentocracy cancel {m}` stops it")));
    }
    Ok(out)
}

pub fn problems(conn: &Connection, stuck_s: f64) -> Result<Vec<Value>> {
    Ok([thresholds(conn)?, agents(conn)?, errors(conn)?, stuck(conn, stuck_s)?].concat())
}

pub fn scan(conn: &Connection, stuck_s: f64) -> Result<Value> {
    let mid = root(conn)?;
    let known: BTreeMap<String, Value> = taskgraph::tasks(conn, &mid)?.into_iter().map(|t| (py_str(&t["plan_key"]), t)).collect();
    let mut found: Vec<(String, Value)> = vec![];
    for pr in problems(conn, stuck_s)? {
        let k = py_str(&pr["key"]);
        match found.iter_mut().find(|(x, _)| *x == k) {
            Some(slot) => slot.1 = pr, // a dict keeps the last value at the first key's place
            None => found.push((k, pr)),
        }
    }
    let refs = db::EventRefs { mission_id: Some(&mid), ..Default::default() };
    let (mut opened, mut resolved) = (vec![], vec![]);
    for (k, pr) in &found {
        let mut spec = Spec::new(k, &format!("{}. Evidence: {}", py_str(&pr["title"]), py_str(&pr["detail"])));
        spec.risk = "medium".into();
        taskgraph::add(conn, &mid, &spec)?; // refreshes the evidence
        let prior = known.get(k).map(|t| py_str(&t["state"]));
        if prior.as_deref().is_none_or(|s| s == "DONE" || s == "FAILED") {
            if prior.is_some() {
                taskgraph::mark(conn, &mid, k, "NEW", None, None, None)?;
            }
            db::record_event(conn, "system.problem", Some(pr), &refs, true)?;
            opened.push(k.clone());
        }
    }
    for (k, t) in &known {
        let s = py_str(&t["state"]);
        if !found.iter().any(|(x, _)| x == k) && (s == "NEW" || s == "BLOCKED") {
            // RUNNING: an agent is on it; let it finish
            taskgraph::mark(conn, &mid, k, "DONE", None, Some("cleared"), None)?;
            db::record_event(conn, "system.resolved", Some(&json!({"key": k})), &refs, true)?;
            resolved.push(k.clone());
        }
    }
    Ok(json!({"opened": opened, "resolved": resolved, "open": open_problems(conn)?}))
}

pub fn open_problems(conn: &Connection) -> Result<Vec<Value>> {
    let mid = root(conn)?;
    Ok(taskgraph::tasks(conn, &mid)?
        .into_iter()
        .filter(|t| OPEN.contains(&t["state"].as_str().unwrap_or("")))
        .map(|t| {
            let check = py_str(&t["plan_key"]).split(':').nth(1).unwrap_or("").to_string();
            json!({"key": t["plan_key"], "state": t["state"], "description": t["description"], "blocker": t["blocker"],
                   "executed_by": t["executed_by"], "own_fix": REMEDIES.contains(&check.as_str())})
        })
        .collect())
}

// --- remedies: the system's own method, per check -------------------------------------------------------------------
fn remedy(conn: &Connection, check: &str, subject: &str) -> Result<String> {
    if check == "threshold" {
        plane::set_mode(conn, subject, "shadow", "system router: enforcing below readiness thresholds")?;
        return Ok(format!("{subject} back to shadow (reversible; `config_versions` keeps the enforce entry)"));
    }
    let ids = agentalerts::agents_to_recheck(conn, subject, agentalerts::default_recheck_limit())?;
    if !ids.is_empty() {
        orchestrator::probe(conn, Some(&ids), None, 240, 4)?;
    }
    Ok(format!("re-probed {}", if ids.is_empty() { "nothing".into() } else { ids.join(", ") }))
}

/// Own remedy by default; with `agent` (or `use_agent`, letting the router pick) the problem goes to a worker as an
/// intent through `runner(body) -> Outcome dict`. The task closes only when a rescan no longer sees the problem.
pub fn fix(conn: &Connection, key: &str, agent: Option<&str>, use_agent: bool, project: &str, runner: Option<&mut Runner>) -> Result<Value> {
    let mid = root(conn)?;
    let t = taskgraph::tasks(conn, &mid)?.into_iter().find(|t| t["plan_key"] == key).ok_or_else(|| Error::KeyNotFound(key.into()))?;
    let mut parts = key.splitn(3, ':').skip(1);
    let (check, subject) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let agent = agent.filter(|a| !a.is_empty());
    let result = if agent.is_some() || use_agent {
        let runner = runner.ok_or_else(|| Error::Value("an agent fix needs a runner".into()))?;
        taskgraph::mark(conn, &mid, key, "RUNNING", None, Some(agent.unwrap_or("router")), None)?;
        let body = json!({"text": format!("Diagnose and fix this Intentocracy system problem, then explain what you changed: {}", py_str(&t["description"])),
                          "project": project, "allow_write": true, "read_only": false, "approve": false, "verify": [], "agent": agent});
        // a transport failure is an outcome, not a crash
        let out = runner(&body).unwrap_or_else(|e| json!({"accepted": false, "message": char_slice(&e, 0, 200)}));
        let out = if out.is_object() { out } else { json!({}) };
        let ok = truthy(&out["accepted"]) || matches!(out["acceptance_state"].as_str(), Some("accepted" | "already_satisfied"));
        let by = format!("{}/{}", py_str(&out["agent_id"]), py_str(&out["run_id"]));
        let why = if truthy(&out["failure_type"]) { &out["failure_type"] } else { &out["state"] };
        let msg = out["message"].as_str().unwrap_or("");
        let blocker = (!ok).then(|| format!("{}: {}", py_str(why), char_slice(msg, 0, 160)));
        taskgraph::mark(conn, &mid, key, if ok { "NEW" } else { "BLOCKED" }, blocker.as_deref(), Some(&by), None)?;
        json!({"by": "agent", "ok": ok, "agent_id": out["agent_id"], "run_id": out["run_id"], "state": out["state"]})
    } else if REMEDIES.contains(&check) {
        json!({"by": "system", "ok": true, "did": remedy(conn, check, subject)?})
    } else {
        return Err(Error::Value(format!("{check} has no built-in remedy; pass an agent")));
    };
    let mut ev = json!({"key": key});
    ev.as_object_mut().unwrap().extend(result.as_object().unwrap().clone());
    db::record_event(conn, "system.fix", Some(&ev), &db::EventRefs { mission_id: Some(&mid), ..Default::default() }, true)?;
    let s = scan(conn, STUCK_S)?;
    let still_open = s["open"].as_array().into_iter().flatten().any(|o| o["key"] == key);
    let cleared = s["resolved"].as_array().into_iter().flatten().any(|r| r == key);
    ev["resolved"] = json!(cleared || !still_open);
    Ok(ev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::mem;

    const KEY: &str = "sys:threshold:agent_router";

    fn events(c: &Connection, kind: &str) -> i64 {
        c.query_row("SELECT count(*) FROM events WHERE kind=?", [kind], |r| r.get(0)).unwrap()
    }

    fn opened(v: &Value) -> Vec<String> {
        v["opened"].as_array().unwrap().iter().map(py_str).collect()
    }

    fn err_event(c: &Connection, e: &str) {
        db::record_event(c, "daemon.discovery_error", Some(&json!({"error": e})), &Default::default(), true).unwrap();
    }

    #[test]
    fn threshold_breach_opens_one_task_and_own_fix_resolves_it() {
        let c = mem();
        plane::promote(&c, "agent_router", "t", true).unwrap(); // enforce with no evidence: readiness fails
        let s = scan(&c, STUCK_S).unwrap();
        assert_eq!(opened(&s), [KEY]);
        assert_eq!(s["open"][0]["own_fix"], true);
        assert!(opened(&scan(&c, STUCK_S).unwrap()).is_empty());
        assert_eq!(events(&c, "system.problem"), 1); // logged once, not every scan
        assert_ne!(taskgraph::root(&c, None).unwrap(), root(&c).unwrap()); // never picked by `graph step`
        let out = fix(&c, KEY, None, false, ".", None).unwrap();
        assert_eq!(out["by"], "system");
        assert_eq!(out["resolved"], true);
        assert_eq!(plane::mode(&c, "agent_router").unwrap(), "shadow");
        assert!(open_problems(&c).unwrap().is_empty());
        plane::promote(&c, "agent_router", "t", true).unwrap(); // recurs: the same task reopens
        assert_eq!(opened(&scan(&c, STUCK_S).unwrap()), [KEY]);
    }

    #[test]
    fn errors_go_to_an_agent_and_clear_after_the_fix() {
        let c = mem();
        err_event(&c, "boom");
        let key = "sys:errors:daemon.discovery_error";
        assert_eq!(opened(&scan(&c, STUCK_S).unwrap()), [key]);
        assert!(matches!(fix(&c, key, None, false, ".", None), Err(Error::Value(_)))); // no built-in remedy
        let mut seen = vec![];
        let mut run = |b: &Value| -> std::result::Result<Value, String> {
            seen.push(b.clone());
            Ok(json!({"accepted": true, "agent_id": "x:1"}))
        };
        let out = fix(&c, key, Some("x:1"), false, ".", Some(&mut run)).unwrap();
        assert_eq!(seen[0]["agent"], "x:1");
        assert!(seen[0]["text"].as_str().unwrap().contains("boom"));
        assert_eq!(out["resolved"], true); // errors before the fix no longer count
        err_event(&c, "again");
        assert_eq!(opened(&scan(&c, STUCK_S).unwrap()), [key]);
    }

    #[test]
    fn failed_agent_fix_blocks_the_task() {
        let c = mem();
        err_event(&c, "boom");
        scan(&c, STUCK_S).unwrap();
        let mut run = |_: &Value| -> std::result::Result<Value, String> { Ok(json!({"accepted": false, "state": "FAILED", "message": "no"})) };
        let out = fix(&c, "sys:errors:daemon.discovery_error", None, true, ".", Some(&mut run)).unwrap();
        assert_eq!(out["resolved"], false);
        let open = open_problems(&c).unwrap();
        assert_eq!(open[0]["state"], "BLOCKED");
        assert_eq!(open[0]["blocker"], "FAILED: no");
    }
}
