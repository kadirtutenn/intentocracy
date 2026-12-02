//! Port of economics.py: expected cost of reaching an ACCEPTED outcome, estimated per context from this ledger's own
//! verified runs.
//!
//! Context ladder (narrowest sufficiently supported level wins, broader only when necessary, never other buckets):
//!
//! ```text
//! agent x bucket x risk x size  ->  agent x bucket x risk  ->  agent x bucket
//! ```
//!
//! Each estimate carries its evidence count `n`, a probability interval and a `sparse` flag. Cost is KNOWN only when at
//! least MIN_N attempts at that level reported usage/2 components; otherwise it is None and nothing is imputed.
//!
//! ```text
//! expected_cost = cost_per_attempt / p_accept
//! ```
//!
//! No dollar price is ever invented: money is not part of the estimate.
use crate::db;
use crate::error::Result;
use crate::security::truthy;
use crate::util::{fmt_num, round_int, round_to};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

pub const MIN_N: usize = 3;
/// cache_read measured as separate from fresh input (LESSONS: usage/2)
pub const CACHE_TRUSTED: [&str; 3] = ["claude", "codex", "opencode"];
/// provider trouble and crashes are not the executor's economics
pub const EXCLUDED_FAILURES: [&str; 1] = ["ENVIRONMENT"];
/// a candidate whose realized cost exceeds the incumbent's by this is dropped
pub const UNECONOMIC_FACTOR: f64 = 1.5;
/// necessary, not sufficient, before anyone considers enforcing M-size economic routing
pub const SHADOW_MIN_COMPARABLE: i64 = 20;
/// below this a baseline comparison is reported as descriptive only
pub const MIN_PAIRED_KEYS: usize = 20;

/// The router's explicit cost weights (`policy["cost_weights"]`).
#[derive(Debug, Clone, Copy)]
pub struct Weights {
    pub input_fresh_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
}
impl Weights {
    pub fn from_value(v: &Value) -> Option<Self> {
        let g = |k: &str| v.get(k).and_then(|x| x.as_f64());
        Some(Self { input_fresh_tokens: g("input_fresh_tokens")?, output_tokens: g("output_tokens")?, cache_read_tokens: g("cache_read_tokens")? })
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.as_f64())
}

pub fn size(fp: &Value) -> &'static str {
    let c = match fp.get("complexity") {
        Some(c) if truthy(c) => c.as_f64().unwrap_or(1.0),
        _ => 1.0,
    };
    size_of(c)
}

fn size_of(c: f64) -> &'static str {
    if c <= 2.0 { "S" } else if c == 3.0 { "M" } else { "L" }
}

fn flag(conn: Option<&Connection>, key: &str) -> Result<bool> {
    Ok(match conn {
        Some(c) => db::get_config(c, key)?.map(|v| truthy(&v)).unwrap_or(true),
        None => true,
    })
}

/// Economic routing applies only to low-risk, S-sized implementation work (and only while not revoked).
pub fn in_scope(fp: &Value, conn: Option<&Connection>) -> Result<bool> {
    Ok(flag(conn, "router.economic")? && fp["risk"] == "low" && size(fp) == "S" && fp.get("mutates").is_some_and(truthy))
}

/// M-size shadow: medium-risk mutating work, any predicted size. Recorded beside the real decision and never applied.
pub fn shadow_scope(fp: &Value, conn: Option<&Connection>) -> Result<bool> {
    Ok(flag(conn, "router.economic_shadow")? && fp["risk"] == "medium" && fp.get("mutates").is_some_and(truthy))
}

/// What `_economic` would pick (no exploration) over the same eligible candidates, without touching them.
/// `cands`: objects with `agent_id`, `p_accept`, `tier`.
pub fn shadow_pick(conn: &Connection, cands: &[Value], fp: &Value, weights: &Weights, quality_floor: f64, actual: &str) -> Result<Value> {
    let mut ests: Vec<(String, Estimate)> = Vec::new();
    for c in cands {
        let id = c["agent_id"].as_str().unwrap_or_default().to_string();
        let e = estimate(conn, &id, fp, weights)?;
        ests.push((id, e));
    }
    let est_of = |id: &str| ests.iter().find(|(k, _)| k == id).map(|(_, e)| e);
    let p_accept = |c: &Value| c["p_accept"].as_f64().unwrap_or(0.0);
    let q: Vec<&Value> = cands.iter().filter(|c| p_accept(c) >= quality_floor).collect();
    let qualified: Vec<&Value> = if q.is_empty() { cands.iter().collect() } else { q };
    let mut known: Vec<&Value> = qualified.into_iter().filter(|c| est_of(c["agent_id"].as_str().unwrap_or_default()).is_some_and(|e| e.expected_cost.is_some())).collect();
    if known.is_empty() {
        return Ok(json!({"pick": null, "agrees": null, "reason": "no candidate has cost evidence"}));
    }
    known.sort_by(|a, b| {
        let key = |c: &Value| {
            let e = est_of(c["agent_id"].as_str().unwrap_or_default()).unwrap();
            (e.expected_cost.unwrap(), c["tier"].as_i64().unwrap_or(0), c["agent_id"].as_str().unwrap_or_default().to_string())
        };
        let (ka, kb) = (key(a), key(b));
        ka.0.cmp(&kb.0).then(p_accept(b).partial_cmp(&p_accept(a)).unwrap_or(std::cmp::Ordering::Equal)).then(ka.1.cmp(&kb.1)).then(ka.2.cmp(&kb.2))
    });
    let e = est_of(known[0]["agent_id"].as_str().unwrap_or_default()).unwrap();
    Ok(json!({"pick": e.agent_id, "agrees": e.agent_id == actual, "expected_cost": e.expected_cost, "p": e.p, "n": e.n, "level": e.level,
              "actual_expected_cost": est_of(actual).and_then(|a| a.expected_cost)}))
}

/// Shadow picks vs what was routed and realized. Counterfactual outcomes are unobserved by construction: only the
/// routed agent ran, so a disagreement shows where a decision would change, not that it would have been better.
pub fn shadow_report(conn: &Connection) -> Result<Value> {
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for r in crate::util::query_maps(
        conn,
        "SELECT d.task_id, d.selected_agent_id, d.candidates, d.created_at,
                (SELECT accepted FROM runs x WHERE x.task_id=d.task_id AND x.mode='primary'
                   AND x.ended_at IS NOT NULL ORDER BY x.started_at DESC LIMIT 1) AS accepted
         FROM routing_decisions d WHERE d.candidates LIKE '%econ_shadow%' ORDER BY d.created_at",
        [],
    )? {
        let cands = db::loads(r["candidates"].as_str())?.unwrap_or(Value::Null);
        let sh = cands.as_array().and_then(|a| a.iter().find_map(|c| c.get("econ_shadow"))).filter(|s| truthy(s));
        if let Some(Value::Object(sh)) = sh {
            let mut row = Map::new();
            row.insert("task_id".into(), r["task_id"].clone());
            row.insert("routed".into(), r["selected_agent_id"].clone());
            row.insert("accepted".into(), r["accepted"].clone());
            row.extend(sh.clone());
            rows.push(row);
        }
    }
    let comparable: Vec<&Map<String, Value>> = rows.iter().filter(|x| x.get("agrees").is_some_and(|a| !a.is_null())).collect();
    let dis: Vec<&&Map<String, Value>> = comparable.iter().filter(|x| !truthy(&x["agrees"])).collect();
    let start = dis.len().saturating_sub(20);
    let disagreements: Vec<Value> = dis[start..]
        .iter()
        .map(|x| {
            let mut o = Map::new();
            for k in ["task_id", "routed", "pick", "expected_cost", "actual_expected_cost", "accepted"] {
                o.insert(k.into(), x.get(k).cloned().unwrap_or(Value::Null));
            }
            Value::Object(o)
        })
        .collect();
    Ok(json!({"decisions": rows.len(), "comparable": comparable.len(), "agree": comparable.len() - dis.len(), "disagree": dis.len(),
              "no_cost_evidence": rows.len() - comparable.len(),
              "routed_accepted_on_disagreement": dis.iter().filter(|x| x["accepted"] == json!(1)).count(),
              "disagreements": disagreements,
              "enforce_ready": false, // a Human Authority Gate (ADR-013), never derived from a threshold
              "min_comparable": SHADOW_MIN_COMPARABLE}))
}

fn attempt_cost(cost: &Value, adapter: &str, w: &Weights) -> Option<f64> {
    let (f, o, c) = (num(cost.get("input_fresh_tokens")), num(cost.get("output_tokens")), num(cost.get("cache_read_tokens")));
    let (f, o) = (f?, o?);
    let cache = if CACHE_TRUSTED.contains(&adapter) { c.unwrap_or(0.0) } else { 0.0 };
    Some(w.input_fresh_tokens * f + w.output_tokens * o + w.cache_read_tokens * cache)
}

struct Row {
    accepted: f64,
    cost: Value,
    failure_type: Option<String>,
    bucket: Option<String>,
    risk: Option<String>,
    cx: Option<f64>,
}

fn rows(conn: &Connection, agent_id: &str) -> Result<Vec<Row>> {
    let mut st = conn.prepare(
        "SELECT r.accepted, r.cost, r.failure_type, t.bucket, json_extract(t.fingerprint,'$.risk') AS risk,
                json_extract(t.fingerprint,'$.complexity') AS cx
         FROM runs r JOIN tasks t ON t.task_id=r.task_id
         WHERE r.agent_id=? AND r.mode='primary' AND r.ended_at IS NOT NULL AND r.accepted IS NOT NULL
           AND coalesce(json_extract(r.metadata,'$.role'),'') != 'planner'",
    )?;
    type Raw = (f64, Option<String>, Option<String>, Option<String>, Option<String>, Option<f64>);
    let raw: Vec<Raw> = st
        .query_map([agent_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<std::result::Result<_, _>>()?;
    raw.into_iter()
        .map(|(accepted, cost, failure_type, bucket, risk, cx)| {
            Ok(Row { accepted, cost: db::loads(cost.as_deref())?.filter(truthy).unwrap_or_else(|| json!({})), failure_type, bucket, risk, cx })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Estimate {
    pub agent_id: String,
    pub level: String,
    pub n: i64,
    pub wins: i64,
    pub n_cost: i64,
    pub sparse: bool,
    pub p: f64,
    pub p_lo: f64,
    pub p_hi: f64,
    pub expected_attempts: f64,
    pub cost_per_attempt: Option<i64>,
    pub expected_cost: Option<i64>,
    pub latency_s: Option<f64>,
    pub verification_s: Option<f64>,
}

impl Estimate {
    pub fn to_value(&self) -> Value {
        json!({"agent_id": self.agent_id, "level": self.level, "n": self.n, "wins": self.wins, "n_cost": self.n_cost, "sparse": self.sparse,
               "p": self.p, "p_lo": self.p_lo, "p_hi": self.p_hi, "expected_attempts": self.expected_attempts,
               "cost_per_attempt": self.cost_per_attempt, "expected_cost": self.expected_cost,
               "latency_s": self.latency_s, "verification_s": self.verification_s})
    }
}

/// `fp`: the task fingerprint (`bucket`, `risk`, `complexity`).
pub fn estimate(conn: &Connection, agent_id: &str, fp: &Value, weights: &Weights) -> Result<Estimate> {
    let adapter = agent_id.split(':').next().unwrap_or_default();
    let all: Vec<Row> = rows(conn, agent_id)?.into_iter().filter(|r| !r.failure_type.as_deref().is_some_and(|f| EXCLUDED_FAILURES.contains(&f))).collect();
    let sz = size(fp);
    let (bucket, risk) = (fp["bucket"].as_str(), fp["risk"].as_str());
    let row_size = |r: &Row| size_of(r.cx.filter(|c| *c != 0.0).unwrap_or(1.0));
    type Pred<'a> = Box<dyn Fn(&Row) -> bool + 'a>;
    let levels: Vec<(&str, Pred)> = vec![
        ("bucket+risk+size", Box::new(|r| r.bucket.as_deref() == bucket && r.risk.as_deref() == risk && row_size(r) == sz)),
        ("bucket+risk", Box::new(|r| r.bucket.as_deref() == bucket && r.risk.as_deref() == risk)),
        ("bucket", Box::new(|r| r.bucket.as_deref() == bucket)),
    ];
    let mut chosen: (&str, Vec<&Row>) = ("none", vec![]);
    for (name, pred) in &levels {
        let sel: Vec<&Row> = all.iter().filter(|r| pred(r)).collect();
        if sel.len() >= MIN_N {
            chosen = (name, sel);
            break;
        }
        if sel.len() > chosen.1.len() {
            chosen = (name, sel); // nothing sufficiently supported: keep the best-supported level, flagged sparse
        }
    }
    let (level, sel) = chosen;
    let n = sel.len() as i64;
    let wins = sel.iter().map(|r| r.accepted).sum::<f64>() as i64;
    let (a, b) = (1.0 + wins as f64, 1.0 + (n - wins) as f64); // uniform prior: sparse evidence stays wide
    let p = a / (a + b);
    let sd = (a * b / ((a + b).powi(2) * (a + b + 1.0))).sqrt();
    let costs: Vec<f64> = sel.iter().filter_map(|r| attempt_cost(&r.cost, adapter, weights)).collect();
    let walls: Vec<f64> = sel.iter().filter_map(|r| num(r.cost.get("wall_time_s"))).collect();
    let ver: Vec<f64> = sel.iter().filter_map(|r| num(r.cost.get("verification_cost_s"))).collect();
    let known = costs.len() >= MIN_N;
    let per_attempt = known.then(|| costs.iter().sum::<f64>() / costs.len() as f64);
    let mean = |v: &[f64], nd: usize| (v.len() >= MIN_N).then(|| round_to(v.iter().sum::<f64>() / v.len() as f64, nd));
    Ok(Estimate {
        agent_id: agent_id.to_string(),
        level: level.to_string(),
        n,
        wins,
        n_cost: costs.len() as i64,
        sparse: (n as usize) < MIN_N,
        p: round_to(p, 4),
        p_lo: round_to((p - 1.28 * sd).max(0.0), 4),
        p_hi: round_to((p + 1.28 * sd).min(1.0), 4),
        expected_attempts: round_to(1.0 / p, 2),
        cost_per_attempt: per_attempt.map(round_int),
        expected_cost: per_attempt.map(|c| round_int(c / p)),
        latency_s: mean(&walls, 1),
        verification_s: mean(&ver, 2),
    })
}

/// Stop rule for exploration: repeated evidence that this candidate is not worth another attempt.
pub fn uneconomic(est: &Estimate, incumbent: Option<&Estimate>) -> Option<String> {
    if est.n >= 2 && est.wins == 0 && est.level != "none" {
        return Some(format!("{}/{} accepted", est.wins, est.n));
    }
    if let (Some(inc), Some(ec)) = (incumbent, est.expected_cost.filter(|c| *c != 0)) {
        if let Some(ic) = inc.expected_cost.filter(|c| *c != 0) {
            if ec as f64 > UNECONOMIC_FACTOR * ic as f64 {
                return Some(format!("expected cost {ec} > {}x incumbent {ic}", fmt_num(UNECONOMIC_FACTOR)));
            }
        }
    }
    None
}

#[derive(Clone)]
struct BRow {
    agent_id: String,
    accepted: f64,
    started_at: String,
    k: String,
    tok: Option<f64>,
}

/// Static selection vs evidence-driven selection on PAIRED observations: a key (benchmark id, else task) that >=2
/// agents ran with a verified verdict. `static:<agent>` always uses that agent (keys it did not run are not scored);
/// `evidence` replays the ledger in time order and, per key, picks the agent with the lowest expected cost per accepted
/// outcome estimated from runs that finished BEFORE the key (no look-ahead; unknown cost is not ranked). Outcomes of
/// the unchosen agents are never imputed. Reports cost per accepted outcome, never a significance claim.
pub fn baseline_report(conn: &Connection) -> Result<Value> {
    let mut all: Vec<BRow> = Vec::new();
    for r in crate::util::query_maps(
        conn,
        "SELECT r.agent_id, r.accepted, r.started_at, r.cost, r.failure_type,
                coalesce(json_extract(r.metadata,'$.benchmark'), r.task_id) AS k
         FROM runs r WHERE r.mode IN ('primary','replay','shadow') AND r.ended_at IS NOT NULL AND r.accepted IS NOT NULL
           AND coalesce(json_extract(r.metadata,'$.role'),'') != 'planner' ORDER BY r.started_at",
        [],
    )? {
        let cost = db::loads(r["cost"].as_str())?.filter(truthy).unwrap_or_else(|| json!({}));
        let ft = r["failure_type"].as_str().map(String::from);
        if ft.as_deref().is_some_and(|f| EXCLUDED_FAILURES.contains(&f)) {
            continue;
        }
        all.push(BRow {
            agent_id: r["agent_id"].as_str().unwrap_or_default().to_string(),
            accepted: r["accepted"].as_f64().unwrap_or(0.0),
            started_at: r["started_at"].as_str().unwrap_or_default().to_string(),
            k: crate::util::py_str(&r["k"]),
            tok: num(cost.get("total_tokens")),
        });
    }
    // by_key keeps first-appearance order (Python dict), like the time-ordered rows
    let mut by_key: Vec<(String, Vec<BRow>)> = Vec::new();
    for r in &all {
        match by_key.iter_mut().find(|(k, _)| *k == r.k) {
            Some((_, v)) => v.push(r.clone()),
            None => by_key.push((r.k.clone(), vec![r.clone()])),
        }
    }
    let paired: Vec<&(String, Vec<BRow>)> = by_key
        .iter()
        .filter(|(_, v)| v.iter().map(|x| x.agent_id.as_str()).collect::<std::collections::BTreeSet<_>>().len() >= 2)
        .collect();
    let tally = |picks: &[&BRow]| -> Value {
        let acc = picks.iter().filter(|p| p.accepted != 0.0).count();
        let toks: Vec<f64> = picks.iter().filter_map(|p| p.tok).collect();
        let tpa = (acc > 0 && toks.len() == picks.len()).then(|| round_int(toks.iter().sum::<f64>() / acc as f64));
        json!({"keys": picks.len(), "accepted": acc, "tokens_per_accepted": tpa})
    };
    let first = |v: &[BRow], a: &str| -> Option<BRow> { v.iter().filter(|r| r.agent_id == a).min_by(|x, y| x.started_at.cmp(&y.started_at)).cloned() };
    let agents: Vec<String> = paired.iter().flat_map(|(_, v)| v.iter().map(|r| r.agent_id.clone())).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let mut static_: Map<String, Value> = Map::new();
    for a in &agents {
        let picks: Vec<BRow> = paired.iter().filter_map(|(_, v)| first(v, a)).collect();
        static_.insert(a.clone(), tally(&picks.iter().collect::<Vec<_>>()));
    }
    let mut order: Vec<&&(String, Vec<BRow>)> = paired.iter().collect();
    order.sort_by_key(|(_, v)| v.iter().map(|r| r.started_at.clone()).min().unwrap_or_default());
    let (mut chosen, mut no_evidence): (Vec<BRow>, i64) = (vec![], 0);
    for (_, v) in order.iter().map(|x| &***x) {
        let t0 = v.iter().map(|r| r.started_at.clone()).min().unwrap_or_default();
        let mut best: Option<(f64, String)> = None;
        let cand: std::collections::BTreeSet<&str> = v.iter().map(|r| r.agent_id.as_str()).collect();
        for a in cand {
            let prior: Vec<f64> = all.iter().filter(|r| r.agent_id == a && r.started_at < t0 && r.tok.is_some()).map(|r| r.tok.unwrap()).collect();
            if prior.len() < MIN_N {
                continue;
            }
            let prior_acc = all.iter().filter(|r| r.agent_id == a && r.started_at < t0 && r.tok.is_some()).map(|r| r.accepted).sum::<f64>();
            let p = (1.0 + prior_acc) / (2.0 + prior.len() as f64);
            let cost = prior.iter().sum::<f64>() / prior.len() as f64 / p;
            if best.as_ref().is_none_or(|(bc, ba)| cost < *bc || (cost == *bc && a < ba.as_str())) {
                best = Some((cost, a.to_string()));
            }
        }
        match best {
            None => no_evidence += 1,
            Some((_, a)) => chosen.extend(first(v, &a)),
        }
    }
    let mut evidence = tally(&chosen.iter().collect::<Vec<_>>());
    evidence["no_evidence_keys"] = json!(no_evidence);
    Ok(json!({"paired_keys": paired.len(), "agents": agents.len(), "static": static_, "evidence": evidence,
              "descriptive_only": paired.len() < MIN_PAIRED_KEYS, "min_paired_keys": MIN_PAIRED_KEYS}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    const CHEAP: &str = "opencode:build@x";
    const CHEAP2: &str = "agy:default@default";
    const STRONG: &str = "claude:default@opus";
    const W: Weights = Weights { input_fresh_tokens: 0.4, output_tokens: 0.8, cache_read_tokens: 0.05 };

    fn fp() -> Value {
        json!({"bucket": "code_small_edit", "risk": "low", "complexity": 1, "mutates": true})
    }

    fn setup(c: &Connection) {
        for a in [CHEAP, CHEAP2, STRONG] {
            agent(c, a, 0);
        }
    }

    fn obs(c: &Connection, agent_id: &str, accepted: bool, fresh: i64, out: i64, cache: i64, fp: &Value) -> String {
        let t = db::now();
        let (iid, mid, tid, rid) = (db::new_id("int"), db::new_id("mis"), db::new_id("tsk"), db::new_id("run"));
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)", rusqlite::params![iid, "x", "x", "low", t]).unwrap();
        c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", rusqlite::params![mid, iid, "NEW", t, t]).unwrap();
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?)",
                  rusqlite::params![tid, mid, fp["bucket"].as_str().unwrap(), "x", db::dumps(fp), t]).unwrap();
        let cost = json!({"input_fresh_tokens": fresh, "output_tokens": out, "cache_read_tokens": cache, "total_tokens": fresh + out + cache, "wall_time_s": 10.0});
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, mode, cost) VALUES (?,?,?,?,?,?,?,?,?,?)",
                  rusqlite::params![rid, mid, tid, agent_id, t, t, "done", accepted as i64, "primary", db::dumps(&cost)]).unwrap();
        rid
    }
    fn history(c: &Connection, a: &str, wins: usize, losses: usize, fresh: i64) {
        for ok in std::iter::repeat_n(true, wins).chain(std::iter::repeat_n(false, losses)) {
            obs(c, a, ok, fresh, 0, 0, &fp());
        }
    }

    #[test]
    fn unknown_cost_is_never_imputed_or_ranked_cheap() {
        let c = mem();
        setup(&c);
        history(&c, CHEAP, 4, 0, 3000);
        history(&c, STRONG, 4, 0, 10000); // CHEAP2 has no evidence at all
        let est = estimate(&c, CHEAP2, &fp(), &W).unwrap();
        assert!(est.expected_cost.is_none() && est.cost_per_attempt.is_none() && est.sparse);
        let e = estimate(&c, CHEAP, &fp(), &W).unwrap();
        assert_eq!((e.level.as_str(), e.n, e.wins, e.cost_per_attempt, e.expected_cost), ("bucket+risk+size", 4, 4, Some(1200), Some(1200 * 6 / 5)));
        assert_eq!((e.p, e.expected_attempts), (0.8333, 1.2));
    }

    #[test]
    fn cache_reads_are_not_fresh_input_and_unverified_cache_semantics_are_excluded() {
        let c = mem();
        setup(&c);
        for a in [STRONG, CHEAP2] {
            for _ in 0..3 {
                obs(&c, a, true, 1000, 100, 100000, &fp());
            }
        }
        let (claude, agy) = (estimate(&c, STRONG, &fp(), &W).unwrap(), estimate(&c, CHEAP2, &fp(), &W).unwrap());
        assert_eq!(claude.cost_per_attempt, Some(round_int(0.4 * 1000.0 + 0.8 * 100.0 + 0.05 * 100000.0)));
        assert_eq!(agy.cost_per_attempt, Some(round_int(0.4 * 1000.0 + 0.8 * 100.0)));
    }

    #[test]
    fn context_ladder_uses_narrowest_supported_level_and_flags_sparse() {
        let c = mem();
        setup(&c);
        for _ in 0..3 {
            obs(&c, STRONG, true, 1000, 0, 0, &fp());
        }
        let m_sized = json!({"bucket": "code_small_edit", "risk": "low", "complexity": 3, "mutates": true});
        for _ in 0..3 {
            obs(&c, STRONG, false, 9000, 0, 0, &m_sized); // M-sized: must not leak into S estimates
        }
        let s = estimate(&c, STRONG, &fp(), &W).unwrap();
        assert!(s.level == "bucket+risk+size" && s.n == 3 && s.p > 0.7 && !s.sparse);
        let thin = estimate(&c, CHEAP, &fp(), &W).unwrap();
        assert!(thin.n == 0 && thin.sparse && thin.p_hi - thin.p_lo > 0.4);
    }

    #[test]
    fn scope_is_low_risk_small_implementation_only_and_revocable() {
        let c = mem();
        for f in [json!({"bucket": "b", "risk": "medium", "complexity": 1, "mutates": true}), json!({"bucket": "b", "risk": "low", "complexity": 3, "mutates": true}),
                  json!({"bucket": "b", "risk": "low", "complexity": 1, "mutates": false})] {
            assert!(!in_scope(&f, Some(&c)).unwrap());
        }
        assert!(in_scope(&fp(), Some(&c)).unwrap() && in_scope(&fp(), None).unwrap());
        db::set_config(&c, "router.economic", &json!(false), "revoked", "active").unwrap();
        assert!(!in_scope(&fp(), Some(&c)).unwrap());
        let med = json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": true});
        assert!(shadow_scope(&med, Some(&c)).unwrap() && !shadow_scope(&fp(), Some(&c)).unwrap());
        db::set_config(&c, "router.economic_shadow", &json!(false), "t", "active").unwrap();
        assert!(!shadow_scope(&med, Some(&c)).unwrap());
        assert_eq!((size(&json!({"complexity": 2})), size(&json!({"complexity": 3})), size(&json!({"complexity": 4})), size(&json!({}))), ("S", "M", "L", "S"));
    }

    #[test]
    fn uneconomic_stop_rules() {
        let c = mem();
        setup(&c);
        history(&c, CHEAP2, 0, 2, 3000);
        let e = estimate(&c, CHEAP2, &fp(), &W).unwrap();
        assert_eq!(uneconomic(&e, None).unwrap(), "0/2 accepted");
        history(&c, STRONG, 4, 0, 10000);
        history(&c, CHEAP, 4, 0, 30000); // wins, but costs far more than the incumbent
        let (strong, dear) = (estimate(&c, STRONG, &fp(), &W).unwrap(), estimate(&c, CHEAP, &fp(), &W).unwrap());
        assert!(uneconomic(&strong, None).is_none());
        let m = uneconomic(&dear, Some(&strong)).unwrap();
        assert!(m.starts_with("expected cost ") && m.contains("x incumbent"), "{m}");
        assert!(m.contains("> 1.5x"));
    }

    fn shadow_decision(c: &Connection, cands: &Value) {
        let (_, tid) = task(c, "debugging");
        c.execute("INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, candidates, rationale, created_at) VALUES (?,?,?,?,?,?)",
                  rusqlite::params![db::new_id("rt"), tid, CHEAP, db::dumps(cands), "t", db::now()]).unwrap();
    }

    #[test]
    fn shadow_pick_and_report() {
        let c = mem();
        setup(&c);
        let med = json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": true});
        for (a, fresh) in [(CHEAP, 1000), (STRONG, 9000)] {
            for _ in 0..5 {
                obs(&c, a, true, fresh, 0, 0, &med);
            }
        }
        let cands = vec![json!({"agent_id": CHEAP, "p_accept": 0.9, "tier": 1}), json!({"agent_id": STRONG, "p_accept": 0.9, "tier": 3})];
        let sh = shadow_pick(&c, &cands, &med, &W, 0.5, STRONG).unwrap();
        assert_eq!((sh["pick"].as_str(), sh["agrees"].as_bool()), (Some(CHEAP), Some(false)));
        assert!(sh["actual_expected_cost"].as_i64().unwrap() > sh["expected_cost"].as_i64().unwrap());
        shadow_decision(&c, &json!([{"agent_id": CHEAP, "econ_shadow": sh}]));
        let rep = shadow_report(&c).unwrap();
        assert_eq!((rep["decisions"].as_i64(), rep["comparable"].as_i64(), rep["disagree"].as_i64(), rep["enforce_ready"].as_bool()), (Some(1), Some(1), Some(1), Some(false)));
    }

    #[test]
    fn shadow_with_no_cost_evidence_is_not_a_pick() {
        let c = mem();
        setup(&c);
        let med = json!({"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": true});
        let cands = vec![json!({"agent_id": CHEAP, "p_accept": 0.9, "tier": 1})];
        let sh = shadow_pick(&c, &cands, &med, &W, 0.5, CHEAP).unwrap();
        assert_eq!(sh, json!({"pick": null, "agrees": null, "reason": "no candidate has cost evidence"}));
        shadow_decision(&c, &json!([{"agent_id": CHEAP, "econ_shadow": sh}]));
        let rep = shadow_report(&c).unwrap();
        assert_eq!((rep["no_cost_evidence"].as_i64(), rep["comparable"].as_i64()), (Some(1), Some(0)));
        // a recorded disagreement shows up in the list
        let dis = json!({"pick": STRONG, "agrees": false, "expected_cost": 10, "actual_expected_cost": 20, "p": 0.9, "n": 5, "level": "bucket"});
        shadow_decision(&c, &json!([{"agent_id": CHEAP, "econ_shadow": dis}]));
        let rep = shadow_report(&c).unwrap();
        assert_eq!((rep["disagree"].as_i64(), rep["disagreements"][0]["pick"].as_str()), (Some(1), Some(STRONG)));
    }

    #[test]
    fn no_agent_is_named_in_routing_economics() {
        let src = include_str!("economics.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        let re = regex::RegexBuilder::new(r"\b(opus|haiku|sonnet|luna|terra|big-pickle|gemini)\b").case_insensitive(true).build().unwrap();
        assert!(!re.is_match(body));
    }

    #[test]
    fn baseline_report_pairs_keys_without_lookahead_or_imputation() {
        let c = mem();
        setup(&c);
        for i in 0..6 {
            // CHEAP wins cheaply, STRONG wins expensively, same keys
            for (a, fresh) in [(CHEAP, 100), (STRONG, 900)] {
                let rid = obs(&c, a, true, fresh, 0, 0, &fp());
                c.execute("UPDATE runs SET metadata=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"benchmark": format!("b{i}")})), rid]).unwrap();
            }
            c.execute("UPDATE runs SET started_at=? WHERE metadata LIKE ?", rusqlite::params![format!("2026-01-0{}T00:00:00Z", i + 1), format!("%\"b{i}\"%")]).unwrap();
        }
        let r = baseline_report(&c).unwrap();
        assert_eq!((r["paired_keys"].as_i64(), r["descriptive_only"].as_bool()), (Some(6), Some(true)));
        assert!(r["static"][CHEAP]["tokens_per_accepted"].as_i64().unwrap() < r["static"][STRONG]["tokens_per_accepted"].as_i64().unwrap());
        assert!(r["evidence"]["no_evidence_keys"].as_i64().unwrap() >= 3); // first keys have < MIN_N prior runs: no look-ahead
        assert_eq!(r["evidence"]["keys"].as_i64().unwrap() + r["evidence"]["no_evidence_keys"].as_i64().unwrap(), 6);
    }
}
