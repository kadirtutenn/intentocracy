//! Verification, failure attribution and evaluation records. Evidence dominates self-report. Port of `verify.py`.
//! Checks are `serde_json::Value` (`{"passed": bool|null, "results": [{cmd, exit_code, seconds, tail, raw?}], "seconds"}`),
//! exactly the Python dict, so they round-trip into events and artifacts unchanged.
use crate::adapters::{run_proc, ExecResult, RunError, RunSpec, Runner, Watch};
use crate::db;
use crate::error::Result;
use crate::sandbox;
use crate::security::{redact, truthy};
use crate::util::{prefix, round_to, suffix, TempDir};
use regex::{Regex, RegexBuilder};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const FAILURE_TYPES: [&str; 11] = ["MODEL", "CONTEXT", "PROMPT", "SKILL", "TOOL", "ENVIRONMENT", "ROUTING", "DECOMPOSITION",
                                       "VERIFICATION", "PERMISSION", "DEPENDENCY"];
pub const HONEST_UNCERTAINTY: [&str; 2] = ["INSUFFICIENT_EVIDENCE", "BLOCKED"];
pub const PROVIDER_ERRORS: [&str; 24] = ["timed out", "timeout", "not supported", "subscription", "unauthorized", "auth", "rate limit", "quota",
    "overloaded", "429", "403", "401", "credit", "billing", "exhausted", "usage limit", "limit reached", "subscribe", "service unavailable",
    "502", "503", "504", "connection reset", "connection refused"];
pub const PROVIDER_ERRORS_NET: [&str; 4] = ["econnrefused", "econnreset", "could not resolve host", "network is unreachable"];
/// only these move an executor's reputation
pub const MERIT_FAILURES: [&str; 1] = ["MODEL"];
/// what the admission gate may read of a failing check's output (never persisted)
pub const RAW_CHARS: usize = 12000;

static ALWAYS_PASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\|\||;|&&)\s*(true|:|exit\s+0)\s*$|^\s*(true|:|exit\s+0)\s*$").unwrap());
static ENV_OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"command not found|unable to find utility|xcrun: error|could not resolve host|name resolution|no space left on device|operation not permitted|sandbox")
        .case_insensitive(true).build().unwrap()
});
static DEP_OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"no matching distribution|could not find a version that satisfies|ERESOLVE|unable to resolve dependenc|could not resolve dependencies")
        .case_insensitive(true).build().unwrap()
});

#[cfg(test)]
thread_local! {
    pub(crate) static INFER_OVERRIDE: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Deterministic checks the project already defines. Child-project stack decides, not Intentocracy.
pub fn infer_checks(workdir: &Path) -> Vec<String> {
    #[cfg(test)]
    if let Some(v) = INFER_OVERRIDE.with(|c| c.borrow().clone()) {
        return v; // tests monkeypatch `verify.infer_checks`
    }
    let w = workdir;
    let tests = w.join("tests").is_dir();
    if (w.join("pyproject.toml").exists() || w.join("pytest.ini").exists() || tests) && (tests || w.join("pytest.ini").exists()) {
        return vec![if w.join("uv.lock").exists() { "uv run pytest -q" } else { "python3 -m pytest -q" }.to_string()];
    }
    if w.join("package.json").exists() {
        if let Some(Ok(Value::Object(pkg))) = std::fs::read_to_string(w.join("package.json")).ok().map(|t| serde_json::from_str::<Value>(&t)) {
            if pkg.get("scripts").and_then(Value::as_object).is_some_and(|s| s.contains_key("test")) {
                return vec!["npm test --silent".into()];
            }
        }
    }
    if w.join("Package.swift").exists() {
        return vec!["swift build".into()];
    }
    if w.join("Cargo.toml").exists() {
        return vec!["cargo test -q".into()];
    }
    if w.join("go.mod").exists() {
        return vec!["go test ./...".into()];
    }
    vec![]
}

/// Checks that cannot fail (`... || true`, bare `true`): they prove nothing, so they never make a contract authoritative.
pub fn weak_checks(cmds: &[String]) -> Vec<String> {
    cmds.iter().filter(|c| ALWAYS_PASS.is_match(c.trim())).cloned().collect()
}

fn truthy_obj(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| truthy(v))
}

fn results(checks: &Value) -> &[Value] {
    checks.get("results").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn passed(checks: &Value) -> bool {
    checks.get("passed").is_some_and(truthy)
}

fn code(r: &Value) -> Option<i64> {
    r["exit_code"].as_i64()
}

/// Checks that FAIL on the unchanged baseline and PASS now: the only evidence that distinguishes the requested change
/// from the tree as it was. Empty = the checks would pass on an untouched tree (or no baseline exists).
pub fn discriminating(baseline: Option<&Value>, after: Option<&Value>) -> Vec<String> {
    let (Some(baseline), Some(after)) = (truthy_obj(baseline), truthy_obj(after)) else { return vec![] };
    let before: std::collections::HashMap<&str, Option<i64>> =
        results(baseline).iter().map(|r| (r["cmd"].as_str().unwrap_or(""), code(r))).collect();
    results(after)
        .iter()
        .filter(|r| code(r) == Some(0) && matches!(before.get(r["cmd"].as_str().unwrap_or("")), Some(Some(c)) if *c != 0))
        .map(|r| r["cmd"].as_str().unwrap_or("").to_string())
        .collect()
}

fn failing(checks: Option<&Value>) -> Vec<&Value> {
    checks.map(|c| results(c).iter().filter(|r| code(r) != Some(0)).collect()).unwrap_or_default()
}

/// Where a failure came from, finer than the failure type, and what a retry can do about it:
/// implementation_defect (the executor's own change breaks a check: repair it on its branch), no_implementation,
/// no_result, unproven (nothing changed / checks cannot discriminate), unattainable_contract, verifier_cannot_run,
/// verifier_environment (host toolchain/network), dependency, provider. None when there is no failure.
pub fn origin(failure: Option<&str>, checks: Option<&Value>, changed: &[String]) -> Option<String> {
    let failure = failure?;
    let bad = failing(checks);
    Some(match failure {
        "VERIFICATION" => {
            if bad.iter().any(|r| matches!(code(r), Some(126 | 127))) {
                "verifier_cannot_run"
            } else if checks.is_some_and(|c| truthy(c) && passed(c)) {
                "unproven"
            } else {
                "unattainable_contract"
            }
            .into()
        }
        "ENVIRONMENT" => if bad.is_empty() { "provider" } else { "verifier_environment" }.into(),
        "DEPENDENCY" => "dependency".into(),
        "MODEL" => if bad.is_empty() { "no_result" } else if changed.is_empty() { "no_implementation" } else { "implementation_defect" }.into(),
        other => other.to_lowercase(),
    })
}

/// `re.sub(r"(?<![\w.])/tmp/", tmp + "/", cmd)`: literal /tmp/ paths go to the check's own directory.
fn redirect_tmp(cmd: &str, tmp: &str) -> String {
    let mut out = String::with_capacity(cmd.len());
    let mut prev: Option<char> = None;
    let mut rest = cmd;
    while let Some(c) = rest.chars().next() {
        if rest.starts_with("/tmp/") && !prev.is_some_and(|p| p.is_alphanumeric() || p == '_' || p == '.') {
            out.push_str(tmp);
            out.push('/');
            rest = &rest["/tmp/".len()..];
            prev = Some('/');
            continue;
        }
        out.push(c);
        prev = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Run the checks. `run` is injectable (default: a real child process, direct child killed on timeout).
pub fn run_checks(cmds: &[String], workdir: &Path, timeout_s: i64, run: Option<&Runner>, keep_raw: bool) -> Result<Value> {
    let t0 = Instant::now();
    // parallel subtasks run the same checks at once: each call gets its own temp dir, and literal /tmp/ paths in the
    // commands (measured: `--e2e /tmp/e2eC.json`) are redirected into it so runs never overwrite each other's files
    let tmp = TempDir::new("intentocracy-check-")?;
    let tmp_s = tmp.0.to_string_lossy().into_owned();
    let mut res = Vec::new();
    for cmd in cmds {
        res.push(run_check(cmd, &redirect_tmp(cmd, &tmp_s), workdir, &tmp_s, timeout_s, run, keep_raw)?);
    }
    let passed = if res.is_empty() { Value::Null } else { json!(res.iter().all(|r| r["exit_code"].as_i64() == Some(0))) };
    Ok(json!({"passed": passed, "results": res, "seconds": round_to(t0.elapsed().as_secs_f64(), 2)}))
}

fn run_check(cmd: &str, real: &str, workdir: &Path, tmp: &str, timeout_s: i64, run: Option<&Runner>, keep_raw: bool) -> Result<Value> {
    let s = Instant::now();
    // pipefail: `build | tail` must not turn a failing build into success (bash is on every supported host)
    let argv: Vec<String> = if sandbox::which("bash").is_some() {
        vec!["/bin/bash".into(), "-c".into(), format!("set -o pipefail; {real}")]
    } else {
        vec!["/bin/sh".into(), "-c".into(), real.into()]
    };
    let argv = sandbox::check_argv(&argv, workdir, tmp);
    let env = [("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()), ("TMPDIR".into(), format!("{tmp}/")),
               ("TMP".into(), tmp.into()), ("TEMP".into(), tmp.into())];
    let out = match run {
        Some(r) => r(&RunSpec { cmd: &argv, cwd: workdir, timeout_s, stdin_devnull: true, env: &env }),
        None => run_proc(&argv, workdir, &env, Duration::from_secs(timeout_s.max(0) as u64), false, Watch::None),
    };
    let (code, tail, raw) = match out {
        Ok(p) => {
            let both = format!("{}{}", p.stdout, p.stderr);
            (json!(p.code), redact(&suffix(&both, 800)), redact(&suffix(&both, RAW_CHARS)))
        }
        Err(RunError::Timeout { .. }) => (Value::Null, format!("timed out after {timeout_s}s"), String::new()),
        Err(e) => return Err(e.into()),
    };
    let mut r = Map::new();
    r.insert("cmd".into(), json!(cmd));
    r.insert("exit_code".into(), code);
    r.insert("seconds".into(), json!(round_to(s.elapsed().as_secs_f64(), 2)));
    r.insert("tail".into(), json!(tail));
    if keep_raw {
        r.insert("raw".into(), json!(raw));
    }
    Ok(Value::Object(r))
}

fn status_of(worker_return: Option<&Value>) -> Option<&str> {
    worker_return.and_then(|w| w.get("STATUS")).and_then(Value::as_str)
}

fn permission_denials(e: &ExecResult) -> bool {
    e.usage.get("permission_denials").is_some_and(truthy)
}

/// A run that did not deliver a complete, parseable result is a failed attempt, not a Sovereign decision.
fn incomplete(e: &ExecResult, worker_return: Option<&Value>) -> Option<&'static str> {
    let Some(w) = worker_return else {
        // explicit contract ignored vs. no output at all
        return Some(if e.final_text.as_deref().is_some_and(|t| !t.is_empty()) { "MODEL" } else { "TOOL" });
    };
    match w.get("STATUS").and_then(Value::as_str) {
        Some("PARTIAL") => Some(if permission_denials(e) { "PERMISSION" } else { "MODEL" }),
        Some("FAILED") => Some("MODEL"), // the worker itself reports it did not finish the job
        _ => None,
    }
}

/// Classify a failure before any reputation change. None = not a failure. `require_change`: an implementation task
/// that would otherwise pass but left the tree untouched is VERIFICATION (unproven; the checks cannot tell the
/// requested change from the baseline), never an accepted result.
pub fn attribute(e: &ExecResult, worker_return: Option<&Value>, checks: Option<&Value>, write: bool, changed: &[String],
                 authoritative: bool, require_change: bool) -> Option<&'static str> {
    let failure = attribute_inner(e, worker_return, checks, write, changed, authoritative);
    if failure.is_none() && require_change && changed.is_empty() && !status_of(worker_return).is_some_and(|s| HONEST_UNCERTAINTY.contains(&s)) {
        return Some("VERIFICATION");
    }
    failure
}

/// `authoritative`: the acceptance contract is fully machine-verifiable, so passing checks outrank whatever the worker reported.
fn attribute_inner(e: &ExecResult, worker_return: Option<&Value>, checks: Option<&Value>, write: bool, changed: &[String],
                   authoritative: bool) -> Option<&'static str> {
    if let Some(err) = &e.error {
        let l = err.to_lowercase();
        if e.timed_out || l.starts_with("missing binary") || PROVIDER_ERRORS.iter().chain(PROVIDER_ERRORS_NET.iter()).any(|k| l.contains(k)) {
            return Some("ENVIRONMENT");
        }
        return Some("TOOL");
    }
    let checks = truthy_obj(checks);
    if authoritative && checks.is_some_and(passed) {
        return None; // executor_report (even an unparseable one) is evidence, not acceptance authority
    }
    let status = status_of(worker_return);
    if status.is_some_and(|s| HONEST_UNCERTAINTY.contains(&s)) && changed.is_empty() {
        // honest uncertainty is never punished
        return if permission_denials(e) { Some("PERMISSION") } else { None };
    }
    if let Some(c) = checks {
        if passed(c) {
            if status == Some("PARTIAL") {
                return None; // verified by evidence the worker did not produce: not a failure, not yet attested
            }
            return incomplete(e, worker_return); // passing checks never complete an unparsed run
        }
        // VERIFICATION is reserved for a verifier that is broken or untrustworthy. A check that ran and said
        // "no" is an ordinary rejected artifact (retriable); a timeout is the artifact failing to finish.
        if results(c).iter().any(|r| matches!(code(r), Some(126 | 127))) {
            return Some("VERIFICATION"); // the check itself could not execute
        }
        if !write {
            return Some("VERIFICATION"); // criterion unattainable under a read-only mandate: untrustworthy verification
        }
        let out = failing(Some(c)).iter().map(|r| r["tail"].as_str().unwrap_or("")).collect::<Vec<_>>().join(" ");
        if ENV_OUTPUT.is_match(&out) {
            return Some("ENVIRONMENT"); // the host could not run the check: nothing the executor can fix, nothing it is blamed for
        }
        if DEP_OUTPUT.is_match(&out) {
            return Some("DEPENDENCY");
        }
        return Some("MODEL");
    }
    if let Some(f) = incomplete(e, worker_return) {
        return Some(f);
    }
    if status == Some("FAILED") {
        return Some("MODEL");
    }
    None
}

pub fn execution_status(e: &ExecResult, worker_return: Option<&Value>) -> &'static str {
    if e.timed_out {
        "timeout"
    } else if e.error.as_deref().is_some_and(|x| !x.is_empty()) {
        "error"
    } else if worker_return.is_some() {
        "completed"
    } else {
        "unparsed"
    }
}

pub fn verification_status(checks: Option<&Value>) -> &'static str {
    match checks {
        None => "not_run",
        Some(c) if passed(c) => "passed",
        Some(_) => "failed",
    }
}

/// Execution, verification and acceptance stay independent, and acceptance is decided by evidence alone: never by
/// a routing prediction (p_accept, priors, merit). Automatic acceptance needs a COMPLETED execution whose worker
/// reported DONE and either passing checks or (low risk) supporting self-report. An incomplete run is a failed
/// attempt (the Steward retries it). Only a finished run that nothing deterministic can verify waits for the Sovereign.
pub fn acceptance(execution: &str, verification: &str, failure: Option<&str>, worker_status: Option<&str>, auto_accept: bool,
                  authoritative: bool) -> (Option<bool>, Option<&'static str>) {
    if failure.is_some_and(|f| !f.is_empty()) {
        return (Some(false), Some(if verification == "failed" { "deterministic" } else { "runtime" }));
    }
    if authoritative && verification == "passed" && (execution == "completed" || execution == "unparsed") {
        return (Some(true), Some("deterministic")); // fully machine-verifiable contract met: DONE/PARTIAL/FAILED wording is irrelevant
    }
    if worker_status.is_some_and(|s| HONEST_UNCERTAINTY.contains(&s)) {
        return (Some(false), Some("self_report"));
    }
    if verification == "passed" && execution == "completed" && worker_status == Some("PARTIAL") {
        return (None, None); // deterministic criteria met, worker unattested: independent review decides, not a retry
    }
    if execution != "completed" || worker_status != Some("DONE") {
        return (Some(false), Some("runtime"));
    }
    if verification == "passed" {
        return (Some(true), Some("deterministic"));
    }
    if verification == "not_run" && auto_accept {
        return (Some(true), Some("self_report"));
    }
    (None, None)
}

/// Only a failed deterministic check (or a human verdict, elsewhere) moves an executor's reputation.
pub fn counts_for_merit(failure: Option<&str>, checks: Option<&Value>) -> bool {
    failure.is_some_and(|f| MERIT_FAILURES.contains(&f)) && checks.is_some_and(|c| c.get("passed").and_then(Value::as_bool) == Some(false))
}

pub fn cost_vector(e: &ExecResult, prompt: &str, verification_s: f64, orchestration_ms: i64, retries: i64) -> Value {
    let u = &e.usage;
    let g = |k: &str| u.get(k).cloned().unwrap_or(Value::Null);
    let mut o = Map::new();
    o.insert("telemetry".into(), g("telemetry")); // only `usage/2` rows teach the economic router
    o.insert("wall_time_s".into(), json!(round_to(e.wall_time_s, 3)));
    for k in ["input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens", "reasoning_tokens", "total_tokens", "total_source"] {
        o.insert(k.into(), g(k));
    }
    o.insert("monetary_known_usd".into(), g("monetary_known_usd"));
    o.insert("monetary_estimated_usd".into(), g("monetary_estimated_usd"));
    o.insert("compute_time_s".into(), Value::Null);
    o.insert("verification_cost_s".into(), json!(verification_s));
    o.insert("retry_count".into(), json!(retries));
    o.insert("human_attention".into(), json!(0));
    o.insert("context_transfer_tokens".into(), json!(prompt.chars().count() / 4));
    o.insert("orchestration_ms".into(), json!(orchestration_ms));
    Value::Object(o)
}

#[derive(Default)]
pub struct EvalOpts<'a> {
    pub evidence: Option<&'a Value>,
    pub failure_type: Option<&'a str>,
    pub counts_for_merit: bool,
    pub evaluator_id: Option<&'a str>,
    pub score: Option<f64>,
}

pub fn record_evaluation(conn: &Connection, run_id: &str, evaluator_type: &str, passed: bool, o: &EvalOpts) -> Result<String> {
    let eid = db::new_id("evl");
    let evidence = o.evidence.filter(|v| truthy(v)).cloned().unwrap_or_else(|| json!({}));
    db::in_txn(conn, || {
        if o.counts_for_merit || evaluator_type == "human" {
            // one merit vote per run: a later, better-informed verdict (human, scope check, integration) supersedes the
            // earlier one instead of adding a contradictory win+loss for the same attempt
            conn.execute("UPDATE evaluations SET counts_for_merit=0 WHERE run_id=? AND counts_for_merit=1", [run_id])?;
        }
        conn.execute(
            "INSERT INTO evaluations(eval_id, run_id, evaluator_type, evaluator_id, passed, score, evidence, failure_type, \
             counts_for_merit, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
            params![eid, run_id, evaluator_type, o.evaluator_id, passed as i64, o.score, db::dumps(&evidence), o.failure_type,
                    o.counts_for_merit as i64, db::now()],
        )?;
        if let Some(f) = o.failure_type.filter(|f| !f.is_empty()) {
            conn.execute("INSERT INTO failures(failure_id, run_id, failure_type, root_cause, created_at) VALUES (?,?,?,?,?)",
                         params![db::new_id("fai"), run_id, f, prefix(&db::dumps(&evidence), 2000), db::now()])?;
        }
        Ok(())
    })?;
    Ok(eid)
}

/// The executor's self-report contradicts the authoritative checks (DONE vs failed, or not-DONE vs accepted on
/// passing checks). Recorded for calibration; never a reason to retry or to trust the report.
pub fn report_conflict(worker_status: Option<&str>, verification: &str, accepted: Option<bool>) -> bool {
    if verification == "failed" {
        return worker_status == Some("DONE");
    }
    accepted == Some(true) && verification == "passed" && worker_status != Some("DONE") // None = unparsed reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;

    fn failing(tail: &str) -> Value {
        json!({"passed": false, "results": [{"cmd": "c", "exit_code": 1, "seconds": 0.1, "tail": tail}], "seconds": 0.1})
    }
    fn done() -> ExecResult {
        ExecResult { final_text: Some("ok".into()), usage: json!({}), ..ExecResult::new(Some(0), "", "", 1.0) }
    }
    fn f(s: &str) -> Vec<String> { vec![s.to_string()] }

    #[test]
    fn origin_dependency_and_environment_patterns() {
        let cases = [("npm ERR! code ERESOLVE\nnpm ERR! unable to resolve dependency tree", "DEPENDENCY", "dependency"),
                     ("xcrun: error: invalid active developer path", "ENVIRONMENT", "verifier_environment"),
                     ("E   AssertionError: assert 1 == 2", "MODEL", "implementation_defect")];
        for (tail, failure, whence) in cases {
            let checks = failing(tail);
            assert_eq!(attribute(&done(), Some(&json!({"STATUS": "DONE"})), Some(&checks), true, &f("f"), false, false), Some(failure), "{tail}");
            assert_eq!(origin(Some(failure), Some(&checks), &f("f")).as_deref(), Some(whence), "{tail}");
        }
    }

    #[test]
    fn weak_check_patterns() {
        let cmds: Vec<String> = ["swift build || true", "true", "pytest; exit 0", "pytest -q", "grep -q x f | tail -1"].map(String::from).to_vec();
        assert_eq!(weak_checks(&cmds), ["swift build || true", "true", "pytest; exit 0"]);
    }

    #[test]
    fn pipe_cannot_hide_a_failing_verifier() {
        let t = TempDir::new("vf-").unwrap();
        let cmds = ["false | tail -1".to_string(), "sh -c 'exit 3' | cat".to_string()];
        let r = run_checks(&cmds, &t.0, 900, None, false).unwrap();
        assert_eq!(r["passed"], false);
        let codes: Vec<i64> = r["results"].as_array().unwrap().iter().map(|x| x["exit_code"].as_i64().unwrap()).collect();
        assert_eq!(codes, [1, 3]);
    }

    #[test]
    fn parallel_checks_never_share_tmp_files() {
        let t = TempDir::new("vf-").unwrap();
        let name = format!("/tmp/intentocracy-{}.json", uuid::Uuid::new_v4().simple());
        let cmd = format!("echo ok > {name} && test -f {name} && test -n \"$TMPDIR\"");
        let r = run_checks(&[cmd], &t.0, 900, None, false).unwrap();
        assert_eq!(r["passed"], true);
        assert_eq!(r["results"][0]["cmd"].as_str().unwrap().matches(&name).count(), 2); // recorded as written, run in its own dir
        assert!(!Path::new(&name).exists());
    }

    #[test]
    fn redirect_only_literal_tmp_paths() {
        assert_eq!(redirect_tmp("cat /tmp/a x/tmp/b ./tmp/c /tmp/", "T"), "cat T/a x/tmp/b ./tmp/c T/");
    }

    #[test]
    fn timeout_and_keep_raw() {
        let t = TempDir::new("vf-").unwrap();
        let slow = |_: &RunSpec| Err(RunError::Timeout { stdout: String::new(), stderr: String::new() });
        let r = run_checks(&f("sleep 9"), &t.0, 7, Some(&slow), false).unwrap();
        assert_eq!((r["passed"].as_bool(), r["results"][0]["exit_code"].is_null(), r["results"][0]["tail"].as_str()), (Some(false), true, Some("timed out after 7s")));
        let r = run_checks(&f("echo hi"), &t.0, 30, None, true).unwrap();
        assert_eq!(r["results"][0]["raw"].as_str().unwrap().trim(), "hi");
        assert_eq!(run_checks(&[], &t.0, 30, None, false).unwrap()["passed"], Value::Null);
    }

    #[test]
    fn discriminating_needs_fail_then_pass() {
        let res = |a: i64, b: i64| json!({"passed": a + b == 0, "results": [{"cmd": "x", "exit_code": a}, {"cmd": "y", "exit_code": b}]});
        assert_eq!(discriminating(Some(&res(1, 0)), Some(&res(0, 0))), ["x"]);
        assert!(discriminating(None, Some(&res(0, 0))).is_empty());
        assert!(discriminating(Some(&res(0, 0)), Some(&res(0, 0))).is_empty());
    }

    #[test]
    fn unchanged_tree_is_unproven_not_accepted() {
        let ok = json!({"passed": true, "results": [{"cmd": "c", "exit_code": 0, "tail": ""}]});
        let w = json!({"STATUS": "DONE"});
        assert_eq!(attribute(&done(), Some(&w), Some(&ok), true, &[], false, true), Some("VERIFICATION"));
        assert_eq!(origin(Some("VERIFICATION"), Some(&ok), &[]).as_deref(), Some("unproven"));
        assert_eq!(attribute(&done(), Some(&w), Some(&ok), true, &f("x"), false, true), None);
        let honest = json!({"STATUS": "BLOCKED"});
        assert_eq!(attribute(&done(), Some(&honest), None, true, &[], false, true), None);
    }

    #[test]
    fn error_text_decides_environment_vs_tool_and_authoritative_outranks_report() {
        let mut e = done();
        e.error = Some("Missing binary: claude".into());
        assert_eq!(attribute(&e, None, None, true, &[], false, false), Some("ENVIRONMENT"));
        e.error = Some("boom".into());
        assert_eq!(attribute(&e, None, None, true, &[], false, false), Some("TOOL"));
        let ok = json!({"passed": true, "results": []});
        assert_eq!(attribute(&done(), None, Some(&ok), true, &[], true, false), None);
        assert_eq!(attribute(&done(), None, Some(&ok), true, &[], false, false), Some("MODEL"), "final_text but unparsed");
        let read_only = failing("nope");
        assert_eq!(attribute(&done(), Some(&json!({"STATUS": "DONE"})), Some(&read_only), false, &[], false, false), Some("VERIFICATION"));
        let nf = json!({"passed": false, "results": [{"cmd": "c", "exit_code": 127, "tail": ""}]});
        assert_eq!(origin(Some("VERIFICATION"), Some(&nf), &[]).as_deref(), Some("verifier_cannot_run"));
    }

    #[test]
    fn acceptance_table() {
        assert_eq!(acceptance("completed", "failed", Some("MODEL"), Some("DONE"), false, false), (Some(false), Some("deterministic")));
        assert_eq!(acceptance("completed", "passed", None, Some("DONE"), false, false), (Some(true), Some("deterministic")));
        assert_eq!(acceptance("unparsed", "passed", None, None, false, true), (Some(true), Some("deterministic")));
        assert_eq!(acceptance("completed", "passed", None, Some("PARTIAL"), false, false), (None, None));
        assert_eq!(acceptance("completed", "not_run", None, Some("DONE"), true, false), (Some(true), Some("self_report")));
        assert_eq!(acceptance("completed", "not_run", None, Some("DONE"), false, false), (None, None));
        assert_eq!(acceptance("completed", "not_run", None, Some("BLOCKED"), true, false), (Some(false), Some("self_report")));
        assert!(report_conflict(Some("DONE"), "failed", Some(false)) && report_conflict(Some("PARTIAL"), "passed", Some(true)));
        assert!(!report_conflict(Some("DONE"), "passed", Some(true)));
        assert!(counts_for_merit(Some("MODEL"), Some(&json!({"passed": false}))) && !counts_for_merit(Some("TOOL"), Some(&json!({"passed": false}))));
    }

    #[test]
    fn infer_checks_by_stack() {
        let t = TempDir::new("vf-").unwrap();
        assert!(infer_checks(&t.0).is_empty());
        std::fs::write(t.0.join("Cargo.toml"), "").unwrap();
        assert_eq!(infer_checks(&t.0), ["cargo test -q"]);
        std::fs::write(t.0.join("package.json"), r#"{"scripts": {"test": "x"}}"#).unwrap();
        assert_eq!(infer_checks(&t.0), ["npm test --silent"]);
        std::fs::create_dir(t.0.join("tests")).unwrap();
        assert_eq!(infer_checks(&t.0), ["python3 -m pytest -q"]);
        std::fs::write(t.0.join("uv.lock"), "").unwrap();
        assert_eq!(infer_checks(&t.0), ["uv run pytest -q"]);
    }

    #[test]
    fn evaluation_records_supersede_merit_and_failures() {
        use crate::testutil::{mem, task};
        let c = mem();
        let (mid, tid) = task(&c, "research");
        crate::testutil::agent(&c, "claude:a", 0);
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('r1',?,?, 'claude:a', ?, 'done')", params![mid, tid, db::now()]).unwrap();
        record_evaluation(&c, "r1", "deterministic", false, &EvalOpts { counts_for_merit: true, failure_type: Some("MODEL"), evidence: Some(&json!({"k": 1})), ..Default::default() }).unwrap();
        record_evaluation(&c, "r1", "human", true, &EvalOpts::default()).unwrap();
        let merit: i64 = c.query_row("SELECT count(*) FROM evaluations WHERE counts_for_merit=1", [], |r| r.get(0)).unwrap();
        assert_eq!(merit, 0, "human verdict superseded the earlier merit vote (human is not flagged merit itself)");
        let n: i64 = c.query_row("SELECT count(*) FROM failures WHERE run_id='r1' AND root_cause='{\"k\": 1}'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
