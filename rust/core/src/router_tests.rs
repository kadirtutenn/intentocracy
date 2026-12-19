//! Ports of the router scenarios: test_router_gaps (busy leader, one merit vote, half-life, unmeasured cost), test_window_speed
//! (window gate, measured speed), test_economic_routing (route parts), test_router_policy / test_router_categories (route
//! parts), test_priors_dbview::prior_for_clamps, test_agentrouter::route_uses_the_tiebreak.
use crate::router::*;
use crate::routerpolicy;
use crate::testutil::{agent, mem, task, verified_run};
use crate::{db, plane, verify};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const LEAD: &str = "claude:default@lead";
const SECOND: &str = "claude:default@second";
const BOTTOM: &str = "claude:default@bottom";
fn fp_dbg() -> Value {
    json!({"bucket": "debugging", "risk": "low", "complexity": 1, "mutates": false})
}

fn pt() -> PriorTable {
    PriorTable::empty()
}

fn cands(c: &Connection, ids: &[&str]) -> Vec<Value> {
    ids.iter().map(|i| {
        agent(c, i, 0);
        json!({"agent_id": i, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}, "isolation": "native"})
    }).collect()
}

fn route_with(c: &Connection, cs: &[Value], ex: &mut Map<String, Value>, fp: &Value, o: &RouteOpts) -> Result<Value, RouteError> {
    let (_, tid) = task(c, fp["bucket"].as_str().unwrap());
    route(c, &pt(), &tid, fp, cs, ex, o)
}

fn go(c: &Connection, cs: &[Value], fp: &Value) -> Value {
    route_with(c, cs, &mut Map::new(), fp, &RouteOpts::default()).unwrap()
}

fn board(c: &Connection) -> Vec<Value> {
    let cs = cands(c, &[LEAD, SECOND, BOTTOM]);
    for _ in 0..10 {
        verified_run(c, LEAD, "debugging", true, None, 1, None);
        verified_run(c, SECOND, "debugging", true, None, 1, None);
        verified_run(c, BOTTOM, "debugging", false, None, 1, None);
    }
    cs
}

#[test]
fn busy_leader_falls_back_to_the_next_leader_never_the_bottom() {
    let c = mem();
    let cs = board(&c);
    let busy: HashSet<String> = [LEAD.to_string()].into();
    let o = RouteOpts { busy: Some(&busy), ..Default::default() };
    let d = route_with(&c, &cs, &mut Map::new(), &fp_dbg(), &o).unwrap();
    assert_eq!(d["selected_agent_id"], SECOND);
    // both leaders busy: wait, do not hand the work to the 0/10 agent
    let busy: HashSet<String> = [LEAD.to_string(), SECOND.to_string()].into();
    let o = RouteOpts { busy: Some(&busy), ..Default::default() };
    assert!(matches!(route_with(&c, &cs, &mut Map::new(), &fp_dbg(), &o), Err(RouteError::SlotWait(_))));
    let n: i64 = c.query_row("SELECT count(*) FROM routing_decisions WHERE selected_agent_id=?", [BOTTOM], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}

#[test]
fn slot_wait_maps_onto_the_lane_wait() {
    let e: crate::lanes::LaneError = RouteError::SlotWait("x".into()).into();
    assert!(matches!(e, crate::lanes::LaneError::SlotWait));
}

#[test]
fn a_run_casts_one_merit_vote_the_latest() {
    let c = mem();
    agent(&c, LEAD, 0);
    let rid = verified_run(&c, LEAD, "debugging", true, None, 1, None);
    assert_eq!(merit(&c, &pt(), LEAD, "debugging").unwrap().2, 1);
    verify::record_evaluation(&c, &rid, "human", false, &verify::EvalOpts { failure_type: Some("MODEL"), counts_for_merit: true, ..Default::default() }).unwrap();
    let (a, b, n) = merit(&c, &pt(), LEAD, "debugging").unwrap();
    assert_eq!((a, b, n), (PRIOR.0, PRIOR.1 + 1.0, 1)); // the overturn replaces the win, not win+loss
    verify::record_evaluation(&c, &rid, "human", true, &verify::EvalOpts::default()).unwrap(); // a non-merit human verdict still supersedes
    assert_eq!(merit(&c, &pt(), LEAD, "debugging").unwrap().2, 0);
}

#[test]
fn old_evidence_fades_with_the_half_life() {
    let c = mem();
    agent(&c, LEAD, 0);
    let rid = verified_run(&c, LEAD, "debugging", true, None, 1, None);
    let fp = json!({"bucket": "debugging", "risk": null});
    let w = default_policy()["evidence_weights"].clone();
    let fresh = contextual_merit(&c, &pt(), LEAD, &fp, &HashMap::new(), &w, Some(90.0)).unwrap();
    c.execute("UPDATE evaluations SET created_at='2000-01-01T00:00:00.000000Z' WHERE run_id=?", [&rid]).unwrap();
    let old = contextual_merit(&c, &pt(), LEAD, &fp, &HashMap::new(), &w, Some(90.0)).unwrap();
    assert!(fresh.a - PRIOR.0 > 0.59 && old.a - PRIOR.0 < 1e-6); // 26 years ~ nothing left
}

#[test]
fn unmeasured_candidate_does_not_void_cost_scores() {
    let cost = |t: f64| json!({"input_fresh_tokens": t, "output_tokens": t});
    let cs = vec![json!({"agent_id": "cheap", "p_accept": 0.8, "cost": cost(10.0)}), json!({"agent_id": "dear", "p_accept": 0.8, "cost": cost(100.0)}),
                  json!({"agent_id": "new", "p_accept": 0.9, "cost": {}})];
    let s: HashMap<_, _> = economic_scores(&cs, &default_weights()).into_iter().collect();
    assert!(s["new"].is_none() && s["cheap"].unwrap() < s["dear"].unwrap());
}

#[test]
fn prior_for_clamps_and_falls_back() {
    let m = |ii: Option<f64>, tb: Option<f64>| {
        let mut x = Map::new();
        x.insert("slug".into(), json!("x"));
        if let Some(v) = ii { x.insert("intelligence_index".into(), json!(v)); }
        if let Some(v) = tb { x.insert("terminal_bench_40".into(), json!(v)); }
        x
    };
    let t = PriorTable::new(vec![("opus".into(), m(Some(10.0), Some(0.0))), ("haiku".into(), m(Some(50.0), Some(100.0))), ("sonnet".into(), m(None, None))]);
    let close = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9;
    let lo = prior_for(&t, "claude:default@opus", Some("architecture"));
    let hi = prior_for(&t, "claude:default@haiku", Some("architecture"));
    assert!(close(lo, (1.8, 4.2)) && close(hi, (4.8, 1.2)));
    assert!(close(prior_for(&t, "claude:default@haiku", Some("debugging")), hi)); // terminal bench top
    assert!(close(prior_for(&t, "claude:default@opus", Some("debugging")), (1.8, 4.2)));
    assert_eq!(prior_for(&t, "claude:default@sonnet", Some("architecture")), PRIOR); // no metric, no family head start
    assert_eq!(prior_for(&t, "claude:default@haiku", None), PRIOR); // no bucket
    assert_eq!(prior_for(&t, "agy:default@gemini-x", Some("research")), PRIOR);
}

#[test]
fn same_task_id_same_draw_and_the_decision_row_is_stored() {
    let c = mem();
    let cs = cands(&c, &[LEAD, SECOND]);
    let (_, tid) = task(&c, "debugging");
    let a = route(&c, &pt(), &tid, &fp_dbg(), &cs, &mut Map::new(), &RouteOpts::default()).unwrap();
    let b = route(&c, &pt(), &tid, &fp_dbg(), &cs, &mut Map::new(), &RouteOpts::default()).unwrap();
    assert_eq!(a["candidates"], b["candidates"]); // seeded by task id: reproducible
    let (n, ver, cand): (i64, String, String) = c.query_row("SELECT count(*), policy_version, candidates FROM routing_decisions WHERE task_id=?", [&tid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!((n, ver.as_str()), (2, "router/7"));
    assert!(cand.contains("\"excluded\": {}"));
    assert_eq!(a["isolation"], "native");
}

#[test]
fn leaderboard_is_task_specific_sorted_and_prior_aware() {
    let c = mem();
    for a in [LEAD, SECOND, BOTTOM] {
        agent(&c, a, 0);
    }
    for (a, ok) in [(LEAD, true), (LEAD, true), (SECOND, true), (SECOND, false), (BOTTOM, false)] {
        verified_run(&c, a, "debugging", ok, Some(&json!({"wall_time_s": 10.0, "total_tokens": 100})), 1, None);
    }
    verified_run(&c, LEAD, "research", true, None, 1, None);
    let all = leaderboard(&c, &pt(), None).unwrap();
    let dbg: Vec<&str> = all.iter().filter(|r| r["bucket"] == "debugging").map(|r| r["agent_id"].as_str().unwrap()).collect();
    assert_eq!(dbg, [LEAD, SECOND, BOTTOM]);
    assert_eq!(all[0]["bucket"], "debugging");
    let one = leaderboard(&c, &pt(), Some("research")).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!((one[0]["p_accept"].as_f64(), one[0]["verified_samples"].as_i64(), one[0]["mean_wall_s"].as_f64(), one[0]["mean_tokens"].as_i64()), (Some(0.571), Some(1), None, None));
    let lead = all.iter().find(|r| r["agent_id"] == LEAD && r["bucket"] == "debugging").unwrap();
    assert_eq!((lead["wins"].as_i64(), lead["runs"].as_i64(), lead["mean_wall_s"].as_f64(), lead["mean_tokens"].as_i64()), (Some(2), Some(2), Some(10.0), Some(100)));
}

#[test]
fn route_cached_records_a_workflow_hit() {
    let c = mem();
    let cs = cands(&c, &[LEAD]);
    let (_, tid) = task(&c, "debugging");
    let wf = json!({"signature": "abcdef0123456789", "successes": 4, "similarity": 0.9});
    let d = route_cached(&c, &pt(), &tid, &fp_dbg(), &cs[0], &wf).unwrap();
    assert!(d["rationale"].as_str().unwrap().contains("workflow cache hit abcdef0123 (4 verified successes, similarity 0.9); native isolation"));
    let v: String = c.query_row("SELECT policy_version FROM routing_decisions WHERE routing_id=?", [d["routing_id"].as_str()], |r| r.get(0)).unwrap();
    assert_eq!(v, "router/7+workflow");
}

// --- window gate / measured speed ---------------------------------------------------------------------------------------
const FP_EDIT: fn() -> Value = || json!({"bucket": "code_small_edit", "risk": "low", "complexity": 1, "mutates": true});

fn run_row(c: &Connection, agent_id: &str, peak: Option<i64>, wall: f64, window: Option<i64>) {
    let (t, iid, mid, tid) = (db::now(), db::new_id("int"), db::new_id("mis"), db::new_id("tsk"));
    c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)", rusqlite::params![iid, "x", "x", "low", t]).unwrap();
    c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", rusqlite::params![mid, iid, "NEW", t, t]).unwrap();
    c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?)",
              rusqlite::params![tid, mid, "code_small_edit", "x", db::dumps(&FP_EDIT()), t]).unwrap();
    c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, mode, usage, cost) VALUES (?,?,?,?,?,?,?,?,?,?)",
              rusqlite::params![db::new_id("run"), mid, tid, agent_id, t, t, "done", "primary",
                                db::dumps(&json!({"peak_context_tokens": peak, "context_window": window})), db::dumps(&json!({"wall_time_s": wall}))]).unwrap();
}

#[test]
fn window_gate() {
    let c = mem();
    let mk = |id: &str, w: Option<i64>| {
        agent(&c, id, 0);
        json!({"agent_id": id, "enforces": ["read", "write"], "unfiltered": 0, "metadata": w.map_or(json!({}), |w| json!({"context_window": w}))})
    };
    let (small, big, unknown) = (mk("opencode:build@small", Some(100_000)), mk("opencode:build@big", Some(1_000_000)), mk("agy:default@default", None));
    let pool = vec![small.clone(), big.clone(), unknown.clone()];
    assert_eq!(fits_window(&c, &pool, "code_small_edit").unwrap(), (pool.clone(), Map::new())); // unmeasured bucket: no gate
    for _ in 0..3 {
        run_row(&c, "opencode:build@big", Some(150_000), 10.0, None);
    }
    let (keep, ex) = fits_window(&c, &pool, "code_small_edit").unwrap();
    let ids: Vec<&str> = keep.iter().map(|a| a["agent_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["opencode:build@big", "agy:default@default"]);
    assert_eq!(ex.keys().collect::<Vec<_>>(), ["opencode:build@small"]);
    assert_eq!(fits_window(&c, std::slice::from_ref(&small), "code_small_edit").unwrap(), (vec![small.clone()], Map::new())); // never empties the pool
    run_row(&c, "opencode:build@small", None, 10.0, Some(200_000)); // runtime-reported window
    assert_eq!(context_window(&c, &json!({"agent_id": "opencode:build@small"})).unwrap(), Some(200_000));
    let (keep, ex) = eligible(&pool, "low", false, Some((&c, "code_small_edit"))).unwrap();
    assert!(ex.contains_key("opencode:build@small") && keep.len() == 2);
}

#[test]
fn measured_speed_fallback() {
    let c = mem();
    let fast = cands(&c, &["opencode:build@fast"]).remove(0);
    let slow = cands(&c, &["opencode:build@slow"]).remove(0);
    for _ in 0..3 {
        run_row(&c, "opencode:build@fast", None, 20.0, None);
        run_row(&c, "opencode:build@slow", None, 200.0, None);
    }
    let m = measured_speeds(&c, "code_small_edit").unwrap();
    assert_eq!((m["opencode:build@fast"], m["opencode:build@slow"], m.len()), (1.0, 0.0, 2));
    assert!(measured_speeds(&c, "planning").unwrap().is_empty());
    let d = go(&c, &[fast, slow], &FP_EDIT());
    let by: HashMap<&str, &Value> = d["candidates"].as_array().unwrap().iter().map(|x| (x["agent_id"].as_str().unwrap(), x)).collect();
    assert!(by["opencode:build@fast"]["speed_source"] == "measured" && by["opencode:build@slow"]["aa_speed"] == 0.0);
}

// --- economic routing ----------------------------------------------------------------------------------------------------
const CHEAP: &str = "opencode:build@x";
const CHEAP2: &str = "agy:default@default";
const STRONG: &str = "claude:default@opus";

fn setup_agents(c: &Connection) -> Vec<Value> {
    [(CHEAP, 1), (CHEAP2, 1), (STRONG, 3)].iter().map(|(a, tier)| {
        agent(c, a, 0);
        c.execute("UPDATE agents SET metadata=? WHERE agent_id=?", rusqlite::params![db::dumps(&json!({"tier": tier})), a]).unwrap();
        json!({"agent_id": a, "enforces": ["read", "write"], "unfiltered": 0, "isolation": "worktree", "metadata": {"tier": tier}})
    }).collect()
}

fn obs(c: &Connection, agent_id: &str, accepted: bool, fresh: i64, out: i64, fp: &Value) -> String {
    let (t, iid, mid, tid, rid) = (db::now(), db::new_id("int"), db::new_id("mis"), db::new_id("tsk"), db::new_id("run"));
    c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)", rusqlite::params![iid, "x", "x", "low", t]).unwrap();
    c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", rusqlite::params![mid, iid, "NEW", t, t]).unwrap();
    c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?)",
              rusqlite::params![tid, mid, fp["bucket"].as_str(), "x", db::dumps(fp), t]).unwrap();
    c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, mode, cost) VALUES (?,?,?,?,?,?,?,?,?,?)",
              rusqlite::params![rid, mid, tid, agent_id, t, t, "done", accepted as i64, "primary",
                                db::dumps(&json!({"input_fresh_tokens": fresh, "output_tokens": out, "cache_read_tokens": 0, "total_tokens": fresh + out, "wall_time_s": 10.0}))]).unwrap();
    rid
}

fn history(c: &Connection, a: &str, wins: usize, losses: usize, fresh: i64) {
    let fp = FP_EDIT();
    for ok in std::iter::repeat_n(true, wins).chain(std::iter::repeat_n(false, losses)) {
        obs(c, a, ok, fresh, 0, &fp);
    }
}

fn pick_of(d: &Value) -> &str {
    d["selected_agent_id"].as_str().unwrap()
}

fn why(d: &Value) -> &str {
    d["rationale"].as_str().unwrap()
}

#[test]
fn prefers_cheaper_competent_executor() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, CHEAP, 4, 0, 3000);
    history(&c, STRONG, 4, 0, 10000);
    let d = go(&c, &[cs[0].clone(), cs[2].clone()], &FP_EDIT());
    assert_eq!(pick_of(&d), CHEAP);
    assert!(why(&d).contains("economic: expected cost per accepted outcome") && d["exploration"] == false, "{}", why(&d));
}

#[test]
fn repeated_failures_make_cheap_executor_uneconomic() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, CHEAP, 0, 4, 5000); // same per-attempt cost, but it never lands
    history(&c, STRONG, 4, 0, 10000);
    let d = go(&c, &[cs[0].clone(), cs[2].clone()], &FP_EDIT());
    assert_eq!(pick_of(&d), STRONG);
    let est: HashMap<&str, &Value> = d["candidates"].as_array().unwrap().iter().map(|x| (x["agent_id"].as_str().unwrap(), &x["econ"])).collect();
    assert!(est[CHEAP]["expected_cost"].as_i64() > est[STRONG]["expected_cost"].as_i64() && est[CHEAP]["expected_attempts"].as_f64().unwrap() > 5.0);
}

#[test]
fn sparse_cheap_tier_explores_but_strong_similar_history_prevents_it() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, STRONG, 4, 0, 10000);
    let d = go(&c, &[cs[1].clone(), cs[2].clone()], &FP_EDIT());
    assert!(pick_of(&d) == CHEAP2 && d["exploration"] == true && why(&d).contains("cheap-tier exploration"), "{}", why(&d));
    // strong verified similar history (a merit-counted accepted run of the incumbent) yields: no exploration
    let rid = verified_run(&c, STRONG, "code_small_edit", true, Some(&json!({"input_fresh_tokens": 10000, "output_tokens": 0})), 1, None);
    let sim = [json!({"run_id": rid, "agent_id": STRONG, "success": true})];
    let o = RouteOpts { similar: &sim, ..Default::default() };
    let d2 = route_with(&c, &[cs[1].clone(), cs[2].clone()], &mut Map::new(), &FP_EDIT(), &o).unwrap();
    assert!(pick_of(&d2) == STRONG && d2["exploration"] == false);
}

#[test]
fn exploration_stops_when_candidate_proved_uneconomic() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, STRONG, 4, 0, 10000);
    history(&c, CHEAP2, 0, 2, 3000); // two attempts, none accepted: not an exploration surface any more
    let d = go(&c, &[cs[1].clone(), cs[2].clone()], &FP_EDIT());
    assert!(pick_of(&d) == STRONG && d["exploration"] == false);
}

#[test]
fn unknown_cost_is_never_imputed_or_ranked_cheap() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, CHEAP, 4, 0, 3000);
    history(&c, STRONG, 4, 0, 10000); // CHEAP2 has no evidence at all
    let d = go(&c, &cs, &FP_EDIT());
    assert!(pick_of(&d) == CHEAP || pick_of(&d) == CHEAP2);
    assert!(!(pick_of(&d) == CHEAP2 && d["exploration"] == false));
}

#[test]
fn scope_is_low_risk_small_implementation_only_and_revocable() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, CHEAP, 4, 0, 3000);
    history(&c, STRONG, 4, 0, 10000);
    let pair = [cs[0].clone(), cs[2].clone()];
    let base = FP_EDIT();
    for fp in [json!({"bucket": base["bucket"], "risk": "medium", "complexity": 1, "mutates": true}), json!({"bucket": base["bucket"], "risk": "low", "complexity": 3, "mutates": true}),
               json!({"bucket": base["bucket"], "risk": "low", "complexity": 1, "mutates": false})] {
        assert!(go(&c, &pair, &fp)["candidates"][0].get("econ").is_none());
    }
    assert!(go(&c, &pair, &base)["candidates"].as_array().unwrap().iter().any(|x| x.get("econ").is_some()));
    db::set_config(&c, "router.economic", &json!(false), "revoked", "active").unwrap();
    assert!(go(&c, &pair, &base)["candidates"][0].get("econ").is_none());
}

#[test]
fn new_agent_at_incumbents_tier_is_still_explored() {
    let c = mem();
    let cs = setup_agents(&c);
    history(&c, CHEAP, 4, 0, 3000); // proven incumbent, same tier as the newcomer
    let d = go(&c, &cs[..2], &FP_EDIT());
    assert!(pick_of(&d) == CHEAP2 && d["exploration"] == true);
}

fn med() -> Value {
    json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": true})
}

#[test]
fn m_shadow_is_recorded_for_medium_risk_and_never_changes_the_pick() {
    let c = mem();
    let cs = setup_agents(&c);
    for (a, fresh) in [(CHEAP, 1000), (STRONG, 9000)] {
        for _ in 0..5 {
            obs(&c, a, true, fresh, 0, &med());
        }
    }
    let (_, tid) = task(&c, "debugging");
    let with_shadow = route(&c, &pt(), &tid, &med(), &cs, &mut Map::new(), &RouteOpts::default()).unwrap(); // same task id: the same Thompson draw
    db::set_config(&c, "router.economic_shadow", &json!(false), "test", "active").unwrap();
    let without = route(&c, &pt(), &tid, &med(), &cs, &mut Map::new(), &RouteOpts::default()).unwrap();
    assert_eq!(pick_of(&with_shadow), pick_of(&without));
    let rep = crate::economics::shadow_report(&c).unwrap();
    assert!(rep["decisions"] == 1 && rep["comparable"] == 1 && rep["enforce_ready"] == false, "{rep}");
}

#[test]
fn m_shadow_reports_disagreement_and_unknown_cost_is_not_a_pick() {
    let c = mem();
    let cs = setup_agents(&c);
    for _ in 0..5 {
        obs(&c, CHEAP, true, 500, 0, &med());
    }
    go(&c, &cs, &med()); // CHEAP has cost evidence
    assert_eq!(crate::economics::shadow_report(&c).unwrap()["comparable"], 1);
    c.execute("DELETE FROM runs", []).unwrap();
    go(&c, &cs, &med()); // no cost evidence anywhere
    assert_eq!(crate::economics::shadow_report(&c).unwrap()["no_cost_evidence"], 1);
}

#[test]
fn low_risk_scoped_work_and_high_risk_get_no_shadow() {
    let c = mem();
    let cs = setup_agents(&c);
    go(&c, &cs, &FP_EDIT());
    go(&c, &cs, &json!({"bucket": "debugging", "risk": "high", "complexity": 2, "mutates": true}));
    assert_eq!(crate::economics::shadow_report(&c).unwrap()["decisions"], 0);
}

// --- Sovereign routing policy -------------------------------------------------------------------------------------------
const A: &str = "claude:default@haiku";
const B: &str = "codex:default@gpt-x";

fn pol_cands(c: &Connection, ids: &[&str], risk: &str) -> (Vec<Value>, Map<String, Value>) {
    let rows: Vec<Value> = ids.iter().map(|i| {
        agent(c, i, 0);
        json!({"agent_id": i, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}})
    }).collect();
    eligible(&rows, risk, false, None).unwrap()
}

#[test]
fn pin_respected_when_eligible() {
    let c = mem();
    let (cs, mut ex) = pol_cands(&c, &[A, B], "low");
    routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": B}})).unwrap();
    let d = route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap();
    assert!(pick_of(&d) == B && why(&d).contains("pinned by Sovereign policy"));
}

#[test]
fn pin_ignored_with_reason_when_not_eligible() {
    let c = mem();
    agent(&c, A, 0);
    agent(&c, B, 0);
    let rows = [json!({"agent_id": A, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}}), json!({"agent_id": B, "enforces": [], "unfiltered": 0, "metadata": {}})];
    let (cs, mut ex) = eligible(&rows, "medium", false, None).unwrap();
    routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": B}})).unwrap();
    let fp = json!({"bucket": "debugging", "risk": "medium", "complexity": 1, "mutates": false});
    let d = route_with(&c, &cs, &mut ex, &fp, &RouteOpts::default()).unwrap();
    assert!(pick_of(&d) == A && why(&d).contains(&format!("pin {B} ignored: cannot enforce read at medium risk")), "{}", why(&d));
}

#[test]
fn exclusion_respected() {
    let c = mem();
    let (cs, mut ex) = pol_cands(&c, &[A, B], "low");
    routerpolicy::set_policy(&c, &json!({"excluded_agents": [A]})).unwrap();
    let left = routerpolicy::drop_excluded(&c, &cs, &mut ex).unwrap();
    assert_eq!(left.iter().map(|x| x["agent_id"].as_str().unwrap()).collect::<Vec<_>>(), [B]);
    assert!(ex[A].as_str().unwrap().contains("Sovereign"));
    assert_eq!(pick_of(&route_with(&c, &left, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap()), B);
}

#[test]
fn constants_replaced() {
    let c = mem();
    let pol = policy(&c).unwrap();
    assert_eq!(routerpolicy::apply(&c, &pol).unwrap()["exploration_rate"], 0.35);
    routerpolicy::set_policy(&c, &json!({"exploration_rate": 0.05, "cost_weight": 0.7})).unwrap();
    let p = routerpolicy::apply(&c, &pol).unwrap();
    assert!(p["exploration_rate"] == 0.05 && p["econ_exploration_rate"] == 0.05 && p["cost_weight"] == 0.7);
    let (cs, mut ex) = pol_cands(&c, &[A, B], "low");
    assert!(why(&route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap()).contains("cost_weight 0.7"));
    routerpolicy::set_policy(&c, &json!({"exploration_rate": null})).unwrap();
    assert_eq!(routerpolicy::apply(&c, &pol).unwrap()["exploration_rate"], 0.35);
}

#[test]
fn safety_gate_not_bypassed() {
    let c = mem();
    agent(&c, "opencode:unf@x", 1);
    agent(&c, A, 0);
    routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": "opencode:unf@x"}})).unwrap();
    let rows = [json!({"agent_id": "opencode:unf@x", "enforces": ["read", "write"], "unfiltered": 1, "metadata": {}}),
                json!({"agent_id": A, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}})];
    let (cs, mut ex) = eligible(&rows, "low", true, None).unwrap(); // unfiltered lane is read-only
    let d = route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap();
    assert!(pick_of(&d) == A && why(&d).contains("pin opencode:unf@x ignored: unfiltered lane"));
}

// --- ADR-025: stale pins, bottom-of-board exploration, categories --------------------------------------------------------
const CL: &str = "claude:default@sonnet";
const CX: &str = "codex:default@gpt-x";
const OC: &str = "opencode:build@opencode/nemo-free";
const AG: &str = "agy:default@gem";

#[test]
fn stale_pin_below_leaders_is_ignored_with_rationale_and_lock_forces_it() {
    let c = mem();
    let (cs, mut ex) = pol_cands(&c, &[CL, OC], "low");
    for _ in 0..8 {
        verified_run(&c, CL, "debugging", true, None, 1, None);
        verified_run(&c, OC, "debugging", false, None, 1, None);
    }
    routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": OC}})).unwrap();
    let d = route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap();
    assert!(pick_of(&d) == CL && why(&d).contains(&format!("stale pin {OC} ignored")), "{}", why(&d));
    let b = leaderboard(&c, &pt(), None).unwrap();
    let st = routerpolicy::pin_status(&c, &b).unwrap();
    assert_eq!(st.iter().find(|s| s["agent_id"] == OC).unwrap()["state"], "stale");
    routerpolicy::set_policy(&c, &json!({"locked_pins": ["debugging"]})).unwrap();
    let d = route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap();
    assert!(pick_of(&d) == OC && why(&d).contains("pinned by Sovereign policy"));
}

fn exploration_never_picks_the_bottom(econ: bool) {
    let c = mem();
    let (cs, mut ex) = pol_cands(&c, &[CL, OC], "low");
    for _ in 0..10 {
        verified_run(&c, CL, "debugging", true, None, 1, None);
    }
    for _ in 0..2 {
        verified_run(&c, OC, "debugging", false, None, 1, None); // under-measured (<3 runs) AND clearly worse
    }
    routerpolicy::set_policy(&c, &json!({"exploration_rate": 0.5})).unwrap();
    if !econ {
        db::set_config(&c, "router.economic", &json!(false), "test", "active").unwrap();
    }
    let fp = json!({"bucket": "debugging", "risk": "low", "complexity": 1, "mutates": true});
    let picks: HashSet<String> = (0..25).map(|_| pick_of(&route_with(&c, &cs, &mut ex, &fp, &RouteOpts::default()).unwrap()).to_string()).collect();
    assert_eq!(picks, HashSet::from([CL.to_string()]));
}

#[test]
fn exploration_never_picks_the_bottom_plain() {
    exploration_never_picks_the_bottom(false)
}

#[test]
fn exploration_never_picks_the_bottom_economic() {
    exploration_never_picks_the_bottom(true)
}

#[test]
fn thompson_ignores_candidates_far_below_best() {
    let c = mem();
    let (cs, mut ex) = pol_cands(&c, &[CL, OC], "low");
    for _ in 0..10 {
        verified_run(&c, CL, "debugging", true, None, 1, None);
        verified_run(&c, OC, "debugging", false, None, 1, None);
    }
    let picks: HashSet<String> = (0..40).map(|_| pick_of(&route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap()).to_string()).collect();
    assert_eq!(picks, HashSet::from([CL.to_string()]));
}

fn excluded_family_never_chosen(econ: bool) {
    let c = mem();
    let (cs, _) = pol_cands(&c, &[CL, CX, OC, AG], "low");
    routerpolicy::set_policy(&c, &json!({"category_exclusions": {"writing": {"families": ["claude", "codex"], "agents": [AG]}}, "exploration_rate": 0.5})).unwrap();
    if !econ {
        db::set_config(&c, "router.economic", &json!(false), "test", "active").unwrap();
    }
    for _ in 0..12 {
        let fp = json!({"bucket": "writing", "risk": "low", "complexity": 1, "mutates": true});
        let mut ex = Map::new();
        let d = route_with(&c, &cs, &mut ex, &fp, &RouteOpts::default()).unwrap();
        assert_eq!(pick_of(&d), OC);
        assert!(ex[CL].as_str().unwrap().contains("excluded for writing tasks by Sovereign category policy")); // the caller's map gets the reasons
    }
    let d = route_with(&c, &cs, &mut Map::new(), &fp_dbg(), &RouteOpts::default()).unwrap(); // other categories untouched
    assert!([CL, CX, OC, AG].contains(&pick_of(&d)));
}

#[test]
fn excluded_family_never_chosen_for_any_task_type_in_category_plain() {
    excluded_family_never_chosen(false)
}

#[test]
fn excluded_family_never_chosen_for_any_task_type_in_category_economic() {
    excluded_family_never_chosen(true)
}

#[test]
fn category_exclusion_empty_pool_fails_visibly() {
    let c = mem();
    let (cs, _) = pol_cands(&c, &[CL, CX], "low");
    routerpolicy::set_policy(&c, &json!({"category_exclusions": {"writing": {"families": ["claude", "codex"]}}})).unwrap();
    let fp = json!({"bucket": "writing", "risk": "low", "complexity": 1, "mutates": false});
    match route_with(&c, &cs, &mut Map::new(), &fp, &RouteOpts::default()) {
        Err(RouteError::NoEligible(m)) => assert!(m.contains("writing")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn category_pin_and_bucket_pin_precedence() {
    let c = mem();
    let (cs, mut ex) = pol_cands(&c, &[CL, OC], "low");
    routerpolicy::set_policy(&c, &json!({"category_pins": {"coding": OC}})).unwrap();
    assert_eq!(pick_of(&route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap()), OC);
    routerpolicy::set_policy(&c, &json!({"pinned": {"debugging": CL}})).unwrap();
    assert_eq!(pick_of(&route_with(&c, &cs, &mut ex, &fp_dbg(), &RouteOpts::default()).unwrap()), CL);
}

#[test]
fn route_uses_the_tiebreak_inside_ties_only() {
    let c = mem();
    plane::set_mode(&c, "agent_router", "enforce", "t").unwrap();
    let ids = ["x:build@m", "x:plan@m"];
    let cs: Vec<Value> = ids.iter().map(|i| {
        agent(&c, i, 0);
        json!({"agent_id": i, "display_name": i, "metadata": {"tier": 1}, "isolation": "worktree", "enforces": ["read", "write"]})
    }).collect();
    let fp = json!({"bucket": "code_small_edit", "risk": "medium", "complexity": 2});
    let (_, tid) = task(&c, "code_small_edit");
    let run = |tb: Option<&TiebreakFn>| route(&c, &pt(), &tid, &fp, &cs, &mut Map::new(), &RouteOpts { tiebreak: tb, ..Default::default() }).unwrap();
    let base = run(None);
    let want = ids.iter().find(|a| **a != pick_of(&base)).unwrap().to_string();
    let w = want.clone();
    let forced = run(Some(&move |_: &[Value], _: &Value, _: &Map<String, Value>| Ok(Some(w.clone()))));
    assert!(pick_of(&forced) == want && why(&forced).contains("decision model chose it"));
    assert_eq!(pick_of(&run(Some(&|_: &[Value], _: &Value, _: &Map<String, Value>| Ok(None)))), pick_of(&base));
}

#[test]
fn route_stats_count_decisions_and_waits() {
    let c = mem();
    let cs = board(&c);
    STATS.reset();
    go(&c, &cs, &fp_dbg());
    let busy: HashSet<String> = [LEAD.to_string(), SECOND.to_string()].into();
    let _ = route_with(&c, &cs, &mut Map::new(), &fp_dbg(), &RouteOpts { busy: Some(&busy), ..Default::default() });
    let s = STATS.snapshot();
    assert!(s["decisions"].as_u64().unwrap() >= 2 && s["fallbacks"].as_u64().unwrap() >= 1 && s["p50_ms"].is_number());
    let b = leaderboard(&c, &pt(), None).unwrap();
    let st = status(&c, &b).unwrap();
    assert!(st["decisions"].as_i64().unwrap() >= 1 && st["board"]["leaders"]["debugging"]["agent_id"].is_string() && st["flags"]["thompson"] == true, "{st}");
}

/// Parity probe against the Python Core (`PARITY_DIR=<dir> cargo test --lib parity_probe -- --ignored`, then
/// `PYTHONPATH=. uv run python rust/parity/router_probe.py <dir>`): the same populated database + task ids are routed by
/// both, the candidate boards and rationales must match bit for bit (the RNG is Python's Mersenne Twister).
#[test]
#[ignore]
fn parity_probe() {
    let dir = std::path::PathBuf::from(std::env::var("PARITY_DIR").expect("PARITY_DIR"));
    std::fs::create_dir_all(&dir).unwrap();
    let c = db::connect(dir.join("rust.db").to_str().unwrap()).unwrap();
    let ptab = PriorTable::load(&dir.join("home")); // the same priors file the Python side reads via INTENTOCRACY_HOME
    let ids = ["claude:default@sonnet", "claude:default@haiku", "codex:default@gpt-x", "opencode:build@free", "agy:default@gem"];
    for (i, a) in ids.iter().enumerate() {
        agent(&c, a, 0);
        c.execute("UPDATE agents SET metadata=? WHERE agent_id=?", rusqlite::params![db::dumps(&json!({"tier": (i % 4) + 1})), a]).unwrap();
    }
    let mut n = 0;
    for (ai, a) in ids.iter().enumerate() {
        for bucket in ["debugging", "code_small_edit", "research"] {
            for k in 0..(2 + (ai * 2 + bucket.len()) % 9) {
                n += 1;
                let ok = (k + ai + bucket.len()) % 3 != 0;
                let cost = json!({"telemetry": "usage/2", "wall_time_s": 5.0 + (ai * 7 + k) as f64, "input_fresh_tokens": 1000 + 300 * ai + 17 * k,
                                  "output_tokens": 100 + 11 * k, "cache_read_tokens": 5000 + 100 * k, "total_tokens": 7000 + ai * 300});
                let rid = verified_run(&c, a, bucket, ok, Some(&cost), 1, None);
                let risk = ["low", "medium", "low"][n % 3];
                c.execute("UPDATE tasks SET fingerprint=? WHERE task_id=(SELECT task_id FROM runs WHERE run_id=?)",
                          rusqlite::params![db::dumps(&json!({"bucket": bucket, "risk": risk, "complexity": 1 + n % 3, "mutates": true})), rid]).unwrap();
                c.execute("UPDATE runs SET mode='primary', usage=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"peak_context_tokens": 20000 + 1000 * k})), rid]).unwrap();
                c.execute("UPDATE evaluations SET created_at=? WHERE run_id=?", rusqlite::params![format!("2026-0{}-1{}T00:00:00.000000Z", 1 + k % 9, k % 9), rid]).unwrap();
            }
        }
    }
    routerpolicy::set_policy(&c, &json!({"pinned": {"research": "codex:default@gpt-x"}, "category_pins": {"coding": "claude:default@haiku"}})).unwrap();
    let mut cases = vec![];
    let fps = [
        json!({"bucket": "debugging", "risk": "low", "complexity": 1, "mutates": false}),
        json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": true}),
        json!({"bucket": "debugging", "risk": "high", "complexity": 3, "mutates": true}),
        json!({"bucket": "code_small_edit", "risk": "low", "complexity": 1, "mutates": true}),
        json!({"bucket": "research", "risk": "low", "complexity": 2, "mutates": false}),
    ];
    for (i, fp) in fps.iter().cycle().take(15).enumerate() {
        let tid = format!("tsk_probe_{i}");
        let (mid, _) = task(&c, "debugging");
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", rusqlite::params![tid, mid, fp["bucket"].as_str(), "x", db::now()]).unwrap();
        let cs: Vec<Value> = ids.iter().enumerate().map(|(k, a)| json!({"agent_id": a, "enforces": ["read", "write"], "unfiltered": 0, "isolation": if k % 2 == 0 { "native" } else { "worktree" }, "metadata": {"tier": (k % 4) + 1}})).collect();
        let busy: Vec<&str> = if i % 4 == 3 { vec![ids[0]] } else { vec![] };
        cases.push(json!({"task_id": tid, "fp": fp, "cands": cs, "busy": busy, "project_id": null}));
    }
    db::backup(&c, &dir.join("py.db")).unwrap();
    let mut out = vec![];
    for case in &cases {
        let busy: HashSet<String> = case["busy"].as_array().unwrap().iter().map(|b| b.as_str().unwrap().to_string()).collect();
        let cs = case["cands"].as_array().unwrap().clone();
        let o = RouteOpts { busy: Some(&busy), ..Default::default() };
        let r = route(&c, &ptab, case["task_id"].as_str().unwrap(), &case["fp"], &cs, &mut Map::new(), &o);
        out.push(match r {
            Ok(mut d) => { d.as_object_mut().unwrap().remove("routing_id"); d }
            Err(e) => json!({"error": format!("{e}")}),
        });
    }
    std::fs::write(dir.join("cases.json"), serde_json::to_string(&cases).unwrap()).unwrap();
    std::fs::write(dir.join("rust.json"), db::dumps(&Value::Array(out))).unwrap();
}
