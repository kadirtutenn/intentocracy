//! Port of breakers.py: circuit breakers and backpressure: bounded failure instead of runaway retries, storms or cost growth.
use crate::db::{self, EventRefs};
use crate::error::Result;
use crate::util::{cfg_f64, fmt_num, iso_in, py_str, query_maps};
use rusqlite::Connection;
use serde_json::{json, Value};

pub const MAX_IDENTICAL_FAILURES: i64 = 2;

/// `_ago(minutes)`: an ISO timestamp that long before now.
pub fn ago(minutes: f64) -> String {
    iso_in(-minutes)
}

pub fn identical_failures(conn: &Connection, mandate_digest: &str, agent_id: &str) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM runs WHERE agent_id=? AND json_extract(metadata, '$.mandate_digest')=?
         AND failure_type IN ('MODEL','TOOL','CONTEXT','PROMPT','SKILL')",
        [agent_id, mandate_digest],
        |r| r.get(0),
    )?)
}

pub fn blocked_reason(conn: &Connection, mandate_digest: &str, agent_id: &str) -> Result<Option<String>> {
    let n = identical_failures(conn, mandate_digest, agent_id)?;
    Ok((n >= MAX_IDENTICAL_FAILURES).then(|| format!("{agent_id} already failed this identical mandate {n} times")))
}

// --- autonomous retry: bounded by attempts, no-progress, provider trouble, wall time and the token budget ---
pub const MAX_ATTEMPTS: f64 = 3.0;
pub const MAX_RETRY_WALL_S: f64 = 3600.0;
/// another attempt can change these
pub const RETRIABLE: [&str; 7] = ["MODEL", "CONTEXT", "PROMPT", "SKILL", "TOOL", "ENVIRONMENT", "ROUTING"];
/// origins no further executor attempt can change: the verifier/host/contract is the problem, or nothing was done
pub const NO_RETRY_ORIGINS: [(&str, &str); 5] = [
    ("verifier_cannot_run", "the verifier cannot run on this host"),
    ("verifier_environment", "the host environment cannot run the check"),
    ("dependency", "a dependency cannot be resolved"),
    ("unproven", "the tree is unchanged or the checks cannot discriminate (already satisfied?)"),
    ("unattainable_contract", "the acceptance contract is unattainable under this mandate"),
];
/// a looping agent that times out can burn millions in one run; rerouting would spend it again
pub const MAX_RETRY_TOKENS: f64 = 3_000_000.0;
/// consecutive attempts that may repair the executor's own implementation defect on its branch
pub const MAX_REPAIRS: f64 = 2.0;

pub fn chain_tokens(conn: &Connection, history: &[Value]) -> Result<i64> {
    let ids: Vec<&str> = history.iter().filter_map(|h| h["run_id"].as_str()).filter(|s| !s.is_empty()).collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let list = ids.iter().map(|i| format!("'{}'", i.replace('\'', ""))).collect::<Vec<_>>().join(",");
    Ok(tokens_spent(conn, "", &format!("run_id IN ({list})"))?["total"].as_i64().unwrap_or(0))
}

/// None means one more autonomous attempt is allowed. `history`: evidence of every finished attempt, oldest first
/// (objects with `run_id`, `failure_type`, `origin`, `signature`).
pub fn retry_stop_reason(conn: &Connection, history: &[Value], elapsed_s: f64) -> Result<Option<String>> {
    let last = &history[history.len() - 1];
    let origin = last["origin"].as_str().filter(|o| !o.is_empty());
    if let Some((o, why)) = origin.and_then(|o| NO_RETRY_ORIGINS.iter().find(|(k, _)| *k == o)) {
        return Ok(Some(format!("{o}: {why}; another executor attempt cannot fix it")));
    }
    if origin == Some("implementation_defect") {
        let repairs = history.iter().filter(|h| h["origin"] == "implementation_defect").count() as i64 - 1;
        if repairs as f64 >= cfg_f64(conn, "retry.max_repairs", MAX_REPAIRS)? {
            return Ok(Some(format!("repair budget spent ({repairs} repair attempts)")));
        }
    }
    let ft = last["failure_type"].as_str().filter(|f| !f.is_empty());
    if !ft.is_some_and(|f| RETRIABLE.contains(&f)) {
        return Ok(Some(format!("{} is not fixable by retrying", ft.unwrap_or("unattributed failure"))));
    }
    if history.len() as f64 >= cfg_f64(conn, "retry.max_attempts", MAX_ATTEMPTS)? {
        return Ok(Some(format!("retry limit reached ({} attempts)", history.len())));
    }
    if history[..history.len() - 1].iter().any(|h| h["signature"] == last["signature"]) {
        return Ok(Some("no progress: the same failure repeated".into()));
    }
    if history.len() >= 2 && history[history.len() - 2..].iter().all(|h| matches!(h["failure_type"].as_str(), Some("ENVIRONMENT" | "TOOL"))) {
        return Ok(Some("provider/tool failed twice in a row".into()));
    }
    if elapsed_s >= cfg_f64(conn, "retry.max_wall_s", MAX_RETRY_WALL_S)? {
        return Ok(Some(format!("retry wall time exhausted ({}s)", elapsed_s as i64)));
    }
    let spent = chain_tokens(conn, history)?;
    if spent as f64 >= cfg_f64(conn, "retry.max_tokens", MAX_RETRY_TOKENS)? {
        return Ok(Some(format!("retry token cap reached ({spent} tokens already spent on failed attempts)")));
    }
    budget_exhausted(conn, None)
}

// --- provider failure storms: open a circuit per runtime and let it cool down ---
pub const STORM_FAILURES: i64 = 3;
pub const STORM_WINDOW_MIN: f64 = 30.0;
pub const COOLDOWN_MIN: f64 = 15.0;
pub const COST_SPIKE_FACTOR: f64 = 5.0;
pub const MAX_LOAD_PER_CPU: f64 = 1.5;

pub fn provider_storm(conn: &Connection, adapter: &str) -> Result<bool> {
    let mut st = conn.prepare(
        "SELECT r.failure_type, r.started_at, json_extract(r.metadata, '$.failure_origin') FROM runs r JOIN agents a ON a.agent_id=r.agent_id
         WHERE a.adapter=? AND r.ended_at IS NOT NULL ORDER BY r.started_at DESC LIMIT ?",
    )?;
    type Row = (Option<String>, String, Option<String>);
    let rows: Vec<Row> = st.query_map(rusqlite::params![adapter, STORM_FAILURES], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    Ok(rows.len() as i64 == STORM_FAILURES
        && rows.iter().all(|r| r.0.as_deref() == Some("ENVIRONMENT") && matches!(r.2.as_deref(), None | Some("provider")))
        && rows[rows.len() - 1].1 >= iso_in(-STORM_WINDOW_MIN))
}

pub fn open_circuit(conn: &Connection, adapter: &str) -> Result<String> {
    let until = iso_in(COOLDOWN_MIN);
    conn.execute("UPDATE agents SET metadata=json_set(metadata, '$.circuit_open_until', ?) WHERE adapter=?", [&until, adapter])?;
    conn.execute(
        "UPDATE agents SET status='temporarily_failed', healthy=0, status_at=?,
         status_reason='provider failure storm: circuit open' WHERE adapter=? AND status='healthy'",
        [&db::now(), adapter],
    )?;
    db::record_event(conn, "breaker.provider_storm", Some(&json!({"adapter": adapter, "open_until": until})), &EventRefs::default(), true)?;
    Ok(until)
}

/// `agent` is an agents row as the registry returns it (`metadata` already decoded).
pub fn circuit_open(agent: &Value) -> bool {
    agent["metadata"]["circuit_open_until"].as_str().is_some_and(|u| !u.is_empty() && u > db::now().as_str())
}

pub fn cost_spike(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    let Some(r) = query_maps(
        conn,
        "SELECT r.agent_id, t.bucket, json_extract(r.cost, '$.total_tokens') AS tokens FROM runs r
         JOIN tasks t ON t.task_id=r.task_id WHERE r.run_id=?",
        [run_id],
    )?
    .into_iter()
    .next() else {
        return Ok(None);
    };
    let tokens = &r["tokens"];
    let Some(tok) = tokens.as_f64() else { return Ok(None) };
    let mut prior: Vec<Value> = query_maps(
        conn,
        "SELECT json_extract(r.cost, '$.total_tokens') AS v FROM runs r JOIN tasks t ON t.task_id=r.task_id
         WHERE r.agent_id=? AND t.bucket=? AND r.run_id != ? AND json_extract(r.cost, '$.total_tokens') IS NOT NULL",
        rusqlite::params![r["agent_id"].as_str(), r["bucket"].as_str(), run_id],
    )?
    .into_iter()
    .map(|m| m["v"].clone())
    .collect();
    if prior.len() < 3 {
        return Ok(None);
    }
    prior.sort_by(|a, b| a.as_f64().partial_cmp(&b.as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    let median = &prior[prior.len() / 2];
    if tok > COST_SPIKE_FACTOR * median.as_f64().unwrap_or(0.0) {
        let why = format!("{} tokens > {}x median {} for {} on {}", py_str(tokens), fmt_num(COST_SPIKE_FACTOR), py_str(median),
                          py_str(&r["agent_id"]), py_str(&r["bucket"]));
        let refs = EventRefs { run_id: Some(run_id), agent_id: r["agent_id"].as_str(), ..Default::default() };
        db::record_event(conn, "breaker.cost_spike", Some(&json!({"reason": why})), &refs, true)?;
        return Ok(Some(why));
    }
    Ok(None)
}

pub const UNKNOWN_USAGE_ESTIMATE: i64 = 100_000;

/// Token spend for budgets. Unknown usage is never free: a run whose usage is unknown counts with its legacy
/// magnitude when one was recorded, otherwise with a pessimistic estimate. `where_` is trusted SQL (as in Python).
pub fn tokens_spent(conn: &Connection, since: &str, where_: &str) -> Result<Value> {
    let (mut known, mut estimated, mut unknown_runs) = (0i64, 0i64, 0i64);
    let mut st = conn.prepare(&format!("SELECT cost FROM runs WHERE started_at >= ? AND ended_at IS NOT NULL AND {where_}"))?;
    let costs: Vec<Option<String>> = st.query_map([since], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    for cost in costs {
        let c = db::loads(cost.as_deref())?.filter(crate::security::truthy).unwrap_or_else(|| json!({}));
        if let Some(t) = c.get("total_tokens").filter(|t| !t.is_null()) {
            known += t.as_i64().or_else(|| t.as_f64().map(|f| f as i64)).unwrap_or(0);
        } else {
            unknown_runs += 1;
            let legacy = c.get("legacy_tokens").and_then(|l| l.get("tokens")).and_then(|t| t.as_i64()).filter(|t| *t != 0);
            estimated += legacy.unwrap_or(UNKNOWN_USAGE_ESTIMATE);
        }
    }
    Ok(json!({"known": known, "estimated_unknown": estimated, "unknown_runs": unknown_runs, "total": known + estimated}))
}

/// Optional daily token budget (config `budget.daily_tokens`); unknown usage is not counted as zero spend.
/// `mission_id`: the mission asking, so its own pre-run reservation is not counted against itself.
pub fn budget_exhausted(conn: &Connection, mission_id: Option<&str>) -> Result<Option<String>> {
    let limit = db::get_config(conn, "budget.daily_tokens")?.filter(crate::security::truthy);
    let Some(limit) = limit else { return Ok(None) };
    let since = iso_in(-(24.0 * 60.0));
    let used = tokens_spent(conn, &since, "1=1")?["total"].as_f64().unwrap_or(0.0) + in_flight(conn, &since, mission_id)?;
    Ok((used >= limit.as_f64().unwrap_or(f64::INFINITY))
        .then(|| format!("daily token budget exhausted ({} >= {}, running runs estimated)", fmt_num(used), py_str(&limit))))
}

/// past the budget gate, no runs row yet
pub const PRE_RUN: [&str; 4] = ["CLASSIFIED", "PLANNED", "BUDGETED", "READY"];

/// Runs still executing are spend already committed: concurrent missions (and a DAG's parallel subtasks) must not
/// each see the budget as free. A mission past classification without a running run is a reservation too (the
/// window between its budget check and its runs row). Each counts as the median of recent known spend, else the
/// pessimistic estimate.
pub fn in_flight(conn: &Connection, since: &str, exclude_mission: Option<&str>) -> Result<f64> {
    let mut n: i64 = conn.query_row("SELECT count(*) FROM runs WHERE started_at >= ? AND ended_at IS NULL", [since], |r| r.get(0))?;
    n += conn.query_row(
        "SELECT count(*) FROM missions m WHERE m.state IN ('CLASSIFIED','PLANNED','BUDGETED','READY')
         AND m.updated_at >= ? AND m.mission_id != coalesce(?, '')
         AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.mission_id=m.mission_id AND r.ended_at IS NULL)",
        rusqlite::params![since, exclude_mission],
        |r| r.get::<_, i64>(0),
    )?;
    if n == 0 {
        return Ok(0.0);
    }
    let mut known: Vec<f64> = query_maps(
        conn,
        "SELECT json_extract(cost,'$.total_tokens') AS v FROM runs WHERE started_at >= ?
         AND json_extract(cost,'$.total_tokens') IS NOT NULL",
        [since],
    )?
    .into_iter()
    .filter_map(|m| m["v"].as_f64())
    .collect();
    known.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let per = if known.is_empty() { UNKNOWN_USAGE_ESTIMATE as f64 } else { known[known.len() / 2] };
    Ok(n as f64 * per)
}

pub fn backpressure() -> Option<String> {
    let load1 = crate::util::loadavg().0;
    let cpus = crate::util::cpu_count();
    (load1 / cpus as f64 > MAX_LOAD_PER_CPU).then(|| format!("load {load1:.1} on {cpus} CPUs exceeds {}/CPU", fmt_num_f(MAX_LOAD_PER_CPU)))
}

fn fmt_num_f(x: f64) -> String {
    crate::db::py_float_repr(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn run(c: &Connection, agent_id: &str, digest: &str, failure_type: &str) {
        let (mid, tid) = task(c, "research");
        let t = db::now();
        c.execute(
            "INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, failure_type, metadata) VALUES (?,?,?,?,?,?,?,?,?)",
            rusqlite::params![db::new_id("run"), mid, tid, agent_id, t, t, "failed", failure_type, db::dumps(&json!({"mandate_digest": digest}))],
        ).unwrap();
    }

    #[test]
    fn non_agent_failures_do_not_count() {
        let c = mem();
        agent(&c, "a:1", 0);
        for ft in ["ENVIRONMENT", "VERIFICATION", "DEPENDENCY"] {
            run(&c, "a:1", "md1", ft);
        }
        assert_eq!(identical_failures(&c, "md1", "a:1").unwrap(), 0);
        assert!(blocked_reason(&c, "md1", "a:1").unwrap().is_none());
    }

    #[test]
    fn agent_failures_count() {
        let c = mem();
        agent(&c, "a:1", 0);
        for ft in ["ENVIRONMENT", "VERIFICATION", "DEPENDENCY", "MODEL", "TOOL"] {
            run(&c, "a:1", "md1", ft);
        }
        assert_eq!(identical_failures(&c, "md1", "a:1").unwrap(), 2);
        assert_eq!(blocked_reason(&c, "md1", "a:1").unwrap().unwrap(), "a:1 already failed this identical mandate 2 times");
    }

    #[test]
    fn scoped_to_digest_and_agent() {
        let c = mem();
        agent(&c, "a:1", 0);
        agent(&c, "b:1", 0);
        run(&c, "a:1", "md1", "MODEL");
        run(&c, "a:1", "md2", "TOOL");
        run(&c, "b:1", "md1", "MODEL");
        assert_eq!(identical_failures(&c, "md1", "a:1").unwrap(), 1);
    }

    fn failure(run_id: &str) -> Value {
        json!({"run_id": run_id, "failure_type": "ENVIRONMENT", "origin": null, "signature": run_id})
    }

    fn spent_run(c: &Connection, run_id: &str, tokens: i64) {
        let (mid, tid) = task(c, "research");
        let t = db::now();
        c.execute("INSERT OR IGNORE INTO agents(agent_id, adapter, display_name, created_at) VALUES ('sp:1','sp','sp',?)", [&t]).unwrap();
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, cost) VALUES (?,?,?,?,?,?,?,?)",
                  rusqlite::params![run_id, mid, tid, "sp:1", t, t, "failed", db::dumps(&json!({"total_tokens": tokens}))]).unwrap();
    }

    #[test]
    fn retry_stops_once_failed_attempts_spent_the_token_cap() {
        let c = mem();
        spent_run(&c, "run_a", MAX_RETRY_TOKENS as i64);
        assert!(retry_stop_reason(&c, &[failure("run_a")], 10.0).unwrap().unwrap().contains("token cap"));
    }

    #[test]
    fn retry_continues_below_the_cap() {
        let c = mem();
        spent_run(&c, "run_a", 1000);
        assert!(retry_stop_reason(&c, &[failure("run_a")], 10.0).unwrap().is_none());
    }

    #[test]
    fn retry_rules_origin_repeat_attempts_and_budget() {
        let c = mem();
        let h = |ft: Value, origin: Value, sig: &str| json!({"run_id": sig, "failure_type": ft, "origin": origin, "signature": sig});
        let why = |hist: &[Value], el: f64| retry_stop_reason(&c, hist, el).unwrap();
        assert!(why(&[h(json!("MODEL"), json!("dependency"), "a")], 1.0).unwrap().starts_with("dependency: a dependency cannot be resolved"));
        assert_eq!(why(&[h(json!(null), json!(null), "a")], 1.0).unwrap(), "unattributed failure is not fixable by retrying");
        assert_eq!(why(&[h(json!("VERIFICATION"), json!(null), "a")], 1.0).unwrap(), "VERIFICATION is not fixable by retrying");
        assert_eq!(why(&[h(json!("MODEL"), json!(null), "a"), h(json!("MODEL"), json!(null), "a")], 1.0).unwrap(), "no progress: the same failure repeated");
        let three = [h(json!("MODEL"), json!(null), "a"), h(json!("MODEL"), json!(null), "b"), h(json!("MODEL"), json!(null), "c")];
        assert_eq!(why(&three, 1.0).unwrap(), "retry limit reached (3 attempts)");
        let env2 = [h(json!("ENVIRONMENT"), json!(null), "a"), h(json!("TOOL"), json!(null), "b")];
        assert_eq!(why(&env2, 1.0).unwrap(), "provider/tool failed twice in a row");
        assert_eq!(why(&[h(json!("MODEL"), json!(null), "a")], 4000.0).unwrap(), "retry wall time exhausted (4000s)");
        let defects = [h(json!("MODEL"), json!("implementation_defect"), "a"), h(json!("MODEL"), json!("implementation_defect"), "b"),
                       h(json!("MODEL"), json!("implementation_defect"), "c")];
        assert_eq!(why(&defects, 1.0).unwrap(), "repair budget spent (2 repair attempts)");
        db::set_config(&c, "budget.daily_tokens", &json!(1000), "t", "active").unwrap();
        spent_run(&c, "run_x", 5000);
        assert_eq!(why(&[h(json!("MODEL"), json!(null), "a")], 1.0).unwrap(),
                   "daily token budget exhausted (5000 >= 1000, running runs estimated)");
    }

    #[test]
    fn storm_opens_the_circuit_and_cost_spike_flags_outliers() {
        let c = mem();
        agent(&c, "x:1", 0);
        for _ in 0..3 {
            let (mid, tid) = task(&c, "research");
            let t = db::now();
            c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, failure_type) VALUES (?,?,?,?,?,?,?,?)",
                      rusqlite::params![db::new_id("run"), mid, tid, "x:1", t, t, "failed", "ENVIRONMENT"]).unwrap();
        }
        assert!(provider_storm(&c, "x").unwrap());
        let until = open_circuit(&c, "x").unwrap();
        assert!(circuit_open(&json!({"metadata": {"circuit_open_until": until}})));
        assert!(!circuit_open(&json!({"metadata": {}})));
        let st: String = c.query_row("SELECT status FROM agents WHERE agent_id='x:1'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "temporarily_failed");

        for (i, tok) in [100, 100, 100, 100, 1000].iter().enumerate() {
            let (mid, tid) = task(&c, "research");
            let t = db::now();
            c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, cost) VALUES (?,?,?,?,?,?,?,?)",
                      rusqlite::params![format!("rs{i}"), mid, tid, "x:1", t, t, "done", db::dumps(&json!({"total_tokens": tok}))]).unwrap();
        }
        assert_eq!(cost_spike(&c, "rs4").unwrap().unwrap(), "1000 tokens > 5x median 100 for x:1 on research");
        assert!(cost_spike(&c, "rs0").unwrap().is_none());
    }
}
