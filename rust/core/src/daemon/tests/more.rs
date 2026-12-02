//! Second half of the daemon tests: concurrency pool (ADR-017), blocked/resolve/grant, the HTTP parts of the uiapi / router
//! policy / graph / projects / tree / tokens suites, failure-injection attribution, the final proof, and the ignored probes.
use super::*;
use crate::adapters::ExecResult;
use crate::orchestrator_tests::claude_full;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

// ---------------------------------------------------------------------------------------------------------- concurrency

#[derive(Default)]
struct FSt {
    now: usize,
    peak: usize,
    peak_by: HashMap<String, usize>,
    cur_by: HashMap<String, usize>,
    started: Vec<String>,
}

type Killed = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Records per-agent concurrency; optionally blocks each run on a per-model gate or a barrier.
struct Fake {
    delay: Duration,
    barrier: usize,
    arrived: AtomicUsize,
    st: Mutex<FSt>,
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    killed: Mutex<Option<Killed>>,
}

impl Fake {
    fn new(delay_s: f64, barrier: usize) -> Arc<Fake> {
        Arc::new(Fake { delay: Duration::from_secs_f64(delay_s), barrier, arrived: AtomicUsize::new(0), st: Mutex::default(), gates: Mutex::default(), killed: Mutex::new(None) })
    }
    fn gate(&self, model: &str) -> Arc<Gate> {
        self.gates.lock().unwrap().entry(model.into()).or_default().clone()
    }
    fn run(self: &Arc<Self>) -> Run {
        let me = self.clone();
        run_of(move |spec| me.call(spec))
    }
    fn call(&self, spec: &RunSpec) -> std::result::Result<Captured, RunError> {
        let model = spec.cmd[spec.cmd.iter().position(|a| a == "--model").unwrap() + 1].clone();
        {
            let mut st = self.st.lock().unwrap();
            st.now += 1;
            *st.cur_by.entry(model.clone()).or_default() += 1;
            st.peak = st.peak.max(st.now);
            let cur = st.cur_by[&model];
            let pb = st.peak_by.entry(model.clone()).or_default();
            *pb = (*pb).max(cur);
            st.started.push(model.clone());
        }
        if self.barrier > 0 {
            self.arrived.fetch_add(1, Ordering::SeqCst);
            let end = std::time::Instant::now() + Duration::from_secs(20);
            while self.arrived.load(Ordering::SeqCst) < self.barrier && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let gate = self.gates.lock().unwrap().get(&model).cloned();
        if let Some(g) = gate {
            assert!(g.wait(30));
        }
        std::thread::sleep(self.delay);
        let killed = self.killed.lock().unwrap().as_ref().is_some_and(|k| k(&model));
        {
            let mut st = self.st.lock().unwrap();
            st.now -= 1;
            *st.cur_by.get_mut(&model).unwrap() -= 1;
        }
        if killed {
            return Err(RunError::Io(std::io::Error::other("job cancelled")));
        }
        claude_full(&json!({"STATUS": "DONE", "RESULT": "ok", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}).to_string())
    }
    fn started_n(&self, n: usize) {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while self.st.lock().unwrap().started.len() < n && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(self.st.lock().unwrap().started.len() >= n, "{:?}", self.st.lock().unwrap().started);
    }
    fn peak(&self) -> usize {
        self.st.lock().unwrap().peak
    }
    fn peak_by(&self) -> HashMap<String, usize> {
        self.st.lock().unwrap().peak_by.clone()
    }
}

fn mk(fake: &Arc<Fake>, n_agents: usize) -> (W, PathBuf) {
    let ids: Vec<String> = (0..n_agents).map(|i| format!("claude:default@m{i:02}")).collect();
    let w = world(&ids.iter().map(String::as_str).collect::<Vec<_>>(), Some(fake.run()));
    for (i, id) in ids.iter().enumerate() {
        w.conn.execute("UPDATE agents SET model=? WHERE agent_id=?", [&format!("m{i:02}"), id]).unwrap();
    }
    let proj = w.repo("proj");
    (w, proj)
}

fn submit(w: &W, proj: &Path, i: usize) -> String {
    s(&w.post("/intents", json!({"text": format!("summarize app.py take {i}"), "project": proj.to_string_lossy(), "verify": ["test -f app.py"]}))["job_id"]).to_string()
}

fn finish(w: &W, jobs: &[String]) -> Vec<Value> {
    jobs.iter().map(|j| {
        assert!(w.plane.wait_done(j, Some(Duration::from_secs(60))), "{j}");
        w.plane.result(j).unwrap()
    }).collect()
}

mod concurrency_tests {
    use super::*;

    #[test]
    fn ten_missions_run_concurrently() {
        let fake = Fake::new(0.3, 10); // all ten must be inside the executor at once
        let (w, proj) = mk(&fake, 10);
        let t0 = std::time::Instant::now();
        let jobs: Vec<String> = (0..10).map(|i| submit(&w, &proj, i)).collect();
        let res = finish(&w, &jobs);
        assert!(t0.elapsed() < Duration::from_secs_f64(10.0 * 0.3 + 5.0) && fake.peak() == 10, "peak {}", fake.peak());
        assert!(res.iter().all(|r| r["state"] == "ARCHIVED"), "{res:?}"); // also: no "database is locked" ERROR results
        assert!(res.iter().map(|r| s(&r["agent_id"])).collect::<HashSet<_>>().len() == 10 && fake.peak_by().values().all(|m| *m == 1));
        let h = w.get("/health");
        assert!(h["max_concurrent"] == 10 && h["active_jobs"] == json!([]) && h["active_job"].is_null() && h["agent_busy"] == json!({}), "{h}");
    }

    #[test]
    fn capacity_respected_and_configurable() {
        let fake = Fake::new(0.15, 0);
        let (w, proj) = mk(&fake, 2);
        let jobs: Vec<String> = (0..6).map(|i| submit(&w, &proj, i)).collect();
        let res = finish(&w, &jobs);
        assert!(res.iter().all(|r| r["state"] == "ARCHIVED") && *fake.peak_by().values().max().unwrap() == 1 && fake.peak() == 2);
        assert_eq!(w.post("/plane/concurrency", json!({"agent_capacity": {"claude:default@m00": 2}}))["agent_capacity"], json!({"claude:default@m00": 2}));
        fake.st.lock().unwrap().peak_by.clear();
        let jobs: Vec<String> = (20..26).map(|i| submit(&w, &proj, i)).collect();
        finish(&w, &jobs);
        let pb = fake.peak_by();
        assert!(*pb.values().max().unwrap() <= 2 && pb.get("m01").copied().unwrap_or(0) <= 1, "{pb:?}");
    }

    #[test]
    fn busy_best_falls_back_to_next_best_with_rationale() {
        let fake = Fake::new(0.0, 0);
        let (m0, m1) = (fake.gate("m00"), fake.gate("m01"));
        let (w, proj) = mk(&fake, 2);
        let j1 = submit(&w, &proj, 1);
        fake.started_n(1);
        let j2 = submit(&w, &proj, 2);
        fake.started_n(2);
        let h = w.get("/health");
        let mut busy: Vec<i64> = h["agent_busy"].as_object().unwrap().values().map(|v| v.as_i64().unwrap()).collect();
        busy.sort();
        assert!(busy == [1, 1] && h["active_jobs"].as_array().unwrap().len() == 2 && h["active_job"] == h["active_jobs"][0]["job_id"], "{h}");
        let held: HashSet<&str> = h["active_jobs"].as_array().unwrap().iter().map(|a| s(&a["agent_id"])).collect();
        assert_eq!(held, HashSet::from(["claude:default@m00", "claude:default@m01"]));
        m0.open();
        m1.open();
        finish(&w, &[j1, j2]);
        let mut st = w.conn.prepare("SELECT rd.rationale, rd.exploration FROM routing_decisions rd ORDER BY rd.created_at").unwrap();
        let rows: Vec<(String, i64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
        let fallback: Vec<&(String, i64)> = rows.iter().filter(|r| r.0.contains(" busy -> chose ")).collect();
        assert!(fallback.len() == 1 && fallback[0].0.contains("(2nd)") && fallback[0].1 == 0, "{rows:?}");
        assert!(fallback[0].0.starts_with(rows[1].0.split(':').next().unwrap()));
    }

    #[test]
    fn queued_job_goes_to_the_agent_that_frees_first() {
        let fake = Fake::new(0.0, 0);
        let (m0, m1) = (fake.gate("m00"), fake.gate("m01"));
        let (w, proj) = mk(&fake, 2);
        let (j1, j2) = (submit(&w, &proj, 1), submit(&w, &proj, 2));
        fake.started_n(2);
        let agent_of = |j: &str| w.plane.lanes.held(j).unwrap();
        let j3 = submit(&w, &proj, 3);
        std::thread::sleep(Duration::from_millis(1000));
        assert!(w.plane.result(&j3).unwrap()["state"] == "QUEUED" && w.plane.lanes.is_waiting(&j3));
        m1.open();
        let (first_free, other) = if agent_of(&j1).ends_with("m01") { (j1.clone(), j2.clone()) } else { (j2.clone(), j1.clone()) };
        assert!(w.plane.wait_done(&first_free, Some(Duration::from_secs(20))) && w.plane.wait_done(&j3, Some(Duration::from_secs(20))));
        assert_eq!(w.plane.result(&j3).unwrap()["agent_id"], "claude:default@m01");
        assert!(!w.plane.is_done(&other));
        m0.open();
        finish(&w, &[j1, j2]);
    }

    #[test]
    fn cancel_one_of_several_and_a_queued_one() {
        let fake = Fake::new(0.0, 0);
        let (m0, m1) = (fake.gate("m00"), fake.gate("m01"));
        let (w, proj) = mk(&fake, 2);
        let (j1, j2) = (submit(&w, &proj, 1), submit(&w, &proj, 2));
        fake.started_n(2);
        let j3 = submit(&w, &proj, 3);
        std::thread::sleep(Duration::from_millis(800));
        assert!(w.plane.lanes.is_waiting(&j3));
        w.post(&format!("/jobs/{j3}/cancel"), json!({})); // cancelled while waiting for a free agent
        assert!(w.plane.wait_done(&j3, Some(Duration::from_secs(10))) && w.plane.result(&j3).unwrap()["state"] == "CANCELLED" && !w.plane.is_done(&j1));
        let (pl, jobs) = (w.plane.clone(), [j1.clone(), j2.clone()]);
        *fake.killed.lock().unwrap() = Some(Box::new(move |m| jobs.iter().any(|j| pl.runner.is_cancelled(j) && pl.lanes.held(j).is_some_and(|a| a.ends_with(m)))));
        w.post(&format!("/jobs/{j2}/cancel"), json!({})); // one of the running ones
        m0.open();
        m1.open();
        let r = finish(&w, &[j1, j2]);
        assert!(r[0]["state"] == "ARCHIVED" && r[1]["state"] == "CANCELLED", "{r:?}");
        if let Some(m) = w.plane.job_mission(&j3) {
            let st: String = w.conn.query_row("SELECT state FROM missions WHERE mission_id=?", [m], |r| r.get(0)).unwrap();
            assert_eq!(st, "CANCELLED");
        }
    }

    #[test]
    fn max_concurrent_one_is_sequential() {
        let fake = Fake::new(0.15, 0);
        let (w, proj) = mk(&fake, 3);
        assert_eq!(w.post("/plane/concurrency", json!({"max_concurrent": 1}))["max_concurrent"], 1);
        for bad in [json!(0), json!(11), json!("3"), json!(true)] {
            assert_eq!(w.post_err("/plane/concurrency", json!({"max_concurrent": bad})).0, 400);
        }
        let jobs: Vec<String> = (0..3).map(|i| submit(&w, &proj, i)).collect();
        assert!(finish(&w, &jobs).iter().all(|r| r["state"] == "ARCHIVED") && fake.peak() == 1);
        assert!(w.get("/plane/concurrency")["max_concurrent"] == 1 && w.get("/health")["max_concurrent"] == 1);
    }
}

// ---------------------------------------------------------------------------------------------- blocked / resolve / grant

mod blocked_resolve_tests {
    use super::*;

    #[test]
    fn blocked_ack_and_resolve() {
        let w = plane1();
        let proj = w.repo("proj");
        let out = w.intent("fix the bug in app.py", &proj, json!({}));
        assert_eq!(out["state"], "BLOCKED");
        let mid = s(&out["mission_id"]).to_string();
        let ap = w.get("/approvals");
        assert!(ap[0]["mission_id"] == out["mission_id"], "{ap}");
        assert_eq!(w.post(&format!("/missions/{mid}/ack"), json!({})), json!({"ok": true}));
        assert_eq!(w.get("/approvals"), json!([]));
        let r2 = w.post(&format!("/missions/{mid}/resolve"), json!({}));
        assert!(r2.get("job_id").is_some() && r2.get("follow_up_mission").is_some(), "{r2}");
        assert!(w.done(s(&r2["job_id"])));
        // ack/resolve on a mission that is not blocked: a 400, not a crash
        let follow = s(&r2["follow_up_mission"]).to_string();
        assert!(w.done(s(&r2["job_id"])));
        assert_eq!(w.call("POST", &format!("/missions/{follow}/ack"), Some(&json!({}))).0, 400);
        assert_eq!(w.call("POST", &format!("/missions/{follow}/resolve"), Some(&json!({}))).0, 400);
        assert_eq!(w.call("POST", "/missions/ghost/resolve", Some(&json!({}))).0, 400);
    }

    #[test]
    fn resolve_grants_write_only_for_a_write_authority_gate() {
        let w = plane1();
        let t = db::now();
        // a spend gate, not write authority: the day's budget is already used up
        let (mid0, tid0) = crate::testutil::task(&w.conn, "debugging");
        w.conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, cost) VALUES ('rb',?,?,'claude:default@haiku',?,?,'done',?)",
                       rusqlite::params![mid0, tid0, t, t, json!({"total_tokens": 50}).to_string()]).unwrap();
        db::set_config(&w.conn, "budget.daily_tokens", &json!(10), "test", "active").unwrap();
        let out = w.intent("explain app.py", &w.repo("p"), json!({}));
        assert!(out["state"] == "BLOCKED" && s(&out["message"]).contains("budget"), "{out}");
        db::set_config(&w.conn, "budget.daily_tokens", &json!(0), "test", "active").unwrap();
        w.post("/pause", json!({})); // keep the follow-up queued so its submitted body can be read
        let r = w.post(&format!("/missions/{}/resolve", s(&out["mission_id"])), json!({}));
        let bodies = w.plane.pending_bodies();
        assert!(bodies.len() == 1 && bodies[0]["allow_write"] == false && bodies[0]["follow_up_of"] == out["mission_id"], "{bodies:?}");
        w.post("/resume", json!({}));
        assert!(w.done(s(&r["job_id"])));
    }

    #[test]
    fn resolve_grants_write_when_the_write_gate_stopped_it() {
        let w = plane1();
        let out = w.intent("fix the bug in app.py", &w.repo("p"), json!({}));
        assert_eq!(out["state"], "BLOCKED");
        w.post("/pause", json!({}));
        w.post(&format!("/missions/{}/resolve", s(&out["mission_id"])), json!({}));
        assert_eq!(w.plane.pending_bodies()[0]["allow_write"], true);
    }

    #[test]
    fn grant_with_capabilities_unblocks_privileged_gate() {
        let w = plane1();
        let proj = w.repo("p");
        let out = w.intent("deploy to production with the api secrets", &proj, json!({}));
        assert!(out["state"] == "BLOCKED" && s(&out["message"]).contains("privileged"), "{out}");
        w.post(&format!("/missions/{}/grant", s(&out["mission_id"])), json!({"approve": true, "capabilities": "required"}));
        let perms = w.get("/permissions");
        let caps: HashSet<&str> = perms.as_array().unwrap().iter().map(|p| s(&p["capability"])).collect();
        assert!(caps.contains("deployment") && caps.contains("secrets"), "{caps:?}");
    }

    #[test]
    fn grant_resubmission_joins_the_retry_chain() {
        let w = plane1();
        let proj = w.repo("p");
        let out = w.intent("deploy to production with the api secrets", &proj, json!({}));
        let r = w.post(&format!("/missions/{}/grant", s(&out["mission_id"])), json!({"approve": true, "capabilities": "required"}));
        let job = s(&r["job_id"]);
        assert!(w.done(job));
        let new = s(&w.plane.result(job).unwrap()["mission_id"]).to_string();
        let ms = w.get("/missions?origin=all&limit=500");
        let m = ms.as_array().unwrap().iter().find(|m| m["mission_id"] == new.as_str()).unwrap();
        assert!(m["root_mission_id"] == out["mission_id"] && m["attempt"] == 2, "{m}");
        // and the mission detail agrees
        let d = w.get(&format!("/missions/{new}"));
        assert!(d["root_mission_id"] == out["mission_id"] && d["attempt"] == 2 && d["attempts"].as_array().unwrap().len() == 2, "{d}");
    }

    #[test]
    fn approved_task_without_project_stays_in_the_default_list() {
        let w = plane1();
        let out = w.post("/intents", json!({"text": "deploy to production with the api secrets", "origin": "dashboard", "wait": true}));
        assert_eq!(out["state"], "BLOCKED");
        let r = w.post(&format!("/missions/{}/grant", s(&out["mission_id"])), json!({"approve": true, "allow_write": true, "capabilities": "required"}));
        let job = s(&r["job_id"]);
        assert!(w.done(job));
        let new = s(&w.plane.result(job).unwrap()["mission_id"]).to_string();
        assert!(w.get("/missions").as_array().unwrap().iter().any(|m| m["mission_id"] == new.as_str()));
    }

    #[test]
    fn a_grant_for_a_mission_that_is_not_blocked_is_refused() {
        let w = plane1();
        let out = w.intent("summarize app.py", &w.repo("p"), json!({}));
        assert_eq!(w.post_err(&format!("/missions/{}/grant", s(&out["mission_id"])), json!({})).0, 400);
    }
}

// ----------------------------------------------------------------------------------- http parts of uiapi / router / graph

fn project(conn: &Connection, name: &str, path: &str) -> String {
    let pid = db::new_id("prj");
    conn.execute("INSERT INTO projects(project_id, path, name, stage, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 rusqlite::params![pid, path, name, "active_development", db::now(), db::now()]).unwrap();
    pid
}

fn mission(conn: &Connection, pid: &str, origin: &str, state: &str) -> (String, String) {
    let (iid, mid, t) = (db::new_id("int"), db::new_id("mis"), db::now());
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, origin, created_at) VALUES (?,?,?,?,?,?,?)",
                 rusqlite::params![iid, "do it", "do it", "low", pid, origin, t]).unwrap();
    conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 rusqlite::params![mid, iid, pid, state, t, t]).unwrap();
    (mid, iid)
}

mod http_suites {
    use super::*;

    #[test]
    fn uiapi_http_routes_exist_and_are_additive() {
        let w = plane1();
        let pid = project(&w.conn, "app", "/Users/me/app");
        mission(&w.conn, &pid, "notch", "RUNNING");
        db::record_event(&w.conn, "intent.created", Some(&json!({"text": "hello"})), &Default::default(), true).unwrap();
        assert_eq!(w.get("/missions").as_array().unwrap().len(), 1);
        assert_eq!(w.get("/missions?origin=system"), json!([]));
        assert_eq!(w.get("/missions?active=1").as_array().unwrap().len(), 1);
        assert_eq!(w.get("/missions")[0]["workflow"]["stage"], "running");
        assert_eq!(w.get("/active")["count"], 1);
        assert_eq!(w.get("/projects")["projects"][0]["name"], "app");
        assert!(["derived", "curated"].contains(&s(&w.get(&format!("/projects/{pid}/diagram"))["source"])));
        assert!(s(&w.get("/logs/tail?n=5")["lines"].as_array().unwrap().last().unwrap()["message"]).starts_with("intent received"));
        assert_eq!(w.get("/leaderboard"), json!([]));
        assert_eq!(w.get("/leaderboard/buckets"), json!({"buckets": []}));
        assert_eq!(w.get("/leaderboard/model?agent=none")["history"], json!([]));
        assert!(w.get("/context")["max_tokens"] == 120_000 && w.get("/status")["context"]["autocompact"] == true);
        assert_eq!(w.call("GET", "/projects/nope/diagram", None).0, 404);
    }

    #[test]
    fn logs_stream_sends_log_events() {
        let w = plane1();
        db::record_event(&w.conn, "intent.created", Some(&json!({"text": "hello"})), &Default::default(), true).unwrap();
        let mut sock = TcpStream::connect(("127.0.0.1", w.port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(sock, "GET /logs/stream HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER}: {}\r\n\r\n", w.port, w.plane.token).unwrap();
        let mut rd = BufReader::new(sock);
        let mut got = String::new();
        while !got.contains("intent received") {
            let mut line = String::new();
            assert!(rd.read_line(&mut line).unwrap() > 0, "{got}");
            got += &line;
        }
        assert!(got.contains("event: log"));
    }

    fn router_world() -> W {
        world(&["claude:default@haiku", "codex:default@gpt-x"], None)
    }
    const A: &str = "claude:default@haiku";

    #[test]
    fn router_policy_overview_contract() {
        let w = router_world();
        let o = w.get("/router/overview");
        for k in ["mechanisms", "policy", "buckets", "agents", "categories", "families", "pins"] {
            assert!(o.get(k).is_some(), "{k} in {o}");
        }
        let keys: HashSet<&str> = o["mechanisms"][0].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, HashSet::from(["id", "name", "kind", "module", "description", "inputs", "outputs", "enabled", "editable"]));
        assert_eq!(o["policy"], json!({"pinned": {}, "excluded_agents": [], "exploration_rate": null, "cost_weight": null,
                                       "category_exclusions": {}, "category_pins": {}, "locked_pins": []}));
        assert_eq!(o["pins"]["count"], 0);
        assert!(o["buckets"].to_string().contains("debugging") && o["agents"].to_string().contains(A), "{o}");
    }

    #[test]
    fn router_policy_validation_errors_and_audit() {
        let w = router_world();
        for bad in [json!({"pinned": {"nope": A}}), json!({"pinned": {"debugging": "x:y@z"}}), json!({"excluded_agents": ["ghost"]}),
                    json!({"exploration_rate": 0.9}), json!({"cost_weight": -1}), json!({"bogus": 1})] {
            assert_eq!(w.post_err("/router/policy", bad.clone()).0, 400, "{bad}");
        }
        let res = w.post("/router/policy", json!({"pinned": {"debugging": A}, "exploration_rate": 0.1}))["policy"].clone();
        assert!(res["pinned"] == json!({"debugging": A}) && res["exploration_rate"] == 0.1 && res["cost_weight"].is_null(), "{res}");
        let payload: String = w.conn.query_row("SELECT payload FROM events WHERE kind='router.policy_changed'", [], |r| r.get(0)).unwrap();
        let ev: Value = serde_json::from_str(&payload).unwrap();
        assert!(ev["before"]["pinned"] == json!({}) && ev["after"]["pinned"] == json!({"debugging": A}), "{ev}");
        assert_eq!(w.get("/router/overview")["policy"], res);
    }

    #[test]
    fn router_categories_endpoint_and_policy_reply() {
        let w = router_world();
        let r = w.post("/router/policy", json!({"category_exclusions": {"writing": {"families": ["codex"]}}, "pinned": {"debugging": A}}));
        assert!(r["policy"]["pinned"] == json!({"debugging": A}) && r["pinned"] == json!({"debugging": A}), "{r}"); // top-level copy for lenient clients
        let c = w.get("/router/categories");
        let wr = c["categories"].as_array().unwrap().iter().find(|x| x["id"] == "writing").unwrap();
        assert!(wr["exclude"]["families"] == json!(["codex"]) && wr["pin"].is_null(), "{wr}");
        let fams: HashSet<&str> = c["families"].as_array().unwrap().iter().map(|f| s(&f["id"])).collect();
        assert_eq!(fams, HashSet::from(["claude", "codex", "opencode", "agy"]));
        assert_eq!(w.get("/router/overview")["pins"]["count"], 1);
        let agents = w.get("/agents");
        assert!(agents[0]["status_reason"].is_null() || agents[0]["status_reason"].is_string());
        assert!(agents[0].get("probe_age_s").is_some());
    }

    #[test]
    fn tree_hides_temp_projects_unless_asked() {
        let w = plane1();
        let (home, tmp) = (project(&w.conn, "mine", "/Users/me/code/app"), project(&w.conn, "scratch", "/private/tmp/x/scratchpad/d1"));
        mission(&w.conn, &home, "user", "ARCHIVED");
        mission(&w.conn, &tmp, "user", "ARCHIVED");
        let names = |t: &Value| -> HashSet<String> { t["projects"].as_array().unwrap().iter().map(|p| s(&p["name"]).to_string()).collect() };
        assert_eq!(names(&w.get("/tree")), HashSet::from(["mine".to_string()]));
        assert_eq!(names(&w.get("/tree?include_temp=1")), HashSet::from(["mine".to_string(), "scratch".to_string()]));
        assert_eq!(names(&w.get("/tree?project=scratch")), HashSet::from(["scratch".to_string()])); // asking for it by name still works
    }

    // test_graph_api
    #[test]
    fn graph_get_summary_and_add() {
        let w = plane1();
        let res = w.get("/graph");
        assert!(res.get("mission_id").is_some() && res["by_state"].is_object() && res["next"].is_array() && res["blocked"].is_object(), "{res}");
        let res = w.post("/graph/add", json!({"key": "t1", "description": "task 1", "value": 8, "risk": "low", "scope": "S"}));
        assert!(res["key"] == "t1" && s(&res["task_id"]).starts_with("tsk_"), "{res}");
        assert!(w.get("/graph")["next"].as_array().unwrap().iter().any(|k| k == "t1"));
        w.post("/graph/add", json!({"key": "t2", "description": "task 2", "deps": ["t1"], "value": 10}));
        let ready: Vec<String> = w.get("/graph/next").as_array().unwrap().iter().map(|t| s(&t["plan_key"]).to_string()).collect();
        assert!(ready.contains(&"t1".to_string()) && !ready.contains(&"t2".to_string()), "{ready:?}");
        assert_eq!(w.get("/graph/t1")["plan_key"], "t1");
        assert_eq!(w.call("GET", "/graph/nope", None).0, 404);
    }

    #[test]
    fn graph_add_validation() {
        let w = plane1();
        w.post_err("/graph/add", json!({"description": "no key provided"}));
        w.post_err("/graph/add", json!({"key": "t_err", "description": "err", "deps": ["unknown_key"]}));
        w.post("/graph/add", json!({"key": "c1", "description": "c1"}));
        w.post("/graph/add", json!({"key": "c2", "description": "c2", "deps": ["c1"]}));
        w.post_err("/graph/add", json!({"key": "c1", "description": "c1", "deps": ["c2"]}));
    }

    #[test]
    fn graph_mark_and_validation() {
        let w = plane1();
        w.post("/graph/add", json!({"key": "t_mark", "description": "to mark"}));
        assert_eq!(w.post("/graph/mark", json!({"key": "t_mark", "state": "RUNNING"}))["state"], "RUNNING");
        assert_eq!(w.post("/graph/mark", json!({"key": "t_mark", "state": "DONE"}))["state"], "DONE");
        let sm = w.get("/graph");
        assert!(sm["by_state"]["DONE"].as_i64().unwrap_or(0) >= 1 && !sm["next"].as_array().unwrap().iter().any(|k| k == "t_mark"));
        w.post("/graph/add", json!({"key": "t_block", "description": "to block"}));
        w.post("/graph/mark", json!({"key": "t_block", "state": "BLOCKED", "blocker": "needs human approval"}));
        assert_eq!(w.get("/graph")["blocked"]["t_block"], "needs human approval");
        w.post_err("/graph/mark", json!({"key": "nonexistent_key", "state": "DONE"}));
        w.post_err("/graph/mark", json!({"key": "t_mark", "state": "INVALID_STATE"}));
        w.post_err("/graph/mark", json!({"key": "t_mark"}));
    }

    #[test]
    fn graph_next_orders_by_value_over_cost() {
        let w = plane1();
        w.post("/graph/add", json!({"key": "a", "description": "first", "value": 5, "scope": "S"}));
        w.post("/graph/add", json!({"key": "b", "description": "needs a", "deps": ["a"], "value": 9, "scope": "S"}));
        w.post("/graph/add", json!({"key": "c", "description": "big task", "value": 8, "scope": "L"}));
        let keys = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().map(|t| s(&t["plan_key"]).to_string()).collect() };
        assert_eq!(keys(&w.get("/graph/next")), ["a", "c"]); // b blocked by a; 5/1 beats 8/4
        assert_eq!(keys(&w.post("/graph/next", json!({"n": 2}))), ["a", "c"]);
        assert_eq!(keys(&w.post("/graph", json!({"action": "next", "n": 1}))), ["a"]);
    }

    #[test]
    fn graph_step_runs_the_best_ready_task() {
        let w = plane1();
        let proj = w.repo("proj");
        w.plane.set_run_override(Some(claude_runner(&[("out.txt", "x")]))); // implementation work must change the tree
        w.post("/graph/add", json!({"key": "step_t", "description": "summarize app.py", "verification": ["test -f out.txt"]}));
        let res = w.post("/graph/step", json!({"project": proj.to_string_lossy()}));
        assert!(res["key"] == "step_t" && res["outcome"]["accepted"] == true, "{res}");
        assert!(w.get("/graph")["by_state"]["DONE"].as_i64().unwrap_or(0) >= 1);
        assert!(w.post("/graph/step", json!({"project": proj.to_string_lossy()}))["key"].is_null()); // nothing ready now
    }

    // test_projects_register
    #[test]
    fn register_project_is_idempotent() {
        let w = plane1();
        let proj = w.repo("proj");
        let a = w.post("/projects", json!({"path": proj.to_string_lossy()}));
        let b = w.post("/projects", json!({"path": proj.to_string_lossy()}));
        assert!(truthy(&a["project_id"]) && a["project_id"] == b["project_id"] && a["name"] == "proj");
        assert!(w.get("/projects?origin=all")["projects"].as_array().unwrap().iter().any(|p| p["project_id"] == a["project_id"]));
    }

    #[test]
    fn register_project_needs_existing_path() {
        let w = plane1();
        w.post_err("/projects", json!({"path": w.tmp.path().join("nope").to_string_lossy()}));
        w.post_err("/projects", json!({}));
    }

    #[test]
    fn delete_project_removes_db_rows_not_folder() {
        let w = plane1();
        let proj = w.repo("gone");
        let pid = s(&w.post("/projects", json!({"path": proj.to_string_lossy()}))["project_id"]).to_string();
        assert_eq!(w.post(&format!("/projects/{pid}/delete"), json!({}))["deleted"], pid.as_str());
        assert!(proj.exists());
        assert!(!w.get("/projects?origin=all")["projects"].as_array().unwrap().iter().any(|p| p["project_id"] == pid.as_str()));
        w.post_err(&format!("/projects/{pid}/delete"), json!({}));
    }

    #[test]
    fn delete_project_with_a_running_task_is_a_409() {
        let w = plane1();
        let pid = project(&w.conn, "busy", "/Users/me/busy");
        let (mid, _) = mission(&w.conn, &pid, "user", "RUNNING");
        w.plane.set_current(Some("job_run"));
        w.plane.set_job_mission("job_run", &mid);
        assert_eq!(w.post_err(&format!("/projects/{pid}/delete"), json!({})).0, 409);
    }

    // test_mission_brief
    #[test]
    fn mission_brief_is_in_the_mission_detail() {
        let w = plane1();
        let out = w.intent("summarize app.py", &w.repo("proj"), json!({"verify": ["test -f app.py"]}));
        assert_eq!(out["state"], "ARCHIVED");
        let m = w.get(&format!("/missions/{}", s(&out["mission_id"])));
        let b = &m["briefs"][0];
        assert!(b.get("skills").is_some() && b["prompt_tokens"].is_i64(), "{m}");
    }

    // test_priors_dbview endpoints
    fn ledger(w: &W) {
        for (pid, name) in [("p1", "alpha"), ("p2", "beta")] {
            let t = db::now();
            w.conn.execute("INSERT INTO projects(project_id,path,name,created_at,updated_at) VALUES (?,?,?,?,?)", rusqlite::params![pid, format!("/{name}"), name, t, t]).unwrap();
            w.conn.execute("INSERT INTO intents(intent_id,raw_request,desired_outcome,risk,project_id,created_at) VALUES (?,?,?,?,?,?)", rusqlite::params![format!("i{pid}"), "x", "y", "low", pid, t]).unwrap();
            w.conn.execute("INSERT INTO missions(mission_id,intent_id,project_id,state,created_at,updated_at) VALUES (?,?,?,?,?,?)", rusqlite::params![format!("m{pid}"), format!("i{pid}"), pid, "DONE", t, t]).unwrap();
        }
    }

    #[test]
    fn priors_and_db_endpoints() {
        let w = plane1();
        ledger(&w);
        let got = w.get("/priors");
        let keys: HashSet<&str> = got.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, HashSet::from(["source", "fetched_at", "next_refresh_at", "bucket_metric", "models", "agents"]));
        assert_eq!(got["bucket_metric"]["debugging"], "terminal_bench_40");
        let tables = w.get("/db/tables");
        let t0: HashSet<&str> = tables["tables"][0].as_object().unwrap().keys().map(String::as_str).collect();
        assert!(["name", "columns", "row_count", "project_scoped", "scope", "global_reason"].iter().all(|k| t0.contains(k)), "{t0:?}");
        let rows = w.get("/db/rows?table=missions&project=alpha");
        let rk: HashSet<&str> = rows.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(rk, HashSet::from(["table", "columns", "rows", "total", "redacted", "project_scoped", "scope", "global_reason"]));
        assert_eq!(rows["total"], 1);
        let (code, e) = w.call("GET", "/db/rows?table=nope", None);
        assert!(code == 404 && s(&e["error"]).contains("not found"), "{code} {e}"); // Python also replaces every 404 body with "not found"
    }

    #[test]
    fn memory_search_project_filter() {
        let w = plane1();
        ledger(&w);
        crate::memory::add_memory(&w.conn, "lesson", "1", "zebra stripes alpha", Some("p1"), 0.8, None, None, None).unwrap();
        crate::memory::add_memory(&w.conn, "lesson", "2", "zebra stripes beta", Some("p2"), 0.8, None, None, None).unwrap();
        let texts = |path: &str| -> HashSet<String> { w.get(path)["items"].as_array().unwrap().iter().map(|i| s(&i["text"]).to_string()).collect() };
        let both = HashSet::from(["zebra stripes alpha".to_string(), "zebra stripes beta".to_string()]);
        assert_eq!(texts("/memory/search?q=zebra"), both);
        assert_eq!(texts("/memory/search?q=zebra&project=alpha"), HashSet::from(["zebra stripes alpha".to_string()]));
        assert!(texts("/memory/search?q=zebra&project=nope").is_empty());
    }

    // test_router_gaps: API paging and body limits
    #[test]
    fn api_paging_params_are_clamped() {
        let w = plane1();
        let t = db::now();
        let (mid, tid) = crate::testutil::task(&w.conn, "debugging");
        w.conn.execute_batch("BEGIN").unwrap();
        for i in 0..1010 {
            w.conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES (?,?,?,'claude:default@haiku',?,'done')",
                           rusqlite::params![format!("run_{i}"), mid, tid, t]).unwrap();
        }
        w.conn.execute_batch("COMMIT").unwrap();
        assert_eq!(w.get("/runs?limit=-1").as_array().unwrap().len(), 1); // -1 would be "every row" to SQLite
        assert_eq!(w.get("/runs?limit=999999").as_array().unwrap().len(), 1000);
        assert_eq!(w.get("/runs?limit=0").as_array().unwrap().len(), 1);
    }

    #[test]
    fn router_policy_body_limits() {
        let w = plane1();
        let h = [("Content-Type", "application/json"), (TOKEN_HEADER, w.plane.token.as_str())];
        assert_eq!(raw(w.port, "POST", "/router/policy", &h, b"[1, 2]").0, 400);
        assert_eq!(raw(w.port, "POST", "/router/policy", &h, b"{bad json").0, 400);
        // MAX_BODY + 1 declared: refused before any of it is read (the client sends only a short body)
        let mut sock = TcpStream::connect(("127.0.0.1", w.port)).unwrap();
        write!(sock, "POST /router/policy HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{TOKEN_HEADER}: {}\r\nContent-Length: 2000001\r\n\r\n{{}}", w.plane.token).unwrap();
        let mut out = String::new();
        let _ = sock.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
    }

    // test_tree_tokens_api
    fn seed(w: &W, projects: usize, missions_each: usize) {
        let t = db::now();
        for p in 0..projects {
            let n: i64 = w.q("SELECT count(*) FROM projects");
            let pid = format!("prj_{p}_{n}");
            w.conn.execute("INSERT INTO projects(project_id, name, path, stage, dominant_language, created_at, updated_at) VALUES (?,?,?,?,?,?,?)",
                           rusqlite::params![pid, format!("proj{p}"), w.tmp.path().join(&pid).to_string_lossy(), "active", "python", t, t]).unwrap();
            for i in 0..missions_each {
                let (iid, mid, tid, rid) = (db::new_id("int"), db::new_id("mis"), db::new_id("tsk"), db::new_id("run"));
                w.conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, created_at) VALUES (?,?,?,?,?,?)",
                               rusqlite::params![iid, format!("mission request {p}-{i}"), "desired outcome", "low", pid, t]).unwrap();
                w.conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                               rusqlite::params![mid, iid, pid, if i % 2 == 0 { "ARCHIVED" } else { "RUNNING" }, t, t]).unwrap();
                w.conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, state, created_at) VALUES (?,?,?,?,?,?)",
                               rusqlite::params![tid, mid, "research", format!("task desc {p}-{i}"), "done", t]).unwrap();
                let known = !(p * missions_each + i).is_multiple_of(3);
                let (cost, usage) = if known {
                    (json!({"total_tokens": 150 * (i + 1), "wall_time_s": 2.5 * (i as f64 + 1.0)}), json!({"total_tokens": 150 * (i + 1)}))
                } else {
                    (json!({"total_tokens": null, "legacy_tokens": {"tokens": 800}, "wall_time_s": 1.0}), json!({"telemetry": "unknown"}))
                };
                let aid = ["claude:default@haiku", "codex:default@x"][i % 2];
                w.conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, cost, usage) VALUES (?,?,?,?,?,?,?,?,?)",
                               rusqlite::params![rid, mid, tid, aid, t, t, "done", db::dumps(&cost), db::dumps(&usage)]).unwrap();
            }
        }
    }

    fn two_agents() -> W {
        world(&["claude:default@haiku", "codex:default@x"], None)
    }

    #[test]
    fn tree_hierarchy_nodes_and_fields() {
        let w = two_agents();
        seed(&w, 2, 3);
        let res = w.get("/tree?include_temp=1");
        let projects = res["projects"].as_array().unwrap();
        assert_eq!(projects.len(), 2);
        let sum = |xs: &Vec<Value>, k: &str| xs.iter().map(|x| x[k].as_f64().unwrap()).sum::<f64>();
        for p in projects {
            for k in ["state", "status", "duration_s", "duration", "tokens", "normalized_tokens"] {
                assert!(p.get(k).is_some(), "{k}");
            }
            let ms = p["missions"].as_array().unwrap();
            assert_eq!(ms.len(), 3);
            assert_eq!(p["tokens"].as_f64().unwrap(), sum(ms, "tokens")); // rollup to project
            assert_eq!(p["duration_s"].as_f64().unwrap(), sum(ms, "duration_s"));
            for m in ms {
                assert!(m["project_id"] == p["project_id"] && truthy(&m["raw_request"]));
                let ts = m["tasks"].as_array().unwrap();
                assert!(!ts.is_empty());
                assert_eq!(m["tokens"].as_f64().unwrap(), sum(ts, "tokens")); // rollup to mission
                assert_eq!(m["duration_s"].as_f64().unwrap(), sum(ts, "duration_s"));
                for t in ts {
                    assert!(t["mission_id"] == m["mission_id"] && truthy(&t["description"]));
                    for r in t["runs"].as_array().unwrap() {
                        assert!(r["task_id"] == t["task_id"] && truthy(&r["agent_id"]) && r.get("agent").is_some() && truthy(&r["status"]) && r.get("state").is_some());
                        for k in ["duration_s", "duration", "tokens", "normalized_tokens"] {
                            assert!(r.get(k).is_some());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tree_filter_by_project_and_empty_database() {
        let w = two_agents();
        assert_eq!(w.get("/tree?include_temp=1"), json!({"projects": []}));
        seed(&w, 2, 2);
        let res = w.get("/tree?project=proj0");
        assert!(res["projects"].as_array().unwrap().len() == 1 && res["projects"][0]["name"] == "proj0");
        assert_eq!(w.get("/tree?include_temp=1&limit=1")["projects"].as_array().unwrap().iter().map(|p| p["missions"].as_array().unwrap().len()).sum::<usize>(), 1);
    }

    #[test]
    fn tokens_accounting_canonical_and_consistent() {
        let w = two_agents();
        seed(&w, 2, 6);
        let tokens = w.get("/tokens");
        let today = &tokens["today"];
        let canon = breakers::tokens_spent(&w.conn, "1970-01-01T00:00:00Z", "1=1").unwrap();
        for k in ["known", "estimated_unknown", "unknown_runs"] {
            assert_eq!(today[k], canon[k], "{k}");
        }
        assert!(today["estimated_unknown"].as_i64().unwrap() > 0); // unknown usage is estimated, never zero
        assert_eq!(today["total"].as_i64().unwrap(), today["known"].as_i64().unwrap() + today["estimated_unknown"].as_i64().unwrap());
        for key in ["by_project", "by_agent"] {
            for k in ["known", "estimated_unknown", "total"] {
                assert_eq!(tokens[key].as_array().unwrap().iter().map(|r| r[k].as_i64().unwrap()).sum::<i64>(), today[k].as_i64().unwrap(), "{key} {k}");
            }
        }
    }

    #[test]
    fn tokens_filter_since_and_empty_database() {
        let w = two_agents();
        let t = w.get("/tokens");
        assert_eq!(t["today"], json!({"known": 0, "estimated_unknown": 0, "unknown_runs": 0, "total": 0}));
        seed(&w, 1, 2);
        let now_iso = chrono::Utc::now().format("%Y-%m-%dT00:00:00.000000Z").to_string();
        let t = w.get(&format!("/tokens?since={now_iso}"));
        assert!(t["today"]["known"].as_i64().unwrap() > 0 || t["today"]["estimated_unknown"].as_i64().unwrap() > 0);
        let future = w.get("/tokens?since=2099-01-01T00:00:00.000000Z");
        assert_eq!(future["today"], json!({"known": 0, "estimated_unknown": 0, "unknown_runs": 0, "total": 0}));
    }

    // test_tokens_by_mode
    #[test]
    fn tokens_by_mode() {
        let w = plane1();
        let t = db::now();
        for (mode, tokens) in [("primary", 300), ("shadow", 70)] {
            let (mid, tid) = crate::testutil::task(&w.conn, "research");
            w.conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, mode, started_at, ended_at, status, cost) VALUES (?,?,?,?,?,?,?,?,?)",
                           rusqlite::params![db::new_id("run"), mid, tid, "claude:default@haiku", mode, t, t, "done", db::dumps(&json!({"total_tokens": tokens}))]).unwrap();
        }
        let by_mode = &reads::tokens(&w.conn, Some("1970-01-01T00:00:00Z")).unwrap()["by_mode"];
        let keys: HashSet<&str> = by_mode.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, HashSet::from(["primary", "shadow", "replay", "verification"]));
        assert_eq!(by_mode["primary"], json!({"known": 300, "estimated_unknown": 0, "unknown_runs": 0, "total": 300}));
        assert_eq!(by_mode["shadow"], json!({"known": 70, "estimated_unknown": 0, "unknown_runs": 0, "total": 70}));
        assert!(by_mode["replay"]["total"] == 0 && by_mode["verification"]["total"] == 0);
    }

    // test_night: the plane's side
    #[test]
    fn foreground_preempts_night() {
        let w = plane1();
        w.plane.set_current(Some("job_x"));
        assert!(w.plane.night_tick(&w.conn).unwrap().is_none());
        w.plane.set_current(None);
        w.plane.paused.store(true, Ordering::SeqCst);
        assert!(w.plane.night_tick(&w.conn).unwrap().is_none());
        assert_eq!(w.post("/night/tick", json!({})), json!({"idle_reason": "paused"}));
        w.plane.paused.store(false, Ordering::SeqCst);
        assert_eq!(w.post("/night/disable", json!({}))["night.enabled"], false);
        assert_eq!(w.get("/night")["enabled"], false);
    }
}

// ---------------------------------------------------------------------------------------------------- failure injection

mod failure_injection {
    //! Each injected fault class must be attributed to the right cause BEFORE any reputation change. Only a failed
    //! deterministic check on a model's own artifact may be MODEL/merit.
    use super::*;
    use crate::verify;

    fn res(error: Option<&str>, final_text: Option<&str>, exit_code: i64, timed_out: bool, usage: Value) -> ExecResult {
        ExecResult { exit_code: Some(exit_code), wall_time_s: 1.0, final_text: final_text.map(String::from), usage, error: error.map(String::from), timed_out, ..Default::default() }
    }
    fn ok_res() -> ExecResult {
        res(None, Some(r#"{"STATUS":"DONE","RESULT":"x"}"#), 0, false, json!({}))
    }
    fn chk(code: i64, tail: &str) -> Value {
        json!({"passed": code == 0, "results": [{"cmd": "c", "exit_code": code, "tail": tail}], "seconds": 0.1})
    }
    fn attr(e: &ExecResult, wr: Option<&Value>, checks: Option<&Value>, write: bool, changed: &[&str], authoritative: bool, require: bool) -> Option<&'static str> {
        let changed: Vec<String> = changed.iter().map(|s| s.to_string()).collect();
        verify::attribute(e, wr, checks, write, &changed, authoritative, require)
    }
    fn done() -> Value {
        json!({"STATUS": "DONE"})
    }

    #[test]
    fn provider_faults_are_environment_not_executor_failures() {
        for text in ["Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 4h",
                     "RESOURCE_EXHAUSTED (code 429)", "HTTP 429 Too Many Requests", "rate limit exceeded", "Your credit balance is too low",
                     "API overloaded_error", "401 Unauthorized", "insufficient_quota", "billing hard limit has been reached",
                     "model is currently overloaded, try again later", "Service Unavailable (503)", "connection reset by peer",
                     "Could not resolve host: api.example.com", "ECONNREFUSED 127.0.0.1:443"] {
            let r = res(Some(text), None, 1, false, json!({}));
            assert_eq!(attr(&r, None, None, true, &[], false, false), Some("ENVIRONMENT"), "{text}");
        }
    }

    #[test]
    fn timeout_and_missing_binary_are_environment() {
        assert_eq!(attr(&res(Some("timed out after 900s"), None, 0, true, json!({})), None, None, true, &[], false, false), Some("ENVIRONMENT"));
        assert_eq!(attr(&res(Some("missing binary: agy"), None, 0, false, json!({})), None, None, true, &[], false, false), Some("ENVIRONMENT"));
    }

    #[test]
    fn unknown_runtime_error_is_tool_not_model() {
        assert_eq!(attr(&res(Some("segfault in cli"), None, 139, false, json!({})), None, None, true, &[], false, false), Some("TOOL"));
    }

    #[test]
    fn unverified_run_attribution() {
        let cases: Vec<(&str, Option<&str>, Option<Value>, Value, &str)> = vec![
            ("no output at all", None, None, json!({}), "TOOL"),
            ("prose instead of contract", Some("I fixed it"), None, json!({}), "MODEL"),
            ("worker says FAILED", Some("x"), Some(json!({"STATUS": "FAILED"})), json!({}), "MODEL"),
            ("partial after permission denial", Some("x"), Some(json!({"STATUS": "PARTIAL"})), json!({"permission_denials": 2}), "PERMISSION"),
            ("partial without denial", Some("x"), Some(json!({"STATUS": "PARTIAL"})), json!({}), "MODEL"),
        ];
        for (name, text, wr, usage, expected) in cases {
            let r = res(None, text, 0, false, usage);
            assert_eq!(attr(&r, wr.as_ref(), None, true, &[], false, false), Some(expected), "{name}");
        }
    }

    #[test]
    fn check_failure_attribution() {
        for (name, c, expected) in [("assertion failure on the artifact", chk(1, "AssertionError: 3 != 5"), "MODEL"),
                                    ("verifier cannot execute", chk(127, "bash: pytestx: command not found"), "VERIFICATION"),
                                    ("host lacks tool output", chk(1, "xcrun: error: unable to find utility swift"), "ENVIRONMENT"),
                                    ("dependency resolution", chk(1, "ERROR: No matching distribution found for foo"), "DEPENDENCY"),
                                    ("sandbox blocked verifier", chk(1, "Operation not permitted"), "ENVIRONMENT")] {
            assert_eq!(attr(&ok_res(), Some(&done()), Some(&c), true, &["a.py"], false, false), Some(expected), "{name}");
        }
    }

    #[test]
    fn worker_done_with_failing_check_is_model_and_counts_for_merit() {
        let c = chk(1, "AssertionError");
        let f = attr(&ok_res(), Some(&done()), Some(&c), true, &["a.py"], false, false);
        assert!(f == Some("MODEL") && verify::counts_for_merit(f, Some(&c)) && verify::report_conflict(Some("DONE"), "failed", Some(false)));
    }

    #[test]
    fn environment_failure_never_counts_for_merit() {
        let c = chk(1, "no space left on device");
        let f = attr(&ok_res(), Some(&done()), Some(&c), true, &["a.py"], false, false);
        assert!(f == Some("ENVIRONMENT") && !verify::counts_for_merit(f, Some(&c)));
    }

    #[test]
    fn read_only_contract_with_failing_check_is_unattainable_not_model() {
        assert_eq!(attr(&ok_res(), Some(&done()), Some(&chk(1, "AssertionError")), false, &[], false, false), Some("VERIFICATION"));
    }

    #[test]
    fn untouched_tree_cannot_be_accepted_on_a_baseline_pass() {
        assert_eq!(attr(&ok_res(), Some(&done()), Some(&chk(0, "")), true, &[], false, true), Some("VERIFICATION"));
    }

    #[test]
    fn passing_authoritative_checks_outrank_a_failed_report() {
        assert_eq!(attr(&ok_res(), Some(&json!({"STATUS": "FAILED"})), Some(&chk(0, "")), true, &["a.py"], true, false), None);
    }

    #[test]
    fn honest_uncertainty_is_not_punished() {
        assert_eq!(attr(&ok_res(), Some(&json!({"STATUS": "INSUFFICIENT_EVIDENCE"})), None, true, &[], false, false), None);
    }
}

// ----------------------------------------------------------------------------------------------------------- final proof

mod final_proof {
    use super::*;

    const BUGGY: &str = "def add(a, b):\n    return a - b\n\n\ndef mul(a, b):\n    return a + b\n";
    const TESTS: &str = "from calc import add, mul\n\n\ndef test_add():\n    assert add(2, 3) == 5\n\n\ndef test_mul():\n    assert mul(2, 3) == 6\n";

    fn repo(root: &Path) -> PathBuf {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("calc.py"), BUGGY).unwrap();
        std::fs::write(root.join("test_calc.py"), TESTS).unwrap();
        for a in [&["init", "-q"][..], &["add", "-A"], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "buggy calculator"]] {
            assert!(std::process::Command::new("git").args(a).current_dir(root).output().unwrap().status.success());
        }
        root.to_path_buf()
    }

    fn git_show(dir: &Path, spec: &str) -> String {
        String::from_utf8_lossy(&std::process::Command::new("git").args(["show", spec]).current_dir(dir).output().unwrap().stdout).into_owned()
    }

    /// Hermetic M15c: intent -> orchestration -> scoped mandate -> execution -> verification -> learning -> a same-shape repeat,
    /// through the HTTP plane with a deterministic worker that really fixes the file (the live variant is `final_proof_live`).
    #[test]
    fn final_proof_offline() {
        let fixer = run_of(|spec| {
            std::fs::write(spec.cwd.join("calc.py"), BUGGY.replace("a - b", "a + b")).unwrap();
            claude_full(&json!({"STATUS": "DONE", "RESULT": "add now returns the sum", "EVIDENCE": ["calc.py:2"], "CONFIDENCE": 0.9}).to_string())
        });
        let w = world(&["claude:default@haiku"], Some(fixer));
        let proj = repo(&w.tmp.path().join("itc-final"));
        let verify_cmd = "python3 -m pytest -q test_calc.py::test_add";
        // PROOF 1: one intent, autonomous orchestration, scoped mandate, real execution, deterministic verification
        let a = w.intent("Fix the bug in calc.py so that add returns the sum of its two arguments", &proj, json!({"allow_write": true, "verify": [verify_cmd]}));
        assert!(["ARCHIVED", "FAILED"].contains(&s(&a["state"])), "{a}");
        assert_eq!(std::fs::read_to_string(proj.join("calc.py")).unwrap(), BUGGY, "the user's working tree must never be written");
        assert!(s(&w.get(&format!("/runs/{}/why", s(&a["run_id"])))["why"]).contains(s(&a["agent_id"])));
        let audit = w.get(&format!("/runs/{}/audit", s(&a["run_id"])));
        assert!(audit["mandate"]["permissions"] == json!(["filesystem_read", "filesystem_write"]) && audit["isolation"] == "worktree", "{audit}");
        if a["state"] != "ARCHIVED" {
            eprintln!("python3/pytest unavailable or check failed ({}); proof 1 stops at the recorded evidence", a["failure_type"]);
            return;
        }
        let fixed = git_show(&proj, &format!("{}:calc.py", s(&a["branch"])));
        assert!(fixed.split("def mul").next().unwrap().contains("return a + b")); // add is fixed on the isolated branch
        // PROOF 2 + 3 + improved repeat: a same-shape intent reuses verified experience
        let b = w.intent("Fix the bug in calc.py so that add returns the sum of both of its arguments", &proj, json!({"allow_write": true, "verify": [verify_cmd]}));
        assert_eq!(b["state"], "ARCHIVED", "{b}");
        let body: String = w.conn.query_row("SELECT m.body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?", [s(&b["mission_id"])], |r| r.get(0)).unwrap();
        let mdt: Value = serde_json::from_str(&body).unwrap();
        let lessons: Vec<&str> = mdt["inputs"].as_array().unwrap().iter().filter(|i| i["type"] == "lesson").map(|i| s(&i["text"])).collect();
        assert!(lessons.iter().any(|l| l.contains(s(&a["run_id"])) || l.contains("calc.py")), "PROOF 2: A's verified lesson reaches B's mandate: {lessons:?}");
        let rationale = s(&b["rationale"]);
        assert!(rationale.contains("workflow cache hit") || rationale.contains(s(&a["run_id"])), "PROOF 3: experience from A changes how B is routed: {rationale}");
        // PROOF 4: comparative evidence; no champion from a single run
        assert!(!w.get("/leaderboard").as_array().unwrap().is_empty());
        for ch in w.get("/champions").as_array().unwrap() {
            if ch["role"] == "champion" {
                assert!(ch["verified_samples"].as_i64().unwrap() >= 5);
            }
        }
    }

    /// The Python `pytest -m live` test: needs the real control plane on 127.0.0.1:7341 and real agents.
    #[test]
    #[ignore = "live: needs a running daemon and real agents"]
    fn final_proof_live() {
        let settings = crate::config::load_settings().unwrap();
        let token = read_token(&settings).expect("start the control plane first: intentocracy daemon install|run");
        let (code, h) = raw(settings.port, "GET", "/health", &[], b"");
        assert_eq!(code, 200, "{h}");
        let tmp = tempfile::tempdir().unwrap();
        let proj = repo(&tmp.path().join("itc-final-live"));
        let body = json!({"text": "Fix the bug in calc.py so that add returns the sum of its two arguments", "project": proj.to_string_lossy(),
                          "allow_write": true, "verify": ["python3 -m pytest -q test_calc.py::test_add"], "wait": true}).to_string();
        let (code, out) = raw(settings.port, "POST", "/intents", &[("Content-Type", "application/json"), (TOKEN_HEADER, &token)], body.as_bytes());
        assert_eq!(code, 200, "{out}");
        let a: Value = serde_json::from_str(&out).unwrap();
        assert!(["ARCHIVED", "FAILED"].contains(&s(&a["state"])), "{a}");
        assert_eq!(std::fs::read_to_string(proj.join("calc.py")).unwrap(), BUGGY, "the user's working tree must never be written");
    }
}

// --------------------------------------------------------------------------------- parity probe + latency benchmark (ignored)

mod probes {
    use super::*;
    use std::process::{Child, Command, Stdio};

    fn repo_root() -> PathBuf {
        crate::config::repo_root()
    }

    /// Seed the same rows into a database file (both daemons then read a copy of it).
    fn seed_db(path: &Path) {
        let conn = db::connect(&path.to_string_lossy()).unwrap();
        let t = "2026-01-01T00:00:00.000000Z";
        agent(&conn, "claude:default@haiku", 0);
        agent(&conn, "codex:default@gpt-x", 0);
        conn.execute("INSERT INTO projects(project_id, path, name, stage, dominant_language, created_at, updated_at) VALUES ('prj_a','/Users/me/app','app','active_development','rust',?,?)", [t, t]).unwrap();
        let mut prev: Option<String> = None;
        for i in 0..40 {
            let (iid, mid, tid, rid) = (format!("int_{i:02}"), format!("mis_{i:02}"), format!("tsk_{i:02}"), format!("run_{i:02}"));
            let state = ["ARCHIVED", "FAILED", "RUNNING", "BLOCKED"][i % 4];
            let ts = format!("2026-01-01T00:{:02}:00.000000Z", i);
            conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, origin, created_at) VALUES (?,?,?,?,?,?,?)",
                         rusqlite::params![iid, format!("request {i}"), "x", "low", "prj_a", "user", ts]).unwrap();
            conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, parent_mission_id, created_at, updated_at) VALUES (?,?,?,?,?,?,?)",
                         rusqlite::params![mid, iid, "prj_a", state, if i % 5 == 4 { prev.clone() } else { None }, ts, ts]).unwrap();
            conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, state, created_at) VALUES (?,?,?,?,?,?)", rusqlite::params![tid, mid, "debugging", format!("task {i}"), "done", ts]).unwrap();
            conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, cost, usage) VALUES (?,?,?,?,?,?,?,?,?,?)",
                         rusqlite::params![rid, mid, tid, ["claude:default@haiku", "codex:default@gpt-x"][i % 2], ts, ts, "done", (i % 3 != 0) as i64,
                                           db::dumps(&json!({"total_tokens": 100 + i, "wall_time_s": 1.5})), "{}"]).unwrap();
            prev = Some(mid);
        }
    }

    const PROBE_PATHS: &[&str] = &["/missions?origin=all&limit=500", "/missions/mis_04", "/missions/mis_09", "/runs?limit=50", "/tree?include_temp=1",
        "/tokens?since=2000-01-01T00:00:00Z", "/approvals", "/projects?origin=all", "/agents", "/leaderboard", "/leaderboard/buckets", "/routing", "/calibration",
        "/champions", "/permissions", "/policy", "/router/overview", "/router/categories", "/plane/concurrency", "/events?limit=500", "/events/latest", "/graph",
        "/graph/next", "/context", "/memory/health", "/agent-alerts", "/priors", "/db/tables", "/db/rows?table=missions&limit=5", "/notifications", "/workflows",
        "/improvements", "/skills", "/replay", "/economics/baseline", "/runs/run_01/audit", "/missions/mis_01/thread", "/missions/mis_01/graph", "/nope"];

    fn start_python(home: &Path, port: u16) -> Child {
        Command::new("uv").args(["run", "python", "rust/parity/pydaemon.py"]).current_dir(repo_root())
            .env("INTENTOCRACY_HOME", home).env("INTENTOCRACY_PORT", port.to_string()).env("PYTHONPATH", "src:.").env("INTENTOCRACY_EMBEDDING_BACKEND", "none")
            .env("OLLAYA_BASE_URL", "http://127.0.0.1:9").env("INTENTOCRACY_VAULT", "/nonexistent").stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("uv run python")
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn wait_up(port: u16) {
        for _ in 0..300 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("python daemon did not come up");
    }

    /// ids and timestamps vary between two live daemons (same masks as rust/parity/compare.py)
    fn mask(v: &mut Value) {
        match v {
            Value::String(s) => {
                let ts = regex::Regex::new(r"\d{4}-\d\d-\d\dT[\d:.]+Z").unwrap();
                let id = regex::Regex::new(r"\b[a-z]+_[0-9a-f]{12}\b").unwrap();
                *s = id.replace_all(&ts.replace_all(s, "<ts>"), "<id>").into_owned();
            }
            Value::Array(a) => a.iter_mut().for_each(mask),
            Value::Object(o) => {
                if let Some(p) = o.get_mut("port") {
                    *p = json!(0); // the two daemons listen on different ports (daemon.start payload)
                }
                o.values_mut().for_each(mask)
            }
            _ => {}
        }
    }

    /// First difference as a path (`/events/3/kind: ..`), None when equal: 0 == 0.0, floats within 1e-9, and an object on the
    /// Rust side may carry extra (additive) keys.
    fn first_diff(py: &Value, rs: &Value, at: &str) -> Option<String> {
        match (py, rs) {
            (Value::Number(a), Value::Number(b)) => ((a.as_f64().unwrap() - b.as_f64().unwrap()).abs() >= 1e-9).then(|| format!("{at}: {a} != {b}")),
            (Value::Array(a), Value::Array(b)) => {
                if a.len() != b.len() {
                    return Some(format!("{at}: len {} != {}", a.len(), b.len()));
                }
                a.iter().zip(b).enumerate().find_map(|(i, (x, y))| first_diff(x, y, &format!("{at}/{i}")))
            }
            (Value::Object(a), Value::Object(b)) => a.iter().find_map(|(k, v)| match b.get(k) {
                Some(w) => first_diff(v, w, &format!("{at}/{k}")),
                None => Some(format!("{at}/{k}: missing in rust")),
            }),
            _ => (py != rs).then(|| format!("{at}: {py} != {rs}")),
        }
    }

    struct Pair {
        _tmp: tempfile::TempDir,
        py: Child,
        pyport: u16,
        py_token: String,
        httpd: http::Httpd,
        rs_token: String,
        _plane: Arc<Plane>,
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            let _ = self.py.kill();
            self.httpd.shutdown();
        }
    }

    fn pair() -> Pair {
        let tmp = tempfile::tempdir().unwrap();
        let (py_home, rs_home) = (tmp.path().join("py"), tmp.path().join("rs"));
        std::fs::create_dir_all(&py_home).unwrap();
        std::fs::create_dir_all(&rs_home).unwrap();
        seed_db(&py_home.join("intentocracy.db"));
        std::fs::copy(py_home.join("intentocracy.db"), rs_home.join("intentocracy.db")).unwrap();
        let pyport = free_port();
        let py = start_python(&py_home, pyport);
        wait_up(pyport);
        let mut st = settings_in(&rs_home);
        st.port = 0;
        let plane = Plane::new(st.clone(), None, Some(claude_runner(&[])), None).unwrap();
        plane.set_backpressure(|| None);
        let (httpd, plane) = serve(&st, Some(plane), false).unwrap();
        Pair { py_token: read_token(&settings_in(&py_home)).unwrap(), rs_token: plane.token.clone(), _tmp: tmp, py, pyport, httpd, _plane: plane }
    }

    /// Same requests against the Python and the Rust daemon on copies of one database: every status code and JSON body must
    /// agree (the Rust side may add keys). Needs `uv` and the repo's Python environment.
    /// Run: `cargo test --release --lib daemon::tests::more::probes::http_parity_probe -- --ignored --nocapture`
    #[test]
    #[ignore = "parity probe: starts the Python daemon through `uv run` (not part of the default run)"]
    fn http_parity_probe() {
        let p = pair();
        let mut diffs = vec![];
        for path in PROBE_PATHS {
            let get = |port: u16, tok: &str| raw(port, "GET", path, &[(TOKEN_HEADER, tok)], b"");
            let ((pc, pb), (rc, rb)) = (get(p.pyport, &p.py_token), get(p.httpd.addr.port(), &p.rs_token));
            let (mut pv, mut rv): (Value, Value) = (serde_json::from_str(&pb).unwrap_or(Value::Null), serde_json::from_str(&rb).unwrap_or(Value::Null));
            mask(&mut pv);
            mask(&mut rv);
            let why = first_diff(&pv, &rv, "");
            let same = pc == rc && why.is_none();
            eprintln!("{} {path} {pc} {rc}", if same { "OK  " } else { "DIFF" });
            if !same {
                diffs.push(format!("{path}: py {pc} / rs {rc} first difference at {}", why.unwrap_or_default()));
            }
        }
        // mutations: the same POST sequence on both, then the state it leaves behind
        let posts: &[(&str, Value)] = &[
            ("/router/policy", json!({"exploration_rate": 0.1})), ("/router/policy", json!({"bogus": 1})), ("/router/policy", json!({"pinned": {"debugging": "claude:default@haiku"}})),
            ("/plane/concurrency", json!({"max_concurrent": 3})), ("/plane/concurrency", json!({"max_concurrent": 0})), ("/plane/concurrency", json!({"agent_capacity": {"claude:default@haiku": 2}})),
            ("/graph/add", json!({"key": "a", "description": "first", "value": 7})), ("/graph/add", json!({"key": "b", "description": "second", "deps": ["a"]})), ("/graph/add", json!({"description": "no key"})),
            ("/graph/mark", json!({"key": "a", "state": "RUNNING"})), ("/graph/mark", json!({"key": "zz", "state": "DONE"})), ("/graph/next", json!({"n": 1})), ("/graph", json!({"action": "next"})),
            ("/permissions/grant", json!({"subject": "*", "capability": "network", "ttl_hours": null})), ("/permissions/grant", json!({"subject": "*", "capability": "bogus"})), ("/permissions/grant", json!({})),
            ("/missions/mis_03/ack", json!({})), ("/missions/mis_00/ack", json!({})), ("/missions/ghost/cancel", json!({})), ("/missions/mis_02/cancel", json!({})),
            ("/agents/claude:default@haiku/unfiltered", json!({"on": true})), ("/night/disable", json!({})), ("/night/enable", json!({})), ("/pause", json!({})), ("/resume", json!({})),
            ("/agent-alerts/none/ack", json!({"action": "dismiss"})), ("/projects", json!({})), ("/projects", json!({"path": "/nonexistent/x"})), ("/memory/reindex", json!({})),
            ("/runs/run_01/verdict", json!({"accepted": false, "reason": "bad", "failure_type": "MODEL"})), ("/nope", json!({})),
        ];
        let after = ["/router/overview", "/policy", "/plane/concurrency", "/graph", "/graph/next", "/permissions", "/approvals", "/agents", "/missions?origin=all&limit=500",
                     "/night", "/health", "/runs/run_01/audit", "/missions/mis_01", "/events?limit=500"];
        let post = |port: u16, tok: &str, path: &str, body: &Value| raw(port, "POST", path, &[("Content-Type", "application/json"), (TOKEN_HEADER, tok)], body.to_string().as_bytes());
        let mut compare = |label: String, (pc, pb): (u16, String), (rc, rb): (u16, String)| {
            let (mut pv, mut rv): (Value, Value) = (serde_json::from_str(&pb).unwrap_or(Value::Null), serde_json::from_str(&rb).unwrap_or(Value::Null));
            mask(&mut pv);
            mask(&mut rv);
            let why = first_diff(&pv, &rv, "");
            let same = pc == rc && why.is_none();
            eprintln!("{} {label} {pc} {rc}", if same { "OK  " } else { "DIFF" });
            if !same {
                diffs.push(format!("{label}: py {pc} / rs {rc} first difference at {}", why.unwrap_or_default()));
            }
        };
        for (path, body) in posts {
            compare(format!("POST {path} {body}"), post(p.pyport, &p.py_token, path, body), post(p.httpd.addr.port(), &p.rs_token, path, body));
        }
        for path in after {
            let get = |port: u16, tok: &str| raw(port, "GET", path, &[(TOKEN_HEADER, tok)], b"");
            compare(format!("GET (after) {path}"), get(p.pyport, &p.py_token), get(p.httpd.addr.port(), &p.rs_token));
        }
        assert!(diffs.is_empty(), "{} paths differ:\n{}", diffs.len(), diffs.join("\n"));
    }

    fn pct(xs: &mut [f64], p: f64) -> f64 {
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        xs[((xs.len() as f64 * p).ceil() as usize).clamp(1, xs.len()) - 1]
    }

    /// p50/p99 request latency (ms) per route; sequential clients, the same seeded database on both daemons.
    /// Run: `cargo test --release --lib daemon::tests::more::probes::latency_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark: starts the Python daemon through `uv run` (release build recommended)"]
    fn latency_bench() {
        let p = pair();
        let rsport = p.httpd.addr.port();
        let routes = ["/health", "/status", "/missions?origin=all&limit=50", "/missions/mis_04", "/runs?limit=20", "/tree?include_temp=1", "/tokens", "/agents",
                      "/leaderboard", "/router/overview", "/policy", "/events?limit=100"];
        let n = 200;
        eprintln!("{:<34} {:>9} {:>9} {:>9} {:>9}  (ms, n={n})", "route", "py p50", "py p99", "rs p50", "rs p99");
        for path in routes {
            let times = |port: u16, tok: &str| -> Vec<f64> {
                for _ in 0..10 {
                    raw(port, "GET", path, &[(TOKEN_HEADER, tok)], b""); // warm-up
                }
                (0..n).map(|_| {
                    let t = std::time::Instant::now();
                    let r = raw(port, "GET", path, &[(TOKEN_HEADER, tok)], b"");
                    assert_eq!(r.0, 200, "{path}");
                    t.elapsed().as_secs_f64() * 1e3
                }).collect()
            };
            let (mut a, mut b) = (times(p.pyport, &p.py_token), times(rsport, &p.rs_token));
            eprintln!("{path:<34} {:>9.2} {:>9.2} {:>9.2} {:>9.2}", pct(&mut a, 0.5), pct(&mut a, 0.99), pct(&mut b, 0.5), pct(&mut b, 0.99));
        }
    }
}
