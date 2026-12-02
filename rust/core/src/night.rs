//! Port of night.py: Night Ministry, bounded background evaluation and maintenance. Foreground work always wins.
//!
//! Runs only when the control plane is idle, not paused and not under backpressure. There is no token or job budget
//! (Sovereign decision 2026-10-15); usage is reported, never capped.
use crate::adapters::Runner;
use crate::config::Settings;
use crate::error::Result;
use crate::lanes::Lanes;
use crate::memory::{self, Embedder};
use crate::router::PriorTable;
use crate::{benchmarks, breakers, champions, db, improve, orchestrator};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

pub const MAINTENANCE_EVERY_S: u64 = 6 * 3600;

/// What the ministry needs from the daemon's control plane (`self.plane` in Python).
pub trait NightPlane {
    /// foreground work active
    fn busy(&self) -> bool;
    fn paused(&self) -> bool;
    fn backpressure(&self) -> Option<String>;
    fn settings(&self) -> &Settings;
    fn embedder(&self) -> Option<&dyn Embedder>;
    fn lanes(&self) -> &Lanes;
    fn prior_table(&self) -> &PriorTable;
    /// the cancellable runner bound to the "night" job (`runner.bound("night")`); None = real processes
    fn runner(&self) -> Option<&Runner<'_>>;
}

pub fn budget_usage(conn: &Connection) -> Result<Value> {
    let jobs: i64 = conn.query_row("SELECT count(*) FROM events WHERE kind='night.job' AND ts >= ?", [breakers::ago(60.0)], |r| r.get(0))?;
    let mut out = Map::new();
    out.insert("jobs_last_hour".into(), json!(jobs));
    let spent = breakers::tokens_spent(conn, &breakers::ago(24.0 * 60.0), "mode != 'primary'")?;
    for (k, v) in spent.as_object().cloned().unwrap_or_default() {
        out.insert(format!("background_tokens_24h{}", if k == "total" { String::new() } else { format!("_{k}") }), v);
    }
    Ok(Value::Object(out))
}

pub fn maintenance(conn: &Connection, embedder: Option<&dyn Embedder>) -> Result<Value> {
    let mut out = Map::new();
    if let Some(e) = embedder {
        match memory::reindex(conn, e, 32) {
            Ok(n) => {
                out.insert("reindexed".into(), json!(n));
            }
            Err(crate::error::Error::Unavailable(m)) => {
                out.insert("reindex".into(), json!(format!("skipped: {m}")));
            }
            Err(e) => return Err(e),
        }
    }
    let expired: Vec<String> = {
        let mut st = conn.prepare(
            "SELECT permission_id FROM permissions WHERE revoked_at IS NULL AND expires_at IS NOT NULL
             AND expires_at <= ? AND permission_id NOT IN
             (SELECT json_extract(payload, '$.permission_id') FROM events WHERE kind='security.expired')")?;
        let rows = st.query_map([db::now()], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for pid in &expired {
        db::record_event(conn, "security.expired", Some(&json!({"permission_id": pid})), &Default::default(), true)?;
    }
    out.insert("expired_permissions".into(), json!(expired.len()));
    let paths: Vec<String> = {
        let mut st = conn.prepare("SELECT DISTINCT path FROM projects")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for path in paths {
        // one hung repo (network mount, lock) must not stall the rest of maintenance: workspace::git times out at 60 s
        let _ = crate::workspace::git(&["-C", &path, "worktree", "prune"], None);
    }
    let stale = conn.execute(
        "UPDATE memory_documents SET superseded_by='expired' WHERE superseded_by IS NULL
         AND ttl_days IS NOT NULL AND julianday('now') - julianday(created_at) > ttl_days", [])?;
    out.insert("stale_memories".into(), json!(stale));
    Ok(Value::Object(out))
}

pub struct NightMinistry {
    pub interval_s: f64,
    last_maintenance: Option<Instant>,
    pub last: Option<Value>,
}

impl Default for NightMinistry {
    fn default() -> Self {
        NightMinistry { interval_s: 60.0, last_maintenance: None, last: None }
    }
}

impl NightMinistry {
    pub fn new(interval_s: f64) -> Self {
        NightMinistry { interval_s, ..Default::default() }
    }

    pub fn idle_reason(&self, plane: &dyn NightPlane) -> Option<String> {
        if plane.busy() {
            return Some("foreground work active".into());
        }
        if plane.paused() {
            return Some("paused".into());
        }
        plane.backpressure()
    }

    pub fn tick(&mut self, plane: &dyn NightPlane, conn: &Connection) -> Result<Option<Value>> {
        if self.idle_reason(plane).is_some() {
            return Ok(None);
        }
        let mut tuning = improve::evaluate_observing(conn)?;
        tuning.extend(improve::tune(conn)?.into_iter().map(|i| json!({"applied": i})));
        let mut out = Map::new();
        out.insert("tuning".into(), json!(tuning));
        if self.last_maintenance.is_none_or(|t| t.elapsed() > Duration::from_secs(MAINTENANCE_EVERY_S)) {
            out.insert("maintenance".into(), maintenance(conn, plane.embedder())?);
            self.last_maintenance = Some(Instant::now());
        }
        let pick = || -> Result<Option<(String, String)>> {
            match conn.query_row("SELECT replay_id, agent_id FROM night_replay_queue WHERE status='queued' ORDER BY created_at LIMIT 1", [],
                                 |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                Ok(v) => Ok(Some(v)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e.into()),
            }
        };
        let mut queued = pick()?;
        if queued.is_none() && !champions::enqueue_coverage_replays(conn, plane.prior_table(), 2)?.is_empty() {
            queued = pick()?;
        }
        if self.idle_reason(plane).is_some() {
            // re-check right before spending: foreground may have arrived
            return Ok(Some(Value::Object(out)));
        }
        let settings = plane.settings();
        let job = if let Some((replay_id, agent)) = queued {
            let _slot = plane.lanes().holding(conn, &agent, &format!("night-{replay_id}"))?; // agent capacity is shared (ADR-017)
            orchestrator::execute_replay(conn, settings, plane.prior_table(), &replay_id, plane.runner())?
        } else if let Some((agent, bench)) = benchmarks::next_benchmark(conn)? {
            let _slot = plane.lanes().holding(conn, &agent, &format!("night-bench-{bench}"))?;
            benchmarks::run(conn, settings, &agent, &bench, plane.runner())?
        } else {
            json!({"idle": "nothing to evaluate"})
        };
        db::record_event(conn, "night.job", Some(&job), &Default::default(), true)?;
        out.insert("job".into(), job);
        let out = Value::Object(out);
        self.last = Some(out.clone());
        Ok(Some(out))
    }

    /// `loop`: ticks every interval on a fresh connection until `stopped(interval)` says the plane is stopping.
    /// Background work never takes the plane down: a failed tick is an event.
    pub fn run_loop(&mut self, plane: &dyn NightPlane, open: impl Fn() -> Result<Connection>, stopped: impl Fn(Duration) -> bool) {
        while !stopped(Duration::from_secs_f64(self.interval_s)) {
            let Ok(conn) = open() else { continue };
            if let Err(e) = self.tick(plane, &conn) {
                let _ = db::record_event(&conn, "night.error", Some(&json!({"error": format!("{e:?}")})), &Default::default(), true);
            }
        }
    }
}
