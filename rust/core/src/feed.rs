//! Port of feed.py: durable event feed + actionable notifications derived from the persisted `events` table.
//! The cursor is the events rowid. Every function returns the exact JSON shape the Python version returns.
use crate::db;
use crate::error::{Error, Result};
use crate::security::truthy;
use crate::util::{or_value, prefix, query_map, query_maps};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

pub const NOTIFY_KINDS: [&str; 3] = ["mission.transition", "gate.raised", "retry.stopped"];

fn title(kind: &str) -> &'static str {
    match kind {
        "completed" => "Done",
        "failed" => "Failed",
        "blocked" => "Needs your authority",
        "awaiting_verdict" => "Needs your verdict",
        "quarantined" => "Quarantined",
        "cancelled" => "Cancelled",
        _ => "Stopped after retries", // bounded_failure
    }
}

fn event_value(r: &Map<String, Value>) -> Result<Value> {
    let g = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let payload = db::loads(r.get("payload").and_then(|v| v.as_str()))?.unwrap_or(Value::Null);
    Ok(json!({"cursor": g("rowid"), "event_id": g("event_id"), "ts": g("ts"), "kind": g("kind"), "intent_id": g("intent_id"),
              "mission_id": g("mission_id"), "run_id": g("run_id"), "agent_id": g("agent_id"), "payload": payload}))
}

/// Events strictly after `after`, oldest first. `next_cursor` is where to resume (unchanged when nothing is new).
pub fn read(conn: &Connection, after: i64, limit: i64, mission_id: Option<&str>, kind: Option<&str>) -> Result<Value> {
    let mut q = String::from("SELECT rowid, * FROM events WHERE rowid > ?");
    let mut args: Vec<rusqlite::types::Value> = vec![after.into()];
    if let Some(m) = mission_id.filter(|m| !m.is_empty()) {
        q += " AND mission_id=?";
        args.push(m.to_string().into());
    }
    if let Some(k) = kind.filter(|k| !k.is_empty()) {
        q += " AND kind LIKE ?";
        args.push(if k.ends_with('*') { format!("{}%", k.trim_end_matches('*')) } else { k.to_string() }.into());
    }
    args.push(limit.min(500).into());
    let rows = query_maps(conn, &format!("{q} ORDER BY rowid LIMIT ?"), rusqlite::params_from_iter(args))?;
    let mut evs = Vec::new();
    for r in &rows {
        let mut e = event_value(r)?;
        if let Some(n) = notification(conn, &e)? {
            e["notification"] = n;
        }
        evs.push(e);
    }
    let next = evs.last().map(|e| e["cursor"].clone()).unwrap_or(json!(after));
    Ok(json!({"events": evs, "next_cursor": next}))
}

pub fn latest_cursor(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COALESCE(max(rowid), 0) FROM events", [], |r| r.get(0))?)
}

pub fn notifications(conn: &Connection, after: i64, limit: i64) -> Result<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut cur = after;
    let marks = vec!["?"; NOTIFY_KINDS.len()].join(",");
    let sql = format!("SELECT rowid, * FROM events WHERE rowid > ? AND kind IN ({marks}) ORDER BY rowid LIMIT 200");
    while (out.len() as i64) < limit {
        let mut args: Vec<rusqlite::types::Value> = vec![cur.into()];
        args.extend(NOTIFY_KINDS.iter().map(|k| k.to_string().into()));
        let rows = query_maps(conn, &sql, rusqlite::params_from_iter(args))?;
        if rows.is_empty() {
            break;
        }
        for r in &rows {
            cur = r["rowid"].as_i64().unwrap_or(cur);
            if let Some(n) = notification(conn, &event_value(r)?)? {
                out.push(n);
                if out.len() as i64 >= limit {
                    break;
                }
            }
        }
    }
    Ok(json!({"notifications": out, "next_cursor": cur}))
}

fn str_of<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str())
}

/// A human-facing, actionable view of an event, or None when it is not the Sovereign's concern.
pub fn notification(conn: &Connection, e: &Value) -> Result<Option<Value>> {
    let Some(mid) = str_of(e, "mission_id").filter(|m| !m.is_empty()) else { return Ok(None) };
    let null = Value::Null;
    let p = if e["payload"].is_object() { &e["payload"] } else { &null };
    let mut kind: Option<String> = None;
    match str_of(e, "kind").unwrap_or("") {
        "mission.transition" => {
            let to = str_of(p, "to");
            if to == Some("ARCHIVED") && matches!(str_of(p, "from"), Some("ACCEPTED" | "LEARNING")) {
                kind = Some("completed".into());
            } else if to == Some("FAILED") {
                let rejected: Option<i64> = conn
                    .query_row("SELECT 1 FROM events WHERE mission_id=? AND kind='run.autonomous_reject'", [mid], |r| r.get(0))
                    .ok();
                if rejected.is_none() {
                    kind = Some("failed".into()); // an autonomous rejection is the Steward's to retry; retry.stopped announces its end
                }
            } else if matches!(to, Some("QUARANTINED" | "CANCELLED")) {
                kind = to.map(|t| t.to_lowercase());
            }
        }
        "gate.raised" => {
            kind = Some(if str_of(p, "gate") == Some("acceptance_authority") { "awaiting_verdict" } else { "blocked" }.into());
        }
        "retry.stopped" => kind = Some("bounded_failure".into()),
        _ => {}
    }
    let Some(kind) = kind else { return Ok(None) };
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT i.raw_request, i.risk FROM missions m JOIN intents i ON i.intent_id=m.intent_id WHERE m.mission_id=?",
            [mid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let mut run_id = or_value(e.get("run_id"), p.get("run_id"));
    if run_id.is_null() && matches!(kind.as_str(), "completed" | "failed" | "awaiting_verdict" | "bounded_failure") {
        let r: Option<String> = conn
            .query_row("SELECT run_id FROM runs WHERE mission_id=? ORDER BY started_at DESC LIMIT 1", [mid], |r| r.get(0))
            .ok();
        run_id = r.map(Value::String).unwrap_or(Value::Null);
    }
    let request = row.as_ref().and_then(|r| r.0.clone()).unwrap_or_default();
    let level = if matches!(kind.as_str(), "blocked" | "awaiting_verdict" | "quarantined") { "attention" } else { "info" };
    Ok(Some(json!({
        "id": format!("{mid}:{kind}"), "cursor": e["cursor"], "ts": e["ts"], "kind": kind, "mission_id": mid, "run_id": run_id,
        "level": level, "title": title(&kind), "body": prefix(&request, 200), "reason": p.get("reason").cloned().unwrap_or(Value::Null),
        "actions": actions(&kind, mid, run_id.as_str()), "suggestions": suggestions(&kind, &request)
    })))
}

/// What the Sovereign can do from here. `authority: explicit` actions are never free text and never inferred.
pub fn actions(kind: &str, mission_id: &str, run_id: Option<&str>) -> Value {
    let mut a = vec![json!({"type": "open", "mission_id": mission_id}),
                     json!({"type": "follow_up", "path": "/intents", "method": "POST", "prefill": {"follow_up_of": mission_id}})];
    if kind == "blocked" {
        a.push(json!({"type": "grant", "authority": "explicit", "path": format!("/missions/{mission_id}/grant"), "method": "POST"}));
        a.push(json!({"type": "cancel", "authority": "explicit", "path": format!("/missions/{mission_id}/cancel"), "method": "POST"}));
    }
    if let (true, Some(rid)) = (kind == "awaiting_verdict", run_id.filter(|r| !r.is_empty())) {
        a.push(json!({"type": "verdict", "authority": "explicit", "path": format!("/runs/{rid}/verdict"), "method": "POST"}));
    }
    Value::Array(a)
}

/// Prefill text for the composer: deterministic, never executed by itself.
pub fn suggestions(kind: &str, _request: &str) -> Value {
    let v: &[&str] = match kind {
        "completed" => &["Explain what changed and why", "Add or extend tests covering this change"],
        "failed" | "bounded_failure" => &["Explain why this failed", "Retry with a narrower scope"],
        "quarantined" => &["Explain why this keeps failing"],
        "awaiting_verdict" => &["Explain the evidence for this result"],
        "cancelled" => &["Resume this with a narrower scope"],
        _ => &[],
    };
    json!(v)
}

/// The whole conversation around a mission: root -> follow-ups and retry attempts, each with its runs, attachments
/// and state history. Everything comes from persisted rows.
pub fn thread(conn: &Connection, mission_id: &str) -> Result<Value> {
    let mut root = mission_id.to_string();
    loop {
        let r: Option<Option<String>> = conn
            .query_row("SELECT COALESCE(follow_up_of, parent_mission_id) FROM missions WHERE mission_id=?", [&root], |r| r.get(0))
            .ok();
        match r.flatten().filter(|s| !s.is_empty()) {
            Some(up) => root = up,
            None => break,
        }
    }
    let mut ids: Vec<String> = Vec::new();
    let mut frontier = vec![root.clone()];
    while !frontier.is_empty() {
        ids.extend(frontier.iter().cloned());
        let mut next = Vec::new();
        for f in &frontier {
            let mut st = conn.prepare("SELECT mission_id FROM missions WHERE follow_up_of=? OR parent_mission_id=?")?;
            let found: Vec<String> = st.query_map([f, f], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            next.extend(found.into_iter().filter(|x| !ids.contains(x)));
        }
        frontier = next;
    }
    let mut items: Vec<Value> = Vec::new();
    for mid in &ids {
        let Some(m) = query_map(
            conn,
            "SELECT m.mission_id, m.state, m.created_at, m.follow_up_of, m.parent_mission_id, i.intent_id,
                    i.raw_request, i.origin, CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk FROM missions m JOIN intents i ON i.intent_id=m.intent_id
             WHERE m.mission_id=?",
            [mid],
        )?
        else {
            return Err(Error::KeyNotFound(mid.clone()));
        };
        let kind = if truthy(&m["follow_up_of"]) { "follow_up" } else if truthy(&m["parent_mission_id"]) { "retry" } else { "intent" };
        let intent_id = m["intent_id"].as_str().unwrap_or_default().to_string();
        let attachments = query_maps(
            conn,
            "SELECT ia.artifact_id, ia.name, a.media_type, a.size FROM intent_artifacts ia
             JOIN artifacts a USING(artifact_id) WHERE ia.intent_id=?",
            [&intent_id],
        )?;
        let runs = query_maps(
            conn,
            "SELECT run_id, agent_id, status, accepted, acceptance_source, failure_type,
                    json_extract(metadata, '$.acceptance_state') AS acceptance_state
             FROM runs WHERE mission_id=? ORDER BY started_at",
            [mid],
        )?;
        let mut transitions = Vec::new();
        for e in query_maps(conn, "SELECT ts, payload FROM events WHERE mission_id=? AND kind='mission.transition' ORDER BY rowid", [mid])? {
            let p = db::loads(e["payload"].as_str())?.unwrap_or(Value::Null);
            transitions.push(json!({"ts": e["ts"], "from": p.get("from").cloned().unwrap_or(Value::Null),
                                    "to": p.get("to").cloned().unwrap_or(Value::Null), "reason": p.get("reason").cloned().unwrap_or(Value::Null)}));
        }
        let mut item = m;
        item.insert("kind".into(), json!(kind));
        item.insert("attachments".into(), json!(attachments));
        item.insert("runs".into(), json!(runs));
        item.insert("transitions".into(), json!(transitions));
        items.push(Value::Object(item));
    }
    items.sort_by(|a, b| a["created_at"].as_str().cmp(&b["created_at"].as_str()));
    Ok(json!({"root": root, "missions": items}))
}

const ROLES: [&str; 4] = ["planner", "helper", "wiring", "behavior"];

fn role_of(meta: Option<&str>) -> Result<Option<String>> {
    let Some(text) = meta.filter(|t| !t.is_empty()) else { return Ok(None) };
    let m = db::loads(Some(text))?.unwrap_or(Value::Null);
    Ok(m.get("role").and_then(|r| r.as_str()).filter(|r| ROLES.contains(r)).map(String::from))
}

/// Observable execution graph of a mission thread, derived only from persisted rows (no graph store).
pub fn graph(conn: &Connection, mission_id: &str) -> Result<Value> {
    let t = thread(conn, mission_id)?;
    let mut nodes: Vec<Value> = Vec::new();
    let mut edges: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut node = |nid: &str, typ: &str, label: Value, kw: Value| {
        if !seen.iter().any(|s| s == nid) {
            seen.push(nid.to_string());
            let mut n = json!({"id": nid, "type": typ, "label": label});
            if let Value::Object(extra) = kw {
                n.as_object_mut().unwrap().extend(extra);
            }
            nodes.push(n);
        }
    };
    let get = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    let first_text = |sql: &str, id: &str| -> Option<String> {
        conn.query_row(sql, [id], |r| r.get::<_, Option<String>>(0)).ok().flatten()
    };
    for m in t["missions"].as_array().cloned().unwrap_or_default() {
        let mid = m["mission_id"].as_str().unwrap_or_default().to_string();
        let runs = m["runs"].as_array().cloned().unwrap_or_default();
        let last_run = runs.last();
        let agent_id = last_run.map(|r| get(r, "agent_id")).unwrap_or(Value::Null);
        let mut role: Option<String> = None;
        if let Some(lr) = last_run {
            if let Some(aid) = lr["agent_id"].as_str().filter(|a| !a.is_empty()) {
                role = role_of(first_text("SELECT metadata FROM agents WHERE agent_id=?", aid).as_deref())?;
                if role.is_none() {
                    role = role_of(first_text("SELECT metadata FROM runs WHERE run_id=?", lr["run_id"].as_str().unwrap_or_default()).as_deref())?;
                }
            }
        }
        let mut files = json!([]);
        let mut check = Value::Null;
        if let Some(rid) = last_run.and_then(|r| r["run_id"].as_str()).filter(|r| !r.is_empty()) {
            let payload: Option<String> = conn
                .query_row(
                    "SELECT payload FROM events WHERE mission_id=? AND run_id=? AND kind='run.brief' ORDER BY rowid DESC LIMIT 1",
                    [&mid, rid],
                    |r| r.get(0),
                )
                .ok();
            if let Some(text) = payload.filter(|p| !p.is_empty()) {
                let bp = db::loads(Some(&text))?.filter(truthy).unwrap_or_else(|| json!({}));
                if bp["files"].is_array() {
                    files = if truthy(&bp["files"]) { bp["files"].clone() } else { json!([]) };
                }
                if let Some(c) = bp["checks"].as_array().and_then(|c| c.first()) {
                    check = c.clone();
                }
            }
        }
        node(&mid, "mission", json!(prefix(m["raw_request"].as_str().unwrap_or_default(), 80)),
             json!({"state": m["state"], "origin": m["origin"], "risk": m["risk"], "agent_id": agent_id, "role": role,
                    "files": files, "check": check}));
        if truthy(&m["follow_up_of"]) {
            edges.push(json!({"from": m["follow_up_of"], "to": mid, "type": "follow_up"}));
        } else if truthy(&m["parent_mission_id"]) {
            edges.push(json!({"from": m["parent_mission_id"], "to": mid, "type": "retry"}));
        }
        for a in m["attachments"].as_array().cloned().unwrap_or_default() {
            node(a["artifact_id"].as_str().unwrap_or_default(), "artifact", a["name"].clone(), json!({"media_type": a["media_type"]}));
            edges.push(json!({"from": a["artifact_id"], "to": mid, "type": "attached"}));
        }
        for r in &runs {
            let rid = r["run_id"].as_str().unwrap_or_default();
            node(rid, "run", r["agent_id"].clone(),
                 json!({"accepted": r["accepted"], "acceptance_state": r["acceptance_state"], "failure_type": r["failure_type"]}));
            edges.push(json!({"from": mid, "to": rid, "type": "executed_by"}));
            for d in query_maps(conn, "SELECT memory_id, entity_type FROM memory_documents WHERE source_run_id=?", [rid])? {
                node(d["memory_id"].as_str().unwrap_or_default(), "learning", d["entity_type"].clone(), json!({}));
                edges.push(json!({"from": rid, "to": d["memory_id"], "type": "learned"}));
            }
        }
        let intent_id = m["intent_id"].as_str().unwrap_or_default();
        for e in query_maps(conn, "SELECT rowid, kind, payload, run_id FROM events WHERE (mission_id=? OR intent_id=?) ORDER BY rowid", [&mid, intent_id])? {
            let p = db::loads(e["payload"].as_str())?.unwrap_or(Value::Null);
            let k = e["kind"].as_str().unwrap_or_default();
            let nid = format!("evt:{}", e["rowid"]);
            let pg = |key: &str| p.get(key).cloned().unwrap_or(Value::Null);
            let run_or_mission = || if truthy(&e["run_id"]) { e["run_id"].clone() } else { json!(mid) };
            if k == "gate.raised" {
                node(&nid, "gate", pg("gate"), json!({"reason": pg("reason")}));
                edges.push(json!({"from": mid, "to": nid, "type": "gated_by"}));
            } else if k == "workflow.hit" || k == "intent.already_satisfied" {
                node(&nid, "cache", json!(if k == "workflow.hit" { "compiled workflow" } else { "already satisfied" }),
                     json!({"detail": or_value(p.get("signature"), p.get("checks"))}));
                edges.push(json!({"from": mid, "to": nid, "type": "shortcut"}));
            } else if k == "retry.scheduled" || k == "retry.stopped" {
                node(&nid, "retry", json!(k.split('.').nth(1).unwrap_or_default()),
                     json!({"reason": or_value(p.get("reason"), p.get("failure_type")), "attempt": pg("attempt")}));
                edges.push(json!({"from": mid, "to": nid, "type": "retried"}));
            } else if k.starts_with("breaker.") || (k == "mission.transition" && p.get("to").and_then(|t| t.as_str()) == Some("QUARANTINED")) {
                node(&nid, "breaker", json!(if k.starts_with("breaker.") { k } else { "identical-failure breaker" }), json!({"reason": pg("reason")}));
                edges.push(json!({"from": run_or_mission(), "to": nid, "type": "tripped"}));
            } else if k == "security.revoke_propagated" {
                node(&nid, "revocation", pg("permission_id"), json!({}));
                edges.push(json!({"from": run_or_mission(), "to": nid, "type": "stopped_by"}));
            }
        }
        for x in query_maps(conn, "SELECT task_id, state, description FROM tasks WHERE mission_id=?", [&mid])? {
            let tid = x["task_id"].as_str().unwrap_or_default();
            let mut st = conn.prepare("SELECT depends_on FROM task_deps WHERE task_id=?")?;
            let deps: Vec<String> = st.query_map([tid], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            let has_dependents = conn.query_row("SELECT 1 FROM task_deps WHERE depends_on=?", [tid], |_| Ok(())).is_ok();
            if !deps.is_empty() || has_dependents {
                node(tid, "task", json!(prefix(x["description"].as_str().unwrap_or_default(), 60)), json!({"state": x["state"]}));
                for d in deps {
                    let ds: Option<String> = conn.query_row("SELECT state FROM tasks WHERE task_id=?", [&d], |r| r.get(0)).ok();
                    edges.push(json!({"from": d, "to": tid, "type": "depends_on", "satisfied": ds.as_deref() == Some("DONE")}));
                }
            }
        }
    }
    let kept: Vec<Value> = edges
        .into_iter()
        .filter(|e| {
            let has = |k: &str| e[k].as_str().is_some_and(|s| seen.iter().any(|x| x == s));
            has("from") && has("to")
        })
        .collect();
    Ok(json!({"root": t["root"], "nodes": nodes, "edges": kept}))
}

fn state_kind(state: &str) -> Option<&'static str> {
    Some(match state {
        "ARCHIVED" => "completed",
        "FAILED" => "failed",
        "VERIFYING" => "awaiting_verdict",
        "BLOCKED" => "blocked",
        "QUARANTINED" => "quarantined",
        "CANCELLED" => "cancelled",
        _ => return None,
    })
}

/// Contextual composer help for a mission in its CURRENT state.
pub fn next_steps(conn: &Connection, mission_id: &str) -> Result<Value> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT m.state, i.raw_request, (SELECT run_id FROM runs WHERE mission_id=m.mission_id
             ORDER BY started_at DESC LIMIT 1) FROM missions m JOIN intents i ON i.intent_id=m.intent_id
             WHERE m.mission_id=?",
            [mission_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((state, request, run_id)) = row else { return Err(Error::KeyNotFound(mission_id.into())) };
    let kind = state_kind(&state);
    Ok(json!({"mission_id": mission_id, "state": state,
              "suggestions": kind.map(|k| suggestions(k, &request)).unwrap_or(json!([])),
              "actions": actions(kind.unwrap_or(""), mission_id, run_id.as_deref())}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    #[test]
    fn graph_includes_agent_id_role_files_check_state() {
        let c = mem();
        agent(&c, "opencode:build@big-pickle", 0);
        let (mid, tid) = task(&c, "research");
        let rid = db::new_id("run");
        let t = db::now();
        c.execute(
            "INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, verified, cost)
             VALUES (?,?,?,?,?,?,?,?,1,?)",
            rusqlite::params![rid, mid, tid, "opencode:build@big-pickle", t, t, "done", 1, "{}"],
        ).unwrap();
        c.execute("UPDATE agents SET metadata=? WHERE agent_id=?", [r#"{"role": "helper"}"#, "opencode:build@big-pickle"]).unwrap();
        let iid: String = c.query_row("SELECT intent_id FROM missions WHERE mission_id=?", [&mid], |r| r.get(0)).unwrap();
        let payload = db::dumps(&json!({"files": ["src/intentocracy/feed.py"], "checks": ["uv run pytest -q tests/test_graph_agents.py"]}));
        c.execute(
            "INSERT INTO events(event_id, intent_id, mission_id, run_id, agent_id, kind, payload, ts) VALUES (?,?,?,?,?,?,?,?)",
            rusqlite::params![db::new_id("evt"), iid, mid, rid, "opencode:build@big-pickle", "run.brief", payload, t],
        ).unwrap();
        let g = graph(&c, &mid).unwrap();
        let node = g["nodes"].as_array().unwrap().iter().find(|n| n["id"] == json!(mid)).unwrap();
        assert_eq!(node["agent_id"], "opencode:build@big-pickle");
        assert_eq!(node["role"], "helper");
        assert_eq!(node["files"], json!(["src/intentocracy/feed.py"]));
        assert_eq!(node["check"], "uv run pytest -q tests/test_graph_agents.py");
        assert!(truthy(&node["state"]));
        assert_eq!(g["root"], json!(mid));
        // the run node hangs off the mission by an executed_by edge
        assert!(g["edges"].as_array().unwrap().iter().any(|e| e["type"] == "executed_by" && e["to"] == json!(rid)));
    }

    fn event(c: &Connection, mid: &str, kind: &str, payload: Value) {
        crate::db::record_event(c, kind, Some(&payload), &db::EventRefs { mission_id: Some(mid), ..Default::default() }, true).unwrap();
    }

    #[test]
    fn notifications_actions_cursor_and_next_steps() {
        let c = mem();
        let (mid, tid) = task(&c, "research");
        event(&c, &mid, "gate.raised", json!({"gate": "acceptance_authority", "reason": "needs a human"}));
        event(&c, &mid, "gate.raised", json!({"gate": "capability"}));
        event(&c, &mid, "mission.transition", json!({"from": "ACCEPTED", "to": "ARCHIVED"}));
        event(&c, &mid, "mission.transition", json!({"from": "NEW", "to": "READY"})); // not a notification
        let n = notifications(&c, 0, 50).unwrap();
        let kinds: Vec<_> = n["notifications"].as_array().unwrap().iter().map(|x| x["kind"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["awaiting_verdict", "blocked", "completed"]);
        let blocked = &n["notifications"][1];
        let types: Vec<_> = blocked["actions"].as_array().unwrap().iter().map(|a| a["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["open", "follow_up", "grant", "cancel"]);
        assert_eq!(blocked["level"], "attention");
        assert_eq!(blocked["id"], json!(format!("{mid}:blocked")));
        assert_eq!(n["next_cursor"], 4);
        // limit stops mid-page and the cursor is where it stopped
        let one = notifications(&c, 0, 1).unwrap();
        assert_eq!(one["notifications"].as_array().unwrap().len(), 1);
        assert_eq!(one["next_cursor"], 1);
        // read(): wildcard kind, cursor, notification attached
        let r = read(&c, 0, 100, Some(&mid), Some("gate.*")).unwrap();
        assert_eq!(r["events"].as_array().unwrap().len(), 2);
        assert_eq!(r["events"][0]["notification"]["kind"], "awaiting_verdict");
        assert_eq!(read(&c, 4, 100, None, None).unwrap()["next_cursor"], 4);
        assert_eq!(latest_cursor(&c).unwrap(), 4);
        // next_steps in a state with a verdict action vs unknown state
        c.execute("UPDATE missions SET state='VERIFYING' WHERE mission_id=?", [&mid]).unwrap();
        agent(&c, "a:1", 0);
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('r1', ?, ?, 'a:1', ?, 'done')",
                  [&mid, &tid, &db::now()]).unwrap();
        let ns = next_steps(&c, &mid).unwrap();
        assert_eq!(ns["state"], "VERIFYING");
        assert!(ns["actions"].as_array().unwrap().iter().any(|a| a["type"] == "verdict"));
        assert!(!ns["suggestions"].as_array().unwrap().is_empty());
        assert!(matches!(next_steps(&c, "nope"), Err(Error::KeyNotFound(_))));
    }

    #[test]
    fn thread_walks_root_followups_and_autonomous_rejection_is_not_failed() {
        let c = mem();
        let (root, _) = task(&c, "research");
        let (child, _) = task(&c, "research");
        c.execute("UPDATE missions SET follow_up_of=? WHERE mission_id=?", [&root, &child]).unwrap();
        let th = thread(&c, &child).unwrap();
        assert_eq!(th["root"], json!(root));
        let ms = th["missions"].as_array().unwrap();
        assert_eq!(ms.len(), 2);
        assert!(ms.iter().any(|m| m["kind"] == "follow_up") && ms.iter().any(|m| m["kind"] == "intent"));
        event(&c, &root, "run.autonomous_reject", json!({}));
        event(&c, &root, "mission.transition", json!({"from": "VERIFYING", "to": "FAILED"}));
        assert!(notifications(&c, 0, 50).unwrap()["notifications"].as_array().unwrap().is_empty());
    }
}
