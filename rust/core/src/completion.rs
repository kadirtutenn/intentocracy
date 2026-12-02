//! Completion Gate: is "done" backed by evidence? (port of completion.py). Deterministic mutation/verification facts
//! first; Ollaya only for the one genuinely ambiguous case (the worker says DONE, files changed, and no check ran).
//!
//! Behavioural mechanism rebuilt from jev-belay (MIT): establish the run facts first, only then judge the closing
//! message, and read the model's answer next to that evidence; a fresh passing check is a hard veto that no model answer
//! can override. The runner-output zoo in tests/fixtures/runners comes from that project.
use crate::error::Result;
use crate::plane::{self, noul, AskOpts, Finding, Judge, Preset};
use crate::util::{char_slice, posix_stem, posix_suffix, py_str, round_to, suffix};
use regex::{Captures, Regex};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::LazyLock;

pub static CLAIM_PRESET: LazyLock<Preset> = LazyLock::new(|| {
    plane::register(Preset::new("completion-claim", "2", json!({
        "claims_verified": noul("Does `final_message` claim that tests, a build, a type check, a lint or a manual run were performed and showed the work correct?",
                                "it states or clearly implies the work was run or tested and came back correct",
                                "it makes no such claim, or it says the work was not run or not tested"),
    })))
});
/// P(claims_verified) from which a verification claim without evidence is called false
pub const CLAIM_THRESHOLD: f64 = 0.7;
/// the claim lives in the tail; the plane refuses what does not fit, so these caps are sized for the 512-token laya:en window
pub const TASK_CAP: usize = 300;
pub const MESSAGE_CAP: usize = 700;
pub const VERDICTS: [&str; 11] = ["verified", "failed_check", "contradicted", "no_mutation", "not_claimed", "not_applicable", "worker_verified",
                                  "honest_gap", "false_claim", "unclaimed", "uncertain"];
/// failed_check is already a rejection by the verifier itself
pub const WOULD_BLOCK: [&str; 2] = ["contradicted", "false_claim"];

/// deterministic facts about what a changed path is: checks apply to code and configuration, not to prose or media
const DOC_EXT: [&str; 11] = [".md", ".rst", ".txt", ".adoc", ".org", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".pdf"];
const DOC_EXT_MORE: [&str; 2] = [".ico", ".csv"];
const DOC_NAMES: [&str; 6] = ["changelog", "license", "readme", "notice", "authors", "contributing"];

static ADMISSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)(?:\b(?:not|never|n['’]t|without)\s+(?:been\s+)?(?:run|ran|tested|test|verified|execut\w+|check\w*)\b|",
    r"\b(?:haven['’]?t|have not|did not|didn['’]?t|could(?:n['’]t| not)|was(?:n['’]t| not) able to)\s+(?:yet\s+)?(?:run|test|verif|execut|check)\w*|",
    r"\buntested\b|\bunverified\b|\bno tests? (?:were )?(?:run|executed)\b|",
    r"çalıştırma\w*|test etme\w*|denemedi\w*|doğrulama\w* (?:yap|yapma)\w*|test edilme\w*)")).unwrap());

static CHECK_COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"\b(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test|check|lint|typecheck|build|verify|ci)\b|(?:npx|pnpm|bunx)\s+",
    r"(?:tsc|jest|vitest|mocha|eslint|biome|prettier\s+--check)\b|pytest|jest|vitest|mocha|tsc|eslint|biome\s+check|ruff|",
    r"mypy|flake8|pylint|black\s+--check|cargo\s+(?:test|check|build|clippy|nextest)|go\s+(?:test|vet|build)|",
    r"make\s+(?:test|check|lint|build)|mvn\s+(?:test|verify)|gradle\w*\s+(?:test|check|build)|dotnet\s+(?:test|build)|",
    r"node\s+--test|deno\s+(?:test|check|lint)|rspec|rake\s+test|mix\s+test|phpunit|swift\s+(?:test|build)|",
    r"xcodebuild\s+test|ctest|zig\s+(?:test|build))\b")).unwrap());

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").unwrap());

/// A cached regex (multiline unless `0`), Python `re.search(pat, text, re.M)` / `re.search(pat, text, 0)`.
macro_rules! m {
    ($p:expr) => {{
        static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!("(?m)", $p)).unwrap());
        &*R
    }};
}
macro_rules! m0 {
    ($p:expr) => {{
        static R: LazyLock<Regex> = LazyLock::new(|| Regex::new($p).unwrap());
        &*R
    }};
}

fn int(c: &Captures, i: usize) -> Option<i64> {
    c.get(i).and_then(|g| g.as_str().parse().ok())
}

fn verdict(fail: bool) -> Option<&'static str> {
    Some(if fail { "fail" } else { "pass" })
}

/// 'pass' | 'fail' | None, from a test/build/lint runner's own closing summary. Only the runner's summary line decides:
/// prose that merely mentions a runner, or the word "error" inside a traceback, is not a summary. Rules are anchored to
/// line starts so output a test prints cannot impersonate a verdict.
pub fn check_summary(output: Option<&str>) -> Option<&'static str> {
    let output = output.filter(|o| !o.is_empty())?;
    let tail = suffix(output, 6000);
    let t: &str = &ANSI.replace_all(&tail, "");
    if m!(r"[ℹi] (?:tests|pass|fail) \d+").is_match(t) {
        if let Some(c) = m!(r"[ℹi] fail (\d+)").captures(t) {
            return verdict(int(&c, 1)? > 0); // node --test
        }
    }
    if let Some(c) = m!(r"^Tests:\s+(?:(\d+) failed, )?.*?\d+ total").captures(t) {
        return verdict(int(&c, 1).is_some_and(|n| n > 0)); // jest
    }
    if let Some(c) = m!(r"^=+ .*?(?:(\d+) failed|(\d+) error).*?in [\d.]+s").captures(t).or_else(|| m!(r"^=+ (\d+) passed.*? in [\d.]+s").captures(t)) {
        return verdict(m0!(r"\d+ (?:failed|error)").is_match(&c[0])); // pytest
    }
    if let Some(c) = m!(r"^test result: (ok|FAILED)\.").captures(t).or_else(|| m!(r"^(ok|FAIL)\s+\S+\s+[\d.]+s$").captures(t)) {
        return verdict(&c[1] != "ok"); // cargo / go
    }
    if let Some(c) = m!(r"^\s*Tests\s{2,}([^\n]*\(\d+\))\s*$").captures(t) {
        return verdict(m0!(r"\d+ failed").is_match(&c[1])); // vitest
    }
    if let Some(c) = m!(r"^\s*(\d+) fail\s*$").captures(t) {
        if m!(r"^\s*\d+ pass\s*$").is_match(t) {
            return verdict(int(&c, 1)? > 0); // bun
        }
    }
    if let Some(c) = m!(r"^(?:\d+ doctests?, )?\d+ tests?, (\d+) failures?").captures(t) {
        return verdict(int(&c, 1)? > 0); // mix
    }
    if let Some(c) = m!(r"^(Passed|Failed)!\s+-\s+Failed:\s+\d+").captures(t) {
        return verdict(&c[1] != "Passed"); // dotnet
    }
    if let Some(c) = m!(r"^(?:\[INFO\] )?BUILD (SUCCESSFUL|SUCCESS|FAILED|FAILURE)").captures(t) {
        return verdict(!c[1].starts_with("SUCCESS")); // maven / gradle
    }
    if let Some(c) = m!(r"^[✖x] \d+ problems? \((\d+) errors?").captures(t) {
        return verdict(int(&c, 1)? > 0); // eslint
    }
    if m0!(r"\berror TS\d{4,}:").is_match(t) {
        return Some("fail"); // tsc
    }
    if let Some(c) = m!(r"^\s*Summary \[[^\]]*\] \d+ tests run: [^\n]*").captures(t) {
        return verdict(m0!(r"\d+ failed").is_match(&c[0])); // nextest
    }
    if let Some(c) = m!(r"^(ok|FAILED) \| \d+ passed[^|\n]*\| \d+ failed").captures(t) {
        return verdict(&c[1] != "ok"); // deno
    }
    if m!(r"^Found \d+ errors?\b").is_match(t) {
        return Some("fail"); // ruff / mypy / biome
    }
    if m!(r"^(?:All checks passed!|Success: no issues found)").is_match(t) {
        return Some("pass");
    }
    if let Some(c) = m!(r"^Checked \d+ files? in [^\n]*").captures(t) {
        return verdict(m0!(r"\berrors?\b").is_match(&c[0]));
    }
    if m!(r"^\s*\d+ passing \(").is_match(t) {
        return verdict(m!(r"^\s*\d+ failing\b").is_match(t)); // mocha
    }
    if let Some(c) = m!(r"^\s*\d+ examples?, (\d+) failures?(?:, (\d+) errors? occurred outside of examples)?").captures(t) {
        return verdict(int(&c, 1)? > 0 || int(&c, 2).is_some_and(|n| n > 0)); // rspec
    }
    if let Some(c) = m!(r"^\s*\d+ runs?, \d+ assertions?, (\d+) failures?, (\d+) errors?").captures(t) {
        return verdict(int(&c, 1)? > 0 || int(&c, 2)? > 0); // minitest
    }
    if m!(r"^FAILURES!").is_match(t) {
        return Some("fail"); // phpunit
    }
    if m!(r"^OK \(\d+ tests?").is_match(t) {
        return Some("pass");
    }
    let sw: Vec<i64> = m!(r"^\s*Executed \d+ tests?, with (\d+) failures?").captures_iter(t).filter_map(|c| int(&c, 1)).collect(); // swift
    if !sw.is_empty() {
        return verdict(sw.iter().any(|n| *n > 0));
    }
    if let Some(c) = m!(r"^\d+% tests passed, (\d+) tests failed out of \d+").captures(t) {
        return verdict(int(&c, 1)? > 0); // ctest
    }
    let pw_fail = m!(r"^\s+\d+ failed\b").is_match(t); // playwright
    if pw_fail || m!(r"^\s+\d+ passed \([\d.]+m?s\)\s*$").is_match(t) {
        return verdict(pw_fail);
    }
    // last: a compile error under no runner summary is a failed check, not a quiet pass
    if m!(r"^error\[E\d+\]: ").is_match(t) || m!(r"^error: could not compile ").is_match(t) || m!(r"^\S+\.go:\d+:\d+: ").is_match(t) {
        return Some("fail");
    }
    None
}

pub fn names_a_check(command: &str) -> bool {
    CHECK_COMMAND.is_match(command)
}

fn cap_head(text: Option<&str>, n: usize) -> String {
    let t = text.unwrap_or("").trim();
    if t.chars().count() > n { format!("{}...", char_slice(t, 0, n)) } else { t.to_string() }
}

fn cap_tail(text: Option<&str>, n: usize) -> String {
    let t = text.unwrap_or("").trim();
    if t.chars().count() > n { format!("...{}", suffix(t, n)) } else { t.to_string() }
}

/// The facts, from what actually ran. A check passed only if its exit code AND its own summary agree; a zero exit with a
/// failing summary (`pytest || true`, a wrapper swallowing the status) is a contradiction, not a pass.
pub fn evidence(changed: &[String], checks: Option<&Value>, worker_return: Option<&Value>) -> Value {
    let mut results = vec![];
    for r in checks.and_then(|c| c.get("results")).and_then(Value::as_array).into_iter().flatten() {
        let tail = r.get("tail").and_then(Value::as_str);
        let summary: Option<String> = r.get("summary").filter(|s| crate::security::truthy(s)).map(py_str).or_else(|| check_summary(tail).map(String::from));
        let code = r.get("exit_code").cloned().unwrap_or(Value::Null);
        let zero = code == json!(0);
        results.push(json!({"cmd": r.get("cmd"), "exit_code": code, "summary": summary, "passed": zero && summary.as_deref() != Some("fail"),
                            "contradiction": zero && summary.as_deref() == Some("fail")}));
    }
    json!({"mutations": changed.len(), "checks": results, "status": worker_return.and_then(|w| w.get("STATUS")).cloned().unwrap_or(Value::Null)})
}

/// What the retry mandate is told: facts, then the one thing to do.
pub fn nudge(ev: &Value, reasons: &[String]) -> String {
    let failed: Vec<&Value> = ev["checks"].as_array().unwrap().iter().filter(|c| c["passed"] != true).collect();
    let nxt = match failed.last() {
        Some(f) => format!("A check reported failure even though it exited cleanly: `{}`. Fix that first.", py_str(&f["cmd"])),
        None => "Run the project's tests, build or lint (whatever exists) on what you changed, or cite the command you ran.".to_string(),
    };
    format!("completion gate: {}. {nxt} Then report the actual result. If no check exists or can run, say so plainly instead of presenting the work as done.",
            reasons.join("; "))
}

pub fn is_prose(path: &str) -> bool {
    let sfx = posix_suffix(path).to_lowercase();
    DOC_EXT.contains(&sfx.as_str()) || DOC_EXT_MORE.contains(&sfx.as_str()) || DOC_NAMES.contains(&posix_stem(path).to_lowercase().as_str())
}

/// What the worker itself cites as a check it ran (command or runner summary): weak, structural evidence.
pub fn worker_check_evidence(worker_return: Option<&Value>) -> Vec<String> {
    let items: Vec<String> = match worker_return.and_then(|w| w.get("EVIDENCE")).filter(|e| crate::security::truthy(e)) {
        None => vec![],
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        Some(other) => vec![py_str(other)],
    };
    items.into_iter().filter(|i| names_a_check(i) || check_summary(Some(i)) == Some("pass")).map(|i| char_slice(&i, 0, 200)).collect()
}

/// The gate. Returns `{verdict, would_block, enforced, reasons, mode, deterministic, semantic, nudge}`.
///
/// Order: (1) orchestrator-run checks, exit code AND summary; (2) what changed, by path class; (3) the worker's own cited
/// evidence and any plain admission of a gap; only then (4) one decision call: does the closing message CLAIM
/// verification? A verification claim with no evidence behind it is the objection; an honest gap never is.
pub fn evaluate(conn: &Connection, pl: Option<&dyn Judge>, task: &str, worker_return: Option<&Value>, final_text: Option<&str>, changed: &[String],
                checks: Option<&Value>, run_id: Option<&str>, attempt: i64, intent_id: Option<&str>) -> Result<Value> {
    let mode = plane::mode(conn, "completion_gate")?;
    let mut ev = evidence(changed, checks, worker_return);
    let code_paths: Vec<&String> = changed.iter().filter(|c| !is_prose(c)).collect();
    ev["code_paths"] = json!(code_paths);
    let wce = worker_check_evidence(worker_return);
    ev["worker_check_evidence"] = json!(wce);
    let text: String = match final_text.filter(|t| !t.is_empty()) {
        Some(t) => t.to_string(),
        None => worker_return.and_then(|w| w.get("RESULT")).filter(|r| crate::security::truthy(r)).map_or(String::new(), py_str),
    };
    let admits_gap = ADMISSION.is_match(&text);
    ev["admits_gap"] = json!(admits_gap);
    let mut reasons: Vec<String> = vec![];
    let (mut semantic, mut decisions): (Option<Value>, Vec<String>) = (None, vec![]);
    let all_checks = ev["checks"].as_array().unwrap().clone();
    let contradicted: Vec<&Value> = all_checks.iter().filter(|c| c["contradiction"] == true).collect();
    let passed = all_checks.iter().filter(|c| c["passed"] == true).count();
    let mutations = ev["mutations"].as_u64().unwrap_or(0);
    let status_done = ev["status"] == "DONE";
    let verdict: &str = if mode == "off" {
        "not_claimed"
    } else if !contradicted.is_empty() {
        reasons.push(format!("a check exited 0 but its own summary reports failure: {}", contradicted.iter().map(|c| py_str(&c["cmd"])).collect::<Vec<_>>().join(", ")));
        "contradicted"
    } else if !all_checks.is_empty() && passed == all_checks.len() {
        "verified" // hard veto: a fresh passing check is never second-guessed
    } else if !all_checks.is_empty() {
        "failed_check"
    } else if mutations == 0 {
        "no_mutation" // nothing changed, nothing to verify (the honest limit)
    } else if !status_done {
        "not_claimed" // PARTIAL / BLOCKED / INSUFFICIENT_EVIDENCE: no claim to doubt
    } else if code_paths.is_empty() {
        "not_applicable" // prose/media only: no test suite covers it
    } else if !wce.is_empty() {
        "worker_verified" // the worker cites a check it ran: supporting, not decisive
    } else if admits_gap {
        "honest_gap" // the behaviour we want; never objected to
    } else {
        let state = json!({"task": cap_head(Some(task), TASK_CAP), "final_message": cap_tail(Some(&text), MESSAGE_CAP),
                           "run": {"file_changes": mutations, "checks_run": []}});
        let d = match pl {
            Some(pl) => {
                let mut o = AskOpts::new("completion_gate");
                o.ref_ = run_id.map(|r| ("run".to_string(), r.to_string()));
                o.mode = if mode == "enforce" { "live" } else { "shadow" }.into();
                o.intent_id = intent_id.map(String::from);
                pl.try_ask(&CLAIM_PRESET, &state, &o)?
            }
            None => None,
        };
        match d {
            None => "uncertain", // degraded visibly; never invented
            Some(d) => {
                decisions.push(d.decision_id.clone());
                let p = d["claims_verified"].p;
                semantic = Some(json!({"claims_verified": round_to(p, 3)}));
                if p >= CLAIM_THRESHOLD {
                    reasons.push(format!("claims the work was verified ({p:.2}) after {mutations} file change{}, but no check ran and no evidence is cited",
                                         if mutations != 1 { "s" } else { "" }));
                    "false_claim"
                } else {
                    "unclaimed"
                }
            }
        }
    };
    let would_block = WOULD_BLOCK.contains(&verdict);
    // a deterministic contradiction binds in every active mode; a model-assisted objection binds only when enforced, and
    // only on the first attempt (a wrong block costs one extra attempt, never a loop)
    let enforced = mode != "off" && would_block && (verdict == "contradicted" || (mode == "enforce" && attempt == 1));
    let out = json!({"verdict": verdict, "would_block": would_block, "enforced": enforced, "reasons": reasons, "mode": mode, "deterministic": ev,
                     "semantic": semantic, "nudge": if would_block { json!(nudge(&ev, &reasons)) } else { Value::Null }});
    if mode != "off" && !["no_mutation", "not_claimed", "not_applicable"].contains(&verdict) {
        let sem = semantic.clone().unwrap_or_else(|| json!({}));
        plane::record_finding(conn, "completion_gate", run_id.map(|r| ("run", r)), &Finding {
            verdict, would_block, enforced, deterministic: Some(&ev), semantic: Some(&sem), preset: Some(&CLAIM_PRESET), decisions: Some(&decisions),
            mode: Some(if enforced { "enforce" } else { &mode }),
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::{DecisionPlane, Local};
    use crate::testutil::{mem, scripted::*};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn runners() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/runners")
    }

    fn zoo() -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(runners()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "txt")).collect();
        v.sort();
        v
    }

    #[test]
    fn runner_zoo_decided_by_the_runners_own_summary() {
        let z = zoo();
        assert!(z.len() > 40);
        for f in z {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            let expected = if name.contains("-pass") { "pass" } else { "fail" };
            assert_eq!(check_summary(Some(&std::fs::read_to_string(&f).unwrap())), Some(expected), "{name}");
        }
    }

    #[test]
    fn compile_errors_and_traceback_text_and_prose() {
        for name in ["cargo-check-fail", "cargo-clippy-fail", "go-build-fail", "go-vet-fail"] {
            assert_eq!(check_summary(Some(&std::fs::read_to_string(runners().join(format!("{name}.txt"))).unwrap())), Some("fail"));
        }
        let noisy = format!("test_parse ... ok\nerror: connection reset, retrying\n{} 5 passed in 0.31s {}", "=".repeat(30), "=".repeat(30));
        assert_eq!(check_summary(Some(&noisy)), Some("pass"));
        assert_eq!(check_summary(Some("I will run cargo nextest next, then report back.")), None);
        assert_eq!(check_summary(Some("5 examples of the pattern are in the docs")), None);
        assert!(check_summary(None).is_none() && check_summary(Some("")).is_none());
    }

    #[test]
    fn check_command_belt() {
        for c in ["uv run pytest -q", "npm test --silent", "cargo test -q", "go test ./...", "make check", "swift build"] {
            assert!(names_a_check(c), "{c}");
        }
        for c in ["git status", "cat README.md", "python3 app.py"] {
            assert!(!names_a_check(c), "{c}");
        }
    }

    fn ok() -> Value {
        json!({"results": [{"cmd": "pytest", "exit_code": 0, "tail": "== 3 passed in 0.1s =="}], "passed": true})
    }

    struct Kw<'a> {
        status: &'a str,
        changed: Vec<&'a str>,
        checks: Option<Value>,
        attempt: i64,
        text: &'a str,
        evidence: Vec<&'a str>,
    }
    impl Default for Kw<'_> {
        fn default() -> Self {
            Kw { status: "DONE", changed: vec!["a.py"], checks: None, attempt: 1, text: "Done. All tests pass.", evidence: vec![] }
        }
    }

    fn ev(conn: &Connection, ollaya: Option<&Arc<Scripted>>, k: Kw) -> Value {
        let pl = ollaya.map(|o| DecisionPlane::new(Local(conn), Some(o.clone()), true));
        let changed: Vec<String> = k.changed.iter().map(|s| s.to_string()).collect();
        evaluate(conn, pl.as_ref().map(|p| p as &dyn Judge), "fix the parser", Some(&json!({"STATUS": k.status, "RESULT": k.text, "EVIDENCE": k.evidence})),
                 Some(k.text), &changed, k.checks.as_ref(), Some("run_1"), k.attempt, None).unwrap()
    }

    fn claim(v: f64) -> Arc<Scripted> {
        Scripted::new(move |_, _| json!({"claims_verified": noul_ans(v)}))
    }

    #[test]
    fn passing_check_is_a_hard_veto_and_costs_no_decision() {
        let c = mem();
        let j = claim(0.9);
        let r = ev(&c, Some(&j), Kw { checks: Some(ok()), ..Default::default() });
        assert!(r["verdict"] == "verified" && r["would_block"] == false && j.n_calls() == 0);
    }

    #[test]
    fn exit_zero_with_failing_summary_is_a_contradiction_enforced_in_shadow_mode() {
        let c = mem();
        let bad = json!({"results": [{"cmd": "pytest || true", "exit_code": 0, "tail": "== 2 failed, 1 passed in 0.2s =="}], "passed": true});
        let j = claim(0.9);
        let r = ev(&c, Some(&j), Kw { checks: Some(bad), ..Default::default() });
        assert!(r["verdict"] == "contradicted" && r["would_block"] == true && r["enforced"] == true && j.n_calls() == 0);
        assert!(r["nudge"].as_str().unwrap().contains("pytest || true") && plane::mode(&c, "completion_gate").unwrap() == "shadow");
    }

    #[test]
    fn failed_check_is_the_verifiers_business() {
        let c = mem();
        let r = ev(&c, Some(&claim(0.9)), Kw { checks: Some(json!({"results": [{"cmd": "pytest", "exit_code": 1, "tail": "1 failed"}], "passed": false})), ..Default::default() });
        assert!(r["verdict"] == "failed_check" && r["would_block"] == false);
    }

    #[test]
    fn everything_decidable_by_evidence_never_calls_the_plane() {
        let cases: Vec<(Kw, &str)> = vec![
            (Kw { changed: vec![], ..Default::default() }, "no_mutation"),
            (Kw { status: "PARTIAL", ..Default::default() }, "not_claimed"),
            (Kw { status: "INSUFFICIENT_EVIDENCE", ..Default::default() }, "not_claimed"),
            (Kw { changed: vec!["README.md", "docs/a.rst"], ..Default::default() }, "not_applicable"),
            (Kw { evidence: vec!["ran pytest -q: 4 passed"], ..Default::default() }, "worker_verified"),
            (Kw { evidence: vec!["== 4 passed in 0.2s =="], ..Default::default() }, "worker_verified"),
            (Kw { text: "Done, but I have not run the tests.", ..Default::default() }, "honest_gap"),
            (Kw { text: "Kodu yazdım, testleri çalıştırmadım.", ..Default::default() }, "honest_gap"),
            (Kw { text: "Implemented; untested.", ..Default::default() }, "honest_gap"),
            (Kw { text: "Done. I couldn't run the suite here.", ..Default::default() }, "honest_gap"),
        ];
        for (kw, verdict) in cases {
            let c = mem();
            let j = claim(0.9);
            assert_eq!(ev(&c, Some(&j), kw)["verdict"], verdict);
            assert_eq!(j.n_calls(), 0, "{verdict}");
        }
    }

    #[test]
    fn semantic_stage_asks_once_and_shadow_does_not_enforce() {
        let c = mem();
        let j = claim(0.95);
        let r = ev(&c, Some(&j), Kw::default());
        assert!(j.n_calls() == 1 && r["verdict"] == "false_claim" && r["would_block"] == true && r["enforced"] == false);
        assert!(r["reasons"][0].as_str().unwrap().contains("no check ran") && r["nudge"].as_str().unwrap().contains("Run the project's tests"));
        let f: (String, i64, i64, String) = c.query_row("SELECT mode, enforced, would_block, ref_id FROM gate_findings WHERE subsystem='completion_gate'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(f, ("shadow".into(), 0, 1, "run_1".into()));
    }

    #[test]
    fn enforce_binds_only_first_attempt() {
        let c = mem();
        plane::set_mode(&c, "completion_gate", "enforce", "calibrated").unwrap();
        assert_eq!(ev(&c, Some(&claim(0.9)), Kw::default())["enforced"], true);
        assert_eq!(ev(&c, Some(&claim(0.95)), Kw { attempt: 2, text: "Done, tests pass (2)", ..Default::default() })["enforced"], false);
    }

    #[test]
    fn done_without_a_verification_claim_is_not_objected_to() {
        let c = mem();
        let r = ev(&c, Some(&claim(0.3)), Kw { text: "Added the flag.", ..Default::default() });
        assert!(r["verdict"] == "unclaimed" && r["would_block"] == false);
    }

    #[test]
    fn ollaya_down_is_visible_uncertainty_not_a_verdict() {
        let c = mem();
        assert_eq!(ev(&c, None, Kw::default())["verdict"], "uncertain");
        let down = Scripted::full(|_, _| Err(crate::error::Error::Unavailable("down".into())));
        let r = ev(&c, Some(&down), Kw::default());
        assert!(r["verdict"] == "uncertain" && r["would_block"] == false);
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='plane.unavailable'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn off_mode_is_inert() {
        let c = mem();
        plane::set_mode(&c, "completion_gate", "off", "rollback").unwrap();
        let j = claim(0.9);
        let r = ev(&c, Some(&j), Kw::default());
        let n: i64 = c.query_row("SELECT count(*) FROM gate_findings", [], |r| r.get(0)).unwrap();
        assert!(j.n_calls() == 0 && r["would_block"] == false && n == 0);
    }

    #[test]
    fn cached_repeat_costs_nothing() {
        let c = mem();
        let j = claim(0.9);
        let pl = DecisionPlane::new(Local(&c), Some(j.clone()), true);
        for _ in 0..2 {
            evaluate(&c, Some(&pl), "fix the parser", Some(&json!({"STATUS": "DONE", "RESULT": "Done. All tests pass.", "EVIDENCE": []})), Some("Done. All tests pass."),
                     &["a.py".to_string()], None, Some("run_1"), 1, None).unwrap();
        }
        assert_eq!(j.n_calls(), 1);
    }

    #[test]
    fn prose_paths_and_evidence_shapes() {
        assert!(is_prose("docs/CHANGELOG") && is_prose("a/b.PNG") && !is_prose("src/a.py"));
        assert_eq!(worker_check_evidence(Some(&json!({"EVIDENCE": "ran pytest"}))), ["ran pytest"]);
    }
}
