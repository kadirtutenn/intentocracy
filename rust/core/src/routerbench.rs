//! Router micro-benchmarks (U5): `#[ignore]` tests that print `BENCH <name> <us/op>` lines. The same inputs run against
//! the Python routers (`/tmp/router_bench.py`-style script in RUST_STATE.md) so the numbers are comparable:
//!
//!   cargo test --release --lib routerbench -- --ignored --nocapture
//!
//! A: `agentrouter.tied_set` + preset build; B: pure `execrouter` compute; C/D: `execrouter.decide` against an
//! in-memory / on-disk DB (config reads + learned-evidence query + finding insert); E: the policy reads one routed task
//! makes (Python: `apply` + `drop_excluded` + `category_filter` + `pin_for(get)` = four config queries; Rust: one read
//! shared through the `_with` variants, or a `PolicyCache` hit); F: a tied tie-break with no client (finding insert).
use crate::testutil::{agent, mem};
use crate::{agentrouter, db, execrouter, plane, routerpolicy};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

fn bench(name: &str, n: usize, mut f: impl FnMut(usize)) -> f64 {
    for i in 0..(n / 10).max(1) {
        f(i);
    }
    let t = Instant::now();
    for i in 0..n {
        f(i);
    }
    let us = t.elapsed().as_secs_f64() * 1e6 / n as f64;
    println!("BENCH {name} {us:.3}");
    us
}

fn cands() -> Vec<Value> {
    (0..8).map(|i| json!({"agent_id": format!("x:agent{i}@m"), "p_accept": 0.7 + (i as f64) * 0.004, "expected_cost": 1.0 + (i as f64) * 0.01, "tier": 1, "isolation": "worktree"})).collect()
}

fn agents() -> Map<String, Value> {
    (0..8).map(|i| (format!("x:agent{i}@m"), json!({"agent_id": format!("x:agent{i}@m"), "display_name": format!("x:agent{i}@m"), "metadata": {"role": "build", "tier": 1}}))).collect()
}

#[test]
#[ignore]
fn router_bench() {
    // A
    let q = cands();
    let pick = q[0].clone();
    let ag = agents();
    bench("A_tied_set_8", 20_000, |_| {
        let tied = agentrouter::tied_set(&q, &pick);
        let crit: Vec<String> = tied.iter().map(|c| agentrouter::describe(c, &ag[c["agent_id"].as_str().unwrap()])).collect();
        std::hint::black_box(crit);
    });
    // B
    let fp = json!({"bucket": "debugging", "risk": "medium", "complexity": 2});
    let hist = vec![json!({"effort": "low", "signature": "s1", "execution": "completed", "unmet": [], "checks": [{"cmd": "pytest", "tail": "1 failed: AssertionError assert 3 == 4"}]})];
    bench("B_exec_pure", 20_000, |_| {
        let (e, _) = execrouter::initial(&fp);
        let r = execrouter::escalate(&hist, e, Some("low"), None);
        std::hint::black_box((execrouter::failure_kind(Some("E   AssertionError: 3 != 4")), r));
    });
    // C / D
    let claude = json!({"agent_id": "claude:default@sonnet", "adapter": "claude"});
    let conn = mem();
    bench("C_exec_decide_mem", 3_000, |i| {
        std::hint::black_box(execrouter::decide(&conn, None, &claude, &fp, &[], &format!("int_{i}"), Some("run_1"), "").unwrap());
    });
    let dir = crate::util::TempDir::new("routerbench-").unwrap();
    let disk = db::connect(dir.0.join("b.db").to_str().unwrap()).unwrap();
    bench("D_exec_decide_disk", 500, |i| {
        std::hint::black_box(execrouter::decide(&disk, None, &claude, &fp, &[], &format!("int_{i}"), Some("run_1"), "").unwrap());
    });
    // E
    let c = mem();
    for i in 0..6 {
        agent(&c, &format!("x:agent{i}@m"), 0);
    }
    routerpolicy::set_policy(&c, &json!({"excluded_agents": ["x:agent5@m"], "exploration_rate": 0.1})).unwrap();
    let pool = cands();
    let pol = json!({"exploration_rate": 0.35, "econ_exploration_rate": 0.35});
    bench("E_policy_4_reads", 5_000, |_| {
        let mut ex = Map::new();
        let p = routerpolicy::apply(&c, &pol).unwrap();
        let l = routerpolicy::drop_excluded(&c, &pool, &mut ex).unwrap();
        let k = routerpolicy::category_filter(&c, "debugging", &l, Some(&mut ex)).unwrap();
        let pin = routerpolicy::pin_for(&routerpolicy::get(&c).unwrap(), "debugging");
        std::hint::black_box((p, k, pin));
    });
    bench("E_policy_1_read_with", 5_000, |_| {
        let mut ex = Map::new();
        let op = routerpolicy::get(&c).unwrap();
        let p = routerpolicy::apply_with(&op, &pol);
        let l = routerpolicy::drop_excluded_with(&op, &pool, &mut ex);
        let k = routerpolicy::category_filter_with(&op, "debugging", &l, Some(&mut ex)).unwrap();
        let pin = routerpolicy::pin_for(&p, "debugging");
        std::hint::black_box((p, k, pin));
    });
    let cache = routerpolicy::PolicyCache::new(Duration::from_secs(5));
    bench("E_policy_cached", 5_000, |_| {
        let mut ex = Map::new();
        let op = cache.get(&c).unwrap();
        let p = routerpolicy::apply_with(&op, &pol);
        let l = routerpolicy::drop_excluded_with(&op, &pool, &mut ex);
        let k = routerpolicy::category_filter_with(&op, "debugging", &l, Some(&mut ex)).unwrap();
        let pin = routerpolicy::pin_for(&p, "debugging");
        std::hint::black_box((p, k, pin));
    });
    // F
    let f = mem();
    let two: Vec<Value> = cands()[..2].to_vec();
    bench("F_tiebreak_tied_no_client", 3_000, |_| {
        let tb = agentrouter::make_tiebreak(&f, None, "plan it", None, None).unwrap();
        std::hint::black_box(tb(&two, &two[0], &ag).unwrap());
    });
    let _ = plane::mode(&f, "agent_router");
    // G / H: the whole decision (`router::route`, 5 candidates, 15 verified runs each, medium risk): in-memory and on disk (WAL)
    let pt = crate::router::PriorTable::new(crate::priors::Priors::seed().models);
    let fp = json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": true});
    let conn = mem();
    let gc = route_setup(&conn);
    bench("G_route_mem_5cand", 1_000, |i| {
        std::hint::black_box(crate::router::route(&conn, &pt, &format!("tsk_b{}", i % 200), &fp, &gc, &mut Map::new(), &Default::default()).unwrap());
    });
    let fp_plain = json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": false});
    bench("G2_route_mem_no_shadow", 1_000, |i| {
        std::hint::black_box(crate::router::route(&conn, &pt, &format!("tsk_b{}", i % 200), &fp_plain, &gc, &mut Map::new(), &Default::default()).unwrap());
    });
    let ids: Vec<&str> = gc.iter().map(|a| a["agent_id"].as_str().unwrap()).collect();
    let w = crate::router::default_weights();
    bench("G3_cost_vectors", 1_000, |_| { std::hint::black_box(crate::router::cost_vectors(&conn, &ids, "debugging", &w).unwrap()); });
    bench("G4_shadow_estimates", 1_000, |_| {
        let ww = crate::economics::Weights { input_fresh_tokens: 0.4, output_tokens: 0.8, cache_read_tokens: 0.05 };
        for a in &ids { std::hint::black_box(crate::economics::estimate(&conn, a, &fp, &ww).unwrap()); }
    });
    bench("G5_measured_speeds", 1_000, |_| { std::hint::black_box(crate::router::measured_speeds(&conn, "debugging").unwrap()); });
    let dconn = db::connect(dir.0.join("route.db").to_str().unwrap()).unwrap();
    let dc = route_setup(&dconn);
    bench("H_route_disk_5cand", 300, |i| {
        std::hint::black_box(crate::router::route(&dconn, &pt, &format!("tsk_b{}", i % 200), &fp, &dc, &mut Map::new(), &Default::default()).unwrap());
    });
    bench("I_leaderboard", 1_000, |_| {
        std::hint::black_box(crate::router::leaderboard(&conn, &pt, None).unwrap());
    });
}

/// The benchmark database (the Python twin builds the same rows): 5 agents x 15 verified debugging runs with usage/2 costs,
/// plus 200 pre-made tasks `tsk_b0..199` to route.
fn route_setup(c: &Connection) -> Vec<Value> {
    let ids = ["claude:default@sonnet", "claude:default@haiku", "codex:default@gpt-x", "opencode:build@free", "agy:default@gem"];
    for (ai, a) in ids.iter().enumerate() {
        agent(c, a, 0);
        for k in 0..15 {
            let cost = json!({"telemetry": "usage/2", "wall_time_s": 5.0 + (ai * 7 + k) as f64, "input_fresh_tokens": 1000 + 300 * ai + 17 * k, "output_tokens": 100 + 11 * k, "cache_read_tokens": 5000, "total_tokens": 7000});
            crate::testutil::verified_run(c, a, "debugging", (k + ai) % 3 != 0, Some(&cost), 1, None);
        }
    }
    let (mid, _) = crate::testutil::task(c, "debugging");
    for i in 0..200 {
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", rusqlite::params![format!("tsk_b{i}"), mid, "debugging", "x", db::now()]).unwrap();
    }
    let cs = ids.iter().enumerate().map(|(k, a)| json!({"agent_id": a, "enforces": ["read", "write"], "unfiltered": 0, "isolation": if k % 2 == 0 { "native" } else { "worktree" }, "metadata": {"tier": (k % 4) + 1}})).collect();
    cs
}

#[test]
fn bench_inputs_are_sane() {
    // the benchmark inputs must keep tying (A, F) and the policy path must agree across its three read strategies
    let q = cands();
    assert!(agentrouter::tied_set(&q, &q[0]).len() >= 2);
    let c: Connection = mem();
    for i in 0..6 {
        agent(&c, &format!("x:agent{i}@m"), 0);
    }
    routerpolicy::set_policy(&c, &json!({"excluded_agents": ["x:agent5@m"]})).unwrap();
    let pool = cands();
    let (mut e1, mut e2) = (Map::new(), Map::new());
    let a = routerpolicy::drop_excluded(&c, &pool, &mut e1).unwrap();
    let b = routerpolicy::drop_excluded_with(&routerpolicy::get(&c).unwrap(), &pool, &mut e2);
    assert_eq!(a, b);
    assert_eq!(e1, e2);
}

/// Parity probe against Python (`cargo test dump_router_views -- --ignored --nocapture`): the same calls, `db.dumps` text.
#[test]
#[ignore]
fn dump_router_views() {
    let c = mem();
    for a in ["claude:default@haiku", "codex:default@gpt-x", "opencode:build@opencode/free"] {
        agent(&c, a, 0);
    }
    routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": "claude:default@haiku"}, "category_pins": {"writing": "codex:default@gpt-x"},
        "category_exclusions": {"research": {"families": ["opencode"]}}, "locked_pins": ["writing"], "exploration_rate": 0.1})).unwrap();
    println!("OUT {}", db::dumps(&routerpolicy::overview(&c, &[]).unwrap()));
    let d = execrouter::decide(&c, None, &json!({"agent_id": "claude:default@haiku", "adapter": "claude"}), &json!({"bucket": "debugging", "risk": "high", "complexity": 3}), &[], "int_7", Some("run_1"), "").unwrap();
    println!("OUT {}", db::dumps(&d));
    println!("OUT {}", db::dumps(&json!(crate::patterns::report(&c, None).unwrap()[..3].to_vec())));
    println!("OUT {}", db::dumps(&crate::agentusage::view(&c, 30).unwrap()));
    println!("OUT {}", db::dumps(&crate::autocompact::status(&c, 10).unwrap()));
}
