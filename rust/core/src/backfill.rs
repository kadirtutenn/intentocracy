//! One-time, idempotent corrections of historical evidence (port of backfill.py); recorded as events, previous values
//! preserved.
use crate::adapters::{self, TELEMETRY};
use crate::db;
use crate::error::Result;
use crate::registry;
use crate::security::truthy;
use crate::util::{query_maps, py_str};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::path::Path;

pub const TOKEN_FIELDS: [&str; 7] = ["input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens", "reasoning_tokens", "total_tokens", "total_source"];

pub(crate) fn raw_stdout(conn: &Connection, meta: &Value) -> Result<Option<String>> {
    for a in meta.get("artifacts").and_then(Value::as_array).into_iter().flatten() {
        let row: Option<String> = conn.prepare_cached("SELECT path FROM artifacts WHERE artifact_id=?")?.query_row([py_str(a)], |r| r.get(0)).ok();
        if let Some(path) = row.filter(|p| Path::new(p).exists()) {
            let text = String::from_utf8_lossy(&std::fs::read(path)?).into_owned();
            return Ok(Some(text.split("\n--stderr--\n").next().unwrap_or("").to_string()));
        }
    }
    Ok(None)
}

/// `{"legacy": {"legacy": {... X}}} -> X`: earlier passes re-wrapped the same row on every start, so the original value is
/// the innermost non-wrapper.
fn unwrap(mut u: Value) -> Value {
    while u.as_object().is_some_and(|m| m.len() == 1 && m.contains_key("legacy")) {
        u = u["legacy"].clone();
    }
    if truthy(&u) { u } else { json!({}) }
}

fn obj(text: Option<&str>) -> Result<Value> {
    Ok(db::loads(text)?.filter(truthy).unwrap_or_else(|| json!({})))
}

/// Re-derive token usage from archived raw output with the measured parsers; otherwise mark it unknown so the economic
/// router never learns from the old, incorrectly combined counters.
pub fn telemetry(conn: &Connection) -> Result<Value> {
    db::in_txn(conn, || {
        let (mut fixed, mut unknown) = (0i64, 0i64);
        // 'unknown' is a terminal verdict: re-selecting it re-wrapped `usage` in {"legacy": ...} on every daemon start
        let rows = query_maps(conn,
            "SELECT r.run_id, r.usage, r.cost, r.metadata, a.adapter FROM runs r JOIN agents a ON a.agent_id=r.agent_id
             WHERE COALESCE(json_extract(r.cost, '$.telemetry'), '') NOT IN (?, 'unknown') AND r.ended_at IS NOT NULL", params![TELEMETRY])?;
        for r in &rows {
            let s = |k: &str| r[k].as_str().map(String::from);
            let mut cost = obj(s("cost").as_deref())?;
            let meta = obj(s("metadata").as_deref())?;
            let raw = raw_stdout(conn, &meta)?;
            let adapter = adapters::adapter(r["adapter"].as_str().unwrap_or(""));
            let usage = match (&raw, adapter) {
                (Some(raw), Some(a)) if !raw.is_empty() => a.extract(raw, None).1,
                _ => json!({}),
            };
            let old = unwrap(db::loads(s("usage").as_deref())?.unwrap_or(Value::Null));
            let cm = cost.as_object_mut().unwrap();
            let mut legacy = Map::new();
            for k in ["tokens", "input_tokens", "output_tokens"] {
                if let Some(v) = cm.remove(k) {
                    legacy.insert(k.into(), v);
                }
            }
            if usage.get("telemetry").and_then(Value::as_str) == Some(TELEMETRY) {
                for k in TOKEN_FIELDS {
                    cm.insert(k.into(), usage.get(k).cloned().unwrap_or(Value::Null));
                }
                cm.insert("telemetry".into(), json!(TELEMETRY));
                fixed += 1;
            } else {
                for k in TOKEN_FIELDS {
                    cm.insert(k.into(), Value::Null);
                }
                cm.insert("telemetry".into(), json!("unknown"));
                unknown += 1;
            }
            cm.insert("legacy_tokens".into(), if legacy.is_empty() { Value::Null } else { Value::Object(legacy) });
            let new_usage = if truthy(&usage) { usage } else if truthy(&old) { json!({"legacy": old}) } else { json!({}) };
            conn.execute("UPDATE runs SET cost=?, usage=? WHERE run_id=?", params![db::dumps(&cost), db::dumps(&new_usage), r["run_id"].as_str()])?;
        }
        let mut flat = 0i64;
        for r in query_maps(conn, "SELECT run_id, usage FROM runs WHERE usage LIKE '{\"legacy\": {\"legacy\"%'", [])? {
            let inner = unwrap(db::loads(r["usage"].as_str())?.unwrap_or(Value::Null));
            let v = if truthy(&inner) { json!({"legacy": inner}) } else { json!({}) };
            conn.execute("UPDATE runs SET usage=? WHERE run_id=?", params![db::dumps(&v), r["run_id"].as_str()])?;
            flat += 1;
        }
        let out = json!({"recomputed": fixed, "marked_unknown": unknown, "unwrapped": flat});
        if !rows.is_empty() || flat != 0 {
            db::insert_event(conn, "backfill.telemetry", Some(&out), &db::EventRefs::default())?;
        }
        Ok(out)
    })
}

/// Split legacy runs into execution / verification / acceptance, and withdraw automatic acceptances that rested on an
/// unparsed or self-declared incomplete execution.
pub fn run_semantics(conn: &Connection) -> Result<Value> {
    db::in_txn(conn, || {
        let rows = query_maps(conn, "SELECT * FROM runs WHERE execution_status IS NULL AND ended_at IS NOT NULL", [])?;
        let mut corrected: Vec<String> = vec![];
        for r in &rows {
            let run_id = r["run_id"].as_str().unwrap_or("");
            let mut meta = obj(r["metadata"].as_str())?;
            let wr = obj(r["worker_return"].as_str())?;
            let execution = match r["status"].as_str() {
                Some("error") => "error",
                Some("interrupted") => "interrupted",
                Some("unparsed") => "unparsed",
                _ => "completed",
            };
            let mut evals: std::collections::HashMap<String, Map<String, Value>> = Default::default();
            for e in query_maps(conn, "SELECT * FROM evaluations WHERE run_id=? ORDER BY created_at", [run_id])? {
                evals.insert(e["evaluator_type"].as_str().unwrap_or("").to_string(), e); // the latest of each type wins
            }
            let det = evals.get("deterministic");
            let verification = match det {
                None => "not_run",
                Some(d) if truthy(&d["passed"]) => "passed",
                Some(_) => "failed",
            };
            let accepted0 = r["accepted"].as_i64();
            let source: Option<&str> = if evals.contains_key("human") {
                Some("human")
            } else if meta.get("benchmark").is_some_and(truthy) {
                Some("known_answer")
            } else if det.is_some_and(|d| d["evaluator_id"].as_str() == Some("plan-structure")) {
                Some("plan_structure")
            } else if det.is_some() {
                Some("deterministic")
            } else if evals.contains_key("self_report") {
                Some("self_report")
            } else if accepted0.is_some() {
                Some("runtime")
            } else {
                None
            };
            let mut accepted = accepted0;
            if accepted == Some(1) && source == Some("deterministic") && (execution != "completed" || wr.get("STATUS").and_then(Value::as_str) != Some("DONE")) {
                accepted = None; // pending the Sovereign: verification passed, execution did not complete cleanly
                conn.execute("UPDATE evaluations SET counts_for_merit=0 WHERE run_id=? AND evaluator_type='deterministic'", [run_id])?;
                meta["acceptance_correction"] = json!({"previous_accepted": 1, "reason": format!(
                    "execution {execution}, worker {}: verification alone does not complete a run", wr.get("STATUS").map_or("None".to_string(), py_str))});
                corrected.push(run_id.to_string());
            }
            conn.execute("UPDATE runs SET execution_status=?, verification_status=?, acceptance_source=?, accepted=?, metadata=? WHERE run_id=?",
                         params![execution, verification, if accepted.is_some() { source } else { None }, accepted, db::dumps(&meta), run_id])?;
        }
        let out = json!({"classified": rows.len(), "acceptance_withdrawn": corrected});
        if !rows.is_empty() {
            db::insert_event(conn, "backfill.run_semantics", Some(&out), &db::EventRefs::default())?;
        }
        Ok(out)
    })
}

/// Agents migrated with a generic legacy status are reclassified from their recorded probe evidence.
pub fn agent_statuses(conn: &Connection) -> Result<Value> {
    let mut fixed = Map::new();
    let rows = query_maps(conn,
        "SELECT agent_id, status, metadata FROM agents WHERE status_reason LIKE 'legacy:%' OR (status='unhealthy' AND json_extract(metadata, '$.probe.ok') = 0)", [])?;
    for r in rows {
        let (id, status) = (r["agent_id"].as_str().unwrap_or(""), r["status"].as_str().unwrap_or(""));
        let meta = obj(r["metadata"].as_str())?;
        let probe = meta.get("probe").filter(|p| truthy(p)).cloned().unwrap_or_else(|| json!({}));
        let (new, why): (String, String) = if probe.get("ok") == Some(&json!(true)) {
            ("healthy".into(), "execution probe succeeded".into())
        } else if let Some(e) = probe.get("error").filter(|e| truthy(e)) {
            (registry::classify_failure(Some(&py_str(e))).to_string(), py_str(e))
        } else {
            ("unhealthy".into(), registry::UNVERIFIED.to_string())
        };
        if new != status || status == "unhealthy" {
            registry::set_status(conn, id, &new, &why)?;
            if new != status {
                fixed.insert(id.to_string(), json!(new));
            }
        }
    }
    if !fixed.is_empty() {
        db::record_event(conn, "backfill.agent_statuses", Some(&Value::Object(fixed.clone())), &db::EventRefs::default(), true)?;
    }
    Ok(Value::Object(fixed))
}

pub fn all(conn: &Connection) -> Result<Value> {
    Ok(json!({"telemetry": telemetry(conn)?, "run_semantics": run_semantics(conn)?, "agent_statuses": agent_statuses(conn)?}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory;
    use crate::testutil::{agent, mem, task};

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name)).unwrap()
    }

    fn legacy_run(c: &Connection, home: &Path, status: &str, accepted: i64, worker_status: Option<&str>, artifact: Option<&str>) -> String {
        let id = "claude:default@haiku";
        if c.query_row::<i64, _, _>("SELECT count(*) FROM agents WHERE agent_id=?", [id], |r| r.get(0)).unwrap() == 0 {
            agent(c, id, 0);
        }
        let (mid, tid) = task(c, "research");
        let rid = db::new_id("run");
        let meta = match artifact {
            Some(a) => json!({"artifacts": [memory::store_artifact(c, home, a.as_bytes(), None, "text/plain", None).unwrap()]}),
            None => json!({}),
        };
        let wr = worker_status.map_or(Value::Null, |s| json!({"STATUS": s}));
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, verified, worker_return, cost, metadata)
                   VALUES (?,?,?,?,?,?,?,?,1,?,?,?)",
                  params![rid, mid, tid, id, db::now(), db::now(), status, accepted, db::dumps(&wr),
                          db::dumps(&json!({"tokens": 999, "input_tokens": 990, "output_tokens": 9, "wall_time_s": 3.0})), db::dumps(&meta)]).unwrap();
        c.execute("INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, counts_for_merit, created_at) VALUES (?,?,?,?,?,?)",
                  params![db::new_id("evl"), rid, "deterministic", 1, 1, db::now()]).unwrap();
        rid
    }

    fn row(c: &Connection, rid: &str) -> Map<String, Value> {
        query_maps(c, "SELECT * FROM runs WHERE run_id=?", [rid]).unwrap().remove(0)
    }

    fn home() -> crate::util::TempDir {
        crate::util::TempDir::new("backfill-home-").unwrap()
    }

    #[test]
    fn unparsed_acceptance_withdrawn() {
        let (c, h) = (mem(), home());
        let rid = legacy_run(&c, &h.0, "unparsed", 1, None, None);
        let out = run_semantics(&c).unwrap();
        let r = row(&c, &rid);
        assert_eq!(out["acceptance_withdrawn"], json!([rid]));
        assert_eq!((r["execution_status"].as_str(), r["verification_status"].as_str(), r["accepted"].is_null(), r["acceptance_source"].is_null()), (Some("unparsed"), Some("passed"), true, true));
        assert_eq!(db::loads(r["metadata"].as_str()).unwrap().unwrap()["acceptance_correction"]["previous_accepted"], 1);
        assert_eq!(run_semantics(&c).unwrap()["classified"], 0); // idempotent
        let merit: i64 = c.query_row("SELECT counts_for_merit FROM evaluations WHERE run_id=?", [&rid], |r| r.get(0)).unwrap();
        assert_eq!(merit, 0); // no longer teaches the router
    }

    #[test]
    fn partial_acceptance_withdrawn_done_kept() {
        let (c, h) = (mem(), home());
        let partial = legacy_run(&c, &h.0, "partial", 1, Some("PARTIAL"), None);
        let done = legacy_run(&c, &h.0, "done", 1, Some("DONE"), None);
        run_semantics(&c).unwrap();
        assert!(row(&c, &partial)["accepted"].is_null());
        let d = row(&c, &done);
        assert_eq!((d["accepted"].as_i64(), d["acceptance_source"].as_str()), (Some(1), Some("deterministic")));
    }

    #[test]
    fn telemetry_recomputed_from_raw_output() {
        let (c, h) = (mem(), home());
        let with_raw = legacy_run(&c, &h.0, "done", 1, Some("DONE"), Some(&fixture("claude_reasoning.out")));
        let without = legacy_run(&c, &h.0, "done", 1, Some("DONE"), None);
        assert_eq!(telemetry(&c).unwrap(), json!({"recomputed": 1, "marked_unknown": 1, "unwrapped": 0}));
        let cost = |rid: &str| db::loads(row(&c, rid)["cost"].as_str()).unwrap().unwrap();
        let (c1, c2) = (cost(&with_raw), cost(&without));
        assert_eq!((&c1["telemetry"], &c1["input_fresh_tokens"], &c1["cache_read_tokens"], &c1["output_tokens"]), (&json!("usage/2"), &json!(2), &json!(8368), &json!(189)));
        assert!(c2["telemetry"] == "unknown" && c2["total_tokens"].is_null() && c2["legacy_tokens"]["tokens"] == 999);
        assert_eq!(c1["wall_time_s"], 3.0);
    }

    #[test]
    fn unknown_usage_is_not_free_for_budgets() {
        let (c, h) = (mem(), home());
        legacy_run(&c, &h.0, "done", 1, Some("DONE"), None); // legacy magnitude 999, now unknown
        telemetry(&c).unwrap();
        let spent = crate::breakers::tokens_spent(&c, "2000-01-01", "1=1").unwrap();
        assert!(spent["known"] == 0 && spent["unknown_runs"] == 1 && spent["total"] == 999, "{spent}");
    }

    #[test]
    fn unknown_telemetry_is_not_rewrapped_and_old_nesting_is_flattened() {
        let (c, h) = (mem(), home());
        let rid = legacy_run(&c, &h.0, "done", 1, Some("DONE"), None);
        c.execute("UPDATE runs SET usage=? WHERE run_id=?", params![db::dumps(&json!({"legacy": {"legacy": {"legacy": {"output_tokens": 7}}}})), rid]).unwrap();
        telemetry(&c).unwrap();
        let once = row(&c, &rid)["usage"].clone();
        assert_eq!(db::loads(once.as_str()).unwrap().unwrap(), json!({"legacy": {"output_tokens": 7}})); // innermost value kept, nesting gone
        for _ in 0..3 {
            telemetry(&c).unwrap();
        }
        assert_eq!(row(&c, &rid)["usage"], once); // a restart no longer deepens it
    }

    #[test]
    fn agent_statuses_reclassify_from_probe_evidence() {
        let c = mem();
        for id in ["claude:a", "claude:b", "claude:c"] {
            agent(&c, id, 0);
        }
        c.execute("UPDATE agents SET status='unhealthy', status_reason='legacy: migrated', metadata=? WHERE agent_id='claude:a'",
                  [db::dumps(&json!({"probe": {"ok": true}}))]).unwrap();
        c.execute("UPDATE agents SET status='unhealthy', status_reason='x', metadata=? WHERE agent_id='claude:b'",
                  [db::dumps(&json!({"probe": {"ok": false, "error": "This API key has expired"}}))]).unwrap();
        c.execute("UPDATE agents SET status='unhealthy', status_reason='legacy: migrated' WHERE agent_id='claude:c'", []).unwrap();
        let fixed = agent_statuses(&c).unwrap();
        assert_eq!(fixed, json!({"claude:a": "healthy", "claude:b": "quota_unavailable"}));
        let st = |id: &str| -> (String, String) { c.query_row("SELECT status, status_reason FROM agents WHERE agent_id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap() };
        assert_eq!(st("claude:a"), ("healthy".into(), "execution probe succeeded".into()));
        assert_eq!(st("claude:c"), ("unhealthy".into(), registry::UNVERIFIED.into())); // not in `fixed`: the status did not change
        assert_eq!(agent_statuses(&c).unwrap(), json!({}));
        let ev: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='backfill.agent_statuses'", [], |r| r.get(0)).unwrap();
        assert_eq!(ev, 1);
    }
}
