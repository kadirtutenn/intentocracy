//! Port of lanes.py: agent lanes: per-agent capacity shared by every concurrently running job (ADR-017).
//!
//! A job claims one slot of exactly the agent routing picked; routing itself is busy-aware. When no eligible agent
//! has a free slot the job waits here and is dispatched to whichever eligible agent frees first.
use crate::db;
use crate::error::Error;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Python `JobCancelled` / `SlotWait` plus the errors `do_route` or the config reads can raise.
#[derive(Debug)]
pub enum LaneError {
    /// `JobCancelled(job_id)`
    Cancelled(String),
    /// Raised by `do_route` when only agents it will not use are free: the job keeps waiting for a slot.
    SlotWait,
    Db(Error),
}
impl From<Error> for LaneError {
    fn from(e: Error) -> Self {
        LaneError::Db(e)
    }
}
impl From<LaneError> for Error {
    fn from(e: LaneError) -> Self {
        match e {
            LaneError::Db(e) => e,
            LaneError::Cancelled(j) => Error::Cancelled(j),
            LaneError::SlotWait => Error::Value("waiting for a slot".into()),
        }
    }
}
impl From<rusqlite::Error> for LaneError {
    fn from(e: rusqlite::Error) -> Self {
        LaneError::Db(e.into())
    }
}

/// free providers rate-limit bursts; one storm would open the whole runtime's circuit
pub const RUNTIME_CAPACITY: [(&str, i64); 1] = [("opencode", 4)];

fn as_int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

pub fn capacity(conn: &Connection, agent_id: &str) -> Result<i64, Error> {
    Ok(db::get_config(conn, "plane.agent_capacity")?.and_then(|c| c.get(agent_id).and_then(as_int)).unwrap_or(1))
}

/// Concurrent jobs per runtime (`plane.runtime_capacity` overrides; None = unlimited).
pub fn runtime_capacity(conn: &Connection, runtime: &str) -> Result<Option<i64>, Error> {
    if let Some(c) = db::get_config(conn, "plane.runtime_capacity")?.and_then(|c| c.get(runtime).and_then(as_int)) {
        return Ok(Some(c));
    }
    Ok(RUNTIME_CAPACITY.iter().find(|(r, _)| *r == runtime).map(|(_, c)| *c))
}

#[derive(Default)]
struct State {
    /// job_id -> agent_id it occupies
    held: HashMap<String, String>,
    /// jobs with no free eligible agent
    waiting: HashSet<String>,
}

#[derive(Default)]
pub struct Lanes {
    state: Mutex<State>,
    cond: Condvar,
}

fn runtime_of(agent_id: &str) -> &str {
    agent_id.split(':').next().unwrap_or(agent_id)
}

impl Lanes {
    pub fn new() -> Self {
        Self::default()
    }

    /// agent_id -> number of jobs holding it
    pub fn counts(&self) -> HashMap<String, usize> {
        let st = self.state.lock().unwrap();
        let mut out = HashMap::new();
        for a in st.held.values() {
            *out.entry(a.clone()).or_insert(0) += 1;
        }
        out
    }

    pub fn held(&self, job_id: &str) -> Option<String> {
        self.state.lock().unwrap().held.get(job_id).cloned()
    }

    pub fn waiting_count(&self) -> usize {
        self.state.lock().unwrap().waiting.len()
    }

    pub fn is_waiting(&self, job_id: &str) -> bool {
        self.state.lock().unwrap().waiting.contains(job_id)
    }

    pub fn release(&self, job_id: &str) {
        let mut st = self.state.lock().unwrap();
        st.held.remove(job_id);
        st.waiting.remove(job_id);
        self.cond.notify_all();
    }

    pub fn job<'a>(&'a self, job_id: &str, cancelled: impl Fn() -> bool + Send + Sync + 'a) -> JobLane<'a> {
        JobLane { lanes: self, job_id: job_id.to_string(), cancelled: Box::new(cancelled) }
    }

    /// Background work (replay, benchmark) on one fixed agent: waits for and holds that agent's slot until the guard drops.
    pub fn holding<'a>(&'a self, conn: &Connection, agent_id: &str, job_id: &str) -> Result<Holding<'a>, LaneError> {
        let lane = self.job(job_id, || false);
        let agent = agent_id.to_string();
        lane.route(conn, &[agent_id.to_string()], |_busy| Ok(Some(serde_json::json!({"selected_agent_id": agent}))))?;
        Ok(Holding { lanes: self, job_id: job_id.to_string() })
    }
}

/// Releases the slot on drop (Python's `finally: lane.release()`).
pub struct Holding<'a> {
    lanes: &'a Lanes,
    job_id: String,
}
impl Drop for Holding<'_> {
    fn drop(&mut self) {
        self.lanes.release(&self.job_id);
    }
}

pub struct JobLane<'a> {
    lanes: &'a Lanes,
    pub job_id: String,
    cancelled: Box<dyn Fn() -> bool + Send + Sync + 'a>,
}

impl JobLane<'_> {
    /// Run `do_route(busy_ids)` once at least one candidate has a free slot, and claim the chosen agent atomically.
    /// `do_route` returns the decision (an object with `selected_agent_id`), `Ok(None)` to keep waiting, or
    /// `Err(LaneError::SlotWait)`.
    /// ponytail: routing runs under the lanes lock (ms; a semantic tie-break may take longer) so choose+claim cannot race.
    pub fn route(&self, conn: &Connection, candidate_ids: &[String],
                 mut do_route: impl FnMut(&HashSet<String>) -> Result<Option<Value>, LaneError>) -> Result<Value, LaneError> {
        let ids = candidate_ids;
        let l = self.lanes;
        if !conn.is_autocommit() {
            conn.execute_batch("COMMIT")?; // never wait for a slot while holding sqlite's write lock: other jobs would hit "database is locked"
        }
        let mut st = l.state.lock().unwrap();
        st.held.remove(&self.job_id); // a retry re-routes: its own previous slot is not competition
        loop {
            if (self.cancelled)() {
                st.waiting.remove(&self.job_id);
                return Err(LaneError::Cancelled(self.job_id.clone()));
            }
            let mut load: HashMap<&str, i64> = HashMap::new();
            for a in st.held.values() {
                *load.entry(a.as_str()).or_insert(0) += 1;
            }
            let mut rt: HashMap<&str, i64> = HashMap::new();
            for (a, n) in &load {
                *rt.entry(runtime_of(a)).or_insert(0) += n;
            }
            let mut full: HashSet<&str> = HashSet::new();
            for (r, n) in &rt {
                if runtime_capacity(conn, r)?.is_some_and(|c| *n >= c) {
                    full.insert(r);
                }
            }
            let mut busy: HashSet<String> = HashSet::new();
            for a in ids {
                if load.get(a.as_str()).copied().unwrap_or(0) >= capacity(conn, a)? || full.contains(runtime_of(a)) {
                    busy.insert(a.clone());
                }
            }
            if busy.len() < ids.len() {
                let d = match do_route(&busy) {
                    Ok(d) => d,
                    Err(LaneError::SlotWait) => None,
                    Err(e) => return Err(e),
                };
                if let Some(d) = d {
                    let sel = d["selected_agent_id"].as_str().unwrap_or_default().to_string();
                    st.held.insert(self.job_id.clone(), sel);
                    st.waiting.remove(&self.job_id);
                    l.cond.notify_all();
                    return Ok(d);
                }
            }
            st.waiting.insert(self.job_id.clone());
            st = l.cond.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
        }
    }

    pub fn release(&self) {
        self.lanes.release(&self.job_id);
    }

    /// `lane.cancelled()`
    pub fn cancelled(&self) -> bool {
        (self.cancelled)()
    }

    /// The shared slot table (`lane.lanes`).
    pub fn lanes(&self) -> &Lanes {
        self.lanes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Instant;

    fn pick(busy: &HashSet<String>, cands: &[&str]) -> Result<Option<Value>, LaneError> {
        Ok(cands.iter().find(|c| !busy.contains(**c)).map(|c| json!({"selected_agent_id": c})))
    }
    fn wait_until(f: impl Fn() -> bool, secs: u64) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(secs) {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        f()
    }
    fn db_file(d: &tempfile::TempDir) -> String {
        d.path().join("l.db").to_string_lossy().into_owned()
    }

    #[test]
    fn background_work_holds_the_agent_slot() {
        let d = tempfile::tempdir().unwrap();
        let path = db_file(&d);
        let conn = db::connect(&path).unwrap();
        let lanes = Arc::new(Lanes::new());
        let got = Arc::new(StdMutex::new(Vec::new()));
        let guard = lanes.holding(&conn, "claude:default@haiku", "replay-1").unwrap();
        let (l2, g2, p2) = (lanes.clone(), got.clone(), path.clone());
        let t = std::thread::spawn(move || {
            let c = db::connect(&p2).unwrap();
            let r = l2.job("fg", || false).route(&c, &["claude:default@haiku".into()], |_| Ok(Some(json!({"selected_agent_id": "claude:default@haiku"})))).unwrap();
            g2.lock().unwrap().push(r);
        });
        std::thread::sleep(Duration::from_millis(800));
        assert!(!t.is_finished() && got.lock().unwrap().is_empty()); // a foreground job waits while a replay holds the only slot
        drop(guard);
        t.join().unwrap();
        assert_eq!(got.lock().unwrap().len(), 1);
        assert_eq!(lanes.counts(), HashMap::from([("claude:default@haiku".to_string(), 1)]));
    }

    #[test]
    fn runtime_capacity_caps_a_free_provider() {
        let d = tempfile::tempdir().unwrap();
        let path = db_file(&d);
        let conn = db::connect(&path).unwrap();
        db::set_config(&conn, "plane.runtime_capacity", &json!({"opencode": 1}), "t", "active").unwrap();
        let lanes = Arc::new(Lanes::new());
        let (a, b, c) = ("opencode:build@a", "opencode:build@b", "claude:default@haiku");
        lanes.job("j1", || false).route(&conn, &[a.into()], |busy| pick(busy, &[a])).unwrap();
        let r = lanes.job("j2", || false).route(&conn, &[b.into(), c.into()], |busy| pick(busy, &[b, c])).unwrap();
        assert_eq!(r["selected_agent_id"], c);
        let got = Arc::new(StdMutex::new(Vec::new()));
        let (l2, g2, p2) = (lanes.clone(), got.clone(), path);
        let t = std::thread::spawn(move || {
            let cn = db::connect(&p2).unwrap();
            let r = l2.job("j3", || false).route(&cn, &[b.into()], |busy| pick(busy, &[b])).unwrap();
            g2.lock().unwrap().push(r);
        });
        std::thread::sleep(Duration::from_millis(600));
        assert!(!t.is_finished() && got.lock().unwrap().is_empty()); // opencode is at its runtime cap although agent b itself is free
        lanes.release("j1");
        t.join().unwrap();
        assert_eq!(got.lock().unwrap()[0]["selected_agent_id"], b);
    }

    #[test]
    fn keeps_waiting_on_slotwait_and_cancel_raises() {
        let d = tempfile::tempdir().unwrap();
        let path = db_file(&d);
        let conn = db::connect(&path).unwrap();
        let lanes = Arc::new(Lanes::new());
        let (lead, bottom) = ("claude:default@opus", "agy:default@default");
        lanes.job("j1", || false).route(&conn, &[lead.into()], |_| Ok(Some(json!({"selected_agent_id": lead})))).unwrap();
        let calls = Arc::new(StdMutex::new(Vec::<HashSet<String>>::new()));
        let got = Arc::new(StdMutex::new(Vec::new()));
        let (l2, c2, g2, p2) = (lanes.clone(), calls.clone(), got.clone(), path);
        let t = std::thread::spawn(move || {
            let cn = db::connect(&p2).unwrap();
            let r = l2.job("j2", || false).route(&cn, &[lead.into(), bottom.into()], |busy| {
                c2.lock().unwrap().push(busy.clone());
                if busy.contains(lead) { Err(LaneError::SlotWait) } else { Ok(Some(json!({"selected_agent_id": lead}))) }
            });
            g2.lock().unwrap().push(r.unwrap());
        });
        assert!(wait_until(|| !calls.lock().unwrap().is_empty(), 3));
        std::thread::sleep(Duration::from_millis(300));
        assert!(got.lock().unwrap().is_empty() && calls.lock().unwrap()[0].contains(lead)); // waited instead of taking the free bottom agent
        assert!(lanes.is_waiting("j2"));
        lanes.release("j1");
        t.join().unwrap();
        assert_eq!(got.lock().unwrap()[0]["selected_agent_id"], lead);

        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        let cancel_lane = lanes.job("j9", move || f2.load(Ordering::SeqCst));
        flag.store(true, Ordering::SeqCst);
        assert!(matches!(cancel_lane.route(&conn, &[lead.into()], |_| Ok(None)), Err(LaneError::Cancelled(j)) if j == "j9"));
    }

    #[test]
    fn waiting_for_a_slot_releases_the_write_lock() {
        // a job that wrote rows and then waits for a busy agent must not hold sqlite's write lock meanwhile
        let d = tempfile::tempdir().unwrap();
        let path = db_file(&d);
        let conn = db::connect(&path).unwrap();
        let lanes = Arc::new(Lanes::new());
        let agent = "claude:default@opus";
        let guard = lanes.holding(&conn, agent, "planner-1").unwrap();
        let (l2, p2) = (lanes.clone(), path.clone());
        let t = std::thread::spawn(move || {
            let w = db::connect(&p2).unwrap();
            w.execute_batch("BEGIN").unwrap();
            w.execute("INSERT INTO events(event_id, ts, kind, payload) VALUES ('evt_wait', 'x', 'test', '{}')", []).unwrap();
            l2.job("planner-2", || false).route(&w, &[agent.into()], |_| Ok(Some(json!({"selected_agent_id": agent})))).unwrap();
        });
        std::thread::sleep(Duration::from_millis(500));
        assert!(!t.is_finished()); // still waiting for the slot
        let other = db::connect(&path).unwrap();
        other.busy_timeout(Duration::from_millis(500)).unwrap();
        other.execute("INSERT INTO events(event_id, ts, kind, payload) VALUES ('evt_other', 'x', 'test', '{}')", []).unwrap();
        drop(guard);
        t.join().unwrap();
    }

    #[test]
    fn capacity_defaults_and_overrides() {
        let c = crate::testutil::mem();
        assert_eq!(capacity(&c, "a:1").unwrap(), 1);
        assert_eq!(runtime_capacity(&c, "opencode").unwrap(), Some(4));
        assert_eq!(runtime_capacity(&c, "claude").unwrap(), None);
        db::set_config(&c, "plane.agent_capacity", &json!({"a:1": 3}), "t", "active").unwrap();
        db::set_config(&c, "plane.runtime_capacity", &json!({"claude": 2}), "t", "active").unwrap();
        assert_eq!(capacity(&c, "a:1").unwrap(), 3);
        assert_eq!(runtime_capacity(&c, "claude").unwrap(), Some(2));
        assert_eq!(runtime_capacity(&c, "opencode").unwrap(), Some(4));
    }
}
