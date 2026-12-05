//! Ports of the daemon-level Python tests (test_daemon, test_concurrency, test_blocked_resolve, the HTTP parts of
//! test_uiapi / test_router_policy / test_router_categories / test_graph_api, test_failure_injection, test_final_proof) plus
//! the ignored Python-parity probe and latency benchmark. The agent CLIs are faked at the runner boundary like in Python.
use super::*;
use crate::adapters::Captured;
use crate::config::load_settings_from;
use crate::orchestrator_tests::spine_runner;
use crate::testutil::{agent, git_repo};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

mod more;

pub(crate) type Run = Arc<SyncRunner<'static>>;

pub(crate) fn run_of(f: impl Fn(&RunSpec) -> std::result::Result<Captured, RunError> + Send + Sync + 'static) -> Run {
    Arc::new(f)
}

/// tests/test_spine.claude_runner: replies DONE, optionally writing files into the worker's cwd.
pub(crate) fn claude_runner(writes: &'static [(&'static str, &'static str)]) -> Run {
    run_of(spine_runner("DONE", writes, None))
}

pub(crate) struct W {
    pub tmp: tempfile::TempDir,
    pub settings: Settings,
    pub plane: Arc<Plane>,
    pub httpd: http::Httpd,
    pub conn: Connection,
    pub port: u16,
}

impl Drop for W {
    fn drop(&mut self) {
        self.plane.stop();
        self.httpd.shutdown();
    }
}

fn isolate_vault() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // conftest: never read the operator's real vault
    ONCE.call_once(|| std::env::set_var("INTENTOCRACY_VAULT", "/nonexistent/intentocracy-test-vault"));
}

pub(crate) fn settings_in(home: &Path) -> Settings {
    isolate_vault();
    let home = home.to_string_lossy().into_owned();
    load_settings_from(|k| match k {
        "INTENTOCRACY_HOME" => Some(home.clone()),
        "OLLAYA_BASE_URL" => Some("http://127.0.0.1:9".into()), // unreachable: deterministic fallback
        "INTENTOCRACY_EMBEDDING_BACKEND" => Some("none".into()),
        _ => None,
    }).unwrap()
}

/// A daemon on an ephemeral port with the given agents and an injected runner (None = the plain DONE runner).
pub(crate) fn world(agents: &[&str], run: Option<Run>) -> W {
    let tmp = tempfile::tempdir().unwrap();
    let settings = settings_in(&tmp.path().join("home"));
    let conn = db::connect(&settings.db_path().to_string_lossy()).unwrap();
    for a in agents {
        agent(&conn, a, 0);
    }
    let plane = Plane::new(settings.clone(), None, Some(run.unwrap_or_else(|| claude_runner(&[]))), None).unwrap();
    plane.set_backpressure(|| None); // conftest: host load is not a test input
    let mut s = settings.clone();
    s.port = 0;
    let (httpd, plane) = serve(&s, Some(plane), false).unwrap();
    let port = httpd.addr.port();
    W { tmp, settings, plane, httpd, conn, port }
}

pub(crate) fn plane1() -> W {
    world(&["claude:default@haiku"], None)
}

/// One raw HTTP exchange; returns (status, body).
pub(crate) fn raw(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req += &format!("Host: 127.0.0.1:{port}\r\n");
    }
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += &format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (code, body.to_string())
}

impl W {
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let payload = body.map(|b| b.to_string()).unwrap_or_else(|| "{}".into());
        let (code, text) = raw(self.port, method, path, &[("Content-Type", "application/json"), (TOKEN_HEADER, &self.plane.token)],
                               if method == "POST" { payload.as_bytes() } else { b"" });
        (code, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
    /// 2xx or panic (the Python `Client` raises on an HTTP error).
    pub fn get(&self, path: &str) -> Value {
        let (c, v) = self.call("GET", path, None);
        assert!((200..300).contains(&c), "GET {path}: {c} {v}");
        v
    }
    pub fn post(&self, path: &str, body: Value) -> Value {
        let (c, v) = self.call("POST", path, Some(&body));
        assert!((200..300).contains(&c), "POST {path}: {c} {v}");
        v
    }
    pub fn post_err(&self, path: &str, body: Value) -> (u16, Value) {
        let (c, v) = self.call("POST", path, Some(&body));
        assert!(c >= 400, "POST {path} should fail: {c} {v}");
        (c, v)
    }
    pub fn repo(&self, name: &str) -> PathBuf {
        git_repo(&self.tmp.path().join(name))
    }
    pub fn done(&self, job: &str) -> bool {
        self.plane.wait_done(job, Some(Duration::from_secs(60)))
    }
    pub fn q(&self, sql: &str) -> i64 {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }
    pub fn intent(&self, text: &str, proj: &Path, extra: Value) -> Value {
        let mut b = json!({"text": text, "project": proj.to_string_lossy(), "wait": true});
        b.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        self.post("/intents", b)
    }
}

pub(crate) fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}"))
}

fn transitions_of(m: &Value) -> Vec<String> {
    m["events"].as_array().unwrap().iter().filter(|e| e["kind"] == "mission.transition").map(|e| s(&e["to"]).to_string()).collect()
}

/// An openable latch (Python `threading.Event`).
#[derive(Default)]
pub(crate) struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    pub fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
    pub fn is_open(&self) -> bool {
        *self.open.lock().unwrap()
    }
    pub fn wait(&self, secs: u64) -> bool {
        let g = self.open.lock().unwrap();
        *self.cv.wait_timeout_while(g, Duration::from_secs(secs), |o| !*o).unwrap().0
    }
}

mod daemon_tests {
    use super::*;

    #[test]
    fn api_loopback_only() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = settings_in(&tmp.path().join("home"));
        st.host = "0.0.0.0".into();
        assert!(Plane::new(st, None, None, None).is_err());
    }

    #[test]
    fn intent_through_api() {
        let w = plane1();
        let proj = w.repo("proj");
        let out = w.intent("summarize app.py", &proj, json!({"verify": ["test -f app.py"]}));
        assert!(out["state"] == "ARCHIVED" && out["agent_id"] == "claude:default@haiku", "{out}");
        let m = w.get(&format!("/missions/{}", s(&out["mission_id"])));
        assert_eq!(transitions_of(&m).last().unwrap(), "ARCHIVED");
        assert!(s(&w.get(&format!("/runs/{}/why", s(&out["run_id"])))["why"]).contains("claude:default@haiku"));
        assert_eq!(w.get("/status")["missions"], json!({"ARCHIVED": 1}));
    }

    #[test]
    fn restart_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = settings_in(&tmp.path().join("home"));
        let conn = db::connect(&settings.db_path().to_string_lossy()).unwrap();
        let t = db::now();
        agent(&conn, "a:1", 0);
        conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i','x','x','low',?)", [&t]).unwrap();
        conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m','i','RUNNING',?,?)", [&t, &t]).unwrap();
        conn.execute("INSERT INTO tasks(task_id, mission_id, description, created_at) VALUES ('t','m','x',?)", [&t]).unwrap();
        conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('r','m','t','a:1',?,'running')", [&t]).unwrap();
        let pl = Plane::new(settings.clone(), None, None, None).unwrap();
        assert_eq!(pl.recovered, vec!["m".to_string()]);
        let state: String = conn.query_row("SELECT state FROM missions WHERE mission_id='m'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "FAILED");
        let (st, ft): (String, String) = conn.query_row("SELECT status, failure_type FROM runs WHERE run_id='r'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), ft.as_str()), ("interrupted", "ENVIRONMENT"));
        let f: String = conn.query_row("SELECT failure_type FROM failures WHERE run_id='r'", [], |r| r.get(0)).unwrap();
        assert_eq!(f, "ENVIRONMENT");
        Plane::new(settings, None, None, None).unwrap(); // idempotent: a second recovery adds no duplicate attribution
        let n: i64 = conn.query_row("SELECT count(*) FROM failures WHERE run_id='r'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn pause_resume() {
        let w = plane1();
        let proj = w.repo("proj");
        w.post("/pause", json!({}));
        let job = s(&w.post("/intents", json!({"text": "summarize app.py", "project": proj.to_string_lossy()}))["job_id"]).to_string();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(w.get(&format!("/jobs/{job}"))["state"], "QUEUED");
        w.post("/resume", json!({}));
        assert!(w.plane.wait_done(&job, Some(Duration::from_secs(10))));
        assert!(["ARCHIVED", "VERIFYING"].contains(&s(&w.get(&format!("/jobs/{job}"))["state"])));
    }

    #[test]
    fn approvals_and_grant() {
        let w = plane1();
        let proj = w.repo("proj");
        let out = w.intent("fix the bug in app.py", &proj, json!({"allow_write": false}));
        assert_eq!(out["state"], "BLOCKED");
        let ap = w.get("/approvals");
        assert!(ap[0]["mission_id"] == out["mission_id"] && s(&ap[0]["reason"]).contains("--allow-write"), "{ap}");
        w.plane.set_run_override(Some(claude_runner(&[("fix.txt", "x")])));
        let job = s(&w.post(&format!("/missions/{}/grant", s(&out["mission_id"])), json!({"allow_write": true, "verify": ["test -f fix.txt"]}))["job_id"]).to_string();
        assert!(w.done(&job));
        assert_eq!(w.get(&format!("/jobs/{job}"))["state"], "ARCHIVED");
        assert_eq!(w.get(&format!("/missions/{}", s(&out["mission_id"])))["state"], "CANCELLED");
    }

    #[test]
    fn runner_kill_stops_child() {
        let r = Arc::new(JobRunner::default());
        let run = r.bound("job_x");
        let t = std::thread::spawn(move || {
            let cmd = vec!["sleep".to_string(), "30".to_string()];
            run(&RunSpec { cmd: &cmd, cwd: Path::new("."), timeout_s: 60, stdin_devnull: true, env: &[] })
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(r.kill("job_x"), 1);
        let out = t.join().unwrap();
        assert!(out.is_ok_and(|c| c.code != 0));
    }

    #[test]
    fn cancelled_job_cannot_spawn() {
        let r = Arc::new(JobRunner::default());
        r.kill("job_y");
        let cmd = vec!["true".to_string()];
        assert!(r.bound("job_y")(&RunSpec { cmd: &cmd, cwd: Path::new("."), timeout_s: 5, stdin_devnull: true, env: &[] }).is_err());
    }

    #[test]
    fn api_rejects_browser_style_requests() {
        let w = plane1();
        let (p, tok) = (w.port, w.plane.token.clone());
        // CSRF-style text/plain POST without the token
        assert_eq!(raw(p, "POST", "/permissions/grant", &[("Content-Type", "text/plain")], br#"{"subject":"*","capability":"network"}"#).0, 403);
        // JSON but no token
        assert_eq!(raw(p, "POST", "/intents", &[("Content-Type", "application/json")], br#"{"text":"x"}"#).0, 403);
        // DNS rebinding: the right token is irrelevant when Host is not loopback; reads are protected too
        assert_eq!(raw(p, "GET", "/agents", &[("Host", "evil.example:7341"), (TOKEN_HEADER, &tok)], b"").0, 403);
        assert_eq!(raw(p, "GET", "/agents", &[], b"").0, 403);
        assert_eq!(raw(p, "GET", "/agents", &[(TOKEN_HEADER, "wrong")], b"").0, 403);
        assert_eq!(raw(p, "GET", "/health", &[], b"").0, 200);
        assert_eq!(raw(p, "GET", "/agents", &[(TOKEN_HEADER, &tok)], b"").0, 200);
        assert_eq!(raw(p, "GET", "/agents", &[("Host", "[::1]:7341"), (TOKEN_HEADER, &tok)], b"").0, 200);
        assert_eq!(raw(p, "GET", "/nope", &[(TOKEN_HEADER, &tok)], b"").0, 404);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(token_path(&w.settings)).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn body_is_bounded_and_must_be_a_json_object() {
        let w = plane1();
        let h = [("Content-Type", "application/json"), (TOKEN_HEADER, w.plane.token.as_str())];
        assert_eq!(raw(w.port, "POST", "/pause", &h, b"[1]").0, 400); // not an object
        assert_eq!(raw(w.port, "POST", "/pause", &h, b"{nope").0, 400);
        // a lying Content-Length beyond the cap is refused before anything is read
        let mut sock = TcpStream::connect(("127.0.0.1", w.port)).unwrap();
        write!(sock, "POST /pause HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{TOKEN_HEADER}: {}\r\nContent-Length: 99999999\r\n\r\n", w.plane.token).unwrap();
        let mut out = String::new();
        let _ = sock.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
        assert_eq!(raw(w.port, "GET", "/runs?limit=abc", &h, b"").0, 400); // int() failure is a 400, never a 500
    }

    #[test]
    fn job_exception_closes_mission() {
        // Python monkeypatches memory.store_artifact to raise OSError; here the agent boundary raises the same kind of error
        let w = world(&["claude:default@haiku"], Some(run_of(|_| Err(RunError::Io(std::io::Error::other("disk full"))))));
        let proj = w.repo("proj");
        let out = w.intent("summarize app.py", &proj, json!({}));
        assert!(out["state"] == "ERROR" && truthy(&out["mission_id"]), "{out}");
        assert!(s(&out["message"]).contains("disk full"), "{out}");
        assert_eq!(w.get(&format!("/missions/{}", s(&out["mission_id"])))["state"], "FAILED");
    }

    #[test]
    fn a_panicking_job_still_finishes_with_an_error_result() {
        let w = world(&["claude:default@haiku"], Some(run_of(|_| panic!("boom"))));
        let proj = w.repo("proj");
        let out = w.intent("summarize app.py", &proj, json!({}));
        assert_eq!(out["state"], "ERROR", "{out}");
        // the plane survives: the next job runs
        w.plane.set_run_override(Some(claude_runner(&[])));
        assert_eq!(w.intent("summarize app.py again", &proj, json!({}))["state"], "ARCHIVED");
    }

    #[test]
    fn cancel_kills_only_the_owner() {
        let w = plane1();
        let t = db::now();
        w.conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i9','x','x','low',?)", [&t]).unwrap();
        w.conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m9','i9','READY',?,?)", [&t, &t]).unwrap();
        w.plane.set_current(Some("job_other"));
        w.plane.set_job_mission("job_other", "m_other");
        assert_eq!(w.post("/missions/m9/cancel", json!({}))["state"], "CANCELLED");
        assert!(!w.plane.runner.is_cancelled("job_other"));
        // the job that does own a mission is the one stopped
        w.conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m9x','i9','RUNNING',?,?)", [&t, &t]).unwrap();
        w.plane.set_job_mission("job_other", "m9x");
        let r = w.post("/missions/m9x/cancel", json!({}));
        assert_eq!(r["job_id"], "job_other");
        assert!(w.plane.runner.is_cancelled("job_other"));
        assert_eq!(w.call("POST", "/missions/ghost/cancel", Some(&json!({}))).0, 400); // KeyError -> 400
    }

    #[test]
    fn supervision_endpoints() {
        let w = plane1();
        let proj = w.repo("proj");
        let out = w.intent("summarize app.py", &proj, json!({"verify": ["true"]}));
        let ms = w.get("/missions?origin=all");
        let m = &ms[0];
        assert!(m["agent_id"] == out["agent_id"] && m["verification"] == "passed" && m["execution"] == "completed", "{m}");
        assert!(!m["duration_s"].is_null() && m["cost"]["telemetry"] == "usage/2" && s(&m["why"]).starts_with(s(&out["agent_id"])), "{m}");
        let agents = w.get("/agents");
        let a = agents.as_array().unwrap().iter().find(|x| x["agent_id"] == out["agent_id"]).unwrap();
        assert!(a["status"] == "healthy" && a["evidence"][0]["bucket"] == m["bucket"], "{a}");
        let mem = w.get("/memory/health");
        assert!(mem["fts"]["status"] == "healthy" && s(&mem["mode"]).starts_with("fts_only"), "{mem}"); // tests run without an embedder
        let n = w.get("/night");
        assert!(n["budgets"].get("jobs_last_hour").is_some() && n["budgets"].get("background_tokens_24h").is_some() && n.get("recent_jobs").is_some(), "{n}");
        assert!(w.get("/policy").get("router").is_some());
    }

    #[test]
    fn tree_endpoint() {
        let w = plane1();
        let proj = w.repo("proj");
        let out = w.intent("summarize app.py", &proj, json!({"verify": ["true"]}));
        let tree = w.get("/tree?include_temp=1");
        let projects = tree["projects"].as_array().unwrap();
        assert!(!projects.is_empty());
        let p = projects.iter().find(|x| x["name"] == "proj").unwrap_or(&projects[0]);
        let m = &p["missions"][0];
        assert_eq!(m["mission_id"], out["mission_id"]);
        let r = &m["tasks"][0]["runs"][0];
        assert!(r["run_id"] == out["run_id"] && r["agent_id"] == out["agent_id"], "{r}");
        assert!(m["attempt"] == 1 && m["root_mission_id"] == out["mission_id"]); // the tree and the missions list agree on the chain
    }

    #[test]
    fn tokens_endpoint() {
        let w = plane1();
        let proj = w.repo("proj");
        w.intent("summarize app.py", &proj, json!({"verify": ["true"]}));
        let tokens = w.get("/tokens");
        let today = &tokens["today"];
        for k in ["known", "estimated_unknown", "unknown_runs"] {
            assert!(today.get(k).is_some(), "{today}");
        }
        let sum = |list: &str, k: &str| tokens[list].as_array().unwrap().iter().map(|r| r[k].as_i64().unwrap()).sum::<i64>();
        for (list, k) in [("by_project", "known"), ("by_project", "estimated_unknown"), ("by_agent", "known"), ("by_agent", "estimated_unknown")] {
            assert_eq!(sum(list, k), today[k].as_i64().unwrap(), "{list} {k}");
        }
        assert!(tokens["by_mode"]["primary"]["known"].as_i64().unwrap() > 0);
    }

    #[test]
    fn follow_up_with_attachment_reuses_pipeline() {
        let w = plane1();
        let proj = w.repo("proj");
        let first = w.intent("summarize app.py", &proj, json!({"origin": "notch"}));
        let note = w.tmp.path().join("notes.txt");
        std::fs::write(&note, "please focus on the greeting; token=ghp_abcdefghijklmnopqrstuvwxyz0123456789").unwrap();
        let before = w.q(&format!("SELECT count(*) FROM mandates WHERE task_id='{}'", s(&first["task_id"])));
        let second = w.post("/intents", json!({"text": "now explain the greeting", "follow_up_of": first["mission_id"],
                                               "artifacts": [{"path": note.to_string_lossy()}], "origin": "notch", "wait": true}));
        assert!(second["mission_id"] != first["mission_id"] && second["state"] == "ARCHIVED", "{second}");
        let parent: String = w.conn.query_row("SELECT follow_up_of FROM missions WHERE mission_id=?", [s(&second["mission_id"])], |r| r.get(0)).unwrap();
        assert_eq!(parent, s(&first["mission_id"])); // project resolved from the parent, not supplied
        let (path, name): (String, String) = w.conn.query_row(
            "SELECT a.path, ia.name FROM intent_artifacts ia JOIN artifacts a USING(artifact_id) WHERE ia.intent_id=?", [s(&second["intent_id"])],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert!(name == "notes.txt" && !std::fs::read_to_string(path).unwrap().contains("ghp_"));
        let body: String = w.conn.query_row("SELECT body FROM mandates WHERE task_id=?", [s(&second["task_id"])], |r| r.get(0)).unwrap();
        let mdt: Value = serde_json::from_str(&body).unwrap();
        assert!(mdt["artifact_refs"].as_array().unwrap().len() == 1 && mdt["inputs"].as_array().unwrap().iter().any(|i| i["type"] == "followup"), "{mdt}");
        // the parent's mandates are untouched; the follow-up writes like every task that does not opt out
        assert_eq!(w.q(&format!("SELECT count(*) FROM mandates WHERE task_id='{}'", s(&first["task_id"]))), before);
        assert!(mdt["permissions"].as_array().unwrap().iter().any(|p| p == "filesystem_write"));
    }

    #[test]
    fn follow_up_rejects_unknown_parent_and_secret_files() {
        let w = plane1();
        w.post_err("/intents", json!({"text": "x", "follow_up_of": "mis_nope", "wait": true}));
        let key = w.tmp.path().join(".ssh").join("id_rsa");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "secret").unwrap();
        w.post_err("/intents", json!({"text": "x", "project": w.tmp.path().to_string_lossy(), "artifacts": [{"path": key.to_string_lossy()}], "wait": true}));
    }

    #[test]
    fn event_feed_replay_dedup_and_notifications() {
        let w = plane1();
        let proj = w.repo("proj");
        let first = w.get("/events");
        assert!(first["events"].as_array().unwrap().is_empty() || first["next_cursor"].as_i64().unwrap() >= 0);
        let base = w.get("/events?limit=500")["next_cursor"].as_i64().unwrap();
        let out = w.intent("summarize app.py", &proj, json!({}));
        let a = w.get(&format!("/events?after={base}&limit=500"));
        let evs = a["events"].as_array().unwrap();
        let ids: Vec<&str> = evs.iter().map(|e| s(&e["event_id"])).collect();
        let cursors: Vec<i64> = evs.iter().map(|e| e["cursor"].as_i64().unwrap()).collect();
        assert!(!ids.is_empty() && ids.iter().collect::<HashSet<_>>().len() == ids.len() && cursors.windows(2).all(|w| w[0] <= w[1]));
        assert!(w.get(&format!("/events?after={}", a["next_cursor"]))["events"].as_array().unwrap().is_empty()); // resume is exact
        let cut = evs[ids.len() / 2]["cursor"].as_i64().unwrap();
        let tail = w.get(&format!("/events?after={cut}&limit=500"));
        let tail_ids: Vec<&str> = tail["events"].as_array().unwrap().iter().map(|e| s(&e["event_id"])).collect();
        assert_eq!(tail_ids, ids[ids.len() / 2 + 1..].to_vec()); // replay from any cursor is the same suffix
        let n = w.get(&format!("/notifications?after={base}"));
        let done: Vec<&Value> = n["notifications"].as_array().unwrap().iter().filter(|x| x["kind"] == "completed").collect();
        assert!(done.len() == 1 && done[0]["mission_id"] == out["mission_id"], "{n}");
        let types: HashSet<&str> = done[0]["actions"].as_array().unwrap().iter().map(|a| s(&a["type"])).collect();
        assert_eq!(types, HashSet::from(["open", "follow_up"]));
        assert!(truthy(&done[0]["suggestions"]));
        assert!(w.get(&format!("/notifications?after={}", a["next_cursor"]))["notifications"].as_array().unwrap().is_empty());
    }

    #[test]
    fn sse_stream_resumes_from_last_event_id() {
        let w = plane1();
        *w.plane.heartbeat_s.lock().unwrap() = 0.3;
        let proj = w.repo("proj");
        w.intent("summarize app.py", &proj, json!({}));
        let cut = w.get("/events?limit=3")["next_cursor"].as_i64().unwrap();
        let read_stream = |last_id: i64, want: usize| -> Vec<i64> {
            let mut sock = TcpStream::connect(("127.0.0.1", w.port)).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            write!(sock, "GET /events/stream HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER}: {}\r\nLast-Event-ID: {last_id}\r\n\r\n", w.port, w.plane.token).unwrap();
            let mut ids = vec![];
            let mut rd = BufReader::new(sock);
            while ids.len() < want {
                let mut line = String::new();
                assert!(rd.read_line(&mut line).unwrap() > 0, "stream closed early");
                if let Some(rest) = line.strip_prefix("id: ") {
                    ids.push(rest.trim().parse().unwrap());
                }
            }
            ids
        };
        let ids = read_stream(cut, 3);
        assert!(ids[0] > cut && ids.windows(2).all(|p| p[0] <= p[1]), "{ids:?}"); // nothing at or before the cursor is replayed
        // an idle stream keeps sending heartbeats
        let last = w.get("/events/latest")["cursor"].as_i64().unwrap();
        let mut sock = TcpStream::connect(("127.0.0.1", w.port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(sock, "GET /events/stream?after={last} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER}: {}\r\n\r\n", w.port, w.plane.token).unwrap();
        let mut rd = BufReader::new(sock);
        let mut seen = String::new();
        while !seen.contains("heartbeat") {
            let mut line = String::new();
            assert!(rd.read_line(&mut line).unwrap() > 0);
            seen += &line;
        }
    }

    /// A fake whose run blocks (sleeping in a killable child) until released, like the Python `_slow_plane`.
    fn slow_world(started: Arc<Gate>, release: Arc<Gate>) -> W {
        let holder: Arc<std::sync::OnceLock<Arc<Plane>>> = Arc::new(std::sync::OnceLock::new());
        let h = holder.clone();
        let fast = spine_runner("DONE", &[], None);
        let w = world(&["claude:default@haiku"], Some(run_of(move |spec| {
            let pl = h.get().expect("plane");
            started.open();
            if !release.is_open() {
                let cmd = vec!["sleep".to_string(), "30".to_string()];
                let _ = pl.runner.bound(&pl.current().unwrap())(&RunSpec { cmd: &cmd, cwd: Path::new("."), timeout_s: 40, stdin_devnull: true, env: &[] });
            }
            fast(spec)
        })));
        holder.set(w.plane.clone()).ok();
        w
    }

    #[test]
    fn revoke_stops_the_run_using_that_grant() {
        let (started, release) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let w = slow_world(started.clone(), release);
        let proj = w.repo("proj");
        let scope = proj.canonicalize().unwrap().to_string_lossy().into_owned();
        let pid = crate::security::grant(&w.conn, "claude:default@haiku", "git_write", &scope, Some(24.0), "sovereign").unwrap();
        let job = s(&w.post("/intents", json!({"text": "git push the summary of app.py", "project": proj.to_string_lossy(), "read_only": true}))["job_id"]).to_string();
        assert!(started.wait(20));
        let out = w.post(&format!("/permissions/{pid}/revoke"), json!({}));
        assert_eq!(out["stopped_runs"].as_array().unwrap().len(), 1, "{out}");
        assert!(w.plane.wait_done(&job, Some(Duration::from_secs(20))));
        let res = w.get(&format!("/jobs/{job}"));
        assert_eq!(res["state"], "CANCELLED", "{res}");
        let mid = res["mission_id"].as_str().map(String::from).or_else(|| w.plane.job_mission(&job)).unwrap();
        let m = w.get(&format!("/missions/{mid}"));
        assert_eq!(m["state"], "CANCELLED");
        let evs = m["events"].as_array().unwrap();
        assert!(evs.iter().any(|e| e["kind"] == "security.revoke_propagated"));
        assert!(evs.iter().any(|e| e["reason"] == format!("grant {pid} revoked by the Sovereign").as_str()), "{evs:?}");
    }

    #[test]
    fn follow_up_to_running_mission_queues_and_leaves_its_mandate_alone() {
        let (started, release) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let w = slow_world(started.clone(), release.clone());
        let proj = w.repo("proj");
        let job1 = s(&w.post("/intents", json!({"text": "summarize app.py", "project": proj.to_string_lossy()}))["job_id"]).to_string();
        assert!(started.wait(20));
        let mid = w.plane.job_mission(&job1).unwrap();
        let mandates = || -> Vec<(String, String)> {
            let mut st = w.conn.prepare("SELECT mandate_id, digest FROM mandates WHERE task_id IN (SELECT task_id FROM tasks WHERE mission_id=?)").unwrap();
            st.query_map([&mid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect()
        };
        let before = mandates();
        let job2 = s(&w.post("/intents", json!({"text": "also check the imports", "follow_up_of": mid, "origin": "dashboard"}))["job_id"]).to_string();
        assert!(w.get(&format!("/jobs/{job2}"))["state"] == "QUEUED" && w.plane.current().as_deref() == Some(job1.as_str())); // it waits its turn
        assert_eq!(before, mandates());
        release.open();
        w.plane.runner.kill(&job1); // let the sleeping first run end
        assert!(w.plane.wait_done(&job1, Some(Duration::from_secs(20))) && w.plane.wait_done(&job2, Some(Duration::from_secs(30))));
        let m2 = w.plane.job_mission(&job2).unwrap();
        let parent: String = w.conn.query_row("SELECT follow_up_of FROM missions WHERE mission_id=?", [&m2], |r| r.get(0)).unwrap();
        assert_eq!(parent, mid);
    }

    #[test]
    fn notch_intent_resolves_project_and_agent_itself() {
        let w = plane1();
        let proj = w.repo("widgetshop");
        w.intent("summarize app.py", &proj, json!({})); // history exists
        let out = w.post("/intents", json!({"text": "what does widgetshop do?", "origin": "notch", "wait": true}));
        assert!(["ARCHIVED", "VERIFYING"].contains(&s(&out["state"])) && out["agent_id"] == "claude:default@haiku", "{out}");
        let m = w.get(&format!("/missions/{}", s(&out["mission_id"])));
        let ev = m["events"].as_array().unwrap().iter().find(|e| e["kind"] == "intent.project_resolved").unwrap();
        assert!(ev["how"] == "named" && ev["project"] == proj.canonicalize().unwrap().to_string_lossy().as_ref(), "{ev}");
    }

    #[test]
    fn duplicate_idempotency_key_returns_the_first_mission() {
        let w = plane1();
        let proj = w.repo("proj");
        let b = json!({"text": "summarize app.py", "project": proj.to_string_lossy(), "idempotency_key": "k1", "wait": true});
        let a = w.post("/intents", b.clone());
        let again = w.post("/intents", b);
        assert!(again["duplicate"] == true && again["mission_id"] == a["mission_id"], "{again}");
        assert_eq!(w.q("SELECT count(*) FROM missions"), 1);
    }
}
