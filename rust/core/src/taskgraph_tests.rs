//! Task graph tests, kept apart from the module: this is the file the external-benchmark adaptation (SWE-bench / Terminal-Bench
//! style multi-step tasks, GAIA planning) extends. Plans are DATA (`load_plan`), execution is an injected runner.
use crate::taskgraph::*;
use crate::testutil::mem;
use rusqlite::Connection;
use serde_json::{json, Value};

fn g() -> (Connection, String) {
    let c = mem();
    let mid = root(&c, None).unwrap();
    (c, mid)
}

fn keys(c: &Connection, mid: &str) -> Vec<String> {
    ready(c, mid).unwrap().iter().map(|t| t["plan_key"].as_str().unwrap().to_string()).collect()
}

fn m(c: &Connection, mid: &str, k: &str, s: &str) {
    mark(c, mid, k, s, None, None, None).unwrap();
}

#[test]
fn root_is_idempotent() {
    let (c, mid) = g();
    assert_eq!(root(&c, None).unwrap(), mid);
}

#[test]
fn ready_respects_deps_value_and_retries() {
    let (c, mid) = g();
    add(&c, &mid, &Spec::new("a", "first").value(5.0).scope("S")).unwrap();
    add(&c, &mid, &Spec::new("b", "needs a").deps(&["a"]).value(9.0).scope("S")).unwrap();
    add(&c, &mid, &Spec::new("c", "big but valuable").value(8.0).scope("L")).unwrap();
    assert_eq!(keys(&c, &mid), ["a", "c"]); // b blocked by a; 5/1 beats 8/4
    m(&c, &mid, "a", "DONE");
    assert_eq!(keys(&c, &mid)[0], "b");
    for _ in 0..2 {
        m(&c, &mid, "b", "RUNNING");
        m(&c, &mid, "b", "NEW");
    }
    assert!(!keys(&c, &mid).contains(&"b".to_string())); // retry budget spent
    mark(&c, &mid, "c", "BLOCKED", Some("needs secret"), None, None).unwrap();
    assert_eq!(summary(&c, &mid).unwrap()["blocked"], json!({"c": "needs secret"}));
}

#[test]
fn unknown_dependency_rejected() {
    let (c, mid) = g();
    let e = add(&c, &mid, &Spec::new("x", "y").deps(&["nope"])).unwrap_err();
    assert!(matches!(e, crate::error::Error::Value(m) if m.contains("unknown dependency nope")));
    assert!(matches!(mark(&c, &mid, "ghost", "DONE", None, None, None), Err(crate::error::Error::KeyNotFound(_))));
    assert!(matches!(mark(&c, &mid, "ghost", "WEIRD", None, None, None), Err(crate::error::Error::Value(_))));
}

#[test]
fn dag_many_predecessors_and_cycles() {
    let (c, mid) = g();
    add(&c, &mid, &Spec::new("a", "a")).unwrap();
    add(&c, &mid, &Spec::new("b", "b")).unwrap();
    add(&c, &mid, &Spec::new("c", "c").deps(&["a", "b"])).unwrap();
    m(&c, &mid, "a", "DONE");
    assert!(!keys(&c, &mid).contains(&"c".to_string())); // needs both
    m(&c, &mid, "b", "DONE");
    assert!(keys(&c, &mid).contains(&"c".to_string()));
    let e = add(&c, &mid, &Spec::new("a", "a").deps(&["c"])).unwrap_err();
    assert!(e.to_string().contains("cycle"));
}

fn outcome(accepted: bool) -> Value {
    json!({"accepted": accepted, "agent_id": "a", "run_id": "r", "failure_type": "MODEL"})
}

#[test]
fn step_done_then_blocked_continues_independent() {
    let (c, mid) = g();
    add(&c, &mid, &Spec::new("bad", "fails").value(9.0).verification(&["x"])).unwrap();
    add(&c, &mid, &Spec::new("ok", "works").value(1.0)).unwrap();
    let mut runner = |b: &Value| Ok(outcome(b["text"].as_str().unwrap().contains("works")));
    let key = |c: &Connection, r: &mut Runner| step(c, &mid, "/p", r, None).unwrap().map(|s| s["key"].as_str().unwrap().to_string());
    assert_eq!(key(&c, &mut runner).as_deref(), Some("bad")); // attempt 1 -> back to NEW
    assert_eq!(key(&c, &mut runner).as_deref(), Some("bad")); // attempt 2 -> BLOCKED
    assert_eq!(key(&c, &mut runner).as_deref(), Some("ok")); // independent work continues
    assert_eq!(key(&c, &mut runner), None);
    let s = summary(&c, &mid).unwrap();
    assert!(s["by_state"] == json!({"BLOCKED": 1, "DONE": 1}) && s["blocked"].get("bad").is_some());
}

#[test]
fn unfixable_origin_blocks_without_a_second_attempt() {
    let (c, mid) = g();
    add(&c, &mid, &Spec::new("t", "do it")).unwrap();
    let mut calls = 0;
    let mut runner = |_: &Value| {
        calls += 1;
        Ok(json!({"accepted": false, "failure_type": "VERIFICATION", "evidence": {"origin": "unproven"}, "run_id": "run_x"}))
    };
    step(&c, &mid, "/p", &mut runner, None).unwrap();
    assert_eq!(summary(&c, &mid).unwrap()["by_state"], json!({"BLOCKED": 1}));
    assert!(step(&c, &mid, "/p", &mut runner, None).unwrap().is_none());
    assert_eq!(calls, 1);
}

#[test]
fn a_transport_failure_counts_as_an_attempt_and_the_cost_link_keeps_unknown_unknown() {
    let (c, mid) = g();
    let tid = add(&c, &mid, &Spec::new("t", "do it")).unwrap();
    c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status, cost) VALUES ('run_1', ?, ?, 'a', ?, 'done', '{\"total_tokens\": 1234}')",
              rusqlite::params![mid, tid, crate::db::now()]).unwrap_err(); // FK: agent 'a' is not registered
    crate::testutil::agent(&c, "a", 0);
    c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status, cost) VALUES ('run_1', ?, ?, 'a', ?, 'done', '{\"total_tokens\": 1234}')",
              rusqlite::params![mid, tid, crate::db::now()]).unwrap();
    let mut n = 0;
    let mut runner = |_: &Value| {
        n += 1;
        if n == 1 { Err("ConnectionError('boom')".to_string()) } else { Ok(json!({"accepted": true, "agent_id": "a", "run_id": "run_1", "attempts": [{"run_id": "run_1"}, {"run_id": "run_ghost"}]})) }
    };
    step(&c, &mid, "/p", &mut runner, None).unwrap();
    let t = &tasks(&c, &mid).unwrap()[0];
    assert!(t["state"] == "NEW" && t["blocker"].as_str().unwrap().starts_with("ENVIRONMENT: ConnectionError"), "{t}");
    step(&c, &mid, "/p", &mut runner, None).unwrap();
    // run_1 has a total, run_ghost is missing from `runs`: unknown, never zero
    let cost = &costs(&c, &mid).unwrap()["t"];
    assert_eq!((cost["attempts"].as_i64(), cost["known_tokens"].as_i64(), cost["unknown_attempts"].as_i64()), (Some(2), Some(1234), Some(1)));
}

// --- fixture-fed plans (the shape external benchmark cases take) --------------------------------------------------------
/// A SWE-bench-Lite-style instance as a plan: localize -> reproduce -> patch -> verify, the last step carrying the instance's tests.
fn swe_like() -> Value {
    json!([
        {"key": "localize", "description": "find the module responsible for the failing behaviour", "scope": "S", "value": 3},
        {"key": "reproduce", "description": "write a failing test that reproduces the issue", "deps": ["localize"], "scope": "S", "value": 4,
         "verification": ["pytest tests/test_issue.py -q"]},
        {"key": "patch", "description": "fix the bug so the reproduction passes", "deps": ["reproduce"], "scope": "M", "value": 8, "acceptance": ["reproduction passes", "no other test regresses"]},
        {"key": "docs", "description": "note the behaviour change in the changelog", "deps": ["patch"], "scope": "S", "value": 1}
    ])
}

#[test]
fn fixture_plan_loads_in_dependency_order_and_runs_to_idle() {
    let (c, mid) = g();
    let ids = load_plan(&c, &mid, &swe_like()).unwrap();
    assert_eq!(ids.len(), 4);
    assert_eq!(keys(&c, &mid), ["localize"]); // only the first step is ready
    let mut seen = vec![];
    let mut runner = |b: &Value| {
        seen.push(b["text"].as_str().unwrap().to_string());
        Ok(json!({"accepted": true, "agent_id": "x", "run_id": format!("run_{}", seen.len()), "attempts": [{"run_id": format!("run_{}", seen.len())}]}))
    };
    let steps = run_to_idle(&c, &mid, "/repo", &mut runner, None, 20).unwrap();
    assert_eq!(steps.iter().map(|s| s["key"].as_str().unwrap()).collect::<Vec<_>>(), ["localize", "reproduce", "patch", "docs"]);
    assert!(seen[2].contains("Acceptance: reproduction passes; no other test regresses"));
    assert_eq!(summary(&c, &mid).unwrap()["by_state"], json!({"DONE": 4}));
    let cost = costs(&c, &mid).unwrap();
    assert_eq!(cost["patch"]["runs"], json!(["run_3"]));
    assert_eq!(cost["patch"]["unknown_attempts"], 1); // the run row does not exist: unknown, not zero
}

#[test]
fn plan_entries_are_validated_and_reloading_is_idempotent() {
    let (c, mid) = g();
    assert!(load_plan(&c, &mid, &json!({"not": "a list"})).is_err());
    assert!(load_plan(&c, &mid, &json!([{"description": "no key"}])).is_err());
    assert!(load_plan(&c, &mid, &json!([{"key": "b", "deps": ["a"]}])).is_err()); // dependency not loaded yet
    load_plan(&c, &mid, &swe_like()).unwrap();
    m(&c, &mid, "localize", "DONE");
    load_plan(&c, &mid, &swe_like()).unwrap(); // re-adding updates plan fields, never execution state
    assert_eq!(tasks(&c, &mid).unwrap().len(), 4);
    assert_eq!(summary(&c, &mid).unwrap()["by_state"], json!({"DONE": 1, "NEW": 3}));
}
