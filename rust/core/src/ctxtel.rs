//! Port of ctxtel.py: executor context telemetry: how big a session's context is, how much of each turn's input came from
//! cache, and when re-reading a huge cached prefix has stopped being a good deal.
//!
//! Only what the adapter exposes is recorded (usage/2: a field a runtime does not report stays NULL, never 0, never guessed;
//! context size is only known when fresh, cache-read and cache-write input are all known). The recommendation is an event
//! (`context.rollover_recommended`), not an action: nothing here terminates anything.
use crate::error::Result;
use crate::util::{round_int, round_to};
use crate::{autocompact, db};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// a session re-reading a >=50k-token cached prefix on each of >=4 turns, with >=400k cache-read tokens overall, where
/// cache reads are >=85% of everything it took in: cheap per token, but the prefix is paid again every turn.
pub fn defaults() -> Map<String, Value> {
    let Value::Object(m) = json!({"min_turns": 4, "large_prefix_tokens": 50_000, "min_cache_read_tokens": 400_000, "min_cache_share": 0.85}) else { unreachable!() };
    m
}

pub fn thresholds(conn: &Connection) -> Result<Map<String, Value>> {
    let mut t = defaults();
    if let Some(Value::Object(o)) = db::get_config(conn, "context.rollover")?.filter(crate::security::truthy) {
        t.extend(o);
    }
    Ok(t)
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64()
}

/// Record one observation of a session (a run's usage/2 dict) and, when warranted, recommend a rollover. Returns the sample.
pub fn observe(conn: &Connection, session_key: &str, usage: Option<&Value>, run_id: Option<&str>) -> Result<Value> {
    let empty = json!({});
    let u = usage.filter(|u| crate::security::truthy(u)).unwrap_or(&empty);
    let (fresh, cr, cw, out) = (int(&u["input_fresh_tokens"]), int(&u["cache_read_tokens"]), int(&u["cache_write_tokens"]), int(&u["output_tokens"]));
    let turns = int(&u["turns"]);
    let context = match (fresh, cr, cw) {
        (Some(f), Some(r), Some(w)) => Some(f + r + w),
        _ => None,
    };
    let prev: Option<(i64, Option<i64>)> = conn
        .prepare_cached("SELECT seq, context_tokens FROM context_samples WHERE session_key=? ORDER BY seq DESC LIMIT 1")?
        .query_row([session_key], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let growth = match (context, prev) {
        (Some(c), Some((_, Some(p)))) => Some(c - p),
        _ => None,
    };
    let agent: Option<String> = match run_id.filter(|r| !r.is_empty()) {
        Some(r) => conn.prepare_cached("SELECT agent_id FROM runs WHERE run_id=?")?.query_row([r], |x| x.get(0)).optional()?,
        None => None,
    };
    let seq = prev.map_or(0, |p| p.0 + 1);
    let mut sample = json!({"session_key": session_key, "run_id": run_id, "seq": seq, "turns": turns, "context_tokens": context, "cached_input_tokens": cr,
                            "uncached_input_tokens": fresh, "cache_write_tokens": cw, "output_tokens": out, "growth_tokens": growth});
    conn.prepare_cached(
        "INSERT INTO context_samples(sample_id, session_key, run_id, agent_id, seq, turns, context_tokens, cached_input_tokens, uncached_input_tokens,
           cache_write_tokens, output_tokens, growth_tokens, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)")?
        .execute(rusqlite::params![db::new_id("ctx"), session_key, run_id, agent, seq, turns, context, cr, fresh, cw, out, growth, db::now()])?;
    sample["recommendation"] = recommend(conn, session_key)?.unwrap_or(Value::Null);
    sample["autocompact"] = autocompact::on_sample(conn, &sample, run_id)?.unwrap_or(Value::Null);
    Ok(sample)
}

type Row = (Option<String>, Option<String>, Option<i64>, Option<i64>, Option<i64>, Option<i64>);

/// Emit context.rollover_recommended (once per session) when repeated large-prefix reads look economically suspicious.
/// Needs KNOWN turns, cache reads and uncached input; anything unknown means no recommendation.
pub fn recommend(conn: &Connection, session_key: &str) -> Result<Option<Value>> {
    let th = thresholds(conn)?;
    let rows: Vec<Row> = conn
        .prepare_cached("SELECT run_id, agent_id, turns, cached_input_tokens, uncached_input_tokens, cache_write_tokens FROM context_samples WHERE session_key=? ORDER BY seq")?
        .query_map([session_key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if rows.is_empty() || rows.iter().any(|r| r.2.is_none() || r.3.is_none() || r.4.is_none()) {
        return Ok(None);
    }
    let turns: i64 = rows.iter().map(|r| r.2.unwrap()).sum();
    let cache_read: i64 = rows.iter().map(|r| r.3.unwrap()).sum();
    let other: i64 = rows.iter().map(|r| r.4.unwrap() + r.5.unwrap_or(0)).sum();
    let share = if cache_read + other != 0 { cache_read as f64 / (cache_read + other) as f64 } else { 0.0 };
    let per_turn = if turns != 0 { cache_read as f64 / turns as f64 } else { 0.0 };
    let t = |k: &str| th[k].as_f64().unwrap_or(0.0);
    if !(turns as f64 >= t("min_turns") && per_turn >= t("large_prefix_tokens") && cache_read as f64 >= t("min_cache_read_tokens") && share >= t("min_cache_share")) {
        return Ok(None);
    }
    let seen = conn
        .prepare_cached("SELECT 1 FROM events WHERE kind='context.rollover_recommended' AND json_extract(payload,'$.session_key')=?")?
        .query_row([session_key], |_| Ok(()))
        .optional()?;
    if seen.is_some() {
        return Ok(None);
    }
    let last = rows.last().unwrap();
    let payload = json!({"session_key": session_key, "run_id": last.0, "agent_id": last.1, "turns": turns, "cache_read_tokens": cache_read,
        "uncached_input_tokens": other, "cache_share": round_to(share, 3), "avg_cache_read_per_turn": round_int(per_turn), "thresholds": th,
        "advice": "compact the session state and continue in a fresh session instead of re-reading this prefix each turn"});
    let refs = db::EventRefs { run_id: last.0.as_deref(), ..Default::default() };
    db::record_event(conn, "context.rollover_recommended", Some(&payload), &refs, true)?;
    Ok(Some(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{usage2, U2};
    use crate::testutil::{agent, mem, task};

    fn usage(fresh: Option<i64>, cr: Option<i64>, cw: Option<i64>, out: Option<i64>, turns: Option<i64>) -> Value {
        usage2(U2 { fresh: json!(fresh), cache_read: json!(cr), cache_write: json!(cw), output: json!(out), extra: vec![("turns", json!(turns))], ..Default::default() })
    }
    fn events(c: &Connection) -> i64 {
        c.query_row("SELECT count(*) FROM events WHERE kind='context.rollover_recommended'", [], |r| r.get(0)).unwrap()
    }
    fn obs(c: &Connection, k: &str, u: &Value) -> Value {
        observe(c, k, Some(u), None).unwrap()
    }

    #[test]
    fn known_usage_is_recorded_and_unknown_stays_null() {
        let c = mem();
        let s = obs(&c, "s1", &usage(Some(1200), Some(30000), Some(800), Some(500), Some(3)));
        assert_eq!((s["context_tokens"].as_i64(), s["cached_input_tokens"].as_i64(), s["uncached_input_tokens"].as_i64(), s["output_tokens"].as_i64()), (Some(32000), Some(30000), Some(1200), Some(500)));
        assert!(s["growth_tokens"].is_null()); // first sample: nothing to grow from
        let g = obs(&c, "s1", &usage(Some(900), Some(33000), Some(700), Some(400), Some(2)));
        assert!(g["growth_tokens"] == 34600 - 32000 && g["seq"] == 1);
        let u = obs(&c, "s2", &usage(None, Some(5000), None, None, None)); // a runtime that exposes less
        assert!(u["context_tokens"].is_null() && u["uncached_input_tokens"].is_null() && u["output_tokens"].is_null());
        assert!(u["cached_input_tokens"] == 5000 && u["turns"].is_null());
        let row: (Option<i64>, Option<i64>, Option<i64>) = c.query_row("SELECT context_tokens, uncached_input_tokens, cache_write_tokens FROM context_samples WHERE session_key='s2'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(row, (None, None, None));
        assert!(obs(&c, "s3", &json!({}))["context_tokens"].is_null() && observe(&c, "s4", None, None).unwrap()["output_tokens"].is_null());
        let nxt = obs(&c, "s2", &usage(Some(100), Some(6000), Some(50), None, None));
        assert!(nxt["growth_tokens"].is_null()); // previous context unknown: growth stays unknown
    }

    #[test]
    fn large_repeated_prefix_reads_recommend_rollover_once_without_terminating() {
        let c = mem();
        let s = obs(&c, "big", &usage(Some(3000), Some(900_000), Some(20_000), Some(4000), Some(12)));
        let rec = &s["recommendation"];
        assert!(rec["turns"] == 12 && rec["avg_cache_read_per_turn"] == 75_000 && rec["cache_share"].as_f64().unwrap() > 0.97, "{rec}");
        assert_eq!(events(&c), 1);
        obs(&c, "big", &usage(Some(1000), Some(500_000), Some(0), Some(100), Some(6)));
        assert_eq!(events(&c), 1); // once per session
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind LIKE '%terminate%' OR kind LIKE '%kill%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn no_recommendation_for_small_cheap_or_unknown_sessions() {
        let c = mem();
        let none = |k: &str, u: Value| assert!(obs(&c, k, &u)["recommendation"].is_null(), "{k}");
        none("small", usage(Some(500), Some(20_000), Some(0), Some(100), Some(3)));
        none("few-turns", usage(Some(1), Some(450_000), Some(0), Some(1), Some(2))); // one big read, not repeated
        none("fresh-heavy", usage(Some(900_000), Some(450_000), Some(0), Some(1), Some(9)));
        none("no-turns", usage(Some(10), Some(2_000_000), Some(0), Some(1), None)); // unknown turns: not guessed
        none("no-fresh", usage(None, Some(2_000_000), Some(0), Some(1), Some(20)));
        assert_eq!(events(&c), 0);
    }

    #[test]
    fn thresholds_are_tunable_config() {
        let c = mem();
        db::set_config(&c, "context.rollover", &json!({"min_turns": 2, "large_prefix_tokens": 1000, "min_cache_read_tokens": 5000}), "test", "active").unwrap();
        assert!(!obs(&c, "tuned", &usage(Some(100), Some(8000), Some(0), Some(1), Some(4)))["recommendation"].is_null());
    }

    #[test]
    fn observe_with_run_id_records_the_agent_and_feeds_autocompact() {
        let c = mem();
        agent(&c, "claude:x", 0);
        let (mid, tid) = task(&c, "research");
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('run_t', ?, ?, 'claude:x', ?, 'running')", rusqlite::params![mid, tid, db::now()]).unwrap();
        let s = observe(&c, "run_t", Some(&usage(Some(10), Some(20), Some(30), Some(5), Some(1))), Some("run_t")).unwrap();
        let a: String = c.query_row("SELECT agent_id FROM context_samples WHERE session_key='run_t'", [], |r| r.get(0)).unwrap();
        assert!(a == "claude:x" && s["context_tokens"] == 60);
        // over the cap: autocompact reacts (the integration test_autocompact defers to this module)
        db::set_config(&c, "context.max_tokens", &json!(50), "t", "active").unwrap();
        let s2 = observe(&c, "run_t", Some(&usage(Some(10), Some(20), Some(30), Some(5), Some(1))), Some("run_t")).unwrap();
        assert!(s2["autocompact"]["kind"] == "session" && s2["autocompact"]["before_tokens"] == 60, "{s2}");
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='context.autocompact'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
