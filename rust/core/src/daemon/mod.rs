//! Port of daemon.py: the persistent control plane. Loopback-only HTTP API, a bounded pool of concurrent mission workers,
//! restart recovery. The daemon owns mutation; the CLI and the Mac app are clients.
//!
//! Layout: `Plane` (this file: job queue, dispatcher, cancellable runner, recovery, background loops) / `http` (std::net
//! server) / `reads` (supervision queries) / `routes` (auth + dispatch of every route).
pub mod http;
pub mod reads;
mod routes;
#[cfg(test)]
pub(crate) mod tests;

use crate::adapters::{run_proc_hooked, Captured, RunError, RunSpec, Watch};
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::lanes::Lanes;
use crate::memory::{embedder_from, Embedder};
use crate::night::{NightMinistry, NightPlane};
use crate::plane::PlaneClient;
use crate::ollaya::OllayaClient;
use crate::orchestrator::{run_intent, Env, Opts, SyncRunner};
use crate::router::PriorTable;
use crate::security::truthy;
use crate::util::query_maps;
use crate::{backfill, breakers, db, orchestrator, priors, registry, session, skills, states, taskgraph, titles, vault, verify, workspace};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

pub const LOOPBACK: [&str; 3] = ["127.0.0.1", "::1", "localhost"];
pub const TOKEN_HEADER: &str = "X-Intentocracy-Token";
/// rows per API page
pub const MAX_PAGE: i64 = 1000;
pub const DISCOVERY_INTERVAL_S: u64 = 15 * 60;
pub const IN_FLIGHT: [&str; 6] = ["NEW", "CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING"];
pub const MAX_CONCURRENT_DEFAULT: i64 = 10;
pub const MAX_CONCURRENT_LIMIT: i64 = 10;
pub const VERSION: &str = "0.1.0";

pub fn token_path(settings: &Settings) -> PathBuf {
    settings.home.join("control.token")
}

/// A random secret only local processes of this user can read (0600). Browsers cannot attach it.
pub fn ensure_token(settings: &Settings) -> Result<String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let p = token_path(settings);
    if !p.exists() {
        std::fs::create_dir_all(&settings.home)?;
        let mut raw = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
        let token = b64url(&raw);
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p) {
            Ok(mut f) => f.write_all(token.as_bytes())?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {} // a sibling process won the race
            Err(e) => return Err(e.into()),
        }
    }
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    Ok(std::fs::read_to_string(&p)?.trim().to_string())
}

pub fn read_token(settings: &Settings) -> Option<String> {
    std::fs::read_to_string(token_path(settings)).ok().map(|t| t.trim().to_string())
}

fn b64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn io_err(m: String) -> RunError {
    RunError::Io(std::io::Error::other(m))
}

#[derive(Default)]
struct RunnerState {
    cancelled: HashSet<String>,
    procs: HashMap<String, HashSet<u32>>,
}

/// `subprocess.run` look-alike whose children can be killed from another thread (Python `Runner`). A cancelled job may not
/// start anything new. Children run in their own session, so a kill takes the worker's whole process tree.
#[derive(Default)]
pub struct JobRunner {
    st: Mutex<RunnerState>,
}

impl JobRunner {
    fn lock(&self) -> MutexGuard<'_, RunnerState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_cancelled(&self, job_id: &str) -> bool {
        self.lock().cancelled.contains(job_id)
    }

    pub fn cancelled(&self) -> HashSet<String> {
        self.lock().cancelled.clone()
    }

    /// Mark the job cancelled and kill its live children; returns how many were killed.
    pub fn kill(&self, job_id: &str) -> usize {
        let pids: Vec<u32> = {
            let mut st = self.lock();
            st.cancelled.insert(job_id.to_string());
            st.procs.get(job_id).map(|s| s.iter().copied().collect()).unwrap_or_default()
        };
        for p in &pids {
            // SAFETY: plain signal delivery to a process group this runner started (setsid at spawn).
            unsafe { libc::killpg(*p as i32, libc::SIGKILL) };
        }
        pids.len()
    }

    /// The runner for one job: `RunSpec` in, `Captured` out; `Timeout` after `timeout_s`.
    pub fn bound(self: &Arc<Self>, job_id: &str) -> Arc<SyncRunner<'static>> {
        let (me, job) = (self.clone(), job_id.to_string());
        Arc::new(move |spec: &RunSpec| -> std::result::Result<Captured, RunError> {
            if me.is_cancelled(&job) {
                return Err(io_err(format!("job cancelled: {job}")));
            }
            let pid = AtomicU32::new(0);
            let register = |p: u32| {
                pid.store(p, Ordering::SeqCst);
                let kill_now = {
                    let mut st = me.lock();
                    st.procs.entry(job.clone()).or_default().insert(p);
                    st.cancelled.contains(&job) // cancelled between the check above and the spawn
                };
                if kill_now {
                    // SAFETY: as in `kill`.
                    unsafe { libc::killpg(p as i32, libc::SIGKILL) };
                }
            };
            let res = run_proc_hooked(spec.cmd, spec.cwd, spec.env, Duration::from_secs(spec.timeout_s.max(0) as u64), true, Watch::None, Some(&register));
            if let Some(s) = me.lock().procs.get_mut(&job) {
                s.remove(&pid.load(Ordering::SeqCst));
            }
            res
        })
    }
}

/// Interrupt a mission's live runs, free their worktrees and close it (never silently resumed).
pub fn close_mission(conn: &Connection, settings: &Settings, mission_id: &str, to: &str, reason: &str) -> Result<()> {
    for r in query_maps(conn, "SELECT run_id, workdir FROM runs WHERE mission_id=? AND status='running'", [mission_id])? {
        conn.execute("UPDATE runs SET status='interrupted', execution_status='interrupted', ended_at=?, failure_type=?,
                      accepted=0, acceptance_source='runtime' WHERE run_id=?",
                     rusqlite::params![db::now(), (to == "FAILED").then_some("ENVIRONMENT"), r["run_id"].as_str()])?;
        release_worktree(conn, settings, mission_id, r["workdir"].as_str())?;
    }
    let state: Option<String> = conn.query_row("SELECT state FROM missions WHERE mission_id=?", [mission_id], |r| r.get(0)).ok();
    if state.is_some_and(|s| states::allowed(&s, to)) {
        states::transition(conn, mission_id, to, reason, None)?;
    }
    Ok(())
}

fn release_worktree(conn: &Connection, settings: &Settings, mission_id: &str, workdir: Option<&str>) -> Result<()> {
    let Some(w) = workdir.filter(|w| !w.is_empty()) else { return Ok(()) };
    if Path::new(w).starts_with(settings.worktrees()) {
        let proj: Option<String> = conn.query_row("SELECT p.path FROM missions m JOIN projects p ON p.project_id=m.project_id WHERE m.mission_id=?",
                                                  [mission_id], |r| r.get(0)).ok();
        if let Some(path) = proj {
            workspace::release(&workspace::Project { path, ..Default::default() }, Path::new(w))?;
        }
    }
    Ok(())
}

/// Missions interrupted by a crash are closed as FAILED/ENVIRONMENT, never silently resumed.
pub fn recover(conn: &Connection, settings: &Settings) -> Result<Vec<String>> {
    let mut recovered = vec![];
    for r in query_maps(conn, "SELECT run_id, mission_id, workdir FROM runs WHERE status='running'", [])? {
        conn.execute("UPDATE runs SET status='interrupted', execution_status='interrupted', ended_at=?, failure_type='ENVIRONMENT', accepted=0,
                      acceptance_source='runtime' WHERE run_id=?", rusqlite::params![db::now(), r["run_id"].as_str()])?;
        release_worktree(conn, settings, r["mission_id"].as_str().unwrap_or_default(), r["workdir"].as_str())?;
    }
    // attribution must be complete: every interrupted run carries a failure row (also heals pre-fix recoveries)
    for r in query_maps(conn, "SELECT run_id FROM runs r WHERE status='interrupted' AND NOT EXISTS (SELECT 1 FROM failures f WHERE f.run_id=r.run_id)", [])? {
        let rid = r["run_id"].as_str().unwrap_or_default();
        conn.execute("UPDATE runs SET failure_type='ENVIRONMENT', accepted=0, acceptance_source='runtime' WHERE run_id=? AND failure_type IS NULL", [rid])?;
        let ev = json!({"reason": "control plane restarted while the run was in flight"});
        verify::record_evaluation(conn, rid, "runtime", false, &verify::EvalOpts { failure_type: Some("ENVIRONMENT"), evidence: Some(&ev), ..Default::default() })?;
    }
    let mut ids: Vec<String> = query_maps(conn, &format!("SELECT mission_id FROM missions WHERE state IN ({})", vec!["?"; IN_FLIGHT.len()].join(",")),
                                          rusqlite::params_from_iter(IN_FLIGHT.iter()))?.iter().filter_map(|m| m["mission_id"].as_str().map(String::from)).collect();
    ids.extend(query_maps(conn, "SELECT DISTINCT m.mission_id FROM missions m JOIN runs r ON r.mission_id=m.mission_id
                                 WHERE m.state='VERIFYING' AND r.status='interrupted'", [])?.iter().filter_map(|m| m["mission_id"].as_str().map(String::from)));
    for m in ids {
        states::transition(conn, &m, "FAILED", "control plane restarted while the mission was in flight", None)?;
        recovered.push(m);
    }
    if !recovered.is_empty() {
        db::record_event(conn, "daemon.recovery", Some(&json!({"missions": recovered})), &Default::default(), true)?;
    }
    Ok(recovered)
}

#[derive(Default)]
struct Jobs {
    /// submitted, not yet given a pool slot (in memory)
    pending: VecDeque<(String, Value)>,
    /// jobs holding a pool slot
    dispatched: HashSet<String>,
    /// job_id -> started_at, in start order (the first is what old clients see as `active_job`)
    active: Vec<(String, String)>,
    results: HashMap<String, Value>,
    done: HashSet<String>,
    job_missions: HashMap<String, String>,
    cancel_reason: HashMap<String, String>,
}

type Backpressure = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct Plane {
    pub settings: Settings,
    pub token: String,
    pub ollaya: Arc<OllayaClient>,
    pub embedder: Option<Box<dyn Embedder>>,
    pub lanes: Lanes,
    pub runner: Arc<JobRunner>,
    pub paused: AtomicBool,
    pub stopping: AtomicBool,
    pub recovered: Vec<String>,
    pub backfill: Value,
    pub heartbeat_s: Mutex<f64>,
    pub backpressure_poll_s: Mutex<f64>,
    backpressure: Mutex<Backpressure>,
    run_override: Mutex<Option<Arc<SyncRunner<'static>>>>,
    st: Mutex<Jobs>,
    cv: Condvar,
    stop_lock: Mutex<()>,
    stop_cv: Condvar,
    night: Mutex<NightMinistry>,
    night_last: Mutex<Option<Value>>,
    pt: Mutex<Option<(Option<SystemTime>, Arc<PriorTable>)>>,
    worker_started: AtomicBool,
    max_concurrent_cached: AtomicI64,
}

impl Plane {
    /// `run`: an injected agent runner means a test harness (no real runtimes are touched).
    pub fn new(settings: Settings, ollaya: Option<Arc<OllayaClient>>, run: Option<Arc<SyncRunner<'static>>>, embedder: Option<Box<dyn Embedder>>) -> Result<Arc<Plane>> {
        if !LOOPBACK.contains(&settings.host.as_str()) {
            return Err(Error::Value(format!("refusing to bind {}: the control plane is loopback-only", settings.host)));
        }
        let token = ensure_token(&settings)?;
        let ollaya = ollaya.unwrap_or_else(|| Arc::new(OllayaClient::new(&settings.ollaya_url, &settings.ollaya_model)));
        let embedder = embedder.or_else(|| embedder_from(&settings).map(|e| Box::new(e) as Box<dyn Embedder>));
        let conn = db::connect(&settings.db_path().to_string_lossy())?;
        let recovered = recover(&conn, &settings)?;
        let backfill = backfill::all(&conn)?; // idempotent historical corrections
        let plane = Plane {
            pt: Mutex::new(None), worker_started: AtomicBool::new(false),
            token, ollaya, embedder, lanes: Lanes::new(), runner: Arc::default(), paused: AtomicBool::new(false), stopping: AtomicBool::new(false),
            recovered, backfill, heartbeat_s: Mutex::new(15.0), backpressure_poll_s: Mutex::new(5.0),
            backpressure: Mutex::new(Arc::new(breakers::backpressure)), run_override: Mutex::new(run), st: Mutex::default(), cv: Condvar::new(),
            stop_lock: Mutex::new(()), stop_cv: Condvar::new(), night: Mutex::new(NightMinistry::new(60.0)), night_last: Mutex::new(None),
            max_concurrent_cached: AtomicI64::new(MAX_CONCURRENT_DEFAULT), settings,
        };
        plane.max_concurrent(&conn)?;
        Ok(Arc::new(plane))
    }

    pub fn conn(&self) -> Result<Connection> {
        Ok(db::connect(&self.settings.db_path().to_string_lossy())?)
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Prior table as of the file's last change (the file is rewritten by the weekly refresh).
    pub fn pt(&self) -> Arc<PriorTable> {
        let mtime = std::fs::metadata(priors::path(&self.settings.home)).and_then(|m| m.modified()).ok();
        let mut g = self.pt.lock().unwrap_or_else(|e| e.into_inner());
        match &*g {
            Some((m, t)) if *m == mtime => t.clone(),
            _ => {
                let t = Arc::new(PriorTable::load(&self.settings.home));
                *g = Some((mtime, t.clone()));
                t
            }
        }
    }

    pub fn set_backpressure(&self, f: impl Fn() -> Option<String> + Send + Sync + 'static) {
        *self.backpressure.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(f);
    }

    pub fn backpressure(&self) -> Option<String> {
        let f = self.backpressure.lock().unwrap_or_else(|e| e.into_inner()).clone();
        f()
    }

    pub fn set_run_override(&self, run: Option<Arc<SyncRunner<'static>>>) {
        *self.run_override.lock().unwrap_or_else(|e| e.into_inner()) = run;
    }

    pub fn has_run_override(&self) -> bool {
        self.run_override.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// The injected runner, else the cancellable one bound to `id`.
    pub fn runner_for(&self, id: &str) -> Arc<SyncRunner<'static>> {
        self.run_override.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| self.runner.bound(id))
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.cv.notify_all();
        let _g = self.stop_lock.lock();
        self.stop_cv.notify_all();
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// `stopping.wait(d)`: true once the plane is stopping.
    pub fn wait_stop(&self, d: Duration) -> bool {
        let mut g = self.stop_lock.lock().unwrap_or_else(|e| e.into_inner());
        let end = std::time::Instant::now() + d;
        while !self.is_stopping() {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            g = self.stop_cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    // --- work ---
    /// first active job: what old clients see as "active_job"
    pub fn current(&self) -> Option<String> {
        self.jobs().active.first().map(|a| a.0.clone())
    }

    /// test hook: `pl.current = job` (a job pretending to be active)
    pub fn set_current(&self, job_id: Option<&str>) {
        let mut j = self.jobs();
        match job_id {
            None => j.active.clear(),
            Some(id) if !j.active.iter().any(|a| a.0 == id) => j.active.push((id.to_string(), db::now())),
            _ => {}
        }
    }

    pub fn set_job_mission(&self, job_id: &str, mission_id: &str) {
        self.jobs().job_missions.insert(job_id.to_string(), mission_id.to_string());
    }

    pub fn job_mission(&self, job_id: &str) -> Option<String> {
        self.jobs().job_missions.get(job_id).cloned()
    }

    /// A running job owns this mission.
    pub fn mission_is_running(&self, mission_id: &str) -> bool {
        let j = self.jobs();
        j.job_missions.iter().any(|(job, m)| m == mission_id && j.active.iter().any(|a| &a.0 == job))
    }

    pub fn wake(&self) {
        self.cv.notify_all();
    }

    pub fn is_active(&self, job_id: &str) -> bool {
        self.jobs().active.iter().any(|a| a.0 == job_id)
    }

    pub fn result(&self, job_id: &str) -> Option<Value> {
        self.jobs().results.get(job_id).cloned()
    }

    pub fn is_done(&self, job_id: &str) -> bool {
        self.jobs().done.contains(job_id)
    }

    /// `done[job].wait(timeout)`: true when the job finished (None = wait for ever).
    pub fn wait_done(&self, job_id: &str, timeout: Option<Duration>) -> bool {
        let end = timeout.map(|t| std::time::Instant::now() + t);
        let mut g = self.jobs();
        loop {
            if g.done.contains(job_id) {
                return true;
            }
            let step = match end {
                Some(e) => {
                    let left = e.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    left.min(Duration::from_millis(500))
                }
                None => Duration::from_millis(500),
            };
            g = self.cv.wait_timeout(g, step).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    pub fn max_concurrent(&self, conn: &Connection) -> Result<i64> {
        let n = db::get_config(conn, "plane.max_concurrent")?.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(MAX_CONCURRENT_DEFAULT);
        let n = n.clamp(1, MAX_CONCURRENT_LIMIT);
        self.max_concurrent_cached.store(n, Ordering::SeqCst);
        Ok(n)
    }

    pub fn set_concurrency(&self, conn: &Connection, body: &Value) -> Result<Value> {
        let bad_int = |v: &Value| v.as_i64().is_none_or(|n| !(1..=MAX_CONCURRENT_LIMIT).contains(&n)) || v.is_boolean();
        if let Some(n) = body.get("max_concurrent") {
            if bad_int(n) {
                return Err(Error::Value(format!("max_concurrent must be an integer in 1..{MAX_CONCURRENT_LIMIT}")));
            }
            db::set_config(conn, "plane.max_concurrent", n, "set by the Sovereign", "active")?;
        }
        if let Some(cap) = body.get("agent_capacity") {
            let Some(m) = cap.as_object().filter(|m| !m.values().any(bad_int)) else {
                return Err(Error::Value(format!("agent_capacity must map agent ids to integers in 1..{MAX_CONCURRENT_LIMIT}")));
            };
            let mut merged = db::get_config(conn, "plane.agent_capacity")?.and_then(|v| v.as_object().cloned()).unwrap_or_default();
            merged.extend(m.clone());
            db::set_config(conn, "plane.agent_capacity", &Value::Object(merged), "set by the Sovereign", "active")?;
        }
        self.cv.notify_all();
        self.concurrency(conn)
    }

    pub fn concurrency(&self, conn: &Connection) -> Result<Value> {
        Ok(json!({"max_concurrent": self.max_concurrent(conn)?, "agent_capacity": db::get_config(conn, "plane.agent_capacity")?.filter(truthy).unwrap_or(json!({})),
                  "default_agent_capacity": 1}))
    }

    pub fn submit(&self, body: Value) -> String {
        let job_id = db::new_id("job");
        let mut res = json!({"job_id": job_id, "state": "QUEUED"});
        for k in ["intent_id", "mission_id"] {
            if let Some(v) = body.get(k).filter(|v| truthy(v)) {
                res[k] = v.clone();
            }
        }
        let mut j = self.jobs();
        j.results.insert(job_id.clone(), res);
        j.pending.push_back((job_id.clone(), body));
        drop(j);
        self.cv.notify_all();
        job_id
    }

    /// Dispatcher: hands each pending job its own thread (and sqlite connection) while a pool slot is free.
    pub fn worker(self: Arc<Self>) {
        let Ok(conn) = self.conn() else { return };
        while !self.is_stopping() {
            let limit = self.max_concurrent(&conn).unwrap_or(MAX_CONCURRENT_DEFAULT) as usize;
            let mut j = self.jobs();
            if self.paused.load(Ordering::SeqCst) || j.pending.is_empty() || j.dispatched.len() >= limit {
                let _ = self.cv.wait_timeout(j, Duration::from_millis(300));
                continue;
            }
            let (job_id, body) = j.pending.pop_front().unwrap();
            j.dispatched.insert(job_id.clone());
            drop(j);
            let me = self.clone();
            let _ = std::thread::Builder::new().name(format!("job-{job_id}")).spawn(move || me.job(job_id, body));
        }
    }

    fn job(self: Arc<Self>, job_id: String, body: Value) {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let conn = self.conn()?;
            let (me, jid) = (self.clone(), job_id.clone());
            let lane = self.lanes.job(&job_id, move || me.runner.is_cancelled(&jid));
            let r = self.run_job(&conn, &job_id, &body, &lane);
            lane.release();
            r
        }));
        let failure = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("{e}")),
            Err(_) => Some("job thread panicked".to_string()),
        };
        if let Some(msg) = failure {
            // the control plane must survive a bad job: the result is never left dangling
            let mut j = self.jobs();
            j.results.insert(job_id.clone(), json!({"job_id": job_id, "state": "ERROR", "message": msg}));
        }
        self.lanes.release(&job_id);
        let mut j = self.jobs();
        j.active.retain(|a| a.0 != job_id);
        j.dispatched.remove(&job_id);
        j.done.insert(job_id);
        drop(j);
        self.cv.notify_all();
    }

    fn set_result(&self, job_id: &str, mut res: Value) {
        res["job_id"] = json!(job_id);
        self.jobs().results.insert(job_id.to_string(), res);
    }

    fn cancel_reason_of(&self, job_id: &str, default: &str) -> String {
        self.jobs().cancel_reason.get(job_id).cloned().unwrap_or_else(|| default.to_string())
    }

    fn run_job(&self, conn: &Connection, job_id: &str, body: &Value, lane: &crate::lanes::JobLane) -> Result<()> {
        let mut noted = false;
        while let Some(why) = self.backpressure().filter(|_| !self.is_stopping()) { // finish before starting more
            if !noted {
                db::record_event(conn, "daemon.backpressure", Some(&json!({"job_id": job_id, "reason": why})), &Default::default(), true)?;
                self.set_result(job_id, json!({"state": "DEFERRED", "message": why}));
                noted = true;
            }
            std::thread::sleep(Duration::from_secs_f64(*self.backpressure_poll_s.lock().unwrap_or_else(|e| e.into_inner())));
        }
        let mission_of = || body.get("mission_id").and_then(Value::as_str).filter(|m| !m.is_empty()).map(String::from);
        if self.runner.is_cancelled(job_id) {
            self.set_result(job_id, json!({"state": "CANCELLED"}));
            if let Some(m) = mission_of() {
                close_mission(conn, &self.settings, &m, "CANCELLED", &self.cancel_reason_of(job_id, "cancelled before start"))?;
            }
            return Ok(());
        }
        self.jobs().active.push((job_id.to_string(), db::now()));
        let attempt = || -> Result<Value> {
            if self.runner.is_cancelled(job_id) {
                return Err(Error::Cancelled(job_id.to_string()));
            }
            let (pt, runner) = (self.pt(), self.runner_for(job_id));
            let observe = |mid: &str| self.set_job_mission(job_id, mid);
            let vault_root = vault::root(Some(conn)).ok().flatten();
            let mut env = Env::new(&self.settings, &pt);
            env.ollaya = Some(self.ollaya.clone() as Arc<dyn PlaneClient>);
            env.embedder = self.embedder.as_deref();
            env.run = Some(&*runner);
            env.lanes = Some(lane);
            env.observe = Some(&observe);
            env.vault_root = vault_root.as_deref();
            let text = body.get("text").and_then(Value::as_str).unwrap_or_default();
            let out = run_intent(conn, &env, text, body.get("project").and_then(Value::as_str), &opts_of(body))?;
            let mut res = out.to_value();
            if self.runner.is_cancelled(job_id) && out.state != "ARCHIVED" && out.state != "CANCELLED" {
                states::transition(conn, &out.mission_id, "CANCELLED", &self.cancel_reason_of(job_id, "cancelled by the Sovereign"), None)?;
                res["state"] = json!("CANCELLED");
            }
            Ok(res)
        };
        let res = match attempt() {
            Ok(r) => r,
            Err(e) => {
                let cancelled = matches!(e, Error::Cancelled(_)) || self.runner.is_cancelled(job_id);
                let message = if cancelled { self.cancel_reason_of(job_id, "cancelled by the Sovereign") } else { err_text(&e) };
                let mut res = json!({"job_id": job_id, "state": if cancelled { "CANCELLED" } else { "ERROR" }, "message": message});
                if let Some(mid) = self.job_mission(job_id).or_else(mission_of) {
                    res["mission_id"] = json!(mid);
                    close_mission(conn, &self.settings, &mid, if cancelled { "CANCELLED" } else { "FAILED" }, &message)?;
                }
                db::record_event(conn, if cancelled { "daemon.job_cancelled" } else { "daemon.job_error" }, Some(&res), &Default::default(), true)?;
                res
            }
        };
        self.set_result(job_id, res);
        Ok(())
    }

    /// The bodies of jobs submitted but not yet given a pool slot (diagnostics; tests pause the plane to inspect them).
    pub fn pending_bodies(&self) -> Vec<Value> {
        self.jobs().pending.iter().map(|(_, b)| b.clone()).collect()
    }

    pub fn busy(&self) -> bool {
        let j = self.jobs();
        !j.active.is_empty() || !j.pending.is_empty() || !j.dispatched.is_empty()
    }

    /// Background evaluation work yields to foreground missions: it never starts while one is active.
    pub fn run_replays(&self, conn: &Connection, limit: i64) -> Result<Vec<Value>> {
        let mut out = vec![];
        for row in query_maps(conn, "SELECT replay_id, agent_id FROM night_replay_queue WHERE status='queued' ORDER BY created_at LIMIT ?", [limit])? {
            let (rid, agent) = (row["replay_id"].as_str().unwrap_or_default().to_string(), row["agent_id"].as_str().unwrap_or_default().to_string());
            if self.busy() || self.paused.load(Ordering::SeqCst) || self.backpressure().is_some() {
                out.push(json!({"replay_id": rid, "status": "deferred", "reason": "foreground work has priority"}));
                break;
            }
            let _slot = self.lanes.holding(conn, &agent, &format!("replay-{rid}"))?;
            let runner = self.runner_for(&rid);
            out.push(orchestrator::execute_replay(conn, &self.settings, &self.pt(), &rid, Some(&*runner))?);
        }
        Ok(out)
    }

    // --- reads ---
    pub fn health(&self) -> Value {
        let active_jobs = self.active_jobs();
        json!({"ok": true, "version": VERSION, "ollaya": self.ollaya.health(), "paused": self.paused.load(Ordering::SeqCst),
               "queue": self.jobs().pending.len() + self.lanes.waiting_count(), "active_job": self.current(), "active_jobs": active_jobs,
               "max_concurrent": self.max_concurrent_cached.load(Ordering::SeqCst), "agent_busy": self.lanes.counts(), "recovered": self.recovered})
    }

    pub fn active_jobs(&self) -> Vec<Value> {
        let j = self.jobs();
        j.active.iter().filter(|(id, _)| !self.lanes.is_waiting(id))
            .map(|(id, t)| json!({"job_id": id, "mission_id": j.job_missions.get(id), "agent_id": self.lanes.held(id), "started_at": t})).collect()
    }

    pub fn status(&self, conn: &Connection) -> Result<Value> {
        let agents = registry::all_agents(conn)?;
        let healthy = agents.iter().filter(|a| truthy(&a["healthy"])).count();
        let missions: Map<String, Value> = query_maps(conn, "SELECT state, count(*) AS n FROM missions GROUP BY state", [])?
            .into_iter().map(|r| (r["state"].as_str().unwrap_or_default().to_string(), r["n"].clone())).collect();
        let mut out = self.health();
        let o = out.as_object_mut().unwrap();
        o.insert("agents".into(), json!({"healthy": healthy, "known": agents.len()}));
        o.insert("missions".into(), Value::Object(missions));
        o.insert("approvals".into(), json!(reads::approvals(conn)?.len()));
        Ok(out)
    }

    // --- mutations ---
    pub fn cancel(&self, conn: &Connection, mission_or_job: &str) -> Result<Value> {
        if mission_or_job.starts_with("job_") {
            return Ok(json!({"killed": self.runner.kill(mission_or_job)}));
        }
        let row: Option<String> = conn.query_row("SELECT state FROM missions WHERE mission_id=?", [mission_or_job], |r| r.get(0)).ok();
        if row.is_none() {
            return Err(Error::KeyNotFound(mission_or_job.to_string()));
        }
        let owner = {
            let j = self.jobs();
            j.job_missions.iter().find(|(job, m)| *m == mission_or_job && j.active.iter().any(|a| &a.0 == *job)).map(|(job, _)| job.clone())
        };
        if let Some(owner) = owner { // only the job that owns this mission is stopped
            return Ok(json!({"killed": self.runner.kill(&owner), "job_id": owner}));
        }
        close_mission(conn, &self.settings, mission_or_job, "CANCELLED", "cancelled by the Sovereign")?;
        let state: String = conn.query_row("SELECT state FROM missions WHERE mission_id=?", [mission_or_job], |r| r.get(0))?;
        Ok(json!({"state": state}))
    }

    /// Revoke a grant and stop any live run that is exercising it: a revoked authority does not finish its work.
    pub fn revoke(&self, conn: &Connection, permission_id: &str) -> Result<Value> {
        crate::security::revoke(conn, permission_id)?;
        let mut stopped = vec![];
        let live: Vec<String> = self.jobs().active.iter().map(|a| a.0.clone()).collect();
        for job in live {
            let Some(mid) = self.job_mission(&job) else { continue };
            for r in query_maps(conn, "SELECT run_id, metadata FROM runs WHERE mission_id=? AND status='running'", [&mid])? {
                let grants = reads::jl(r.get("metadata")).get("grants").and_then(Value::as_array).cloned().unwrap_or_default();
                if grants.iter().any(|g| g.as_str() == Some(permission_id)) {
                    self.jobs().cancel_reason.insert(job.clone(), format!("grant {permission_id} revoked by the Sovereign"));
                    let rid = r["run_id"].as_str().unwrap_or_default();
                    db::record_event(conn, "security.revoke_propagated", Some(&json!({"permission_id": permission_id, "job_id": job})),
                                     &db::EventRefs { run_id: Some(rid), mission_id: Some(&mid), ..Default::default() }, true)?;
                    self.runner.kill(&job);
                    stopped.push(rid.to_string());
                }
            }
        }
        Ok(json!({"revoked": permission_id, "stopped_runs": stopped}))
    }

    /// Human grants a blocked mission what it lacked; a fresh mission carries the new authority.
    pub fn grant(&self, conn: &Connection, mission_id: &str, body: &Value) -> Result<String> {
        let row = query_maps(conn, "SELECT m.state, i.raw_request, p.path, i.origin FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                                    LEFT JOIN projects p ON p.project_id=m.project_id WHERE m.mission_id=?", [mission_id])?.into_iter().next();
        let Some(row) = row.filter(|r| r["state"] == "BLOCKED") else { return Err(Error::Value(format!("{mission_id} is not blocked"))) };
        let (text, path) = (row["raw_request"].as_str().unwrap_or_default().to_string(), row["path"].as_str().map(String::from));
        let scope = path.clone().unwrap_or_else(|| "*".into());
        // privileged gates read the permissions table, not the approve flag: an explicit grant must write it
        let need = crate::security::required_capabilities(&text);
        let caps: Vec<String> = match body.get("capabilities") {
            Some(Value::String(s)) if s == "required" => need.clone(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).filter(|c| need.iter().any(|n| n == c)).map(String::from).collect(),
            _ => vec![],
        };
        let ttl = match body.get("ttl_hours") {
            None => Some(24.0),
            Some(Value::Null) => None,
            Some(v) => v.as_f64(),
        };
        for cap in caps {
            if !crate::security::missing(conn, std::slice::from_ref(&cap), &scope, None)?.is_empty() {
                crate::security::grant(conn, "*", &cap, &scope, ttl, "sovereign")?;
            }
        }
        let mut payload = Map::new();
        payload.insert("grant".into(), body.clone());
        states::transition(conn, mission_id, "CANCELLED", "superseded by a human grant", Some(&payload))?;
        Ok(self.submit(json!({"text": text, "project": path, "approve": body.get("approve"), "parent_mission_id": mission_id, "origin": row["origin"],
                              "allow_write": body.get("allow_write"), "read_only": body.get("read_only"),
                              "verify": body.get("verify").filter(|v| truthy(v)).cloned().unwrap_or(json!([]))})))
    }

    // --- task graph ---
    pub fn graph_summary(&self, conn: &Connection) -> Result<Value> {
        taskgraph::summary(conn, &taskgraph::root(conn, None)?)
    }

    pub fn graph_tasks(&self, conn: &Connection) -> Result<Vec<Value>> {
        taskgraph::tasks(conn, &taskgraph::root(conn, None)?)
    }

    pub fn graph_next(&self, conn: &Connection, n: i64) -> Result<Vec<Value>> {
        let mut ready = taskgraph::ready(conn, &taskgraph::root(conn, None)?)?;
        if n > 0 {
            ready.truncate(n as usize);
        }
        Ok(ready)
    }

    fn graph_mid(&self, conn: &Connection, body: &Value) -> Result<String> {
        match body.get("mission_id").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            Some(m) => Ok(m.to_string()),
            None => taskgraph::root(conn, None),
        }
    }

    pub fn graph_add(&self, conn: &Connection, body: &Value) -> Result<Value> {
        let mid = self.graph_mid(conn, body)?;
        let s = |ks: &[&str]| ks.iter().find_map(|k| body.get(*k).filter(|v| truthy(v))).map(crate::util::py_str);
        let key = s(&["key", "plan_key"]).ok_or_else(|| Error::Value("key is required".into()))?;
        let desc = s(&["description", "desc"]).unwrap_or_else(|| key.clone());
        let list = |ks: &[&str]| -> Vec<String> { ks.iter().find_map(|k| body.get(*k).filter(|v| truthy(v))).and_then(Value::as_array).map(|a| a.iter().map(crate::util::py_str).collect()).unwrap_or_default() };
        let mut spec = taskgraph::Spec::new(&key, &desc);
        spec.deps = list(&["deps"]);
        spec.acceptance = list(&["acceptance"]);
        spec.verification = list(&["verification", "verify"]);
        spec.risk = body.get("risk").map(crate::util::py_str).unwrap_or_else(|| "low".into());
        spec.scope = body.get("scope").map(crate::util::py_str).unwrap_or_else(|| "M".into());
        spec.executor_class = body.get("executor_class").map(crate::util::py_str).unwrap_or_else(|| "any".into());
        spec.value = match body.get("value") {
            None => 5.0,
            Some(v) => v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).ok_or_else(|| Error::Value("invalid value".into()))?.trunc(),
        };
        let tid = taskgraph::add(conn, &mid, &spec)?;
        Ok(json!({"task_id": tid, "key": key, "plan_key": key, "mission_id": mid}))
    }

    pub fn graph_mark(&self, conn: &Connection, body: &Value) -> Result<Value> {
        let mid = self.graph_mid(conn, body)?;
        let s = |ks: &[&str]| ks.iter().find_map(|k| body.get(*k).filter(|v| truthy(v))).map(crate::util::py_str);
        let key = s(&["key", "plan_key"]).ok_or_else(|| Error::Value("key is required".into()))?;
        let state = s(&["state"]).ok_or_else(|| Error::Value("state is required".into()))?;
        let blocker = body.get("blocker").filter(|v| !v.is_null()).map(crate::util::py_str);
        let by = s(&["executed_by", "by"]);
        taskgraph::mark(conn, &mid, &key, &state, blocker.as_deref(), by.as_deref(), None)?;
        Ok(json!({"key": key, "plan_key": key, "state": state, "blocker": blocker, "executed_by": by}))
    }

    pub fn graph_step(&self, conn: &Connection, body: &Value) -> Result<Value> {
        let mid = self.graph_mid(conn, body)?;
        let project = body.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or(".");
        let proj_path = crate::config::realpath(&crate::config::expanduser(project)).to_string_lossy().into_owned();
        let mut runner = |intent: &Value| self.run_intent_body(conn, intent, &proj_path);
        let res = taskgraph::step(conn, &mid, &proj_path, &mut runner, Some(self.ollaya.clone() as Arc<dyn PlaneClient>))?;
        Ok(res.unwrap_or_else(|| json!({"key": null, "outcome": null, "message": "no runnable task"})))
    }

    /// An intent body (graph step, system fix) run to its Outcome: in this thread when there is no worker to queue
    /// behind, otherwise through the foreground queue (waits up to the run timeout).
    pub fn run_intent_body(&self, conn: &Connection, intent: &Value, proj_path: &str) -> std::result::Result<Value, String> {
        let text = intent.get("text").and_then(Value::as_str).unwrap_or_default();
        let proj = intent.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or(proj_path).to_string();
        let o = |k: &str, d: bool| intent.get(k).map_or(d, truthy);
        let verify: Vec<String> = intent.get("verify").and_then(Value::as_array).map(|a| a.iter().map(crate::util::py_str).collect()).unwrap_or_default();
        if self.has_run_override() || !self.foreground_worker_alive() {
            // one-shot: no worker to queue behind (or a test harness): run in this request's thread
            let runner = if self.has_run_override() { self.runner_for("step") } else { self.runner.bound("step") };
            let pt = self.pt();
            let mut env = Env::new(&self.settings, &pt);
            env.ollaya = Some(self.ollaya.clone() as Arc<dyn PlaneClient>);
            env.embedder = self.embedder.as_deref();
            env.run = Some(&*runner);
            let opts = Opts { allow_write: o("allow_write", true), read_only: o("read_only", false), approve: o("approve", false), verify_cmds: verify,
                          agent: intent.get("agent").and_then(Value::as_str).map(String::from), ..Default::default() };
            return run_intent(conn, &env, text, Some(&proj), &opts).map(|o| o.to_value()).map_err(|e| err_text(&e));
        }
        let mut b = intent.clone();
        b["project"] = json!(proj_path);
        b["wait"] = json!(true);
        let jid = self.submit(b);
        self.wait_done(&jid, Some(Duration::from_secs((3 * self.settings.run_timeout_s + 1200).max(0) as u64)));
        Ok(self.result(&jid).unwrap_or(json!({})))
    }

    pub fn system_fix(&self, conn: &Connection, body: &Value) -> Result<Value> {
        let key = body.get("key").and_then(Value::as_str).ok_or_else(|| Error::KeyNotFound("key".into()))?;
        let project = body.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or(".");
        let proj = crate::config::realpath(&crate::config::expanduser(project)).to_string_lossy().into_owned();
        let mut runner = |intent: &Value| self.run_intent_body(conn, intent, &proj);
        let agent = body.get("agent").and_then(Value::as_str);
        crate::sysrouter::fix(conn, key, agent, body.get("use_agent").is_some_and(truthy), &proj, Some(&mut runner))
    }

    /// Daemon thread: scan every SCAN_EVERY_S; paused means paused. The auditor must never take the plane down.
    fn system_loop(self: Arc<Self>) {
        while !self.wait_stop(Duration::from_secs(crate::sysrouter::SCAN_EVERY_S)) {
            if self.paused.load(Ordering::SeqCst) {
                continue;
            }
            let Ok(conn) = self.conn() else { continue };
            if let Err(e) = crate::sysrouter::scan(&conn, (3 * self.settings.run_timeout_s) as f64) {
                let _ = db::record_event(&conn, "system.scan_error", Some(&json!({"error": err_text(&e)})), &Default::default(), true);
            }
        }
    }

    fn foreground_worker_alive(&self) -> bool {
        self.worker_started.load(Ordering::SeqCst)
    }

    // --- background loops ---
    fn discovery_loop(self: Arc<Self>) {
        let mut first = true;
        while first || !self.wait_stop(Duration::from_secs(DISCOVERY_INTERVAL_S)) {
            if let Ok(conn) = self.conn() {
                if let Err(e) = self.discover_once(&conn, first) { // discovery must never take the plane down
                    let _ = db::record_event(&conn, "daemon.discovery_error", Some(&json!({"error": err_text(&e)})), &Default::default(), true);
                }
            }
            first = false;
        }
    }

    fn discover_once(&self, conn: &Connection, first: bool) -> Result<()> {
        let vault_root = vault::root(Some(conn)).ok().flatten();
        if first {
            // registry reconcile + constitution + health
            registry::Ctx::with_system(|ctx| session::start(conn, &self.settings, None, Some(&self.ollaya), self.embedder.as_deref(), false, ctx, vault_root.as_deref()))?;
        } else {
            registry::Ctx::with_system(|ctx| registry::discover(conn, ctx))?;
        }
        registry::prune(conn, registry::PRUNE_AFTER_DAYS)?;
        let pending = registry::needs_probe(conn)?;
        if !pending.is_empty() && !self.busy() {
            let runner = self.runner.bound("probe");
            orchestrator::probe(conn, Some(&pending), Some(&*runner), 240, 4)?; // unverified / cooled-down agents
        }
        vault::discover(conn, &crate::config::home_dir(), vault_root.as_deref(), self.embedder.as_deref())?;
        skills::discover_tools(conn, &crate::config::home_dir())?;
        Ok(())
    }

    fn priors_loop(self: Arc<Self>) {
        let mut delay = 30; // first check shortly after start, then hourly
        while !self.wait_stop(Duration::from_secs(delay)) {
            delay = 3600;
            if let Ok(conn) = self.conn() {
                priors::tick(&conn, &self.settings.home, self.paused.load(Ordering::SeqCst));
            }
        }
    }

    fn titles_loop(self: Arc<Self>) {
        let (wait, paused) = (|d: Duration| self.wait_stop(d), || self.paused.load(Ordering::SeqCst));
        let open = || self.conn();
        let batch = |c: &Connection| titles::run_batch(c, titles::BATCH, false, &titles::default_exec, &titles::Limits::default());
        titles::run_loop(&wait, &paused, &open, &batch);
    }

    fn night_loop(self: Arc<Self>) {
        let interval = self.night.lock().unwrap_or_else(|e| e.into_inner()).interval_s;
        while !self.wait_stop(Duration::from_secs_f64(interval)) {
            let Ok(conn) = self.conn() else { continue };
            if let Err(e) = self.night_tick(&conn) {
                let _ = db::record_event(&conn, "night.error", Some(&json!({"error": err_text(&e)})), &Default::default(), true);
            }
        }
    }

    pub fn night_view(&self) -> NightView<'_> {
        NightView { plane: self, pt: self.pt(), runner: self.runner_for("night") }
    }

    pub fn night_idle_reason(&self) -> Option<String> {
        NightMinistry::default().idle_reason(&self.night_view())
    }

    pub fn night_last(&self) -> Option<Value> {
        self.night_last.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn night_tick(&self, conn: &Connection) -> Result<Option<Value>> {
        let view = self.night_view();
        let out = self.night.lock().unwrap_or_else(|e| e.into_inner()).tick(&view, conn)?;
        if let Some(o) = out.as_ref().and_then(|o| o.get("job")).map(|_| out.clone()) {
            *self.night_last.lock().unwrap_or_else(|e| e.into_inner()) = o;
        }
        Ok(out)
    }
}

/// What the night ministry needs from the plane (`self.plane` in Python).
pub struct NightView<'a> {
    plane: &'a Plane,
    pt: Arc<PriorTable>,
    runner: Arc<SyncRunner<'static>>,
}

impl NightPlane for NightView<'_> {
    fn busy(&self) -> bool {
        self.plane.busy()
    }
    fn paused(&self) -> bool {
        self.plane.paused.load(Ordering::SeqCst)
    }
    fn backpressure(&self) -> Option<String> {
        self.plane.backpressure()
    }
    fn settings(&self) -> &Settings {
        &self.plane.settings
    }
    fn embedder(&self) -> Option<&dyn Embedder> {
        self.plane.embedder.as_deref()
    }
    fn lanes(&self) -> &Lanes {
        &self.plane.lanes
    }
    fn prior_table(&self) -> &PriorTable {
        &self.pt
    }
    fn runner(&self) -> Option<&crate::adapters::Runner<'_>> {
        Some(&*self.runner)
    }
}

/// `f"{type(e).__name__}: {e}"` with the Python exception names the daemon's clients know.
pub fn err_text(e: &Error) -> String {
    let name = match e {
        Error::Sql(_) => "OperationalError",
        Error::Json(_) => "JSONDecodeError",
        Error::Io(x) if x.kind() == std::io::ErrorKind::NotFound => "FileNotFoundError",
        Error::Io(x) if x.kind() == std::io::ErrorKind::TimedOut => "TimeoutError",
        Error::Io(_) => "OSError",
        Error::KeyNotFound(_) => "KeyError",
        Error::IllegalTransition(_) => "IllegalTransition",
        Error::Permission(_) => "PermissionError",
        Error::Value(_) => "ValueError",
        Error::Policy(_) => "PolicyViolation",
        Error::Workspace(_) => "WorkspaceError",
        Error::Validation(_) => "ValidationError",
        Error::Unavailable(_) => "OllayaUnavailable",
        Error::Cancelled(_) => "JobCancelled",
    };
    format!("{name}: {e}")
}

fn opt_str(b: &Value, k: &str) -> Option<String> {
    b.get(k).filter(|v| truthy(v)).map(crate::util::py_str)
}

/// `run_intent` keyword arguments from a submitted intent body.
fn opts_of(b: &Value) -> Opts {
    let flag = |k: &str| b.get(k).is_some_and(truthy);
    Opts {
        allow_write: flag("allow_write"), read_only: flag("read_only"), approve: flag("approve"),
        verify_cmds: b.get("verify").and_then(Value::as_array).map(|a| a.iter().map(crate::util::py_str).collect()).unwrap_or_default(),
        re_target: opt_str(b, "re_target"), re_basis: opt_str(b, "re_basis"), re_purpose: opt_str(b, "re_purpose"),
        frontier: flag("frontier"), decompose: flag("decompose"),
        follow_up_of: opt_str(b, "follow_up_of"), parent_mission_id: opt_str(b, "parent_mission_id"),
        artifact_refs: b.get("artifact_refs").and_then(Value::as_array).cloned().unwrap_or_default(),
        origin: opt_str(b, "origin"), project_how: opt_str(b, "project_how"), title: opt_str(b, "title"), summary: opt_str(b, "summary"), agent: opt_str(b, "agent"),
        intent_id: opt_str(b, "intent_id"), mission_id: opt_str(b, "mission_id"), ..Default::default()
    }
}

/// Start the daemon: bind, spawn the dispatcher and the background loops. `block`: serve until the plane stops.
pub fn serve(settings: &Settings, plane: Option<Arc<Plane>>, block: bool) -> Result<(http::Httpd, Arc<Plane>)> {
    let plane = match plane {
        Some(p) => p,
        None => Plane::new(settings.clone(), None, None, None)?,
    };
    let me = plane.clone();
    let httpd = http::serve(&settings.host, settings.port, Arc::new(move |req| routes::handle(&me, req)))?;
    plane.worker_started.store(true, Ordering::SeqCst);
    let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
        let _ = std::thread::Builder::new().name(name.into()).spawn(f);
    };
    let p = plane.clone();
    spawn("foreground-worker", Box::new(move || p.worker()));
    if !plane.has_run_override() { // an injected runner means a test harness: never touch real runtimes
        let (a, b, c, d) = (plane.clone(), plane.clone(), plane.clone(), plane.clone());
        spawn("discovery", Box::new(move || a.discovery_loop()));
        spawn("priors-refresh", Box::new(move || b.priors_loop()));
        spawn("titler", Box::new(move || c.titles_loop()));
        spawn("system-router", Box::new(move || d.system_loop()));
    }
    let conn = plane.conn()?;
    if db::get_config(&conn, "night.enabled")?.is_none_or(|v| truthy(&v)) {
        let p = plane.clone();
        spawn("night-ministry", Box::new(move || p.night_loop()));
    }
    db::record_event(&conn, "daemon.start", Some(&json!({"host": settings.host, "port": settings.port, "recovered": plane.recovered})), &Default::default(), true)?;
    if block {
        while !plane.is_stopping() {
            std::thread::sleep(Duration::from_millis(200));
        }
        httpd.shutdown();
    }
    Ok((httpd, plane))
}
