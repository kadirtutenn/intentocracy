//! Acceptance Authority Router (port of acceptrouter.py): for a result the evidence did not settle, decide WHO accepts
//! it (auto, an independent reviewer, or the Sovereign), never WHETHER it is correct.
//!
//! Acceptance is the reward every other router learns from, so this router must not grade its own homework:
//!   * Its score is verified merit only (`router::merit`: counts_for_merit evaluations). An auto-accept records no merit
//!     vote, so auto-accepting more can never raise the score that justified it.
//!   * A random share of would-be auto-accepts (>= `gates::AUDIT_FLOOR`, drawn independently of the score) goes to the
//!     Sovereign anyway. Only those audited verdicts calibrate the auto-accept threshold.
//!   * Calibration is Learn-then-Test fixed-sequence testing with a Clopper-Pearson bound: with probability >= 1-delta
//!     the false-accept rate among auto-accepted results is <= epsilon. No audit evidence -> no threshold -> nothing is
//!     auto-accepted.
//!
//! Inside those bounds the choice is economic: expected token-equivalent cost plus the expected loss of a wrong
//! acceptance. gates.rs owns the bounds; this file never does. Shadow by default (`plane::mode`).
use crate::db::{self, EventRefs};
use crate::error::Result;
use crate::router::{self, PriorTable};
use crate::util::{round_int, round_to};
use crate::{gates, plane};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

pub const SUBSYSTEM: &str = "acceptance_router";
pub const EVENT: &str = "acceptance_router.decision";
/// below this the bound cannot reach a useful epsilon anyway; skip the work
pub const MIN_AUDITED: usize = 30;

/// Token-equivalent prices. ponytail: constants until audit data can fit them per bucket.
pub fn defaults() -> Map<String, Value> {
    let Value::Object(m) = json!({"epsilon": 0.02, "delta": 0.10, "audit_rate": 0.10,
        "loss": {"low": 20_000, "medium": 200_000},     // cost of a wrong acceptance slipping through
        "human_cost": 60_000, "human_latency_s": 3_600, "token_per_second": 20,
        "reviewer_miss": 0.20,                          // P(reviewer accepts a wrong result); reviewer.rs is evidence, not truth
        "reviewer_default_tokens": 20_000, "reviewer_default_s": 120}) else { unreachable!() };
    m
}

fn num(p: &Map<String, Value>, k: &str) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

pub fn policy(conn: &Connection) -> Result<Map<String, Value>> {
    let mut p = defaults();
    if let Some(Value::Object(cfg)) = db::get_config(conn, "acceptance_router.policy")? {
        p.extend(cfg);
    }
    let rate = gates::AUDIT_FLOOR.max(num(&p, "audit_rate").min(1.0)); // the floor is a rule, not a knob
    p.insert("audit_rate".into(), json!(rate));
    Ok(p)
}

/// Clopper-Pearson one-sided upper bound: the largest p with P(Bin(n, p) <= k) >= delta.
pub fn cp_upper(k: usize, n: usize, delta: f64) -> f64 {
    if k >= n {
        return 1.0;
    }
    let cdf = |p: f64| {
        // term_i = C(n,i) p^i (1-p)^(n-i), by recurrence (no big integers)
        let (mut term, mut sum) = ((1.0 - p).powi(n as i32), 0.0);
        for i in 0..=k {
            sum += term;
            term *= (n - i) as f64 / (i + 1) as f64 * p / (1.0 - p);
        }
        sum
    };
    let (mut lo, mut hi) = (k as f64 / n as f64, 1.0);
    for _ in 0..50 {
        let mid = (lo + hi) / 2.0;
        if cdf(mid) >= delta {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    hi
}

/// samples: (score, wrong) from audited would-be auto-accepts only. Fixed-sequence test from the strictest threshold
/// down; the first threshold whose bound exceeds epsilon stops the scan. Returns the loosest certified threshold.
pub fn calibrate(samples: &[(f64, bool)], epsilon: f64, delta: f64) -> Option<f64> {
    let mut ts: Vec<f64> = samples.iter().map(|s| s.0).collect();
    ts.sort_by(|a, b| b.total_cmp(a));
    ts.dedup();
    let mut tau = None;
    for t in ts {
        let sel: Vec<bool> = samples.iter().filter(|s| s.0 >= t).map(|s| s.1).collect();
        if cp_upper(sel.iter().filter(|w| **w).count(), sel.len(), delta) > epsilon {
            break;
        }
        tau = Some(t);
    }
    tau
}

/// (score, wrong) for every audited decision the Sovereign has since judged. Selection is the random draw only.
pub fn audited(conn: &Connection) -> Result<Vec<(f64, bool)>> {
    let mut st = conn.prepare_cached(
        "SELECT json_extract(e.payload,'$.score'), v.passed FROM events e
         JOIN evaluations v ON v.run_id=e.run_id AND v.evaluator_type='human'
         WHERE e.kind=?1 AND json_extract(e.payload,'$.audit')=1")?;
    let rows = st.query_map([EVENT], |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0)))?;
    let mut out = vec![];
    for r in rows {
        if let (Some(s), passed) = r? {
            out.push((s, !passed));
        }
    }
    Ok(out)
}

pub fn threshold(conn: &Connection, pol: Option<&Map<String, Value>>) -> Result<Option<f64>> {
    let owned;
    let pol = match pol {
        Some(p) => p,
        None => {
            owned = policy(conn)?;
            &owned
        }
    };
    let s = audited(conn)?;
    Ok(if s.len() >= MIN_AUDITED { calibrate(&s, num(pol, "epsilon"), num(pol, "delta")) } else { None })
}

/// (tokens, seconds, P(no usable verdict)) of past independent reviews; defaults until there are any.
pub fn reviewer_cost(conn: &Connection) -> Result<(f64, f64, f64)> {
    let mut st = conn.prepare_cached(
        "SELECT json_extract(cost,'$.total_tokens'), json_extract(cost,'$.wall_time_s'), status
         FROM runs WHERE mode='verification' AND ended_at IS NOT NULL")?;
    let rows: Vec<(Option<f64>, Option<f64>, Option<String>)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    let mean = |v: Vec<f64>, d: f64| if v.is_empty() { d } else { v.iter().sum::<f64>() / v.len() as f64 };
    let pol = defaults();
    Ok((mean(rows.iter().filter_map(|r| r.0).collect(), num(&pol, "reviewer_default_tokens")),
        mean(rows.iter().filter_map(|r| r.1).collect(), num(&pol, "reviewer_default_s")),
        if rows.is_empty() { 0.3 } else { rows.iter().filter(|r| r.2.as_deref() != Some("done")).count() as f64 / rows.len() as f64 }))
}

/// Expected token-equivalent cost of each authority, in order auto, reviewer, human. limit_pressure in [0,1): share of
/// the spend window already used; tokens get dearer as the limit nears, human attention does not.
pub fn costs(p: f64, risk: &str, pol: &Map<String, Value>, rev: (f64, f64, f64), limit_pressure: f64) -> [(&'static str, f64); 3] {
    let loss = pol.get("loss").and_then(|l| l.get(risk)).and_then(Value::as_f64).unwrap_or(0.0);
    let tps = num(pol, "token_per_second");
    let tok = 1.0 / (1.0 - limit_pressure).max(1e-3);
    let human = num(pol, "human_cost") + tps * num(pol, "human_latency_s");
    let (r_tok, r_s, r_none) = rev;
    [("auto", (1.0 - p) * loss),
     ("reviewer", tok * r_tok + tps * r_s + r_none * human + (1.0 - r_none) * (1.0 - p) * num(pol, "reviewer_miss") * loss),
     ("human", human)]
}

/// Who decides a run the evidence left open.
pub struct Decide<'a> {
    pub agent_id: &'a str,
    pub fp: &'a Value,
    pub limit_pressure: f64,
    pub run_id: Option<&'a str>,
    pub intent_id: Option<&'a str>,
}

/// {action, audit, score, tau, costs, rule, mode}; recorded as an event so audits can later be joined to human verdicts.
/// `rng` is the audit draw in [0, 1).
pub fn decide(conn: &Connection, pt: &PriorTable, d: &Decide, rng: &mut dyn FnMut() -> f64) -> Result<Value> {
    let (pol, mode) = (policy(conn)?, plane::mode(conn, SUBSYSTEM)?);
    let risk = d.fp.get("risk").and_then(Value::as_str);
    let bucket = d.fp.get("bucket").and_then(Value::as_str);
    let (a, b, _) = router::merit(conn, pt, d.agent_id, bucket.unwrap_or(""))?;
    let score = a / (a + b);
    let mut out = match risk.filter(|r| gates::ROUTABLE_ACCEPTANCE_RISKS.contains(r)) {
        None => json!({"action": "human", "audit": false, "score": round_to(score, 4), "tau": null, "costs": {}, "rule": "risk"}),
        Some(risk) => {
            let tau = threshold(conn, Some(&pol))?;
            let c = costs(score, risk, &pol, reviewer_cost(conn)?, d.limit_pressure);
            let allowed = c.iter().filter(|(k, _)| *k != "auto" || tau.is_some_and(|t| score >= t));
            let action = allowed.fold(None::<(&str, f64)>, |m, &(k, v)| if m.is_some_and(|(_, mv)| mv <= v) { m } else { Some((k, v)) }).unwrap().0;
            let mut out = json!({"action": action, "audit": false, "score": round_to(score, 4), "tau": tau,
                                 "costs": c.iter().map(|(k, v)| (k.to_string(), json!(round_int(*v)))).collect::<Map<_, _>>(), "rule": null});
            if action == "auto" || (tau.is_none() && c[0].1 <= c[1].1.min(c[2].1)) {
                // draw for every would-be auto-accept, including the ones the missing threshold blocks: that is how the
                // first audit sample is ever collected
                let audit = rng() < num(&pol, "audit_rate");
                out["audit"] = json!(audit);
                if audit {
                    out["action"] = json!("human");
                }
            }
            out
        }
    };
    out["mode"] = json!(mode);
    let mut payload = out.clone();
    payload["risk"] = json!(risk);
    payload["bucket"] = json!(bucket);
    payload["audit"] = json!(i64::from(out["audit"] == true));
    db::record_event(conn, EVENT, Some(&payload),
                     &EventRefs { run_id: d.run_id, intent_id: d.intent_id, agent_id: Some(d.agent_id), ..Default::default() }, true)?;
    Ok(out)
}

/// For each tolerated false-accept rate, the share of undetermined results that would skip the Sovereign, plus the
/// audit sample's own unbiased false-accept estimate (uniform draw: no reweighting needed).
pub fn report(conn: &Connection, epsilons: &[f64]) -> Result<Value> {
    let (pol, s) = (policy(conn)?, audited(conn)?);
    let scores: Vec<f64> = conn.prepare_cached("SELECT json_extract(payload,'$.score') FROM events WHERE kind=?")?
        .query_map([EVENT], |r| r.get::<_, Option<f64>>(0))?.filter_map(|r| r.ok().flatten()).collect();
    let (rate, delta) = (num(&pol, "audit_rate"), num(&pol, "delta"));
    let curve: Vec<Value> = epsilons.iter().map(|&eps| {
        let tau = if s.len() >= MIN_AUDITED { calibrate(&s, eps, delta) } else { None };
        let auto = match tau {
            Some(t) if !scores.is_empty() => scores.iter().filter(|x| **x >= t).count() as f64 / scores.len() as f64,
            _ => 0.0,
        };
        json!({"epsilon": eps, "tau": tau, "human_review_avoided": round_to(auto * (1.0 - rate), 4)})
    }).collect();
    let (k, n) = (s.iter().filter(|w| w.1).count(), s.len());
    Ok(json!({"audited": n, "audited_wrong": k, "false_accept_estimate": (n > 0).then(|| round_to(k as f64 / n as f64, 4)),
              "false_accept_upper": (n > 0).then(|| round_to(cp_upper(k, n, delta), 4)),
              "decisions": scores.len(), "audit_rate": rate, "curve": curve}))
}

pub const REPORT_EPSILONS: [f64; 4] = [0.01, 0.02, 0.05, 0.10];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyrandom::PyRandom;
    use crate::testutil::{agent, mem, task};

    fn rng(seed: &str) -> impl FnMut() -> f64 {
        let mut r = PyRandom::seeded(seed);
        move || r.random()
    }
    fn low(conn: &Connection, r: &mut dyn FnMut() -> f64) -> Value {
        let fp = json!({"risk": "low", "bucket": "research"});
        decide(conn, &PriorTable::empty(), &Decide { agent_id: "claude:default@haiku", fp: &fp, limit_pressure: 0.0, run_id: None, intent_id: None }, r).unwrap()
    }

    #[test]
    fn cp_upper_matches_known_values() {
        assert!((cp_upper(0, 100, 0.05) - 0.0295).abs() < 1e-3); // rule of three: ~3/n
        assert_eq!(cp_upper(5, 5, 0.1), 1.0);
    }

    #[test]
    fn calibration_controls_false_accepts_on_simulated_audits() {
        // repeated draws: the certified threshold's true false-accept rate exceeds epsilon in at most ~delta of trials
        let (mut r, eps, delta, trials) = (rng("0"), 0.05, 0.1, 200);
        let mut bad = 0;
        for _ in 0..trials {
            let samples: Vec<(f64, bool)> = (0..300).map(|_| { let x = r(); (x, r() > x) }).collect(); // P(wrong | score) = 1 - score
            if calibrate(&samples, eps, delta).is_some_and(|tau| 1.0 - (1.0 + tau) / 2.0 > eps) {
                bad += 1;
            }
        }
        assert!(bad as f64 / trials as f64 <= delta);
    }

    #[test]
    fn no_audits_means_no_auto_accept() {
        let conn = mem();
        agent(&conn, "claude:default@haiku", 0);
        let d = low(&conn, &mut rng("1"));
        assert!(d["tau"].is_null() && d["action"] != "auto");
    }

    #[test]
    fn high_risk_is_never_routed() {
        let conn = mem();
        let fp = json!({"risk": "high", "bucket": "research"});
        let d = decide(&conn, &PriorTable::empty(), &Decide { agent_id: "x:y", fp: &fp, limit_pressure: 0.0, run_id: None, intent_id: None }, &mut || 0.0).unwrap();
        assert_eq!((d["action"].as_str(), d["rule"].as_str()), (Some("human"), Some("risk")));
    }

    #[test]
    fn audit_floor_is_a_rule() {
        let conn = mem();
        db::set_config(&conn, "acceptance_router.policy", &json!({"audit_rate": 0.0}), "test", "active").unwrap();
        assert_eq!(num(&policy(&conn).unwrap(), "audit_rate"), gates::AUDIT_FLOOR);
    }

    #[test]
    fn auto_and_audit_after_calibration() {
        // enough clean audited verdicts certify a threshold; then would-be auto-accepts are audited at the configured rate
        let conn = mem();
        agent(&conn, "claude:default@haiku", 0);
        for _ in 0..150 {
            let (_, tid) = task(&conn, "research");
            let rid = db::new_id("run");
            conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, mode, started_at, status, metadata)
                          SELECT ?, mission_id, task_id, 'claude:default@haiku', 'primary', ?, 'done', '{}' FROM tasks WHERE task_id=?",
                         rusqlite::params![rid, db::now(), tid]).unwrap();
            db::record_event(&conn, EVENT, Some(&json!({"score": 0.5, "audit": 1})), &EventRefs { run_id: Some(&rid), ..Default::default() }, false).unwrap();
            conn.execute("INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, counts_for_merit, created_at) VALUES (?,?,'human',1,0,?)",
                         rusqlite::params![db::new_id("evl"), rid, db::now()]).unwrap();
        }
        assert_eq!(threshold(&conn, None).unwrap(), Some(0.5)); // 0/150 wrong: bound ~1.5% <= 2%
        plane::set_mode(&conn, SUBSYSTEM, "enforce", "test").unwrap();
        let mut r = rng("7");
        let ds: Vec<Value> = (0..200).map(|_| low(&conn, &mut r)).collect();
        let audited = ds.iter().filter(|d| d["audit"] == true).count();
        assert!(ds.iter().all(|d| d["action"] == "auto" || d["action"] == "human") && (5..=40).contains(&audited));
        assert!(ds.iter().filter(|d| d["audit"] == true).all(|d| d["action"] == "human"));
        let rep = report(&conn, &REPORT_EPSILONS).unwrap();
        assert_eq!(rep["audited"], 150);
        assert_eq!(rep["curve"][1]["tau"], 0.5);
    }

    #[test]
    fn auto_accept_casts_no_merit_vote() {
        // the score comes from counts_for_merit evaluations only; router-auto-accepted runs record none
        let conn = mem();
        let pt = PriorTable::empty();
        let before = router::merit(&conn, &pt, "claude:default@haiku", "research").unwrap();
        db::record_event(&conn, EVENT, Some(&json!({"score": 0.9, "audit": 0, "action": "auto"})), &EventRefs::default(), true).unwrap();
        assert_eq!(router::merit(&conn, &pt, "claude:default@haiku", "research").unwrap(), before);
    }
}
