//! Context cap and autocompact (ADR-024), port of autocompact.py: no executor session or prompt grows past
//! `context.max_tokens` (default 120k).
//!
//! Two enforcement points. (1) Before a run: `render` keeps the mandate prompt under the cap by shrinking its largest
//! inputs, never the mission/constraints/return contract. (2) After a run: when ctxtel measures a session's per-turn
//! context over the cap, the session is compacted into a bounded handoff recorded in a `context.autocompact` event; the
//! next attempt on the same mission starts a FRESH run seeded with that handoff. Revocable: config
//! `context.autocompact` false stops compaction (the cap is then only measured).
use crate::db::{self, EventRefs};
use crate::error::Result;
use crate::mandate;
use crate::plane;
use crate::security::truthy;
use crate::util::{char_slice, py_str};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub const DEFAULT_CAP: i64 = 120_000;
/// chars: ~1.5k tokens
pub const HANDOFF_MAX: usize = 6000;
const KEEP: [&str; 8] = ["MISSION:", "SUCCESS:", "CONSTRAINTS:", "PERMISSIONS:", "End your reply", "STATUS is", "You are a worker", "Act only"];

/// `(cap, enabled)` in ONE config round trip.
fn settings(conn: &Connection) -> Result<(i64, bool)> {
    let c = db::get_configs(conn, &["context.max_tokens", "context.autocompact"])?;
    let cap = c.get("context.max_tokens").map_or(DEFAULT_CAP, |v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(DEFAULT_CAP));
    Ok((cap, c.get("context.autocompact").is_none_or(truthy)))
}

pub fn cap(conn: &Connection) -> Result<i64> {
    Ok(settings(conn)?.0)
}

pub fn enabled(conn: &Connection) -> Result<bool> {
    Ok(settings(conn)?.1)
}

fn tokens(text: &str) -> i64 {
    plane::est_tokens(&json!(text))
}

/// Prompt under the cap. Lines that frame the mandate are kept whole; the longest other lines are halved until it fits.
/// Returns `(text, tokens before)`.
pub fn fit(prompt: &str, cap_tokens: i64) -> (String, i64) {
    let mut lines: Vec<String> = prompt.split('\n').map(String::from).collect();
    while tokens(&lines.join("\n")) > cap_tokens {
        // first of the longest lines that are not framing (Python max() keeps the first maximal element)
        let mut best: Option<(usize, usize)> = None;
        for (j, l) in lines.iter().enumerate() {
            if KEEP.iter().any(|k| l.starts_with(k)) {
                continue;
            }
            let n = l.chars().count();
            if best.is_none_or(|(_, bn)| n > bn) {
                best = Some((j, n));
            }
        }
        match best {
            Some((i, n)) if n >= 200 => {
                let head = char_slice(&lines[i], 0, n / 2);
                lines[i] = format!("{head} [... compacted ...]");
            }
            _ => {
                // only framing is left: hard cut the middle of the whole prompt
                let out = lines.join("\n");
                let keep = (cap_tokens * 3) as usize;
                let chars: Vec<char> = out.chars().collect();
                let head: String = chars[..(keep / 2).min(chars.len())].iter().collect();
                let tail_n = keep.div_ceil(2).min(chars.len()); // Python `out[-keep // 2:]` = out[(-keep)//2:]
                let tail: String = chars[chars.len() - tail_n..].iter().collect();
                return (format!("{head}\n[... compacted ...]\n{tail}"), tokens(prompt));
            }
        }
    }
    (lines.join("\n"), tokens(prompt))
}

/// mandate.render_prompt bounded by the cap; records context.autocompact (kind prompt) when it had to shrink.
pub fn render(conn: &Connection, m: &Value) -> Result<String> {
    let prompt = mandate::render_prompt(m);
    let (limit, on) = settings(conn)?;
    let before = tokens(&prompt);
    if before <= limit || !on {
        return Ok(prompt);
    }
    let (out, _) = fit(&prompt, limit);
    let refs = EventRefs { mission_id: m["mission_id"].as_str(), task_id: m["task_id"].as_str(), ..Default::default() };
    db::record_event(conn, "context.autocompact", Some(&json!({"kind": "prompt", "mandate_id": m.get("mandate_id"), "cap": limit,
        "before_tokens": before, "after_tokens": tokens(&out)})), &refs, true)?;
    Ok(out)
}

/// One turn's context: total known input over turns. None when ctxtel could not measure it.
pub fn per_turn(sample: &Value) -> Option<i64> {
    let c = sample.get("context_tokens").filter(|c| !c.is_null())?;
    let turns = sample.get("turns").and_then(Value::as_i64).filter(|t| *t != 0).unwrap_or(1).max(1);
    let c = c.as_i64().or_else(|| c.as_f64().map(|f| f.floor() as i64))?;
    Some(c.div_euclid(turns))
}

fn joined(v: &Value) -> String {
    match v {
        Value::Array(a) => a.iter().map(py_str).collect::<Vec<_>>().join("; "),
        Value::String(s) => s.chars().map(String::from).collect::<Vec<_>>().join("; "), // Python joins the characters
        other => py_str(other),
    }
}

/// Bounded compact state of a run: its own result, changed files and branch. Never the transcript.
pub fn handoff(conn: &Connection, run_id: &str) -> Result<String> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .prepare_cached("SELECT worker_return, failure_type, metadata FROM runs WHERE run_id=?")?
        .query_row([run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let Some((wr, failure, meta)) = row else { return Ok(String::new()) };
    let wr = db::loads(wr.as_deref())?.filter(truthy).unwrap_or_else(|| json!({}));
    let meta = db::loads(meta.as_deref())?.filter(truthy).unwrap_or_else(|| json!({}));
    let mut lines = vec![format!("previous session ({run_id}) hit the context cap and was compacted; continue from this state, do not redo it:")];
    if let Some(r) = wr.get("RESULT").filter(|v| truthy(v)) {
        lines.push(format!("- result so far: {}", char_slice(&py_str(r), 0, 1500)));
    }
    for k in ["EVIDENCE", "TESTS", "RISKS"] {
        if let Some(v) = wr.get(k).filter(|v| truthy(v)) {
            lines.push(format!("- {}: {}", k.to_lowercase(), char_slice(&joined(v), 0, 600)));
        }
    }
    if let Some(b) = meta.get("branch").filter(|v| truthy(v)) {
        lines.push(format!("- its changes are on branch {} ({} files)", py_str(b), meta.get("changed").map_or("?".to_string(), py_str)));
    }
    if let Some(f) = failure.filter(|f| !f.is_empty()) {
        lines.push(format!("- stopped with {f}"));
    }
    Ok(char_slice(&lines.join("\n"), 0, HANDOFF_MAX))
}

/// Called by ctxtel after each observation: compact when the measured context is over the cap.
pub fn on_sample(conn: &Connection, sample: &Value, run_id: Option<&str>) -> Result<Option<Value>> {
    let ctx = per_turn(sample);
    let (limit, on) = settings(conn)?;
    let (Some(ctx), Some(run_id)) = (ctx, run_id.filter(|r| !r.is_empty())) else { return Ok(None) };
    if ctx <= limit {
        return Ok(None);
    }
    let text = if on { handoff(conn, run_id)? } else { String::new() };
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .prepare_cached("SELECT mission_id, task_id, agent_id FROM runs WHERE run_id=?")?
        .query_row([run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok();
    let payload = json!({"kind": "session", "session_key": sample["session_key"], "run_id": run_id, "cap": limit, "before_tokens": ctx,
                         "after_tokens": if text.is_empty() { Value::Null } else { json!(tokens(&text)) }, "enabled": on, "handoff": text});
    let (m, t, a) = row.unwrap_or((None, None, None));
    let refs = EventRefs { run_id: Some(run_id), mission_id: m.as_deref(), task_id: t.as_deref(), agent_id: a.as_deref(), ..Default::default() };
    db::record_event(conn, "context.autocompact", Some(&payload), &refs, true)?;
    Ok(Some(payload))
}

/// Mandate inputs seeding a fresh run on `mission_id` (the parent of a retry) with its latest compacted handoff.
pub fn inputs(conn: &Connection, mission_id: Option<&str>) -> Result<Vec<Value>> {
    let Some(mission_id) = mission_id.filter(|m| !m.is_empty()) else { return Ok(vec![]) };
    if !enabled(conn)? {
        return Ok(vec![]);
    }
    let payload: Option<String> = conn
        .prepare_cached("SELECT payload FROM events WHERE kind='context.autocompact' AND mission_id=? AND json_extract(payload,'$.kind')='session' ORDER BY ts DESC LIMIT 1")?
        .query_row([mission_id], |r| r.get(0))
        .ok();
    let text = db::loads(payload.as_deref())?.and_then(|p| p.get("handoff").cloned()).filter(truthy);
    Ok(text.map(|t| vec![json!({"type": "retry", "text": t})]).unwrap_or_default())
}

pub fn status(conn: &Connection, n: i64) -> Result<Value> {
    let mut st = conn.prepare_cached("SELECT ts, run_id, mission_id, payload FROM events WHERE kind='context.autocompact' ORDER BY ts DESC LIMIT ?")?;
    let rows = st.query_map(params![n], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut last = vec![];
    for (ts, run_id, mission_id, payload) in rows {
        let p = db::loads(payload.as_deref())?.filter(truthy).unwrap_or_else(|| json!({}));
        last.push(json!({"ts": ts, "run_id": run_id, "mission_id": mission_id, "kind": p.get("kind"), "before_tokens": p.get("before_tokens"),
                         "after_tokens": p.get("after_tokens")}));
    }
    let (limit, on) = settings(conn)?;
    let n: i64 = conn.prepare_cached("SELECT count(*) FROM events WHERE kind='context.autocompact'")?.query_row([], |r| r.get(0))?;
    Ok(json!({"max_tokens": limit, "autocompact": on, "recent": last, "compactions": n}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem, task};

    fn run(conn: &Connection, mid: &str, tid: &str) -> String {
        agent(conn, "a:m", 0);
        conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status, worker_return, metadata) VALUES (?,?,?,?,?,?,?,?)",
            params!["run_a", mid, tid, "a:m", db::now(), "done",
                    db::dumps(&json!({"STATUS": "PARTIAL", "RESULT": "half done: parser written", "EVIDENCE": ["x"]})),
                    db::dumps(&json!({"branch": "intentocracy/run_a", "changed": 2}))]).unwrap();
        "run_a".into()
    }

    #[test]
    fn session_over_cap_is_compacted_into_a_bounded_handoff_and_seeds_the_next_run() {
        let c = mem();
        let (mid, tid) = task(&c, "research");
        let rid = run(&c, &mid, &tid);
        // ctxtel.observe computes context_tokens = fresh + cache_read + cache_write (167k per turn over 3 turns)
        let sample = json!({"session_key": rid, "context_tokens": 502_000, "turns": 3});
        let ev = on_sample(&c, &sample, Some(&rid)).unwrap().unwrap();
        assert_eq!((ev["before_tokens"].as_i64(), ev["cap"].as_i64()), (Some(167_333), Some(120_000)));
        assert!(ev["after_tokens"].as_i64().unwrap() < 1000);
        let h = ev["handoff"].as_str().unwrap();
        assert!(h.contains("half done") && h.chars().count() <= HANDOFF_MAX && h.contains("branch intentocracy/run_a (2 files)") && h.contains("- evidence: x"));
        let i = inputs(&c, Some(&mid)).unwrap();
        assert!(i[0]["type"] == "retry" && i[0]["text"].as_str().unwrap().contains("half done"));
        assert_eq!(status(&c, 10).unwrap()["recent"][0]["before_tokens"], 167_333);
    }

    #[test]
    fn under_cap_unknown_and_revoked_do_not_compact() {
        let c = mem();
        let (mid, tid) = task(&c, "research");
        let rid = run(&c, &mid, &tid);
        assert!(on_sample(&c, &json!({"session_key": "s1", "context_tokens": 41_000, "turns": 2}), Some(&rid)).unwrap().is_none());
        assert!(on_sample(&c, &json!({"session_key": "s2", "context_tokens": null, "turns": 1}), Some(&rid)).unwrap().is_none()); // unknown stays unknown
        assert!(on_sample(&c, &json!({"session_key": "s2", "context_tokens": 900_000, "turns": 1}), None).unwrap().is_none());
        db::set_config(&c, "context.autocompact", &json!(false), "revoke", "active").unwrap();
        let ev = on_sample(&c, &json!({"session_key": "s3", "context_tokens": 900_002, "turns": 1}), Some(&rid)).unwrap().unwrap();
        assert!(ev["handoff"] == "" && ev["after_tokens"].is_null() && inputs(&c, Some(&mid)).unwrap().is_empty()); // measured, not acted on
    }

    #[test]
    fn prompt_never_exceeds_the_cap_and_framing_survives() {
        let c = mem();
        let (mid, tid) = task(&c, "research");
        db::set_config(&c, "context.max_tokens", &json!(2000), "test", "active").unwrap();
        let m = json!({"mandate_id": "m1", "mission_id": mid, "task_id": tid, "mission": "do X", "success": ["ok"], "constraints": ["c"],
                       "permissions": ["filesystem_read"], "inputs": [{"type": "skill", "name": "big", "text": "word ".repeat(20_000)}],
                       "verification": {"commands": []}, "return_contract": {"fields": ["STATUS"]}});
        let p = render(&c, &m).unwrap();
        assert!(plane::est_tokens(&json!(p)) <= 2000 && p.contains("MISSION: do X") && p.contains("End your reply"), "{}", plane::est_tokens(&json!(p)));
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='context.autocompact'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn hard_cut_keeps_head_and_tail_when_only_framing_is_left() {
        let framing = format!("MISSION: {}", "x".repeat(8000));
        let (out, before) = fit(&framing, 100);
        assert!(out.contains("[... compacted ...]") && before > 100);
        assert_eq!(out.chars().count(), 150 + "\n[... compacted ...]\n".len() + 150);
        assert_eq!(per_turn(&json!({"context_tokens": 10, "turns": 0})), Some(10));
    }
}
