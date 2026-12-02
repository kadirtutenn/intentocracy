//! Shared router observability (U5, new): every router (agent tie-break, execution effort, routing policy) counts its
//! decisions and times them in-process, and reports `status(conn)` / `health(conn)` Values that the daemon merges into
//! its health output. Counters are lock-light (atomics + one bounded ring); the persistent facts (findings, verified
//! outcomes, circuit state) come from the database in as few queries as possible.
use crate::error::Result;
use crate::util::round_to;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const RING: usize = 512;

/// In-process decision counters + a bounded latency ring (milliseconds).
pub struct Stats {
    decisions: AtomicU64,
    fallbacks: AtomicU64,
    ring: Mutex<VecDeque<f64>>,
}

impl Stats {
    pub const fn new() -> Stats {
        Stats { decisions: AtomicU64::new(0), fallbacks: AtomicU64::new(0), ring: Mutex::new(VecDeque::new()) }
    }

    /// One decision took `took`; `fallback` = the router could not use its smarter path and fell back to the default.
    pub fn record(&self, took: Duration, fallback: bool) {
        self.decisions.fetch_add(1, Ordering::Relaxed);
        if fallback {
            self.fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        let mut r = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if r.len() == RING {
            r.pop_front();
        }
        r.push_back(took.as_secs_f64() * 1000.0);
    }

    /// Time `f` and record it; `fallback(&result)` decides whether the outcome counts as a fallback.
    pub fn time<T>(&self, fallback: impl Fn(&T) -> bool, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let out = f();
        self.record(t.elapsed(), fallback(&out));
        out
    }

    pub fn reset(&self) {
        self.decisions.store(0, Ordering::Relaxed);
        self.fallbacks.store(0, Ordering::Relaxed);
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// `{decisions, fallbacks, last_decision_ms, p50_ms, p95_ms, window}`; percentiles nearest-rank over the ring.
    pub fn snapshot(&self) -> Value {
        let (last, mut v) = {
            let r = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            (r.back().copied(), r.iter().copied().collect::<Vec<f64>>())
        };
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        json!({"decisions": self.decisions.load(Ordering::Relaxed), "fallbacks": self.fallbacks.load(Ordering::Relaxed),
               "last_decision_ms": last.map(|x| round_to(x, 4)), "p50_ms": pct(&v, 0.5), "p95_ms": pct(&v, 0.95), "window": v.len()})
    }
}

impl Default for Stats {
    fn default() -> Self {
        Stats::new()
    }
}

/// Nearest-rank percentile of a sorted slice (the same rule `plane._pct` uses).
pub fn pct(sorted: &[f64], q: f64) -> Value {
    if sorted.is_empty() {
        return Value::Null;
    }
    json!(round_to(sorted[(sorted.len() - 1).min((q * sorted.len() as f64) as usize)], 4))
}

/// Persisted decision latency of one preset family (live, non-cached calls), as `{calls, last_ms, p50_ms, p95_ms}`.
pub fn persisted_latency(conn: &Connection, contracts: &[&str]) -> Result<Value> {
    let ph = vec!["?"; contracts.len()].join(",");
    let mut st = conn.prepare_cached(&format!(
        "SELECT latency_ms FROM ollaya_decisions WHERE contract IN ({ph}) AND cached=0 AND latency_ms IS NOT NULL ORDER BY created_at"))?;
    let lat: Vec<f64> = st
        .query_map(rusqlite::params_from_iter(contracts.iter()), |r| r.get::<_, f64>(0))?
        .collect::<std::result::Result<_, _>>()?;
    let last = lat.last().copied();
    let mut s = lat.clone();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Ok(json!({"calls": lat.len(), "last_ms": last, "p50_ms": pct(&s, 0.5), "p95_ms": pct(&s, 0.95)}))
}

/// Gate-finding tally of one subsystem in one query: `{findings, by_verdict, enforced, with_outcome}`.
pub fn finding_counts(conn: &Connection, subsystem: &str) -> Result<Value> {
    let mut st = conn.prepare_cached(
        "SELECT verdict, count(*), sum(enforced), sum(outcome IS NOT NULL) FROM gate_findings WHERE subsystem=? GROUP BY verdict")?;
    let rows = st.query_map([subsystem], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?)))?;
    let (mut total, mut enforced, mut known) = (0, 0, 0);
    let mut by = serde_json::Map::new();
    for r in rows {
        let (v, n, e, o) = r?;
        total += n;
        enforced += e.unwrap_or(0);
        known += o.unwrap_or(0);
        by.insert(v, json!(n));
    }
    Ok(json!({"findings": total, "by_verdict": by, "enforced": enforced, "with_outcome": known}))
}

/// Agents whose adapter circuit is currently open (the breaker side of routing health).
pub fn open_circuits(conn: &Connection) -> Result<Vec<String>> {
    Ok(crate::registry::all_agents(conn)?
        .iter()
        .filter(|a| crate::breakers::circuit_open(a))
        .filter_map(|a| a["agent_id"].as_str().map(String::from))
        .collect())
}

/// What the daemon merges into its health payload: one entry per router (agent tie-break, execution effort, operator policy,
/// the main economic router and the skill router). `board` = `router::leaderboard` rows (pin staleness, current leaders).
pub fn health(conn: &Connection, board: &[Value]) -> Result<Value> {
    Ok(json!({
        "agent_router": crate::agentrouter::status(conn)?,
        "exec_router": crate::execrouter::status(conn)?,
        "router_policy": crate::routerpolicy::status(conn, board)?,
        "router": crate::router::status(conn, board)?,
        "skill_router": crate::skillrouter::status(conn)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem, scripted::*};
    use crate::{agentrouter, execrouter, plane, routerpolicy};
    use std::sync::Arc;

    #[test]
    fn stats_track_counts_fallbacks_and_percentiles() {
        let s = Stats::new();
        assert_eq!(s.snapshot()["p50_ms"], Value::Null);
        for ms in 1..=100u64 {
            s.record(Duration::from_millis(ms), ms % 10 == 0);
        }
        let v = s.snapshot();
        assert_eq!((v["decisions"].as_u64(), v["fallbacks"].as_u64(), v["window"].as_u64()), (Some(100), Some(10), Some(100)));
        assert_eq!((v["p50_ms"].as_f64(), v["p95_ms"].as_f64(), v["last_decision_ms"].as_f64()), (Some(51.0), Some(96.0), Some(100.0)));
        let out = s.time(|x: &i32| *x < 0, || 7);
        assert_eq!(out, 7);
        s.reset();
        assert_eq!(s.snapshot()["decisions"], 0);
    }

    #[test]
    fn ring_is_bounded() {
        let s = Stats::new();
        for _ in 0..(RING + 50) {
            s.record(Duration::from_micros(10), false);
        }
        assert_eq!(s.snapshot()["window"].as_u64(), Some(RING as u64));
    }

    #[test]
    fn health_reports_every_router_next_to_the_registry_health() {
        let c = mem();
        agent(&c, "claude:default@sonnet", 0);
        agent(&c, "x:build@m", 0);
        // agent router: one tied decision answered, one with no client (a fallback to the ranker)
        let cand = |id: &str| json!({"agent_id": id, "p_accept": 0.7, "expected_cost": 1.0, "tier": 1, "isolation": "worktree"});
        let agents: serde_json::Map<String, Value> = ["x:build@m", "x:plan@m"].iter().map(|a| (a.to_string(), json!({"agent_id": a, "display_name": a, "metadata": {}}))).collect();
        let pick = cand("x:build@m");
        let q = [pick.clone(), cand("x:plan@m")];
        let j = Scripted::new(|_, _| json!({"agent": choice_ans("a0", json!({"a0": 0.9, "a1": 0.1}))}));
        let client: Option<Arc<dyn plane::PlaneClient>> = Some(j);
        agentrouter::make_tiebreak(&c, client, "plan it", None, None).unwrap()(&q, &pick, &agents).unwrap();
        agentrouter::make_tiebreak(&c, None, "plan it again", None, None).unwrap()(&q, &pick, &agents).unwrap();
        // exec router + policy
        execrouter::decide(&c, None, &json!({"agent_id": "claude:default@sonnet", "adapter": "claude"}), &json!({"bucket": "debugging", "risk": "low", "complexity": 1}), &[], "int_1", Some("run_1"), "").unwrap();
        routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": "x:build@m"}, "excluded_agents": ["claude:default@sonnet"]})).unwrap();
        c.execute("UPDATE agents SET metadata=json_set(metadata, '$.circuit_open_until', '2999-01-01T00:00:00.000000Z') WHERE agent_id='x:build@m'", []).unwrap();
        let h = health(&c, &[]).unwrap();
        let ar = &h["agent_router"];
        assert!(ar["decisions"].as_i64().unwrap() >= 2 && ar["fallbacks"] == 1 && ar["verdicts"]["agree"] == 1 && ar["mode"] == "shadow", "{ar}");
        assert_eq!(ar["breaker"]["open_circuits"], json!(["x:build@m"]));
        assert!(ar["live"]["decisions"].as_u64().unwrap() >= 2 && ar["reward"]["readiness"].is_object() && ar["latency"]["calls"].is_number());
        let xr = &h["exec_router"];
        assert!(xr["decisions"] == 1 && xr["arms"]["shadow"] == 1 && xr["prior"]["evidence_cells"] == 0 && xr["config"]["holdout_pct"] == 20, "{xr}");
        let rp = &h["router_policy"];
        assert!(rp["pins"]["count"] == 1 && rp["excluded_agents"] == 1 && rp["pins"]["states"]["ok"] == 1, "{rp}");
        assert_eq!(rp["breaker"]["open_circuits"], json!(["x:build@m"]));
        // the daemon's health stays one JSON document: the three entries serialize with sorted keys like everything else
        assert!(crate::db::dumps(&h).starts_with("{\"agent_router\": {"));
    }
}
