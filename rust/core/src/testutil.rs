//! Test helpers (port of tests/helpers.py + conftest fixtures).
use crate::db;
use rusqlite::Connection;
use std::path::Path;
use std::process::Command;

pub fn mem() -> Connection {
    db::connect(":memory:").unwrap()
}

pub fn mission(c: &Connection) {
    let t = db::now();
    c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i1','x','x','low',?)", [&t]).unwrap();
    c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m1','i1','NEW',?,?)", [&t, &t]).unwrap();
}

pub fn agent(c: &Connection, agent_id: &str, unfiltered: i64) {
    let t = db::now();
    c.execute(
        "INSERT INTO agents(agent_id, adapter, display_name, enforces, unfiltered, healthy, status, status_reason, last_seen, created_at)
         VALUES (?,?,?,?,?,1,'healthy','test',?,?)",
        rusqlite::params![agent_id, agent_id.split(':').next().unwrap(), agent_id, r#"["read", "write"]"#, unfiltered, t, t],
    ).unwrap();
}

/// tests/helpers.git_repo: a repo with one commit containing app.py.
pub fn git_repo(path: &Path) -> std::path::PathBuf {
    std::fs::create_dir_all(path).unwrap();
    let run = |args: &[&str]| {
        let o = Command::new("git").args(args).current_dir(path).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    };
    run(&["init", "-q"]);
    std::fs::write(path.join("app.py"), "print('hi')\n").unwrap();
    run(&["add", "-A"]);
    run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    path.to_path_buf()
}

/// tests/helpers.task: intent + mission + task for a bucket; returns (mission_id, task_id).
pub fn task(c: &Connection, bucket: &str) -> (String, String) {
    let t = db::now();
    let (iid, mid, tid) = (db::new_id("int"), db::new_id("mis"), db::new_id("tsk"));
    c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)", rusqlite::params![iid, "x", "x", "low", t]).unwrap();
    c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", rusqlite::params![mid, iid, "NEW", t, t]).unwrap();
    c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", rusqlite::params![tid, mid, bucket, "x", t]).unwrap();
    (mid, tid)
}

/// tests/helpers.verified_run: a finished, verified primary-less run with one deterministic evaluation; returns run_id.
pub fn verified_run(c: &Connection, agent_id: &str, bucket: &str, passed: bool, cost: Option<&serde_json::Value>, counts: i64,
                    failure_type: Option<&str>) -> String {
    let (mid, tid) = task(c, bucket);
    let rid = db::new_id("run");
    let t = db::now();
    c.execute(
        "INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, verified, cost) VALUES (?,?,?,?,?,?,?,?,1,?)",
        rusqlite::params![rid, mid, tid, agent_id, t, t, "done", passed as i64, db::dumps(cost.unwrap_or(&serde_json::json!({})))],
    ).unwrap();
    c.execute(
        "INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, failure_type, counts_for_merit, created_at) VALUES (?,?,?,?,?,?,?)",
        rusqlite::params![db::new_id("evl"), rid, "deterministic", passed as i64, failure_type, counts, t],
    ).unwrap();
    rid
}

/// Offline stand-in for the decision client (tests/helpers.ScriptedOllaya + the per-test Versioned/ConcurrentFake
/// variants): every knob Python tests poked at (script, model, runtime, effective model, extra meta) is a field.
pub mod scripted {
    use crate::error::Result;
    use crate::ollaya::Decider;
    use crate::plane::PlaneClient;
    use serde_json::{json, Map, Value};
    use std::sync::{Arc, Mutex};

    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    pub type Script = dyn Fn(&Value, &Value) -> Result<(Value, i64, Value)> + Send + Sync;

    pub enum Rt {
        /// client without `runtime()`
        Absent,
        Fixed(Value),
        /// `runtime()` returns None
        Unreadable,
    }

    pub struct Scripted {
        pub model: Mutex<String>,
        pub script: Mutex<Arc<Script>>,
        pub calls: Mutex<Vec<(Value, Value)>>,
        pub rt: Mutex<Rt>,
        pub effective: Mutex<Option<String>>,
        pub patch: Mutex<Map<String, Value>>,
    }

    pub fn meta() -> Value {
        json!({"state_truncated": false, "input_tokens": 10})
    }

    impl Scripted {
        /// `script(state, questions) -> answers`, latency 5, ScriptedOllaya meta.
        pub fn new(f: impl Fn(&Value, &Value) -> Value + Send + Sync + 'static) -> Arc<Scripted> {
            Self::full(move |s, q| Ok((f(s, q), 5, meta())))
        }

        pub fn full(f: impl Fn(&Value, &Value) -> Result<(Value, i64, Value)> + Send + Sync + 'static) -> Arc<Scripted> {
            Arc::new(Scripted {
                model: Mutex::new("scripted".into()),
                script: Mutex::new(Arc::new(f)),
                calls: Mutex::default(),
                // ScriptedOllaya.runtime() hashes the script's code and captured values: two scripts that answer
                // differently never share cached results. Here every client is its own runtime.
                rt: Mutex::new(Rt::Fixed(json!({"scripted": format!("s{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))}))),
                effective: Mutex::new(None),
                patch: Mutex::default(),
            })
        }

        /// `Versioned` in test_plane_window.py: model laya, runtime with server + digests, effective laya:en.
        pub fn versioned(f: impl Fn(&Value, &Value) -> Value + Send + Sync + 'static) -> Arc<Scripted> {
            let c = Self::new(f);
            *c.model.lock().unwrap() = "laya".into();
            *c.rt.lock().unwrap() = Rt::Fixed(Self::versioned_rt("d1"));
            *c.effective.lock().unwrap() = Some("laya:en".into());
            c
        }

        pub fn versioned_rt(multilingual: &str) -> Value {
            json!({"server": "0.7.1", "models": {"laya:en": "9e5247e3c4f50122c3f8decd0bb1369dae719538582ae882436852e36e700c80", "laya:multilingual": multilingual}})
        }

        pub fn set_script(&self, f: impl Fn(&Value, &Value) -> Value + Send + Sync + 'static) {
            *self.script.lock().unwrap() = Arc::new(move |s, q| Ok((f(s, q), 5, meta())));
        }

        pub fn n_calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl Decider for Scripted {
        fn decide_full(&self, state: &Value, questions: &Value) -> Result<(Value, i64, Value)> {
            self.calls.lock().unwrap().push((state.clone(), questions.clone()));
            let script = self.script.lock().unwrap().clone();
            let (a, lat, mut m) = script(state, questions)?;
            if let Some(e) = &*self.effective.lock().unwrap() {
                m["effective_model"] = json!(e);
            }
            for (k, v) in self.patch.lock().unwrap().iter() {
                m[k] = v.clone();
            }
            Ok((a, lat, m))
        }
    }

    impl PlaneClient for Scripted {
        fn model(&self) -> Option<String> {
            Some(self.model.lock().unwrap().clone())
        }
        fn runtime(&self) -> Option<Option<Value>> {
            match &*self.rt.lock().unwrap() {
                Rt::Absent => None,
                Rt::Fixed(v) => Some(Some(v.clone())),
                Rt::Unreadable => Some(None),
            }
        }
    }

    pub fn noul_ans(p: f64) -> Value {
        json!({"type": "noul", "noul": p})
    }

    pub fn choice_ans(label: &str, probs: Value) -> Value {
        let conf = probs.get(label).and_then(|v| v.as_f64()).unwrap_or(0.9);
        json!({"type": "choice", "choice": label, "confidence": conf, "probabilities": probs})
    }

    pub fn score_ans(level: i64, n: i64) -> Value {
        score_ans_conf(level, n, 0.8)
    }

    pub fn score_ans_conf(level: i64, n: i64, conf: f64) -> Value {
        let probs: Map<String, Value> = (0..n).map(|i| (i.to_string(), json!(if i == level { conf } else { (1.0 - conf) / (n - 1) as f64 }))).collect();
        json!({"type": "score", "score": level as f64, "confidence": conf, "probabilities": probs})
    }
}
