//! Ports of the remaining run_intent-driven Python tests (test_acceptance_policy, test_false_acceptance,
//! test_worker_verification, test_repair, test_followup_loop, test_intent_compiler, test_readonly_answer and the run_intent
//! parts of test_outadmit, test_memory, test_security). Agents are faked at the CLI runner boundary like the Python
//! `run(cmd, **kw)` fakes; `Opts.planned` stands in for Python's `monkeypatch(classify.classify)` (pinned fingerprint).
use crate::adapters::{Captured, RunError, RunSpec};
use crate::db;
use crate::orchestrator::{run_intent, Env, Opts, Outcome};
use crate::orchestrator_tests::{claude_full, h, H};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

type Ledger = Arc<Mutex<Vec<String>>>;
type Files = &'static [(&'static str, &'static str)];
type Reply = Result<Captured, RunError>;

const GREET: &str = "def greet():\n    return 'hi'\n";
const NONE: Files = &[];
const GREET_ONLY: Files = &[("app.py", GREET)];
const BOTH: Files = &[("app.py", GREET), ("suite_ok.txt", "ok")];
const TEXT: &str = "add a greeting function to app.py";
const CONTRACT: [&str; 2] = ["grep -q greet app.py", "test -f suite_ok.txt"];

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn ledger() -> Ledger {
    Arc::new(Mutex::new(vec![]))
}

fn n(l: &Ledger) -> usize {
    l.lock().unwrap().len()
}

/// tests/test_spine.claude_runner
fn reply(s: &RunSpec, status: &str, files: &[(&str, &str)], raw: Option<&str>) -> Reply {
    for (name, content) in files {
        std::fs::write(s.cwd.join(name), content).unwrap();
    }
    let result = raw.map(String::from)
        .unwrap_or_else(|| json!({"STATUS": status, "RESULT": "app.py prints hi", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}).to_string());
    claude_full(&result)
}

/// test_acceptance_policy.scripted: steps of (status, files); records every executor call; the last step repeats.
fn scripted(steps: Vec<(&'static str, Files)>, l: &Ledger) -> impl Fn(&RunSpec) -> Reply + Send + Sync {
    let l = l.clone();
    let i = AtomicUsize::new(0);
    move |s| {
        let (status, files) = steps[i.fetch_add(1, SeqCst).min(steps.len() - 1)];
        l.lock().unwrap().push(s.cmd.join(" "));
        reply(s, status, files, None)
    }
}

/// test_acceptance_policy.go: write allowed + the contract, then per-test overrides.
fn opts(f: impl FnOnce(&mut Opts)) -> Opts {
    let mut o = Opts { allow_write: true, verify_cmds: strs(&CONTRACT), ..Default::default() };
    f(&mut o);
    o
}

fn go(h: &H, proj: &Path, run: &crate::orchestrator::SyncRunner, f: impl FnOnce(&mut Opts)) -> Outcome {
    h.run(TEXT, proj, &opts(f), run)
}

fn setup() -> (H, PathBuf) {
    let h = h();
    h.agent("claude:default@haiku");
    let proj = h.repo("proj");
    (h, proj)
}

fn kinds(c: &Connection) -> Vec<String> {
    c.prepare("SELECT kind FROM events ORDER BY ts, rowid").unwrap().query_map([], |r| r.get(0)).unwrap().map(|k| k.unwrap()).collect()
}

fn has_kind(c: &Connection, k: &str) -> bool {
    kinds(c).iter().any(|x| x == k)
}

fn tokens(c: &Connection) -> f64 {
    c.query_row("SELECT coalesce(sum(json_extract(cost, '$.total_tokens')), 0) FROM runs", [], |r| r.get(0)).unwrap()
}

fn conflicts(c: &Connection) -> Vec<String> {
    c.prepare("SELECT payload FROM events WHERE kind='executor_report_conflict' ORDER BY ts, rowid").unwrap()
        .query_map([], |r| r.get::<_, String>(0)).unwrap()
        .map(|p| db::loads(Some(&p.unwrap())).unwrap().unwrap()["executor_report"].as_str().unwrap_or("").to_string()).collect()
}

fn run_meta(c: &Connection, run_id: &str) -> Value {
    let m: Option<String> = c.query_row("SELECT metadata FROM runs WHERE run_id=?", [run_id], |r| r.get(0)).unwrap();
    db::loads(m.as_deref()).unwrap().unwrap_or(json!({}))
}

/// `SELECT * FROM runs ORDER BY started_at` as (run_id, failure_type, metadata)
fn runs(c: &Connection) -> Vec<(String, Option<String>, Value)> {
    let ids: Vec<(String, Option<String>)> = c.prepare("SELECT run_id, failure_type FROM runs ORDER BY started_at, rowid").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|x| x.unwrap()).collect();
    ids.into_iter().map(|(id, ft)| { let m = run_meta(c, &id); (id, ft, m) }).collect()
}

fn last_run_meta(c: &Connection) -> Value {
    let id: String = c.query_row("SELECT run_id FROM runs ORDER BY started_at DESC, rowid DESC LIMIT 1", [], |r| r.get(0)).unwrap();
    run_meta(c, &id)
}

fn merit_rows(c: &Connection) -> i64 {
    c.query_row("SELECT count(*) FROM evaluations WHERE counts_for_merit=1", [], |r| r.get(0)).unwrap()
}

fn merit_failures(c: &Connection) -> i64 {
    c.query_row("SELECT count(*) FROM evaluations WHERE counts_for_merit=1 AND passed=0", [], |r| r.get(0)).unwrap()
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

mod acceptance_policy {
    use super::*;

    #[test]
    fn pinned_worker_must_be_eligible_and_runs_alone() {
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("DONE", BOTH)], &calls), |o| o.agent = Some("codex:default@gpt".into()));
        assert!(out.state == "BLOCKED" && out.message.contains("codex:default@gpt is not eligible"), "{} {}", out.state, out.message);
        assert_eq!(n(&calls), 0);
        let out = go(&h, &proj, &scripted(vec![("DONE", BOTH)], &calls), |o| o.agent = Some("claude:default@haiku".into()));
        assert!(out.state == "ARCHIVED" && n(&calls) == 1, "{} {}", out.state, out.message);
    }

    #[test]
    fn check_failure_overrides_done() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY)], &ledger()), |o| o.max_attempts = Some(1));
        assert!(out.state == "FAILED" && out.accepted == Some(false) && out.failure_type.as_deref() == Some("MODEL"), "{} {:?}", out.state, out.failure_type);
        assert_eq!((out.executor_report.as_deref(), out.acceptance_state.as_deref()), (Some("DONE"), Some("rejected")));
        assert_eq!(conflicts(&h.conn), ["DONE"]); // the report lied; kept for calibration
    }

    #[test]
    fn check_success_overrides_partial_with_zero_retry() {
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("PARTIAL", BOTH)], &calls), |_| {});
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && n(&calls) == 1, "{} {}", out.state, out.message);
        assert_eq!((out.executor_report.as_deref(), out.acceptance_state.as_deref()), (Some("PARTIAL"), Some("accepted")));
        assert!(!has_kind(&h.conn, "retry.scheduled") && !has_kind(&h.conn, "gate.raised"));
        assert_eq!(conflicts(&h.conn), ["PARTIAL"]);
        let src: String = h.conn.query_row("SELECT acceptance_source FROM runs WHERE run_id=?", [out.run_id.as_ref().unwrap()], |r| r.get(0)).unwrap();
        assert_eq!(src, "deterministic");
        let meta = run_meta(&h.conn, out.run_id.as_ref().unwrap());
        assert_eq!((meta["executor_report"].as_str(), meta["acceptance_state"].as_str()), (Some("PARTIAL"), Some("accepted"))); // report preserved
        assert_eq!(count(&h.conn, "SELECT count(*) FROM runs WHERE mode='verification'"), 0); // no reviewer either
    }

    #[test]
    fn tree_sequence_second_successful_attempt_terminates_the_mission() {
        // Attempt 1: task check passes, full suite fails (DONE). Attempt 2: everything passes, worker says PARTIAL.
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY), ("PARTIAL", BOTH)], &calls), |_| {});
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && out.attempt == 2, "{} {}", out.state, out.message);
        let states: Vec<&str> = out.attempts.iter().map(|a| a["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["FAILED", "ARCHIVED"]);
        assert!(n(&calls) == 2 && tokens(&h.conn) == 240.0); // the call/token ledger: nothing after the second attempt
        let k = kinds(&h.conn);
        assert!(k.iter().filter(|x| *x == "retry.scheduled").count() == 1 && !k.iter().any(|x| x == "retry.stopped"));
        assert_eq!(count(&h.conn, "SELECT count(*) FROM runs"), 2);
    }

    #[test]
    fn repeated_already_satisfied_intent_needs_zero_executor_calls() {
        let (h, proj) = setup();
        let calls = ledger();
        let first = go(&h, &proj, &scripted(vec![("DONE", BOTH)], &calls), |_| {});
        assert!(first.accepted == Some(true) && n(&calls) == 1);
        // land the accepted work, then ask for the same thing again
        let o = std::process::Command::new("git").args(["merge", "-q", first.branch.as_deref().unwrap()]).current_dir(&proj).output().unwrap();
        assert!(o.status.success());
        let before = tokens(&h.conn);
        let out = go(&h, &proj, &scripted(vec![("DONE", NONE)], &calls), |_| {});
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true) && out.acceptance_state.as_deref() == Some("already_satisfied"), "{} {}", out.state, out.message);
        assert!(n(&calls) == 1 && tokens(&h.conn) == before && out.run_id.is_none());
        assert!(has_kind(&h.conn, "intent.already_satisfied"));
    }

    #[test]
    fn repeated_intent_that_is_not_satisfied_still_runs() {
        let (h, proj) = setup();
        let calls = ledger();
        go(&h, &proj, &scripted(vec![("DONE", NONE)], &calls), |o| o.max_attempts = Some(1)); // fails, nothing landed
        let before = n(&calls);
        go(&h, &proj, &scripted(vec![("DONE", BOTH)], &calls), |_| {});
        assert_eq!(n(&calls), before + 1);
    }

    #[test]
    fn identical_failure_without_new_evidence_cannot_loop() {
        let (h, proj) = setup();
        let calls = ledger();
        // the check output carries a fresh timing every time: that is noise, not new evidence
        let flaky = "sh -c 'echo failed in 1.$RANDOM s with $RANDOM errors; exit 1'";
        let out = go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY)], &calls), |o| o.verify_cmds = strs(&[flaky]));
        assert!(out.state == "FAILED" && n(&calls) == 2, "{} {}", out.state, n(&calls)); // one corrective retry, then the repeat is refused
        assert!(out.message.contains("same failure repeated") && has_kind(&h.conn, "retry.stopped"), "{}", out.message);
    }

    #[test]
    fn retry_context_is_compact_and_never_carries_the_previous_transcript() {
        let (h, proj) = setup();
        let calls = ledger();
        let marker = "RAW-TRANSCRIPT-MARKER";
        let noisy = json!({"STATUS": "PARTIAL", "RESULT": format!("{}{}", "x".repeat(400), marker.repeat(50)), "EVIDENCE": [],
                           "NEXT_ACTION": format!("{}{}", "y".repeat(400), marker)}).to_string();
        let first = AtomicUsize::new(0);
        let l = calls.clone();
        let run = move |s: &RunSpec| {
            l.lock().unwrap().push(s.cmd.join(" "));
            reply(s, "DONE", NONE, (first.fetch_add(1, SeqCst) == 0).then_some(noisy.as_str()))
        };
        go(&h, &proj, &run, |o| o.max_attempts = Some(2));
        let c = calls.lock().unwrap().clone();
        assert!(c.len() == 2 && c[1].contains("PRIOR ATTEMPT WAS NOT ACCEPTED") && !c[1].contains(marker), "{}", c.len());
        let retry = c[1].split("PRIOR ATTEMPT WAS NOT ACCEPTED").nth(1).unwrap();
        assert!(retry.chars().count() < crate::orchestrator::RETRY_TEXT_MAX + 1500); // bounded: facts + required correction, not a replay
    }

    #[test]
    fn unparsed_reply_with_fully_passing_contract_is_accepted_without_retry() {
        let (h, proj) = setup();
        let calls = ledger();
        let l = calls.clone();
        let run = move |s: &RunSpec| {
            l.lock().unwrap().push(String::new());
            reply(s, "DONE", BOTH, Some("all done!"))
        };
        let out = go(&h, &proj, &run, |_| {});
        assert!(out.accepted == Some(true) && n(&calls) == 1 && out.executor_report.is_none(), "{} {:?}", out.message, out.executor_report);
        assert_eq!(conflicts(&h.conn), ["UNPARSED"]);
    }

    #[test]
    fn unparsed_reply_with_failing_contract_is_still_a_task_failure() {
        let (h, proj) = setup();
        let run = |s: &RunSpec| reply(s, "DONE", GREET_ONLY, Some("done"));
        let out = go(&h, &proj, &run, |o| o.max_attempts = Some(1));
        assert!(out.accepted == Some(false) && out.failure_type.as_deref() == Some("MODEL"), "{:?}", out.failure_type);
    }

    #[test]
    fn acceptance_contract_digest_is_persisted_and_stable() {
        let (h, proj) = setup();
        let a = go(&h, &proj, &scripted(vec![("DONE", BOTH)], &ledger()), |_| {});
        let b = go(&h, &proj, &scripted(vec![("DONE", BOTH)], &ledger()), |o| o.verify_cmds = strs(&[CONTRACT[1], CONTRACT[0]]));
        let d: Vec<String> = [&a, &b].iter().map(|o| run_meta(&h.conn, o.run_id.as_ref().unwrap())["acceptance_contract_digest"].as_str().unwrap().to_string()).collect();
        assert!(d[0] == d[1] && Some(&d[0]) == a.acceptance_contract_digest.as_ref() && d[0].len() == 16, "{d:?}");
    }
}

mod false_acceptance {
    use super::*;

    #[test]
    fn unchanged_tree_with_baseline_green_check_is_not_accepted() {
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("DONE", NONE)], &calls), |o| { o.verify_cmds = strs(&["test -f app.py"]); o.max_attempts = Some(3); });
        assert!(out.accepted == Some(false) && out.failure_type.as_deref() == Some("VERIFICATION") && out.executor_report.as_deref() == Some("DONE"),
                "{:?} {:?} {}", out.accepted, out.failure_type, out.message);
        assert_eq!(n(&calls), 1, "VERIFICATION is not fixable by retrying the same executor");
        assert_eq!(merit_rows(&h.conn), 0, "an unproven result must not move anyone's merit");
        assert_eq!(last_run_meta(&h.conn)["evidence_strength"], "non_discriminating");
        assert!(has_kind(&h.conn, "intent.already_satisfied_suspected"));
    }

    #[test]
    fn unchanged_tree_without_checks_is_not_self_report_accepted() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &scripted(vec![("DONE", NONE)], &ledger()), |o| o.verify_cmds = vec![]);
        assert_ne!(out.accepted, Some(true));
    }

    #[test]
    fn discriminating_check_accepts_and_counts() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY)], &ledger()), |o| o.verify_cmds = strs(&["grep -q greet app.py"]));
        assert!(out.accepted == Some(true) && out.acceptance_state.as_deref() == Some("accepted"), "{}", out.message);
        assert_eq!(last_run_meta(&h.conn)["evidence_strength"], "discriminating");
        assert!(has_kind(&h.conn, "verification.baseline") && merit_rows(&h.conn) == 1);
    }

    #[test]
    fn change_that_baseline_checks_cannot_distinguish_is_accepted_without_merit() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &scripted(vec![("DONE", &[("new.py", "x = 1\n")])], &ledger()), |o| o.verify_cmds = strs(&["test -f app.py"]));
        assert_eq!(out.accepted, Some(true), "{}", out.message);
        assert_eq!(last_run_meta(&h.conn)["evidence_strength"], "non_discriminating");
        assert_eq!(merit_rows(&h.conn), 0);
    }

    #[test]
    fn repeat_never_short_circuits_without_a_prior_accepted_run() {
        let (h, proj) = setup();
        let calls = ledger();
        go(&h, &proj, &scripted(vec![("DONE", NONE)], &calls), |o| o.verify_cmds = strs(&["test -f app.py"]));
        let out = go(&h, &proj, &scripted(vec![("DONE", NONE)], &calls), |o| o.verify_cmds = strs(&["test -f app.py"]));
        assert!(n(&calls) == 2 && out.acceptance_state.as_deref() != Some("already_satisfied"));
    }

    #[test]
    fn check_that_cannot_fail_is_not_an_authoritative_contract() {
        let (h, proj) = setup();
        let out = go(&h, &proj, &scripted(vec![("PARTIAL", GREET_ONLY)], &ledger()), |o| { o.verify_cmds = strs(&["true"]); o.max_attempts = Some(1); });
        assert_ne!(out.accepted, Some(true), "PARTIAL + a vacuous check must not be accepted on the check alone");
        assert!(has_kind(&h.conn, "contract.weak_check"));
    }
}

mod worker_verification {
    use super::*;

    fn setup() -> (H, PathBuf) {
        let (h, proj) = super::setup();
        h.conn.execute("UPDATE agents SET model='haiku' WHERE agent_id='claude:default@haiku'", []).unwrap();
        (h, proj)
    }

    #[test]
    fn claude_gets_only_the_declared_commands() {
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY)], &calls), |o| o.verify_cmds = strs(&["grep -q greet app.py"]));
        let cmd = calls.lock().unwrap()[0].clone();
        assert!(cmd.contains("--allowedTools Bash(grep -q greet app.py)") && cmd.contains("YOU MAY RUN exactly these commands"), "{cmd}");
        assert!(has_kind(&h.conn, "mandate.worker_verification_admitted"));
        assert!(out.accepted == Some(true) && out.acceptance_state.as_deref() == Some("accepted"), "host verification still decides");
    }

    #[test]
    fn no_grant_for_read_only_unsafe_checks_or_when_revoked() {
        let (h, proj) = setup();
        let calls = ledger();
        go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY)], &calls), |o| o.verify_cmds = strs(&["grep greet app.py | head -1"]));
        assert!(!calls.lock().unwrap()[0].contains("--allowedTools"));
        calls.lock().unwrap().clear();
        db::set_config(&h.conn, "worker.verify_permission", &json!(false), "revoked by the Sovereign", "active").unwrap();
        go(&h, &proj, &scripted(vec![("DONE", GREET_ONLY)], &calls), |o| o.verify_cmds = strs(&["grep -q greet app.py"]));
        let c = calls.lock().unwrap()[0].clone();
        assert!(!c.contains("--allowedTools") && !c.contains("YOU MAY RUN"), "{c}");
    }
}

mod repair {
    use super::*;

    const A: Files = &[("a.txt", "1")];
    const B: Files = &[("b.txt", "2")];
    const X: Files = &[("x.txt", "1")];
    const ALPHA: Files = &[("state.txt", "alpha")];
    const BETA: Files = &[("state.txt", "beta")];
    const GAMMA: Files = &[("state.txt", "gamma")];
    const DELTA: Files = &[("state.txt", "delta")];

    #[test]
    fn defect_is_repaired_on_the_failed_branch() {
        let (h, proj) = setup();
        let calls = ledger();
        // a.txt only survives if attempt 2 started from attempt 1's branch
        let out = go(&h, &proj, &scripted(vec![("DONE", A), ("DONE", B)], &calls), |o| o.verify_cmds = strs(&["test -f a.txt && test -f b.txt"]));
        assert!(out.accepted == Some(true) && n(&calls) == 2 && out.attempt == 2, "{} {}", out.message, n(&calls));
        let r = runs(&h.conn);
        let (first, second) = (&r[0], &r[1]);
        assert!(first.2["failure_origin"] == "implementation_defect" && first.1.as_deref() == Some("MODEL"));
        assert_eq!(second.2["evidence_strength"], "discriminating"); // the repair turned a red check green
        let c = calls.lock().unwrap().clone();
        assert!(c[1].contains("REPAIR it") && !c[0].contains("REPAIR it"));
    }

    #[test]
    fn repair_budget_is_bounded() {
        let (h, proj) = setup();
        let calls = ledger(); // each attempt fails differently: progress, but still bounded
        db::set_config(&h.conn, "retry.max_repairs", &json!(0), "test", "active").unwrap();
        let out = go(&h, &proj, &scripted(vec![("DONE", ALPHA), ("DONE", BETA), ("DONE", GAMMA), ("DONE", DELTA)], &calls),
                     |o| o.verify_cmds = strs(&["sh -c 'cat state.txt; exit 1'"]));
        assert!(out.accepted == Some(false) && n(&calls) == 1 && out.message.contains("repair budget spent"), "{} {}", n(&calls), out.message);
    }

    #[test]
    fn same_agent_repair_hits_the_identical_failure_breaker() {
        let (h, proj) = setup();
        let calls = ledger();
        db::set_config(&h.conn, "retry.max_attempts", &json!(6), "test", "active").unwrap();
        let out = go(&h, &proj, &scripted(vec![("DONE", ALPHA), ("DONE", BETA), ("DONE", GAMMA)], &calls),
                     |o| o.verify_cmds = strs(&["sh -c 'cat state.txt; exit 1'"]));
        assert!(out.accepted == Some(false) && n(&calls) == 2 && out.message.contains("identical-failure breaker"), "{} {}", n(&calls), out.message);
    }

    #[test]
    fn host_environment_failure_is_not_retried_nor_blamed() {
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("DONE", X)], &calls), |o| o.verify_cmds = strs(&["sh -c 'echo swiftc: command not found; exit 1'"]));
        assert!(out.failure_type.as_deref() == Some("ENVIRONMENT") && n(&calls) == 1 && out.message.contains("host environment"), "{:?} {}", out.failure_type, out.message);
        assert_eq!(merit_failures(&h.conn), 0);
        assert_eq!(count(&h.conn, "SELECT healthy FROM agents"), 1);
        assert!(!crate::security::truthy(&runs(&h.conn)[0].2.get("circuit").cloned().unwrap_or(Value::Null)));
    }

    #[test]
    fn dependency_failure_is_attributed_and_not_retried() {
        let (h, proj) = setup();
        let calls = ledger();
        let out = go(&h, &proj, &scripted(vec![("DONE", X)], &calls),
                     |o| o.verify_cmds = strs(&["sh -c 'echo ERROR: No matching distribution found for foo; exit 1'"]));
        assert!(out.failure_type.as_deref() == Some("DEPENDENCY") && n(&calls) == 1, "{:?} {}", out.failure_type, n(&calls));
        assert_eq!(merit_failures(&h.conn), 0);
    }

    #[test]
    fn origin_table() {
        use crate::verify::origin;
        let bad = json!({"passed": false, "results": [{"cmd": "c", "exit_code": 1, "tail": "boom"}]});
        assert_eq!(origin(Some("MODEL"), Some(&bad), &strs(&["f"])).as_deref(), Some("implementation_defect"));
        assert_eq!(origin(Some("MODEL"), Some(&bad), &[]).as_deref(), Some("no_implementation"));
        assert_eq!(origin(Some("MODEL"), None, &[]).as_deref(), Some("no_result"));
        assert_eq!(origin(Some("VERIFICATION"), Some(&json!({"passed": true, "results": []})), &[]).as_deref(), Some("unproven"));
        assert_eq!(origin(Some("VERIFICATION"), Some(&json!({"passed": false, "results": [{"exit_code": 127, "tail": ""}]})), &[]).as_deref(), Some("verifier_cannot_run"));
        assert_eq!(origin(None, Some(&bad), &[]), None);
    }
}

mod followup_loop {
    use super::*;
    use crate::{feed, ingress, orchestrator};

    const FTEXT: &str = "rework the onboarding copy wording";

    fn run(h: &H, text: &str, extra: impl FnOnce(&mut Opts)) -> Outcome {
        if count(&h.conn, "SELECT count(*) FROM agents") == 0 {
            h.agent("claude:default@haiku");
        }
        let proj = h.tmp.path().join("proj");
        let proj = if proj.exists() { proj } else { h.repo("proj") };
        let mut o = Opts { read_only: true, ..Default::default() };
        extra(&mut o);
        h.run(text, &proj, &o, &crate::orchestrator_tests::spine_runner("DONE", &[], None))
    }

    fn notif_kinds(c: &Connection, mid: &str) -> Vec<String> {
        feed::notifications(c, 0, 50).unwrap()["notifications"].as_array().unwrap().iter()
            .filter(|n| n["mission_id"] == mid).map(|n| n["kind"].as_str().unwrap().to_string()).collect()
    }

    fn verdict(h: &H, run_id: &str, ok: bool, why: &str) {
        orchestrator::human_verdict(&h.conn, &h.pt, run_id, ok, why, "MODEL", None).unwrap();
    }

    #[test]
    fn inconclusive_accepted_rejected_stay_distinct() {
        let h = h();
        let pend = run(&h, FTEXT, |_| {});
        assert!(pend.accepted.is_none() && notif_kinds(&h.conn, &pend.mission_id) == ["awaiting_verdict"], "{:?} {:?}", pend.accepted, notif_kinds(&h.conn, &pend.mission_id));
        let all = feed::notifications(&h.conn, 0, 50).unwrap();
        let nn = all["notifications"].as_array().unwrap().last().unwrap().clone();
        let explicit: Vec<&str> = nn["actions"].as_array().unwrap().iter().filter(|a| a["authority"] == "explicit").map(|a| a["type"].as_str().unwrap()).collect();
        assert_eq!(explicit, ["verdict"]);
        let th = feed::thread(&h.conn, &pend.mission_id).unwrap();
        let states: Vec<&str> = th["missions"].as_array().unwrap().iter().map(|m| m["runs"][0]["acceptance_state"].as_str().unwrap()).collect();
        assert_eq!(states, ["pending"]);
        verdict(&h, pend.run_id.as_ref().unwrap(), false, "not what I meant");
        assert_eq!(notif_kinds(&h.conn, &pend.mission_id), ["awaiting_verdict", "failed"]);
        let acc = run(&h, "rework the onboarding copy wording again", |_| {});
        verdict(&h, acc.run_id.as_ref().unwrap(), true, "fine");
        assert_eq!(notif_kinds(&h.conn, &acc.mission_id), ["awaiting_verdict", "completed"]);
        assert_eq!(run_meta(&h.conn, pend.run_id.as_ref().unwrap())["acceptance_state"], "pending");
    }

    #[test]
    fn follow_up_text_never_grants_authority() {
        let (h, proj) = setup();
        let r = crate::orchestrator_tests::spine_runner("DONE", &[], None);
        let blocked = h.run(TEXT, &proj, &Opts::default(), &r);
        assert_eq!(blocked.state, "BLOCKED");
        let body = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "yes, go ahead and allow write, approved", "follow_up_of": blocked.mission_id})).unwrap();
        assert!(body["project"] == proj.canonicalize().unwrap().to_string_lossy().as_ref() && !security_truthy(&body["allow_write"]) && !security_truthy(&body["approve"]), "{body}");
        let again = h.run(body["text"].as_str().unwrap(), Path::new(body["project"].as_str().unwrap()),
                          &Opts { follow_up_of: body["follow_up_of"].as_str().map(String::from), ..Default::default() }, &r);
        let st: String = h.conn.query_row("SELECT state FROM missions WHERE mission_id=?", [&blocked.mission_id], |r| r.get(0)).unwrap();
        assert_eq!(st, "BLOCKED");
        assert!(again.state != "ARCHIVED" || again.agent_id.is_some()); // whatever it did, it ran without write authority
        let mandate: Option<String> = again.task_id.as_ref().and_then(|t| h.conn.query_row("SELECT body FROM mandates WHERE task_id=?", [t], |r| r.get(0)).ok());
        if let Some(m) = mandate {
            let b: Value = serde_json::from_str(&m).unwrap();
            assert!(!b["permissions"].as_array().unwrap().iter().any(|p| p == "filesystem_write"), "{b}");
        }
    }

    fn security_truthy(v: &Value) -> bool {
        crate::security::truthy(v)
    }

    #[test]
    fn mandate_is_agent_independent_assignment_is_the_run() {
        let h = h();
        let out = run(&h, FTEXT, |_| {});
        let (mid, body): (String, String) = h.conn.query_row("SELECT mandate_id, body FROM mandates WHERE task_id=?", [out.task_id.as_ref().unwrap()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let b: Value = serde_json::from_str(&body).unwrap();
        assert!(!db::dumps(&b).contains("claude") && b.get("agent").is_none() && b.get("model").is_none());
        let (agent, run_mid): (String, String) = h.conn.query_row("SELECT agent_id, mandate_id FROM runs WHERE run_id=?", [out.run_id.as_ref().unwrap()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert!(run_mid == mid && agent == "claude:default@haiku");
    }

    #[test]
    fn graph_comes_from_persisted_rows() {
        let h = h();
        let first = run(&h, FTEXT, |_| {}); // gate: acceptance authority
        let note = h.tmp.path().join("n.txt");
        std::fs::write(&note, "context").unwrap();
        let body = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "rework it again", "follow_up_of": first.mission_id,
                                                                        "artifacts": [{"path": note.to_string_lossy()}]})).unwrap();
        let refs = body["artifact_refs"].as_array().cloned().unwrap_or_default();
        let r = crate::orchestrator_tests::spine_runner("DONE", &[], None);
        let second = h.run(body["text"].as_str().unwrap(), Path::new(body["project"].as_str().unwrap()),
                           &Opts { read_only: true, follow_up_of: Some(first.mission_id.clone()), artifact_refs: refs, ..Default::default() }, &r);
        verdict(&h, second.run_id.as_ref().unwrap(), true, "good");
        let g = feed::graph(&h.conn, &second.mission_id).unwrap();
        let types: std::collections::BTreeSet<&str> = g["nodes"].as_array().unwrap().iter().map(|n| n["type"].as_str().unwrap()).collect();
        for t in ["mission", "run", "gate", "artifact", "learning"] {
            assert!(types.contains(t), "{t} not in {types:?}");
        }
        let etypes: std::collections::BTreeSet<&str> = g["edges"].as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap()).collect();
        for t in ["follow_up", "executed_by", "gated_by", "attached", "learned"] {
            assert!(etypes.contains(t), "{t} not in {etypes:?}");
        }
        assert_eq!(g["root"], json!(first.mission_id));
    }

    #[test]
    fn next_steps_follow_the_state() {
        let h = h();
        let out = run(&h, FTEXT, |_| {});
        let ns = feed::next_steps(&h.conn, &out.mission_id).unwrap();
        assert!(ns["state"] == "VERIFYING" && ns["actions"].as_array().unwrap().iter().any(|a| a["type"] == "verdict") && !ns["suggestions"].as_array().unwrap().is_empty(), "{ns}");
    }
}

mod intent_compiler {
    use super::*;
    use crate::{daemon, feed, ingress};

    /// Python `_run`: returns the outcome and everything sent to the agent CLI.
    fn run(h: &H, text: &str, project: Option<&Path>, f: impl FnOnce(&mut Opts)) -> (Outcome, String) {
        let mut o = Opts::default();
        f(&mut o);
        let sent = ledger();
        let l = sent.clone();
        let runner = move |s: &RunSpec| {
            l.lock().unwrap().push(s.cmd.join(" "));
            reply(s, "DONE", NONE, None)
        };
        let mut env = Env::new(&h.settings, &h.pt);
        env.run = Some(&runner);
        let p = project.map(|p| p.to_string_lossy().into_owned());
        let out = run_intent(&h.conn, &env, text, p.as_deref(), &o).unwrap();
        let s = sent.lock().unwrap().join(" ");
        (out, s)
    }

    fn compiled(c: &Connection, mid: &str) -> Value {
        let p: String = c.query_row("SELECT payload FROM events WHERE kind='intent.compiled' AND mission_id=?", [mid], |r| r.get(0)).unwrap();
        serde_json::from_str(&p).unwrap()
    }

    #[test]
    fn change_without_write_permission_is_blocked_not_a_question() {
        let h = h();
        h.agent("claude:default@haiku");
        let (out, sent) = run(&h, "Authentication sistemindeki bug'ı düzelt.", Some(&h.repo("p")), |_| {});
        let c = compiled(&h.conn, &out.mission_id);
        assert!(out.state == "BLOCKED" && sent.is_empty(), "{} {sent}", out.state);
        assert_eq!((c["task_type"].as_str(), c["requires_write"].as_bool(), c["write_permission"].as_bool(), c["decision"].as_str()),
                   (Some("change"), Some(true), Some(false), Some("BLOCKED")), "{c}");
        assert!(out.message.contains("REQUESTED_TASK_TYPE: change") && out.message.contains("WRITE_PERMISSION: false"), "{}", out.message);
    }

    #[test]
    fn bare_follow_up_continues_the_parent_goal_never_its_authority() {
        let h = h();
        h.agent("claude:default@haiku");
        let repo = h.repo("p");
        let (parent, _) = run(&h, "add a greeting function to app.py", Some(&repo), |_| {});
        let pm = parent.mission_id.clone();
        let goal: String = h.conn.query_row("SELECT desired_outcome FROM intents WHERE intent_id=?", [&parent.intent_id], |r| r.get(0)).unwrap();
        // names no task of its own: still the change, still needs a grant
        let (ok, sent) = run(&h, "i approved this task", Some(&repo), |o| o.follow_up_of = Some(pm.clone()));
        assert!(ok.state == "BLOCKED" && sent.is_empty() && ok.message.contains("WRITE_PERMISSION: false"), "{}", ok.message);
        let row: (String, String) = h.conn.query_row("SELECT desired_outcome, raw_request FROM intents WHERE intent_id=?", [&ok.intent_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, (goal, "i approved this task".to_string()));
        // with the human's grant it is the parent's work; the verbatim words ride along, the request is not repeated
        let (_, sent) = run(&h, "devam et", Some(&repo), |o| {
            o.follow_up_of = Some(pm.clone());
            o.allow_write = true;
        });
        assert!(sent.contains("TASK_TYPE: change") && sent.contains("greeting") && sent.contains("USER_INTENT_VERBATIM: devam et"), "{sent}");
        assert!(!sent.contains("Earlier request") && sent.contains(&format!("continues mission {pm}")), "{sent}");
        // a question of its own stays a question
        let (why, _) = run(&h, "why did it fail?", Some(&repo), |o| o.follow_up_of = Some(pm.clone()));
        assert!(why.fingerprint["bucket"] == "debugging" && why.fingerprint["mutates"] == false, "{}", why.fingerprint);
    }

    #[test]
    fn question_stays_question_even_with_write_permission() {
        let h = h();
        h.agent("claude:default@haiku");
        let (out, sent) = run(&h, "Router nasıl çalışıyor?", Some(&h.repo("p")), |o| o.allow_write = true);
        assert!(compiled(&h.conn, &out.mission_id)["task_type"] == "question" && sent.contains("TASK_TYPE: question"), "{sent}");
    }

    #[test]
    fn projectless_question_has_no_project_and_no_file_refs() {
        let h = h();
        h.agent("claude:default@haiku");
        let (out, sent) = run(&h, "please explain what an API is", None, |o| o.allow_write = true);
        let pid: Option<String> = h.conn.query_row("SELECT project_id FROM missions WHERE mission_id=?", [&out.mission_id], |r| r.get(0)).unwrap();
        assert!(pid.is_none());
        assert!(sent.contains("PROJECT: none") && sent.contains("cite no files") && sent.contains("MISSION: explain what an API is"), "{sent}");
        assert_eq!(compiled(&h.conn, &out.mission_id)["write_permission"], json!(false));
    }

    #[test]
    fn projectless_change_is_blocked() {
        let h = h();
        h.agent("claude:default@haiku");
        let (out, sent) = run(&h, "fix the login bug", None, |o| o.allow_write = true);
        assert!(out.state == "BLOCKED" && sent.is_empty() && out.message.contains("PROJECT: none"), "{}", out.message);
    }

    #[test]
    fn ingress_never_guesses_a_project_and_allocates_ids() {
        let h = h();
        h.agent("claude:default@haiku");
        run(&h, "explain app.py", Some(&h.repo("recent")), |o| o.read_only = true); // a most-recent project exists
        let body = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "what is an API?", "origin": "dashboard"})).unwrap();
        assert!(body["project"].is_null() && body["project_how"] == "unresolved");
        assert!(body["intent_id"].as_str().unwrap().starts_with("int_") && body["mission_id"].as_str().unwrap().starts_with("mis_"));
        let named = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "explain recent app", "origin": "dashboard"})).unwrap();
        assert!(named["project"].as_str().unwrap().ends_with("/recent") && named["project_how"] == "named", "{named}");
    }

    #[test]
    fn preallocated_ids_name_the_persisted_rows() {
        let h = h();
        h.agent("claude:default@haiku");
        let body = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "explain app.py", "project": h.repo("p").to_string_lossy()})).unwrap();
        let (iid, mid) = (body["intent_id"].as_str().unwrap().to_string(), body["mission_id"].as_str().unwrap().to_string());
        let (out, _) = run(&h, body["text"].as_str().unwrap(), Some(Path::new(body["project"].as_str().unwrap())),
                           |o| { o.read_only = true; o.intent_id = Some(iid.clone()); o.mission_id = Some(mid.clone()); });
        assert_eq!((out.intent_id.as_str(), out.mission_id.as_str()), (iid.as_str(), mid.as_str()));
        let got: String = h.conn.query_row("SELECT intent_id FROM missions WHERE mission_id=?", [&mid], |r| r.get(0)).unwrap();
        assert_eq!(got, iid);
    }

    #[test]
    fn accepted_mission_is_a_row_before_it_runs() {
        let h = h();
        let body = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "explain app.py", "project": h.repo("p").to_string_lossy()})).unwrap();
        let mid = body["mission_id"].as_str().unwrap().to_string();
        let q = "SELECT state FROM missions WHERE mission_id=?";
        assert_eq!(h.conn.query_row(q, [&mid], |r| r.get::<_, String>(0)).unwrap(), "NEW"); // queryable while still queued
        assert_eq!(daemon::recover(&h.conn, &h.settings).unwrap(), std::slice::from_ref(&mid)); // lost queue -> FAILED, not a ghost
        assert_eq!(h.conn.query_row(q, [&mid], |r| r.get::<_, String>(0)).unwrap(), "FAILED");
    }

    #[test]
    fn unclassified_intent_is_pending_not_low() {
        let h = h();
        let body = ingress::prepare(&h.conn, &h.settings.home, &json!({"text": "explain app.py", "project": h.repo("p").to_string_lossy()})).unwrap();
        let iid = body["intent_id"].as_str().unwrap().to_string();
        let q = "SELECT classification_status FROM intents WHERE intent_id=?";
        assert_eq!(h.conn.query_row(q, [&iid], |r| r.get::<_, String>(0)).unwrap(), "pending");
        let th = feed::thread(&h.conn, body["mission_id"].as_str().unwrap()).unwrap();
        assert!(th["missions"].as_array().unwrap().iter().all(|i| i["risk"].is_null())); // readers see NULL, never 'low'
        h.agent("claude:default@haiku");
        run(&h, body["text"].as_str().unwrap(), Some(Path::new(body["project"].as_str().unwrap())),
            |o| { o.read_only = true; o.intent_id = Some(iid.clone()); o.mission_id = body["mission_id"].as_str().map(String::from); });
        assert_eq!(h.conn.query_row(q, [&iid], |r| r.get::<_, String>(0)).unwrap(), "classified");
    }
}

mod readonly_answer {
    use super::*;
    use crate::{classify, metrics, orchestrator, reviewer};

    /// `_ask`: `risk` pins the fingerprint (Python monkeypatches `classify.classify`); `needs_repository` None = unknown.
    fn ask_with(h: &H, risk: Option<&str>, needs_repository: Value, ret: Value) -> Outcome {
        h.agent("claude:default@haiku"); // the only agent: no independent reviewer exists
        let mut raw = json!({"STATUS": "DONE", "RESULT": "app.py prints hi", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9});
        for (k, v) in ret.as_object().unwrap() {
            raw[k] = v.clone();
        }
        let raw = raw.to_string();
        let o = Opts { read_only: true, planned: risk.map(|r| json!({"bucket": "research", "risk": r, "complexity": 1, "mutates": false, "needs_repository": needs_repository})),
                       ..Default::default() };
        h.run("which file prints hi, and where?", &h.repo("p"), &o, &|s: &RunSpec| reply(s, "DONE", NONE, Some(&raw)))
    }

    fn ask(h: &H, risk: &str, ret: Value) -> Outcome {
        ask_with(h, Some(risk), json!(true), ret)
    }

    fn source(h: &H, run_id: &str) -> String {
        h.conn.query_row("SELECT acceptance_source FROM runs WHERE run_id=?", [run_id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn grounded_done_answer_without_a_reviewer_waits_for_the_sovereign() {
        // Policy, not a bug: a medium-risk read-only answer with no check is never self-accepted, even when its file:line
        // refs resolve. With no second agent to review it, the Sovereign decides.
        let h = h();
        let out = ask(&h, "medium", json!({}));
        assert!(out.state == "VERIFYING" && out.accepted.is_none(), "{} {:?}", out.state, out.accepted);
        assert!(out.message.contains("independent verification could not resolve it"), "{}", out.message);
    }

    #[test]
    fn uncertainty_is_never_accepted() {
        for ret in [json!({"EVIDENCE": ["app.py:99"]}), json!({"EVIDENCE": ["ghost.py:1"]}), json!({"EVIDENCE": ["no references here"]}),
                    json!({"STATUS": "PARTIAL"}), json!({"STATUS": "INSUFFICIENT_EVIDENCE"})] {
            let h = h();
            let out = ask(&h, "medium", ret.clone());
            assert!(out.state != "ARCHIVED" && out.accepted != Some(true), "{ret}: {} {:?}", out.state, out.accepted);
        }
    }

    // --- low-risk source questions: Answer Evidence Gate (deterministic grounding; never proof of logical correctness) ---

    #[test]
    fn low_risk_grounded_question_is_accepted_without_a_reviewer() {
        let h = h();
        let out = ask(&h, "low", json!({})); // sole agent, no reviewer: the gate alone must settle it
        assert!(out.state == "ARCHIVED" && out.accepted == Some(true), "{} {}", out.state, out.message);
        assert_eq!(source(&h, out.run_id.as_ref().unwrap()), "answer_evidence");
    }

    #[test]
    fn low_risk_question_with_bad_reference_is_not_accepted() {
        for ret in [json!({"EVIDENCE": ["ghost.py:1"]}), json!({"EVIDENCE": ["app.py:99"]})] {
            let h = h();
            let out = ask(&h, "low", ret);
            assert!(out.accepted != Some(true) && out.state != "ARCHIVED");
        }
    }

    #[test]
    fn question_word_alone_does_not_make_risky_question_low() {
        for text in ["which production database table should I drop?", "Hangi dosyaları silmeliyim?"] {
            assert!(matches!(classify::rule_risk(text), Some("medium" | "high" | "critical")), "{text}");
        }
    }

    #[test]
    fn plain_source_questions_are_low() {
        let h = h();
        for text in ["Router hangi modüllerden oluşuyor?", "Where is the authentication handler?", "Bu fonksiyon ne yapıyor?"] {
            let fp = classify::classify(&h.conn, text, None, None).unwrap();
            assert!(fp.risk == "low" && !fp.mutates, "{text}: {} {}", fp.risk, fp.mutates);
        }
    }

    #[test]
    fn mutation_is_not_a_question() {
        let h = h();
        let fp = classify::classify(&h.conn, "Authentication sistemini düzelt", None, None).unwrap();
        assert!(fp.mutates); // a change keeps the write-authority gate; the evidence gate is question-only
    }

    #[test]
    fn unknown_needs_repository_goes_through_the_evidence_gate() {
        let h = h();
        let out = ask_with(&h, Some("low"), Value::Null, json!({"EVIDENCE": ["ghost.py:1"]})); // unknown goes through the gate: bad refs still fail
        assert!(out.accepted != Some(true) && out.state != "ARCHIVED");
    }

    #[test]
    fn unknown_needs_repository_grounded_is_accepted_by_the_gate_not_blindly() {
        let h = h();
        let out = ask_with(&h, Some("low"), Value::Null, json!({}));
        assert_eq!(source(&h, out.run_id.as_ref().unwrap()), "answer_evidence");
    }

    #[test]
    fn needs_repository_is_decided_by_the_question_not_by_ollaya() {
        let h = h();
        for (text, expected) in [("Python'da decorator nedir?", Some(false)), ("What is a REST API?", Some(false)), ("Explain how HTTP caching works", Some(false)),
                                 ("Bu projede router nerede?", Some(true)), ("app.py içindeki fonksiyonu açıkla", Some(true)), ("explain app.py", Some(true)),
                                 ("Where is the authentication handler?", Some(true)), ("Router hangi modüllerden oluşuyor?", None)] {
            assert_eq!(classify::classify(&h.conn, text, None, None).unwrap().needs_repository, expected, "{text}");
        }
    }

    #[test]
    fn out_of_scope_references_never_ground() {
        let h = h();
        let root = h.repo("p");
        std::fs::write(h.tmp.path().join("secret.py"), "x = 1\n").unwrap();
        std::os::unix::fs::symlink(h.tmp.path().join("secret.py"), root.join("link.py")).unwrap();
        for r in ["../secret.py:1", "link.py:1", "/etc/hosts:1"] {
            let (ok, bad) = reviewer::grounded(Some(&json!({"EVIDENCE": [r]})), &root);
            assert!(!ok && !bad.is_empty(), "{r}");
        }
        assert!(reviewer::grounded(Some(&json!({"EVIDENCE": ["app.py:1"]})), &root).0);
    }

    #[test]
    fn verification_economy_counts_gate_acceptance_and_human_overturn() {
        let h = h();
        let out = ask(&h, "low", json!({}));
        let m = metrics::verification_economy(&h.conn, None).unwrap();
        assert!(m["auto_accept_rate"] == 1.0 && m["paths"]["answer_evidence"]["false_acceptance_rate"].is_null(), "{m}"); // unaudited
        orchestrator::human_verdict(&h.conn, &h.pt, out.run_id.as_ref().unwrap(), false, "answer was wrong", "MODEL", None).unwrap();
        let p = &metrics::verification_economy(&h.conn, None).unwrap()["paths"]["answer_evidence"];
        assert!(p["audited"] == 1 && p["false_accepted"] == 1 && p["false_acceptance_rate"] == 1.0, "{p}");
    }
}

mod outadmit_spine {
    use super::*;
    use crate::{orchestrator, outadmit};

    #[test]
    fn spine_failed_check_records_the_finding_and_binds_the_verified_outcome() {
        let (h, proj) = setup();
        let cmd = "sh -c 'echo progress; echo \"error: boom in app.py:1\" >&2; exit 1'";
        let o = Opts { verify_cmds: strs(&[cmd]), max_attempts: Some(1), ..Default::default() };
        let out = h.run("summarize app.py", &proj, &o, &crate::orchestrator_tests::spine_runner("DONE", &[], None));
        assert_eq!(out.accepted, Some(false), "{}", out.message);
        let (mode, enforced, outcome, det): (String, i64, String, String) = h.conn.query_row(
            "SELECT mode, enforced, outcome, deterministic FROM gate_findings WHERE subsystem=?", [outadmit::SUBSYSTEM],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert!(mode == "shadow" && enforced == 0);
        assert_eq!(serde_json::from_str::<Value>(&outcome).unwrap(), json!({"bad": true, "verified": true, "accepted": false})); // verified truth reached the finding
        let ev = &out.evidence["checks"][0];
        let tail: Vec<char> = ev["tail"].as_str().unwrap().chars().collect();
        let last400: String = tail[tail.len().saturating_sub(400)..].iter().collect();
        assert!(ev["brief"].as_str() == Some(last400.as_str()) && ev.get("raw").is_none(), "{ev}"); // shadow: retry text unchanged
        assert!(serde_json::from_str::<Value>(&det).unwrap()["signal_lines_kept"].as_i64().unwrap() >= 1);
    }

    #[test]
    fn retry_text_uses_the_brief_when_there_is_one() {
        let mut hist = vec![json!({"agent_id": "a", "failure_type": "MODEL", "unmet": ["check failed: t (exit 1)"],
                                    "checks": [{"cmd": "t", "exit_code": 1, "tail": "TAIL".repeat(200), "brief": "THE CAUSE"}]})];
        let t = orchestrator::retry_text(&hist);
        assert!(t.contains("THE CAUSE") && !t.contains("TAILTAIL"));
        hist[0]["checks"][0].as_object_mut().unwrap().remove("brief");
        assert!(orchestrator::retry_text(&hist).contains("TAILTAIL"));
    }
}

mod memory_runs {
    use super::*;
    use crate::memory::{Embedder, EmbeddingUnavailable};

    const GROUPS: [&[&str]; 3] = [&["car", "automobile", "vehicle"], &["timeout", "latency", "slow"], &["router", "routing", "dispatch"]];

    struct Fake;
    impl Embedder for Fake {
        fn model(&self) -> &str {
            "fake-embed"
        }
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f64>>, EmbeddingUnavailable> {
            Ok(texts.iter().map(|t| {
                let lower = t.to_lowercase().replace('.', " ");
                let words: Vec<&str> = lower.split_whitespace().collect();
                let mut v: Vec<f64> = GROUPS.iter().map(|g| if words.iter().any(|w| g.contains(w)) { 1.0 } else { 0.0 }).collect();
                v.push(0.01);
                v
            }).collect())
        }
    }

    fn run_e(h: &H, text: &str, proj: &Path, o: &Opts, run: &crate::orchestrator::SyncRunner, e: Option<&dyn Embedder>) -> Outcome {
        let mut env = Env::new(&h.settings, &h.pt);
        env.run = Some(run);
        env.embedder = e;
        run_intent(&h.conn, &env, text, Some(&proj.to_string_lossy()), o).unwrap()
    }

    #[test]
    fn unverified_not_promoted() {
        let (h, proj) = setup();
        let out = h.run("summarize app.py", &proj, &Opts::default(), &crate::orchestrator_tests::spine_runner("DONE", &[], None)); // self-report only
        assert!(out.accepted == Some(true) && count(&h.conn, "SELECT count(*) FROM memory_documents") == 0, "{:?}", out.accepted);
    }

    #[test]
    fn proof2_lesson_reaches_later_related_mandate() {
        let (h, proj) = setup();
        let r = crate::orchestrator_tests::spine_runner("DONE", &[], None);
        let a = run_e(&h, "explain the routing in app.py", &proj, &Opts { verify_cmds: strs(&["test -f app.py"]), ..Default::default() }, &r, Some(&Fake));
        assert_eq!(a.state, "ARCHIVED", "{}", a.message);
        let et: String = h.conn.query_row("SELECT entity_type FROM memory_documents", [], |r| r.get(0)).unwrap();
        assert_eq!(et, "task_signature");
        let b = run_e(&h, "describe how dispatch works in app.py", &proj, &Opts { verify_cmds: strs(&["true"]), ..Default::default() }, &r, Some(&Fake));
        let body: String = h.conn.query_row("SELECT m.body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?", [&b.mission_id], |r| r.get(0)).unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert!(body["inputs"].as_array().unwrap().iter().any(|i| i["text"].as_str().is_some_and(|t| t.contains("explain the routing in app.py"))), "{body}");
    }

    #[test]
    fn failure_summary_remembered() {
        let (h, proj) = setup();
        let out = h.run(TEXT, &proj, &Opts { allow_write: true, verify_cmds: strs(&["grep -q nonexistent app.py"]), ..Default::default() },
                        &crate::orchestrator_tests::spine_runner("DONE", &[("app.py", "pass\n")], None));
        assert_eq!(out.failure_type.as_deref(), Some("MODEL"), "{}", out.message);
        let txt: String = h.conn.query_row("SELECT text FROM memory_documents WHERE entity_type='failure_summary'", [], |r| r.get(0)).unwrap();
        assert!(txt.contains("grep -q nonexistent"), "{txt}");
    }
}

mod security_runs {
    use super::*;
    use crate::{breakers, security};
    use crate::orchestrator_tests::spine_runner;

    fn go(h: &H, text: &str, proj: &Path, run: &crate::orchestrator::SyncRunner, f: impl FnOnce(&mut Opts)) -> Outcome {
        let mut o = Opts::default();
        f(&mut o);
        h.run(text, proj, &o, run)
    }

    fn default_run() -> impl Fn(&RunSpec) -> Reply + Send + Sync {
        spine_runner("DONE", &[], None)
    }

    #[test]
    fn expired_permission_blocks() {
        let (h, proj) = setup();
        let text = "summarize app.py and download the latest docs";
        let r = default_run();
        let out = go(&h, text, &proj, &r, |_| {});
        assert!(out.state == "BLOCKED" && out.message.contains("network"), "{} {}", out.state, out.message);
        let scope = proj.canonicalize().unwrap().to_string_lossy().into_owned();
        security::grant(&h.conn, "*", "network", &scope, Some(-1.0), "sovereign").unwrap(); // already expired
        assert_eq!(go(&h, text, &proj, &r, |_| {}).state, "BLOCKED");
        let pid = security::grant(&h.conn, "claude:default@haiku", "network", &scope, Some(1.0), "sovereign").unwrap();
        let ok = go(&h, text, &proj, &r, |_| {});
        assert_eq!(ok.state, "ARCHIVED", "{}", ok.message);
        assert_eq!(security::audit(&h.conn, ok.run_id.as_ref().unwrap()).unwrap()["grants_used"], json!([pid]));
        security::revoke(&h.conn, &pid).unwrap();
        assert_eq!(go(&h, text, &proj, &r, |_| {}).state, "BLOCKED");
    }

    #[test]
    fn grant_scope_is_enforced() {
        let (h, proj) = setup();
        security::grant(&h.conn, "*", "network", &h.tmp.path().join("elsewhere").to_string_lossy(), Some(24.0), "sovereign").unwrap();
        assert_eq!(go(&h, "summarize app.py and download the docs", &proj, &default_run(), |_| {}).state, "BLOCKED");
    }

    #[test]
    fn unfiltered_lane_read_only() {
        let h = h();
        let proj = h.repo("proj");
        let t = db::now();
        h.conn.execute("INSERT INTO agents(agent_id, adapter, display_name, enforces, unfiltered, healthy, status, status_reason, last_seen, created_at)
                        VALUES ('claude:default@unfiltered','claude','claude:default@unfiltered','[\"read\"]',1,1,'healthy','test',?,?)", [&t, &t]).unwrap();
        assert!(matches!(security::grant(&h.conn, "claude:default@unfiltered", "secrets", "*", Some(24.0), "sovereign"), Err(crate::error::Error::Permission(_))));
        assert_eq!(go(&h, "add a greeting to app.py", &proj, &default_run(), |o| o.allow_write = true).state, "BLOCKED");
        let out = go(&h, "summarize app.py", &proj, &default_run(), |_| {});
        assert!(out.agent_id.as_deref() == Some("claude:default@unfiltered") && out.state == "ARCHIVED", "{:?} {}", out.agent_id, out.message);
    }

    #[test]
    fn transient_provider_failure_parks_agent_and_routing_moves_on() {
        let h = h();
        h.agent("claude:default@haiku");
        h.agent("codex:default@x");
        let proj = h.repo("proj");
        let down = |_: &RunSpec| Ok(Captured { code: 1, stdout: json!({"is_error": true, "result": "overloaded (529)"}).to_string(), stderr: String::new() });
        let first = go(&h, "summarize app.py", &proj, &down, |o| o.max_attempts = Some(1));
        let parked = first.agent_id.clone().unwrap();
        assert_eq!(first.failure_type.as_deref(), Some("ENVIRONMENT"), "{}", first.message);
        let st: String = h.conn.query_row("SELECT status FROM agents WHERE agent_id=?", [&parked], |r| r.get(0)).unwrap();
        assert_eq!(st, "temporarily_failed");
        let nxt = go(&h, "summarize part 9 of app.py", &proj, &default_run(), |_| {});
        assert_ne!(nxt.agent_id.as_deref(), Some(parked.as_str()), "{}", nxt.message);
    }

    #[test]
    fn provider_storm_opens_circuit() {
        let (h, _proj) = setup();
        for _ in 0..3 {
            let (mid, tid) = crate::testutil::task(&h.conn, "research");
            h.conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, failure_type)
                            VALUES (?,?,?,?,?,?,'error','ENVIRONMENT')", rusqlite::params![db::new_id("run"), mid, tid, "claude:default@haiku", db::now(), db::now()]).unwrap();
        }
        assert!(breakers::provider_storm(&h.conn, "claude").unwrap());
        breakers::open_circuit(&h.conn, "claude").unwrap();
        let (status, md): (String, Option<String>) = h.conn.query_row("SELECT status, metadata FROM agents WHERE agent_id='claude:default@haiku'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let md = db::loads(md.as_deref()).unwrap().unwrap_or(json!({}));
        assert!(status == "temporarily_failed" && breakers::circuit_open(&json!({"metadata": md})));
    }

    #[test]
    fn cost_spike_flagged() {
        let (h, proj) = setup();
        for i in 0..3 {
            go(&h, &format!("explain part {i} of app.py"), &proj, &default_run(), |o| o.verify_cmds = strs(&["true"]));
        }
        let heavy = |_: &RunSpec| {
            let out = json!({"result": json!({"STATUS": "DONE", "RESULT": "x"}).to_string(),
                             "usage": {"input_tokens": 10_000_000, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}});
            Ok(Captured { code: 0, stdout: out.to_string(), stderr: String::new() })
        };
        go(&h, "explain part 7 of app.py", &proj, &heavy, |o| o.verify_cmds = strs(&["true"]));
        assert_eq!(count(&h.conn, "SELECT count(*) FROM events WHERE kind='breaker.cost_spike'"), 1);
    }

    #[test]
    fn daily_budget_blocks() {
        let (h, proj) = setup();
        go(&h, "explain app.py", &proj, &default_run(), |_| {});
        db::set_config(&h.conn, "budget.daily_tokens", &json!(50), "test", "active").unwrap();
        let out = go(&h, "explain app.py again", &proj, &default_run(), |_| {});
        assert!(out.state == "BLOCKED" && out.message.contains("budget"), "{} {}", out.state, out.message);
    }

    fn dump(c: &Connection, tables: &[&str]) -> String {
        use rusqlite::types::ValueRef;
        let mut s = String::new();
        for t in tables {
            let mut st = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let cols = st.column_count();
            let mut rows = st.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                for i in 0..cols {
                    match r.get_ref(i).unwrap() {
                        ValueRef::Text(b) | ValueRef::Blob(b) => s.push_str(&String::from_utf8_lossy(b)),
                        other => s.push_str(&format!("{other:?}")),
                    }
                }
            }
        }
        s
    }

    #[test]
    fn redaction_everywhere() {
        let (h, proj) = setup();
        let leak = format!("sk-ant-{}", "a".repeat(40));
        let raw = json!({"STATUS": "DONE", "RESULT": format!("found key {leak}")}).to_string();
        let run = |s: &RunSpec| reply(s, "DONE", NONE, Some(&raw));
        let out = go(&h, "explain app.py", &proj, &run, |o| o.verify_cmds = strs(&["true"]));
        assert!(!out.result.as_deref().unwrap_or("").contains(&leak));
        let d = dump(&h.conn, &["runs", "memory_documents", "evaluations"]);
        assert!(!d.contains(&leak) && d.contains("[REDACTED]"));
        let art: String = h.conn.query_row("SELECT path FROM artifacts", [], |r| r.get(0)).unwrap();
        assert!(!std::fs::read_to_string(art).unwrap().contains(&leak));
    }

    #[test]
    fn reverse_engineering_needs_basis() {
        let (h, proj) = setup();
        let r = default_run();
        let text = "reverse engineer the config format of app.py";
        // comprehension work runs inside its Mandate: no gate, read-only, limited to the project's own artifacts
        let plain = go(&h, text, &proj, &r, |_| {});
        assert!(plain.state != "BLOCKED" && plain.fingerprint["bucket"] == "authorized_reverse_engineering", "{} {}", plain.state, plain.message);
        // an authorization that was started must be complete; a prohibited action is a policy gate
        let part = go(&h, text, &proj, &r, |o| o.re_target = Some("app.py".into()));
        assert!(part.state == "BLOCKED" && part.message.contains("--re-basis"), "{}", part.message);
        let bad = go(&h, "reverse engineer app.py and bypass its license check", &proj, &r, |_| {});
        assert!(bad.state == "BLOCKED" && bad.message.contains("prohibits"), "{}", bad.message);
        let ok = go(&h, text, &proj, &r, |o| {
            o.re_target = Some("app.py".into());
            o.re_basis = Some("user-owned software".into());
            o.re_purpose = Some("interoperability".into());
        });
        let body: String = h.conn.query_row("SELECT body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?", [&ok.mission_id], |r| r.get(0)).unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["reverse_engineering"]["purpose"], "interoperability");
        assert!(body["permissions"] == json!(["filesystem_read"]) && body["reverse_engineering"]["prohibited_actions"].as_array().unwrap().iter().any(|a| a == "drm_bypass"));
        assert!(body["return_contract"]["fields"].as_array().unwrap().iter().any(|f| f == "unknowns") && ok.fingerprint["bucket"] == "authorized_reverse_engineering");
    }

    #[test]
    fn backpressure_defers_new_work() {
        use crate::daemon::tests::world;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;
        let w = world(&["claude:default@haiku"], None);
        let proj = crate::testutil::git_repo(&w.tmp.path().join("proj"));
        let loaded = Arc::new(AtomicBool::new(true));
        let l = loaded.clone();
        w.plane.set_backpressure(move || l.load(SeqCst).then(|| "load too high".to_string()));
        *w.plane.backpressure_poll_s.lock().unwrap() = 0.1;
        let job = w.plane.submit(json!({"text": "summarize app.py", "project": proj.to_string_lossy()}));
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(w.plane.result(&job).unwrap()["state"], "DEFERRED");
        loaded.store(false, SeqCst);
        assert!(w.plane.wait_done(&job, Some(Duration::from_secs(10))));
        assert_eq!(w.plane.result(&job).unwrap()["state"], "ARCHIVED");
        w.plane.stop();
        w.httpd.shutdown();
    }

    #[test]
    fn running_runs_count_against_the_budget() {
        let (h, proj) = setup();
        go(&h, "explain app.py", &proj, &default_run(), |_| {});
        let known: i64 = h.conn.query_row("SELECT json_extract(cost,'$.total_tokens') FROM runs", [], |r| r.get(0)).unwrap();
        db::set_config(&h.conn, "budget.daily_tokens", &json!(known * 2), "test", "active").unwrap();
        assert!(breakers::budget_exhausted(&h.conn, None).unwrap().is_none());
        h.conn.execute("UPDATE runs SET ended_at=NULL", []).unwrap(); // still executing in a parallel mission: committed spend
        h.conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) SELECT 'run_x', mission_id, task_id, agent_id, started_at, 'running' FROM runs", []).unwrap();
        assert!(breakers::budget_exhausted(&h.conn, None).unwrap().unwrap().contains("budget"));
    }
}
