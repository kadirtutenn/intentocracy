//! Ports of the CLI-facing Python tests: test_daemon (`test_cli_requires_plane_for_mutations`, `test_cli_uses_plane`),
//! test_graph_api (`test_cli_uses_daemon_when_up`, `test_cli_offline_and_no_plane`), test_cli_weak_warning, test_ledger_table,
//! test_laya_metrics (`test_cli_laya`), test_core (`test_cli_version`), plus argparse and per-command checks.
//! The plane tests run a real in-process daemon over HTTP (like Python's `plane` fixture) with the agent CLIs faked at the runner.
use super::*;
use crate::config::load_settings_from;
use crate::daemon::tests::{claude_runner, settings_in, world, W};
use crate::testutil::git_repo;

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn cli(argv: &[&str], s: &Settings) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with(&args(argv), s, &mut out, &mut err);
    (code, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

/// Settings without a daemon behind them (a free port nobody listens on).
fn down() -> (tempfile::TempDir, Settings) {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = settings_in(&tmp.path().join("home"));
    s.port = free_port();
    (tmp, s)
}

/// Settings that reach the world's daemon.
fn up(w: &W) -> Settings {
    let mut s = w.settings.clone();
    s.port = w.port;
    s
}

#[test]
fn version_and_help() {
    let (_t, s) = down();
    assert_eq!(cli(&["--version"], &s), (0, "intentocracy 0.1.0\n".into(), String::new()));
    let (c, out, _) = cli(&[], &s);
    assert_eq!(c, 0);
    assert!(out.contains("Human intent governs") && out.contains("leaderboard"));
    assert_eq!(cli(&["graph", "--help"], &s).0, 0);
}

#[test]
fn argparse_usage_errors_exit_2() {
    let (_t, s) = down();
    for (argv, needle) in [
        (vec!["nope"], "invalid choice: 'nope'"),
        (vec!["run"], "the following arguments are required: intent"),
        (vec!["memory", "bogus"], "invalid choice: 'bogus'"),
        (vec!["status", "--limit", "x"], "invalid int value: 'x'"),
        (vec!["agent", "a"], "--unfiltered"),
        (vec!["why", "a", "b"], "unrecognized arguments: b"),
        (vec!["status", "--zzz"], "unrecognized arguments: --zzz"),
        (vec!["status", "--limit"], "expected one argument"),
    ] {
        let (c, _, e) = cli(&argv, &s);
        assert_eq!(c, 2, "{argv:?}");
        assert!(e.contains("error:") && e.contains(needle), "{argv:?}: {e}");
    }
}

#[test]
fn argparse_forms() {
    let a = parse(&args(&["run", "do it", "--verify=a", "--verify", "b", "--allow-write", "--project", "/p"])).ok().unwrap().unwrap();
    assert_eq!((a.s("intent").unwrap().as_str(), a.list("verify"), a.flag("allow-write"), a.s("project").unwrap().as_str()), ("do it", vec!["a".into(), "b".into()], true, "/p"));
    let m = parse(&args(&["memory", "search", "q", "-k", "7"])).ok().unwrap().unwrap();
    assert_eq!((m.i("k"), m.s("query").unwrap().as_str()), (7, "q"));
    // a negative number is a value, not an option
    let r = parse(&args(&["router", "policy", "set", "--cost-weight", "-1"])).ok().unwrap().unwrap();
    assert_eq!(r.f("cost-weight"), Some(-1.0));
    let r = parse(&args(&["router", "policy", "set", "--exclude", "a", "b", "--pin", "x=y"])).ok().unwrap().unwrap();
    assert_eq!((r.list("exclude"), r.list("pin")), (vec!["a".into(), "b".into()], vec!["x=y".into()]));
    let r = parse(&args(&["router", "policy", "set", "--exclude"])).ok().unwrap().unwrap();
    assert!(r.has("exclude") && r.list("exclude").is_empty());
    let g = parse(&args(&["graph"])).ok().unwrap().unwrap();
    assert_eq!(g.s("action").unwrap(), "summary");
    assert_eq!(g.i("value"), 5);
}

#[test]
fn warn_weak_flags_checks_that_cannot_fail() {
    let (_t, s) = down();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut cx = Cx { s: &s, out: &mut out, err: &mut err };
    warn_weak(&mut cx, &args(&["true", "pytest -q"]));
    let err = String::from_utf8(err).unwrap();
    assert!(err.starts_with("warning: check cannot fail") && err.contains("true") && !err.contains("pytest"));
}

#[test]
fn ledger_table_format() {
    let rows = vec![
        json!({"bucket": "code_repo_change/medium", "outcomes": 12, "accepted": 9, "accept_rate": 0.75, "tokens_per_accepted": 48210, "work_tokens_per_accepted": 5120, "token_coverage": 1.0}),
        json!({"bucket": "research", "outcomes": 3, "accepted": 0, "accept_rate": 0.0, "tokens_per_accepted": null, "work_tokens_per_accepted": null, "token_coverage": 0.67}),
    ];
    let ok = json!({"ok": true, "checks": {"modes_partition_total": true, "accepted_attempt_ends_the_chain": true}});
    let out = format_ledger_table(&rows, &ok);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4);
    let words = |l: &str| l.split_whitespace().map(str::to_string).collect::<Vec<_>>();
    assert_eq!(words(lines[0]), ["bucket", "outcomes", "accepted", "tokens_per_accepted", "work_tokens_per_accepted", "token_coverage"]);
    assert_eq!(words(lines[1]), ["code_repo_change/medium", "12", "9", "48210", "5120", "1.0"]);
    assert_eq!(words(lines[2]), ["research", "3", "0", "-", "-", "0.67"]);
    assert_eq!(lines[3], "reconcile: ok");
    for word in ["outcomes", "accepted", "tokens_per_accepted", "work_tokens_per_accepted", "token_coverage"] {
        let end = lines[0].find(word).unwrap() + word.len();
        assert!(lines[1].as_bytes()[end - 1] != b' ' && lines[2].as_bytes()[end - 1] != b' ');
        assert!(lines[1..3].iter().all(|l| l.len() <= lines[0].len()));
    }
    assert_eq!(lines[1].find("12").unwrap() + 2, lines[2].find('3').unwrap() + 1);
    let failed = json!({"ok": false, "checks": {"modes_partition_total": false, "bucket_groups_cover_resolved_outcomes": true, "accepted_attempt_ends_the_chain": false}});
    assert_eq!(format_ledger_table(&rows, &failed).lines().last().unwrap(), "reconcile: FAILED accepted_attempt_ends_the_chain modes_partition_total"); // serde_json maps are sorted; Python keeps insertion order
    let empty = format_ledger_table(&[], &ok);
    assert!(empty.lines().last().unwrap() == "reconcile: ok" && empty.lines().count() == 2);
}

#[test]
fn json_dumps_matches_python_indent() {
    let v = json!({"a": [1, 2.5, "é\"\n"], "b": {}, "c": [], "d": null, "e": {"x": true}});
    assert_eq!(dumps_indent(&v, 2, false), "{\n  \"a\": [\n    1,\n    2.5,\n    \"é\\\"\\n\"\n  ],\n  \"b\": {},\n  \"c\": [],\n  \"d\": null,\n  \"e\": {\n    \"x\": true\n  }\n}");
    assert_eq!(dumps_indent(&json!(["é😀"]), 1, true), "[\n \"\\u00e9\\ud83d\\ude00\"\n]");
    assert_eq!(dumps_indent(&json!({"f": 1e-5, "g": 3.0}), 1, true), "{\n \"f\": 1e-05,\n \"g\": 3.0\n}");
}

/// test_daemon::test_cli_requires_plane_for_mutations (+ the graph variants of test_graph_api::test_cli_offline_and_no_plane)
#[test]
fn cli_requires_plane_for_mutations() {
    let (t, s) = down();
    let proj = t.path().to_string_lossy().into_owned();
    for argv in [vec!["run", "summarize", "--project", &proj], vec!["graph", "mark", "t_down", "DONE"], vec!["graph", "add", "t_down", "fail desc"], vec!["graph", "step"],
                 vec!["pause"], vec!["permit", "*", "git_write"], vec!["agent", "x", "--unfiltered", "on"], vec!["accept", "run_x"]] {
        let (c, out, err) = cli(&argv, &s);
        assert_eq!(c, 2, "{argv:?}");
        assert!(err.contains("control plane not running") && out.is_empty(), "{argv:?}: {err}");
    }
}

/// test_graph_api::test_cli_offline_and_no_plane (the --offline half)
#[test]
fn cli_graph_offline() {
    let (_t, s) = down();
    for argv in [vec!["graph", "add", "off_1", "offline task", "--offline"], vec!["graph", "mark", "off_1", "DONE", "--offline"], vec!["graph", "next", "--offline"],
                 vec!["graph", "summary", "--offline"], vec!["graph", "show", "--offline"]] {
        let (c, _, e) = cli(&argv, &s);
        assert_eq!(c, 0, "{argv:?}: {e}");
    }
    let (_, out, _) = cli(&["graph", "--offline"], &s);
    assert!(out.contains("by_state") && out.contains("DONE"), "{out}");
    // reads fall back to SQLite when the plane is down, with no --offline
    let (c, out, _) = cli(&["graph", "show"], &s);
    assert_eq!(c, 0);
    assert!(out.contains("DONE") && out.contains("off_1"), "{out}");
    let (_, out, _) = cli(&["graph", "add", "off_2", "second", "--offline", "--deps", "off_1", "--value", "8"], &s);
    assert!(out.contains("off_2"));
    let (_, out, _) = cli(&["graph", "next", "--offline", "-n", "1"], &s);
    assert!(out.starts_with("off_2") && out.contains(" v8 "), "{out}");
}

/// test_daemon::test_cli_uses_plane
#[test]
fn cli_uses_plane() {
    let w = world(&["claude:default@haiku"], None);
    let proj = w.repo("proj");
    let s = up(&w);
    let (c, out, err) = cli(&["run", "summarize app.py", "--project", &proj.to_string_lossy(), "--verify", "true"], &s);
    assert_eq!(c, 0, "{out} {err}");
    assert!(out.contains("ARCHIVED"), "{out}");
    assert!(err.contains("warning: check cannot fail"), "{err}");
    let (c, out, _) = cli(&["run", "summarize app.py", "--project", &proj.to_string_lossy(), "--json"], &s);
    assert_eq!(c, 0);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["state"], "ARCHIVED");
    // the plane answers status
    let (c, out, _) = cli(&["status"], &s);
    assert_eq!(c, 0);
    assert!(out.contains("plane      running") && out.contains("agents     1 healthy / 1 known"), "{out}");
}

/// test_graph_api::test_cli_uses_daemon_when_up
#[test]
fn cli_uses_daemon_when_up() {
    let w = world(&["claude:default@haiku"], Some(claude_runner(&[("out.txt", "x")])));
    let proj = w.repo("proj");
    let s = up(&w);
    assert_eq!(cli(&["graph", "add", "cli_t1", "CLI added task", "--value", "8"], &s).0, 0);
    assert_eq!(w.q("SELECT count(*) FROM tasks WHERE plan_key='cli_t1' AND state='NEW'"), 1); // via the daemon
    let (c, out, _) = cli(&["graph", "next"], &s);
    assert!(c == 0 && out.starts_with("cli_t1") && out.contains(" v8 "), "{out}");
    assert_eq!(cli(&["graph", "mark", "cli_t1", "RUNNING"], &s).0, 0);
    assert_eq!(cli(&["graph", "mark", "cli_t1", "DONE"], &s).0, 0);
    assert_eq!(cli(&["graph", "summary"], &s).0, 0);
    assert_eq!(cli(&["graph"], &s).0, 0);
    let (c, out, _) = cli(&["graph", "show"], &s);
    assert!(c == 0 && out.contains("DONE") && out.contains("cli_t1"), "{out}");
    assert_eq!(cli(&["graph", "add", "cli_step", "summarize app.py", "--verify", "test -f out.txt"], &s).0, 0);
    let (c, out, err) = cli(&["graph", "step", "--project", &proj.to_string_lossy()], &s);
    assert_eq!(c, 0, "{err}");
    assert!(out.contains("cli_step"), "{out}");
    assert!(w.get("/graph")["by_state"]["DONE"].as_i64().unwrap() >= 2);
    let (_, out, _) = cli(&["graph", "step", "--project", &proj.to_string_lossy()], &s);
    assert_eq!(out.trim(), "no runnable task");
}

#[test]
fn cli_plane_controls() {
    let w = world(&["claude:default@haiku"], None);
    let s = up(&w);
    assert_eq!(cli(&["pause"], &s).1, "{'paused': True}\n");
    assert!(w.plane.paused.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(cli(&["resume"], &s).1, "{'paused': False}\n");
    let (c, out, _) = cli(&["plane", "concurrency", "show"], &s);
    assert!(c == 0 && out.contains("max_concurrent"), "{out}");
    let (c, out, _) = cli(&["plane", "concurrency", "set", "3"], &s);
    assert!(c == 0 && out.contains("\"max_concurrent\": 3"), "{out}");
    let (c, _, e) = cli(&["plane", "concurrency", "set"], &s);
    assert_eq!(c, 1);
    assert!(e.contains("usage: intentocracy plane concurrency set N"));
    // permit / revoke through the plane, then offline
    let (c, out, e) = cli(&["permit", "*", "git_write", "--scope", "/tmp/x", "--ttl-hours", "0"], &s);
    assert!(c == 0 && out.starts_with("granted git_write to * on /tmp/x: prm_"), "{out} {e}");
    let pid = out.trim().rsplit(' ').next().unwrap().to_string();
    assert_eq!(w.q(&format!("SELECT count(*) FROM permissions WHERE permission_id='{pid}' AND revoked_at IS NULL")), 1);
    assert_eq!(cli(&["revoke", &pid], &s).1, format!("revoked {pid}\n"));
    assert_eq!(w.q(&format!("SELECT count(*) FROM permissions WHERE permission_id='{pid}' AND revoked_at IS NULL")), 0);
    let (c, out, _) = cli(&["agent", "claude:default@haiku", "--unfiltered", "on"], &s);
    assert!(c == 0 && out.contains("'unfiltered': True"), "{out}");
    assert_eq!(w.q("SELECT unfiltered FROM agents WHERE agent_id='claude:default@haiku'"), 1);
    // router policy show / set
    let (c, out, e) = cli(&["router", "policy", "set", "--pin", "research=claude:default@haiku", "--cost-weight", "0.3"], &s);
    assert!(c == 0 && out.contains("claude:default@haiku"), "{out} {e}");
    let (c, out, _) = cli(&["router", "policy", "show"], &s);
    assert!(c == 0 && out.contains("\"policy\"") && out.contains("research"), "{out}");
    let (c, out, _) = cli(&["router", "policy", "set", "--unpin", "research", "--cost-weight", "-1"], &s);
    assert!(c == 0 && !out.contains("research"), "{out}");
    // errors from the daemon surface as `error: ...`, exit 1
    let (c, _, e) = cli(&["cancel", "m_unknown"], &s);
    assert!(c == 1 && e.starts_with("error:"), "{e}");
    assert_eq!(cli(&["night", "status"], &s).0, 0);
    assert_eq!(cli(&["improvements"], &s).0, 0);
    assert_eq!(cli(&["laya"], &s).0, 0);
}

/// test_laya_metrics::test_cli_laya (the Python test injects `offline = True`)
#[test]
fn cli_laya() {
    let (_t, s) = down();
    let a = parse(&args(&["laya"])).ok().unwrap().unwrap().with_flag("offline");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut cx = Cx { s: &s, out: &mut out, err: &mut err };
    assert_eq!(cmd_laya(&a, &mut cx).ok(), Some(0));
    assert!(String::from_utf8(out).unwrap().contains("request_count"));
    assert_eq!(cli(&["laya"], &s).0, 2); // a real `laya` has no --offline: it needs the plane
}

#[test]
fn offline_recovery_commands() {
    let (_t, s) = down();
    let (c, out, _) = cli(&["permit", "agent_x", "network", "--offline"], &s);
    assert!(c == 0 && out.contains("granted network to agent_x on *: prm_"), "{out}");
    let conn = db::connect(&s.db_path().to_string_lossy()).unwrap();
    crate::testutil::agent(&conn, "claude:default@haiku", 0);
    let (c, out, _) = cli(&["agent", "claude:default@haiku", "--unfiltered", "on", "--offline"], &s);
    assert_eq!((c, out.as_str()), (0, "{'agent_id': 'claude:default@haiku', 'unfiltered': True}\n"));
    assert_eq!(conn.query_row("SELECT unfiltered FROM agents WHERE agent_id='claude:default@haiku'", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    let (c, out, _) = cli(&["replay", "--enqueue", "2", "--offline"], &s);
    assert!(c == 0 && out.starts_with("{'queued': ["), "{out}");
    let (c, out, _) = cli(&["accept", "run_missing", "--offline"], &s);
    assert_eq!(c, 1, "{out}");
}

#[test]
fn read_only_commands_on_a_fresh_database() {
    let (t, s) = down();
    for argv in [vec!["init"], vec!["status"], vec!["leaderboard"], vec!["leaderboard", "--json"], vec!["calibration"], vec!["champions"], vec!["patterns"], vec!["patterns", "--json"],
                 vec!["ledger"], vec!["ledger", "--table"], vec!["ledger", "--json"], vec!["ctxecon"], vec!["ctxecon", "--baseline"], vec!["ctxecon", "--diagnose"],
                 vec!["workflows"], vec!["skills", "list"], vec!["memory", "health"], vec!["memory", "search", "anything"], vec!["priors"], vec!["titles", "backfill", "--heuristic-only"],
                 vec!["audit", "run_none"]] {
        let (c, _, e) = cli(&argv, &s);
        // everything succeeds on an empty ledger; an unknown run is an error for `audit`
        assert_eq!(c, if argv[0] == "audit" { 1 } else { 0 }, "{argv:?}: {e}");
    }
    let (_, out, _) = cli(&["init"], &s);
    assert!(out.starts_with("state: ") && out.contains("(schema v"));
    let (_, out, _) = cli(&["ledger", "--table"], &s);
    assert!(out.ends_with("reconcile: ok\n"), "{out}");
    let dest = t.path().join("bk.db");
    let (c, out, _) = cli(&["backup", &dest.to_string_lossy()], &s);
    assert!(c == 0 && dest.exists() && out.starts_with("backup: "));
    let (c, out, e) = cli(&["why", "m_none"], &s);
    assert!(c == 0 && !out.trim().is_empty(), "{e}"); // explain() answers for an unknown ref too
    let (_, out, _) = cli(&["status"], &s);
    assert!(out.contains("plane      not running") && out.contains("agents     0 healthy / 0 known"), "{out}");
}

#[test]
fn leaderboard_and_why_read_the_ledger() {
    let w = world(&["claude:default@haiku"], None);
    let proj = w.repo("proj");
    let s = up(&w);
    assert_eq!(cli(&["run", "summarize app.py", "--project", &proj.to_string_lossy()], &s).0, 0);
    let (c, out, _) = cli(&["leaderboard"], &s);
    assert!(c == 0 && out.contains("claude:default@haiku") && out.contains(" p="), "{out}");
    let (_, out, _) = cli(&["leaderboard", "--json"], &s);
    assert!(serde_json::from_str::<Value>(&out).unwrap().is_array());
    let mid = w.conn.query_row("SELECT mission_id FROM missions LIMIT 1", [], |r| r.get::<_, String>(0)).unwrap();
    let (c, out, _) = cli(&["why", &mid], &s);
    assert!(c == 0 && !out.trim().is_empty());
    let (_, out, _) = cli(&["status"], &s);
    assert!(out.contains("missions   ") && out.contains("run        run_"), "{out}");
    let rid = w.conn.query_row("SELECT run_id FROM runs LIMIT 1", [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(cli(&["audit", &rid], &s).0, 0);
}

#[test]
fn load_settings_failure_is_an_error() {
    assert!(load_settings_from(|k| (k == "INTENTOCRACY_PORT").then(|| "abc".into())).is_err());
    let _ = git_repo; // keep the helper import used when the plane tests are filtered out
}

/// CLI output parity with the Python CLI (rust/parity/cli_probe.py): `cargo build && cargo test --lib cli_parity_probe -- --ignored`.
/// Ignored on purpose: needs `uv`, the Python sources and a built `intentocracy` binary.
#[test]
#[ignore]
fn cli_parity_probe() {
    let exe = std::env::current_exe().unwrap();
    // somewhere under target/<profile>/: the first ancestor that holds the built binary
    let bin = exe.ancestors().map(|a| a.join("intentocracy")).find(|p| p.is_file()).expect("run `cargo build` first");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = std::process::Command::new("uv").args(["run", "python", "rust/parity/cli_probe.py"]).arg(&bin).env("PYTHONPATH", "src").current_dir(&root).status().unwrap();
    assert!(st.success(), "CLI output differs from Python (see the MISMATCH lines)");
}

/// tests/test_laya_one_door.py: all Ollaya traffic goes through the DecisionPlane (admission, priority, backpressure, cache),
/// so no module but plane/ollaya calls `ollaya.decide(..)` / `client.consult(..)` directly. Source scan, test code excluded.
#[test]
fn no_direct_decide_outside_plane() {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let call = regex::Regex::new(r"\b(ollaya|client)\.(decide|decide_full|consult)\(").unwrap();
    let mut files = vec![];
    walk(&src, &mut files);
    let mut violations = vec![];
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        let rel = f.strip_prefix(&src).unwrap().to_string_lossy().into_owned();
        if name == "plane.rs" || name == "ollaya.rs" || rel.starts_with("plane/") || name == "tests.rs" || name.ends_with("_tests.rs") || name == "more.rs" || name == "testutil.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        let prod = text.split("#[cfg(test)]").next().unwrap_or(""); // inline `mod tests` sits at the end of the file
        for (i, l) in prod.lines().enumerate() {
            if !l.trim_start().starts_with("//") && call.is_match(l) {
                violations.push(format!("{rel}:{}: {}", i + 1, l.trim()));
            }
        }
    }
    assert!(violations.is_empty(), "direct OllayaClient calls bypass DecisionPlane admission:\n{}", violations.join("\n"));
}
