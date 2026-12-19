//! Port of router.py: economic routing: eligibility first, then contextual merit, then normalized cost.
//!
//! Merit is contextual: evidence from the same bucket and risk counts fully, the same bucket partially, other buckets
//! only as a weak prior, and verified outcomes of semantically similar past tasks count strongly. Heterogeneous cost
//! dimensions are never summed raw: each is min-max normalized within the candidate set, only dimensions known for every
//! candidate are compared, and they are combined with explicit versioned weights. Unknown stays unknown.
//!
//! Rust-side speed (decision path, behaviour unchanged): the whole policy/config set is read in ONE query per route,
//! merit rows + coverage + mean costs come from one query each for the whole candidate set (Python: 3 per candidate),
//! the AA prior scores are computed once (`PriorTable`; Python re-reads and re-normalizes the priors file per call),
//! the routing-decision schema is embedded (no file read per decision), and the decision insert is a prepared statement.
use crate::economics::{self, Estimate, Weights};
use crate::error::{Error, Result};
use crate::priors::{self, Models};
use crate::pyrandom::PyRandom;
use crate::routerpolicy::{self, PolicyError};
use crate::routerstats::Stats;
use crate::security::truthy;
use crate::util::{py_str, round_to};
use crate::{db, mandate};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

/// /7: busy fallback stays among the leaders (else wait), one merit vote per run; /6: measured speed where AA has none,
/// context-window fit gate; /5: Thompson x AA speed
pub const POLICY_VERSION: &str = "router/7";
/// neutral Beta prior, same strength as an AA prior (6): unknown models get no variance edge
pub const PRIOR: (f64, f64) = (3.0, 3.0);
/// AA output speed scales the sampled merit by 1-w .. 1 (unknown speed: the middle)
pub const SPEED_WEIGHT: f64 = 0.15;
/// below this an agent is under-measured for a bucket
pub const MIN_SAMPLES: usize = 3;
pub const QUALITY_FLOOR: f64 = 0.5;
pub const FRONTIER_TIER: i64 = 4;
/// sampling/exploration only among candidates within this p_accept of the best: never the bottom
pub const EXPLORE_GAP: f64 = 0.20;
/// share of recent low-risk decisions that may be cheap-tier exploration
pub const ECON_EXPLORATION_RATE: f64 = 0.25;
/// `DEFAULT_POLICY["cost_weights"]` in Python's dict order (summation order of the cost score).
const DIM_ORDER: [&str; 5] = ["wall_time_s", "input_fresh_tokens", "cache_read_tokens", "output_tokens", "monetary_known_usd"];

/// Decision counters of the main router: `fallbacks` = the pick was rerouted because it was busy, a pin was unusable, or
/// the job had to wait for a slot.
pub static STATS: Stats = Stats::new();

pub fn default_policy() -> Value {
    json!({
        "cost_weights": {"wall_time_s": 1.0, "input_fresh_tokens": 0.4, "cache_read_tokens": 0.05, "output_tokens": 0.8, "monetary_known_usd": 1.0},
        "evidence_weights": {"exact": 1.0, "bucket": 0.6, "other": 0.02, "similar": 0.8},
        "evidence_half_life_days": 90,
        "locality_discount": 0.9,
        "exploration_rate": 0.35,
        "exploration_window": 20,
    })
}

/// `{**DEFAULT_POLICY, ...stored}` with one level of dict merge (`router.policy` is a stored, versioned tunable).
pub fn policy_from(stored: Option<&Value>) -> Value {
    let p = stored.and_then(Value::as_object).cloned().unwrap_or_default();
    let Value::Object(def) = default_policy() else { unreachable!() };
    let mut out = Map::new();
    for (k, v) in def {
        let merged = match (&v, p.get(&k)) {
            (Value::Object(d), over) => {
                let mut m = d.clone();
                if let Some(Value::Object(o)) = over {
                    m.extend(o.clone());
                }
                Value::Object(m)
            }
            (_, Some(x)) => x.clone(),
            (_, None) => v,
        };
        out.insert(k, merged);
    }
    Value::Object(out)
}

/// Routing weights are tunable (M14) but always versioned in config_versions.
pub fn policy(conn: &Connection) -> Result<Value> {
    Ok(policy_from(db::get_config(conn, "router.policy")?.as_ref()))
}

/// Cost weights in Python dict order: the default dimensions first, then any added ones (stored keys sort alphabetically).
pub fn weights_of(pol: &Value) -> Vec<(String, f64)> {
    let w = pol["cost_weights"].as_object().cloned().unwrap_or_default();
    let mut out: Vec<(String, f64)> = DIM_ORDER.iter().filter_map(|d| w.get(*d).and_then(Value::as_f64).map(|x| (d.to_string(), x))).collect();
    out.extend(w.iter().filter(|(k, _)| !DIM_ORDER.contains(&k.as_str())).filter_map(|(k, v)| v.as_f64().map(|x| (k.clone(), x))));
    out
}

pub fn default_weights() -> Vec<(String, f64)> {
    weights_of(&default_policy())
}

// --- priors ---------------------------------------------------------------------------------------------------------
/// The Artificial Analysis prior table with its min-max scores computed ONCE (Python recomputes them per lookup).
pub struct PriorTable {
    models: Models,
    scores: HashMap<String, HashMap<&'static str, Option<f64>>>,
    alias: Mutex<HashMap<String, Option<String>>>,
}

impl PriorTable {
    pub fn new(models: Models) -> PriorTable {
        PriorTable { scores: priors::scores(&models), models, alias: Mutex::default() }
    }

    pub fn load(home: &Path) -> PriorTable {
        PriorTable::new(priors::load(home).models)
    }

    pub fn empty() -> PriorTable {
        PriorTable::new(vec![])
    }

    fn alias(&self, agent_id: &str) -> Option<String> {
        let mut m = self.alias.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(agent_id.to_string()).or_insert_with(|| priors::alias_for(agent_id, &self.models)).clone()
    }

    /// `priors.score(agent, bucket)`
    pub fn score(&self, agent_id: &str, bucket: &str) -> Option<f64> {
        self.scores.get(&self.alias(agent_id)?)?.get(priors::bucket_metric(bucket)).copied().flatten()
    }

    /// `priors.speed(agent)`
    pub fn speed(&self, agent_id: &str) -> Option<f64> {
        self.scores.get(&self.alias(agent_id)?)?.get("output_speed").copied().flatten()
    }
}

/// External benchmark prior (Artificial Analysis, strength 6, p 0.3..0.8) when one is known for this agent and bucket,
/// else a neutral prior: no runtime family gets a head start. Verified evidence accumulates on top.
pub fn prior_for(pt: &PriorTable, agent_id: &str, bucket: Option<&str>) -> (f64, f64) {
    match bucket.filter(|b| !b.is_empty()).and_then(|b| pt.score(agent_id, b)) {
        Some(s) => priors::beta_for(s),
        None => PRIOR,
    }
}

// --- eligibility ------------------------------------------------------------------------------------------------------
fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn meta_get<'a>(a: &'a Value, k: &str) -> Option<&'a Value> {
    a.get("metadata").and_then(|m| m.get(k))
}

fn tier_of(a: &Value) -> i64 {
    meta_get(a, "tier").and_then(Value::as_i64).unwrap_or(2)
}

/// Each kept candidate gets an `isolation`: native (runtime enforces the mode) or worktree. With a connection and a
/// bucket, agents whose known context window cannot hold this bucket's typical peak are excluded too.
pub fn eligible(agents: &[Value], risk: &str, write: bool, window: Option<(&Connection, &str)>) -> Result<(Vec<Value>, Map<String, Value>)> {
    let mode = if write { "write" } else { "read" };
    let (mut keep, mut excluded) = (vec![], Map::new());
    let pool = match window {
        Some((c, b)) if !b.is_empty() => {
            let (a, ex) = fits_window(c, agents, b)?;
            excluded = ex;
            a
        }
        _ => agents.to_vec(),
    };
    for a in &pool {
        let id = str_of(a, "agent_id").to_string();
        let enforces = a["enforces"].as_array().is_some_and(|e| e.iter().any(|x| x.as_str() == Some(mode)));
        let with = |iso: &str| {
            let mut x = a.clone();
            x["isolation"] = json!(iso);
            x
        };
        if a.get("unfiltered").is_some_and(truthy) && (write || risk != "low") {
            excluded.insert(id, json!("unfiltered lane: read-only low-risk only"));
        } else if write && meta_get(a, "role").and_then(Value::as_str) == Some("plan") {
            excluded.insert(id, json!("plan role cannot edit (runtime denies writes)"));
        } else if enforces {
            keep.push(with(if mode == "read" { "native" } else { "worktree" }));
        } else if risk == "low" {
            keep.push(with("worktree"));
        } else {
            excluded.insert(id, json!(format!("cannot enforce {mode} at {risk} risk")));
        }
    }
    Ok((keep, excluded))
}

/// Discovered window (agent metadata), else the largest one the runtime itself reported on a run. None = unknown.
pub fn context_window(conn: &Connection, agent: &Value) -> Result<Option<i64>> {
    if let Some(w) = meta_get(agent, "context_window").filter(|w| truthy(w)) {
        return Ok(w.as_i64().or_else(|| w.as_f64().map(|f| f as i64)));
    }
    let r: Option<f64> = conn
        .prepare_cached("SELECT max(json_extract(usage, '$.context_window')) FROM runs WHERE agent_id=?")?
        .query_row([str_of(agent, "agent_id")], |r| r.get(0))?;
    Ok(r.filter(|x| *x != 0.0).map(|x| x as i64))
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

/// Median largest single-call context of finished runs in this bucket, any agent; None below MIN_SAMPLES runs.
/// ponytail: per-bucket median, not a per-task estimate; add one (repo size, files touched) if buckets prove too coarse.
pub fn needed_context(conn: &Connection, bucket: &str) -> Result<Option<i64>> {
    let mut st = conn.prepare_cached(
        "SELECT json_extract(r.usage, '$.peak_context_tokens') FROM runs r JOIN tasks t ON t.task_id=r.task_id
         WHERE t.bucket=? AND r.ended_at IS NOT NULL AND json_extract(r.usage, '$.peak_context_tokens') > 0")?;
    let mut vals: Vec<f64> = st.query_map([bucket], |r| r.get::<_, f64>(0))?.collect::<std::result::Result<_, _>>()?;
    Ok((vals.len() >= MIN_SAMPLES).then(|| median(&mut vals) as i64))
}

/// Exclude agents whose KNOWN window is below the bucket's typical peak. Unknown window or unmeasured bucket excludes
/// nobody, and the gate never empties the pool: if no agent fits, it is not applied.
pub fn fits_window(conn: &Connection, agents: &[Value], bucket: &str) -> Result<(Vec<Value>, Map<String, Value>)> {
    let Some(need) = needed_context(conn, bucket)? else { return Ok((agents.to_vec(), Map::new())) };
    let (mut keep, mut excluded) = (vec![], Map::new());
    for a in agents {
        match context_window(conn, a)? {
            Some(w) if w < need => {
                excluded.insert(str_of(a, "agent_id").to_string(), json!(format!("context window {w} < typical {bucket} peak {need} tokens")));
            }
            _ => keep.push(a.clone()),
        }
    }
    Ok(if keep.is_empty() { (agents.to_vec(), Map::new()) } else { (keep, excluded) })
}

/// Speed for agents AA does not list: median wall time of finished runs in this bucket, min-max normalised 0..1
/// (fastest 1) across agents with >= MIN_SAMPLES such runs. Empty below two measured agents.
/// ponytail: a separate 0..1 scale from AA's; one shared scale needs AA-listed agents measured here too.
pub fn measured_speeds(conn: &Connection, bucket: &str) -> Result<HashMap<String, f64>> {
    let mut st = conn.prepare_cached(
        "SELECT r.agent_id, json_extract(r.cost, '$.wall_time_s') FROM runs r JOIN tasks t ON t.task_id=r.task_id
         WHERE t.bucket=? AND r.ended_at IS NOT NULL AND json_extract(r.cost, '$.wall_time_s') IS NOT NULL")?;
    let mut by: HashMap<String, Vec<f64>> = HashMap::new();
    for r in st.query_map([bucket], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))? {
        let (a, w) = r?;
        by.entry(a).or_default().push(w);
    }
    let med: HashMap<String, f64> = by.into_iter().filter(|(_, v)| v.len() >= MIN_SAMPLES).map(|(a, mut v)| (a, median(&mut v))).collect();
    if med.len() < 2 {
        return Ok(HashMap::new());
    }
    let lo = med.values().copied().fold(f64::INFINITY, f64::min);
    let hi = med.values().copied().fold(f64::NEG_INFINITY, f64::max);
    Ok(med.into_iter().map(|(a, m)| (a, if hi > lo { 1.0 - (m - lo) / (hi - lo) } else { 0.5 })).collect())
}

// --- merit ----------------------------------------------------------------------------------------------------------
/// Plain per-bucket Beta merit (used by leaderboards and tests): (alpha, beta, n).
pub fn merit(conn: &Connection, pt: &PriorTable, agent_id: &str, bucket: &str) -> Result<(f64, f64, i64)> {
    let mut st = conn.prepare_cached(
        "SELECT e.passed FROM evaluations e JOIN runs r ON r.run_id=e.run_id JOIN tasks t ON t.task_id=r.task_id
         WHERE r.agent_id=? AND t.bucket=? AND e.counts_for_merit=1")?;
    let rows: Vec<bool> = st.query_map([agent_id, bucket], |r| Ok(r.get::<_, Option<i64>>(0)?.unwrap_or(0) != 0))?.collect::<std::result::Result<_, _>>()?;
    let wins = rows.iter().filter(|p| **p).count() as f64;
    let p0 = prior_for(pt, agent_id, Some(bucket));
    Ok((p0.0 + wins, p0.1 + rows.len() as f64 - wins, rows.len() as i64))
}

/// Partially pooled Beta evidence.
#[derive(Debug, Clone)]
pub struct Merit {
    pub p: f64,
    pub a: f64,
    pub b: f64,
    pub exact: usize,
    pub similar: Vec<String>,
}

impl Merit {
    pub fn to_value(&self) -> Value {
        json!({"p": self.p, "a": self.a, "b": self.b, "exact": self.exact, "similar": self.similar})
    }
}

struct EvalRow {
    run_id: String,
    bucket: Option<String>,
    risk: Option<String>,
    passed: bool,
    age: Option<f64>,
}

/// Merit-counting evaluations of every listed agent in ONE query (Python: one per agent for merit, another for coverage).
fn eval_rows(conn: &Connection, agents: &[&str]) -> Result<HashMap<String, Vec<EvalRow>>> {
    let sql = format!(
        "SELECT r.agent_id, r.run_id, t.bucket, json_extract(t.fingerprint, '$.risk') AS risk, e.passed,
                julianday('now') - julianday(e.created_at) AS age
         FROM evaluations e JOIN runs r ON r.run_id=e.run_id JOIN tasks t ON t.task_id=r.task_id
         WHERE r.agent_id IN ({}) AND e.counts_for_merit=1", vec!["?"; agents.len()].join(","));
    let mut st = conn.prepare_cached(&sql)?;
    let mut out: HashMap<String, Vec<EvalRow>> = HashMap::new();
    let rows = st.query_map(rusqlite::params_from_iter(agents.iter()), |r| {
        Ok((r.get::<_, String>(0)?, EvalRow {
            run_id: r.get(1)?,
            bucket: r.get(2)?,
            risk: r.get::<_, Option<rusqlite::types::Value>>(3)?.and_then(|v| match v {
                rusqlite::types::Value::Text(s) => Some(s),
                _ => None,
            }),
            passed: r.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
            age: r.get(5)?,
        }))
    })?;
    for r in rows {
        let (a, row) = r?;
        out.entry(a).or_default().push(row);
    }
    Ok(out)
}

fn merit_of(pt: &PriorTable, agent_id: &str, bucket: &str, risk: Option<&str>, rows: &[EvalRow], similar: &HashMap<String, bool>,
            weights: &Value, half_life: Option<f64>) -> Merit {
    let (mut a, mut b) = prior_for(pt, agent_id, Some(bucket));
    let (mut exact, mut sim_refs) = (0usize, vec![]);
    let w = |k: &str| weights[k].as_f64().unwrap_or(0.0);
    for r in rows {
        let mut x = if r.bucket.as_deref() == Some(bucket) {
            exact += 1;
            if r.risk.as_deref() == risk { w("exact") } else { w("bucket") }
        } else {
            w("other")
        };
        if similar.contains_key(&r.run_id) {
            x = x.max(w("similar"));
            sim_refs.push(r.run_id.clone());
        }
        if let (Some(h), Some(age)) = (half_life, r.age) {
            if age != 0.0 {
                x *= 0.5f64.powf(age.max(0.0) / h);
            }
        }
        if r.passed { a += x } else { b += x }
    }
    Merit { p: a / (a + b), a, b, exact, similar: sim_refs }
}

/// Partially pooled Beta evidence. `similar` maps run_id -> success for similar verified past tasks. With `half_life`
/// (days) each piece of evidence is weighted 0.5 ** (age / half_life).
pub fn contextual_merit(conn: &Connection, pt: &PriorTable, agent_id: &str, fp: &Value, similar: &HashMap<String, bool>, weights: &Value,
                        half_life: Option<f64>) -> Result<Merit> {
    let rows = eval_rows(conn, &[agent_id])?;
    let empty = vec![];
    Ok(merit_of(pt, agent_id, str_of(fp, "bucket"), fp["risk"].as_str(), rows.get(agent_id).unwrap_or(&empty), similar, weights, half_life))
}

/// Merit-counting evaluations across all buckets.
pub fn coverage(conn: &Connection, agent_id: &str) -> Result<i64> {
    Ok(conn.prepare_cached("SELECT count(*) FROM evaluations e JOIN runs r ON r.run_id=e.run_id WHERE r.agent_id=? AND e.counts_for_merit=1")?
        .query_row([agent_id], |r| r.get(0))?)
}

pub type CostVec = Vec<(String, Option<f64>)>;

/// Mean per-run cost dimensions for each listed agent in this bucket (None = unknown), one query for all of them.
/// ponytail: SQLite AVG (compensated sum) instead of Python's naive sum/len: equal for integers, within an ulp for floats.
pub fn cost_vectors(conn: &Connection, agents: &[&str], bucket: &str, dims: &[(String, f64)]) -> Result<HashMap<String, CostVec>> {
    let mut out: HashMap<String, CostVec> = HashMap::new();
    if agents.is_empty() {
        return Ok(out);
    }
    let avg = dims.iter().map(|_| "AVG(json_extract(r.cost, ?))").collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT r.agent_id{}{avg} FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.agent_id IN ({}) AND t.bucket=? AND r.ended_at IS NOT NULL
           AND json_extract(r.cost, '$.telemetry') = ? GROUP BY r.agent_id",
        if dims.is_empty() { "" } else { ", " }, vec!["?"; agents.len()].join(","));
    let mut params: Vec<String> = dims.iter().map(|(d, _)| format!("$.\"{}\"", d.replace('"', ""))).collect();
    params.extend(agents.iter().map(|a| a.to_string()));
    params.push(bucket.to_string());
    params.push(crate::adapters::TELEMETRY.to_string());
    let mut st = conn.prepare_cached(&sql)?;
    let rows = st.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        let id: String = r.get(0)?;
        let v: Result<Vec<Option<f64>>> = (0..dims.len()).map(|i| Ok(r.get::<_, Option<f64>>(i + 1)?)).collect();
        Ok((id, v))
    })?;
    for r in rows {
        let (id, v) = r?;
        out.insert(id, dims.iter().zip(v?).map(|((d, _), x)| (d.clone(), x)).collect());
    }
    Ok(out)
}

/// Mean per-run cost dimensions for this agent in this bucket (None = unknown).
pub fn cost_vector(conn: &Connection, agent_id: &str, bucket: &str, dims: &[(String, f64)]) -> Result<CostVec> {
    Ok(cost_vectors(conn, &[agent_id], bucket, dims)?.remove(agent_id).unwrap_or_else(|| dims.iter().map(|(d, _)| (d.clone(), None)).collect()))
}

fn cost_get(c: &CostVec, d: &str) -> Option<f64> {
    c.iter().find(|(k, _)| k == d).and_then(|(_, v)| *v)
}

/// One candidate for `economic_scores`: id, p_accept, per-dimension cost.
pub struct EcoRow<'a> {
    pub id: &'a str,
    pub p_accept: f64,
    pub cost: &'a CostVec,
}

/// Normalized expected cost per accepted outcome (lower is better); None when nothing is comparable.
pub fn economic_scores_of(cands: &[EcoRow], weights: &[(String, f64)]) -> Vec<Option<f64>> {
    // an unmeasured candidate must not void everyone's cost
    let measured: Vec<usize> = (0..cands.len()).filter(|i| weights.iter().any(|(d, _)| cost_get(cands[*i].cost, d).is_some())).collect();
    let dims: Vec<&(String, f64)> = weights.iter().filter(|(d, _)| measured.len() > 1 && measured.iter().all(|i| cost_get(cands[*i].cost, d).is_some())).collect();
    let mut scores = vec![None; cands.len()];
    if dims.is_empty() {
        return scores;
    }
    for &i in &measured {
        let mut s = 0.0;
        for (d, w) in &dims {
            let vals: Vec<f64> = measured.iter().map(|j| cost_get(cands[*j].cost, d).unwrap()).collect();
            let (lo, hi) = (vals.iter().copied().fold(f64::INFINITY, f64::min), vals.iter().copied().fold(f64::NEG_INFINITY, f64::max));
            let c = cost_get(cands[i].cost, d).unwrap();
            s += w * if hi > lo { (c - lo) / (hi - lo) } else { 0.0 };
        }
        scores[i] = Some((s + 1.0) / cands[i].p_accept); // expected runs per accepted outcome = 1/p
    }
    scores
}

/// `economic_scores(cands, weights)` over `{agent_id, p_accept, cost{dim: number|null}}` objects: agent_id -> score.
pub fn economic_scores(cands: &[Value], weights: &[(String, f64)]) -> Vec<(String, Option<f64>)> {
    let costs: Vec<CostVec> = cands.iter().map(|c| c["cost"].as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_f64())).collect()).unwrap_or_default()).collect();
    let rows: Vec<EcoRow> = cands.iter().zip(&costs).map(|(c, cost)| EcoRow { id: str_of(c, "agent_id"), p_accept: c["p_accept"].as_f64().unwrap_or(0.0), cost }).collect();
    let s = economic_scores_of(&rows, weights);
    cands.iter().zip(s).map(|(c, s)| (str_of(c, "agent_id").to_string(), s)).collect()
}

/// Share of recent low-risk routing decisions that explored. Cold start (no history) explores.
pub fn exploration_share(conn: &Connection, window: i64) -> Result<f64> {
    let rows: Vec<i64> = conn
        .prepare_cached("SELECT exploration FROM routing_decisions WHERE json_extract(fingerprint, '$.risk')='low' ORDER BY created_at DESC LIMIT ?")?
        .query_map([window], |r| Ok(r.get::<_, Option<i64>>(0)?.unwrap_or(0)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(if rows.len() < 5 { 0.0 } else { rows.iter().sum::<i64>() as f64 / rows.len() as f64 })
}

pub fn local_agents(conn: &Connection, project_id: Option<&str>) -> Result<HashSet<String>> {
    let Some(p) = project_id.filter(|p| !p.is_empty()) else { return Ok(HashSet::new()) };
    Ok(conn
        .prepare_cached("SELECT DISTINCT r.agent_id FROM runs r JOIN missions m ON m.mission_id=r.mission_id WHERE m.project_id=? AND r.accepted=1")?
        .query_map([p], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?)
}

// --- route ---------------------------------------------------------------------------------------------------------
/// What `route` can fail with: a wait (`lanes.SlotWait`), a policy that left nobody (`routerpolicy.NoEligible`) or a database error.
#[derive(Debug)]
pub enum RouteError {
    SlotWait(String),
    NoEligible(String),
    Db(Error),
}

impl From<Error> for RouteError {
    fn from(e: Error) -> Self {
        RouteError::Db(e)
    }
}
impl From<rusqlite::Error> for RouteError {
    fn from(e: rusqlite::Error) -> Self {
        RouteError::Db(e.into())
    }
}
impl From<PolicyError> for RouteError {
    fn from(e: PolicyError) -> Self {
        match e {
            PolicyError::NoEligible(m) => RouteError::NoEligible(m),
            PolicyError::Db(e) => RouteError::Db(e),
        }
    }
}
impl From<RouteError> for Error {
    fn from(e: RouteError) -> Self {
        match e {
            RouteError::SlotWait(m) => Error::Value(m),
            RouteError::NoEligible(m) => Error::Policy(m),
            RouteError::Db(e) => e,
        }
    }
}
impl From<RouteError> for crate::lanes::LaneError {
    fn from(e: RouteError) -> Self {
        match e {
            RouteError::SlotWait(_) => crate::lanes::LaneError::SlotWait,
            other => crate::lanes::LaneError::Db(other.into()),
        }
    }
}
impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RouteError::SlotWait(m) | RouteError::NoEligible(m) => write!(f, "{m}"),
            RouteError::Db(e) => write!(f, "{e}"),
        }
    }
}

/// `(qualified candidates, pick, agents{agent_id: row}) -> agent_id to override with, or None` (`agentrouter::make_tiebreak`).
pub type TiebreakFn<'a> = dyn Fn(&[Value], &Value, &Map<String, Value>) -> Result<Option<String>> + 'a;

pub struct RouteOpts<'a> {
    /// `{run_id, agent_id, success}` of semantically similar verified past tasks
    pub similar: &'a [Value],
    pub project_id: Option<&'a str>,
    pub tiebreak: Option<&'a TiebreakFn<'a>>,
    /// agents at capacity
    pub busy: Option<&'a HashSet<String>>,
    pub enforce_policy: bool,
}

impl Default for RouteOpts<'_> {
    fn default() -> Self {
        RouteOpts { similar: &[], project_id: None, tiebreak: None, busy: None, enforce_policy: true }
    }
}

#[derive(Clone)]
struct Cand {
    agent_id: String,
    isolation: String,
    p_accept: f64,
    sample: f64,
    aa_speed: Option<f64>,
    speed_source: Option<&'static str>,
    tier: i64,
    coverage: i64,
    verified_runs: usize,
    similar_evidence: Vec<String>,
    local: bool,
    cost: CostVec,
    expected_cost: Option<f64>,
    econ: Option<Estimate>,
}

impl Cand {
    fn non_native(&self) -> bool {
        self.isolation != "native"
    }

    fn to_value(&self) -> Value {
        let cost: Map<String, Value> = self.cost.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let mut v = json!({"agent_id": self.agent_id, "isolation": self.isolation, "p_accept": self.p_accept, "sample": self.sample,
            "aa_speed": self.aa_speed, "speed_source": self.speed_source, "tier": self.tier, "coverage": self.coverage,
            "verified_runs": self.verified_runs, "similar_evidence": self.similar_evidence, "local": self.local, "cost": cost,
            "expected_cost": self.expected_cost});
        if let Some(e) = &self.econ {
            v["econ"] = e.to_value();
        }
        v
    }
}

fn fcmp(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

fn inf_or(x: Option<f64>) -> f64 {
    x.unwrap_or(f64::INFINITY)
}

/// The sort key of the active ranking (`rank` in Python).
enum Rank {
    /// high risk never explores: best mean merit, then known cost
    HighRisk,
    /// unknown cost is not a handicap here
    Thompson,
    /// the router/4 cost-first ranking (Thompson revoked)
    CostFirst,
    /// Sovereign blend: w * normalized expected cost (unknown = worst) + (1-w) * (1 - p_accept)
    Blend { w: f64, lo: f64, hi: f64 },
}

impl Rank {
    fn cmp(&self, a: &Cand, b: &Cand) -> Ordering {
        let tail = |a: &Cand, b: &Cand| a.tier.cmp(&b.tier).then(a.non_native().cmp(&b.non_native())).then_with(|| a.agent_id.cmp(&b.agent_id));
        match self {
            Rank::HighRisk => fcmp(b.p_accept, a.p_accept).then(fcmp(inf_or(a.expected_cost), inf_or(b.expected_cost))).then_with(|| tail(a, b)),
            Rank::Thompson => fcmp(b.sample, a.sample).then(fcmp(b.p_accept, a.p_accept)).then_with(|| tail(a, b)),
            Rank::CostFirst => fcmp(inf_or(a.expected_cost), inf_or(b.expected_cost)).then(fcmp(b.p_accept, a.p_accept)).then_with(|| tail(a, b)),
            Rank::Blend { w, lo, hi } => {
                let norm = |c: &Cand| match c.expected_cost {
                    None => 1.0,
                    Some(x) if hi > lo => (x - lo) / (hi - lo),
                    Some(_) => 0.0,
                };
                let key = |c: &Cand| w * norm(c) + (1.0 - w) * (1.0 - c.p_accept);
                fcmp(key(a), key(b)).then_with(|| tail(a, b))
            }
        }
    }
}

fn ordinal(n: usize) -> String {
    match n {
        1 => "1st".into(),
        2 => "2nd".into(),
        3 => "3rd".into(),
        n => format!("{n}th"),
    }
}

/// Python f-string of an optional float (`None` or repr).
fn fo(x: Option<f64>) -> String {
    x.map_or("None".into(), db::py_float_repr)
}

fn first_min_by<T>(items: impl IntoIterator<Item = T>, mut cmp: impl FnMut(&T, &T) -> Ordering) -> Option<T> {
    let mut best: Option<T> = None;
    for x in items {
        if best.as_ref().is_none_or(|b| cmp(&x, b) == Ordering::Less) {
            best = Some(x);
        }
    }
    best
}

static ROUTING_DECISION_SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../Intentocracy_base_schema/schemas/routing-decision.schema.json")).expect("embedded schema")
});

fn flag(cfg: &HashMap<String, Value>, key: &str) -> bool {
    cfg.get(key).map(truthy).unwrap_or(true)
}

/// Low-risk S implementation work only. Gates (eligibility, quality floor) already applied by the caller's ranking;
/// here expected cost per ACCEPTED outcome decides among candidates whose cost is actually known. Returns
/// (pick index, why, exploring) or None to leave the decision to the merit ranking.
fn economic(conn: &Connection, cands: &mut [Cand], near: &[usize], proven: bool, fp: &Value, pol: &Value) -> Result<Option<(usize, String, bool)>> {
    let weights = Weights::from_value(&pol["cost_weights"]).unwrap_or(Weights { input_fresh_tokens: 0.4, output_tokens: 0.8, cache_read_tokens: 0.05 });
    for &i in near {
        cands[i].econ = Some(economics::estimate(conn, &cands[i].agent_id, fp, &weights)?);
    }
    let ec = |i: usize| cands[i].econ.as_ref().unwrap();
    let q: Vec<usize> = near.iter().copied().filter(|i| cands[*i].p_accept >= QUALITY_FLOOR).collect();
    let qualified = if q.is_empty() { near.to_vec() } else { q };
    let mut known: Vec<usize> = qualified.iter().copied().filter(|i| ec(*i).expected_cost.is_some()).collect();
    known.sort_by(|a, b| {
        let (x, y) = (&cands[*a], &cands[*b]);
        ec(*a).expected_cost.cmp(&ec(*b).expected_cost).then(fcmp(y.p_accept, x.p_accept)).then(x.tier.cmp(&y.tier)).then_with(|| x.agent_id.cmp(&y.agent_id))
    });
    let incumbent = match known.first() {
        Some(i) => *i,
        None => {
            let mut best = qualified[0];
            for &i in &qualified[1..] {
                let (x, y) = (&cands[i], &cands[best]);
                let o = fcmp(x.p_accept, y.p_accept).then(y.tier.cmp(&x.tier)).then_with(|| x.agent_id.cmp(&y.agent_id));
                if o == Ordering::Greater {
                    best = i;
                }
            }
            best
        }
    };
    // bounded same-or-cheaper-tier exploration: competent, under-evidenced, not-yet-uneconomic candidates, and only when no
    // strong similar verified history already supports the incumbent. Same tier counts, otherwise a new agent at the
    // incumbent's tier could never gather evidence.
    let explorable: Vec<usize> = qualified.iter().copied()
        .filter(|i| (ec(*i).n as usize) < economics::MIN_N && cands[*i].tier <= cands[incumbent].tier && economics::uneconomic(ec(*i), Some(ec(incumbent))).is_none())
        .collect();
    if !explorable.is_empty() && !proven {
        let rate = pol.get("econ_exploration_rate").and_then(Value::as_f64).unwrap_or(ECON_EXPLORATION_RATE);
        if exploration_share(conn, pol["exploration_window"].as_i64().unwrap_or(20))? < rate {
            let pick = first_min_by(explorable.iter().copied(), |a, b| ec(*a).n.cmp(&ec(*b).n).then(cands[*a].tier.cmp(&cands[*b].tier)).then_with(|| cands[*a].agent_id.cmp(&cands[*b].agent_id))).unwrap();
            let why = format!("cheap-tier exploration: tier {} <= incumbent tier {}, {} verified attempts in context ({}), low-risk S work",
                              cands[pick].tier, cands[incumbent].tier, ec(pick).n, ec(pick).level);
            return Ok(Some((pick, why, true)));
        }
    }
    if let Some(&pick) = known.first() {
        // candidates without cost evidence are not ranked at all; they can only be reached by exploration
        let e = ec(pick);
        let vs = match known.get(1) {
            Some(n) => format!(" vs next {} {}", cands[*n].agent_id, ec(*n).expected_cost.unwrap()),
            None => "; only candidate with cost evidence".into(),
        };
        let why = format!("economic: expected cost per accepted outcome {} (p {}, n {} at {})", e.expected_cost.unwrap(), db::py_float_repr(e.p), e.n, e.level) + &vs;
        return Ok(Some((pick, why, false)));
    }
    Ok(None)
}

/// Default ranking is Thompson sampling: each qualified candidate draws from its Beta merit (AA prior + verified
/// evidence), scaled by AA output speed; the draw is seeded by task_id, so a decision is reproducible but repeated tasks
/// spread over comparable agents instead of always crowning the same one. Proven agents still win most draws.
/// `opts.busy`: agents at capacity. If the pick is busy the next-best eligible agent with a free slot is chosen instead
/// (never counted as exploration). `excluded` is the caller's exclusion map: category policy adds to it, like Python.
pub fn route(conn: &Connection, pt: &PriorTable, task_id: &str, fp: &Value, candidates: &[Value], excluded: &mut Map<String, Value>,
             o: &RouteOpts) -> std::result::Result<Value, RouteError> {
    let t0 = Instant::now();
    let r = route_inner(conn, pt, task_id, fp, candidates, excluded, o);
    let fell_back = match &r {
        Ok((_, fb)) => *fb,
        Err(RouteError::SlotWait(_)) => true,
        Err(_) => false,
    };
    STATS.record(t0.elapsed(), fell_back);
    r.map(|(d, _)| d)
}

fn route_inner(conn: &Connection, pt: &PriorTable, task_id: &str, fp: &Value, candidates: &[Value], excluded: &mut Map<String, Value>,
               o: &RouteOpts) -> std::result::Result<(Value, bool), RouteError> {
    let bucket = fp["bucket"].as_str().ok_or_else(|| Error::KeyNotFound("bucket".into()))?;
    let risk = fp["risk"].as_str();
    let cfg = db::get_configs(conn, &["router.policy", routerpolicy::KEY, "router.thompson", "router.economic", "router.economic_shadow"])?;
    let op = routerpolicy::merge(cfg.get(routerpolicy::KEY));
    let kept;
    let candidates: &[Value] = if o.enforce_policy {
        // hard category filter before ANY scoring (Thompson, economic, exploration, pin all see only the survivors)
        kept = routerpolicy::category_filter_with(&op, bucket, candidates, Some(excluded))?;
        &kept
    } else {
        candidates
    };
    if candidates.is_empty() {
        return Err(Error::Value("max() iterable argument is empty".into()).into());
    }
    let pol = routerpolicy::apply_with(&op, &policy_from(cfg.get("router.policy"))); // Sovereign overrides steer the choice; they never widen eligibility
    let mut sim_by_agent: HashMap<&str, HashMap<String, bool>> = HashMap::new();
    for s in o.similar {
        sim_by_agent.entry(str_of(s, "agent_id")).or_default().insert(str_of(s, "run_id").to_string(), truthy(&s["success"]));
    }
    let local = local_agents(conn, o.project_id)?;
    let mut rng = PyRandom::seeded(task_id);
    let ids: Vec<&str> = candidates.iter().map(|a| str_of(a, "agent_id")).collect();
    let measured = if ids.iter().any(|a| pt.speed(a).is_none()) { measured_speeds(conn, bucket)? } else { HashMap::new() };
    let rows = eval_rows(conn, &ids)?;
    let weights = weights_of(&pol);
    let mut costs = cost_vectors(conn, &ids, bucket, &weights)?;
    let ew = &pol["evidence_weights"];
    let half_life = pol["evidence_half_life_days"].as_f64().filter(|h| *h != 0.0);
    let no_sim = HashMap::new();
    let no_rows = vec![];
    let mut cands: Vec<Cand> = Vec::with_capacity(candidates.len());
    for a in candidates {
        let id = str_of(a, "agent_id");
        let agent_rows = rows.get(id).unwrap_or(&no_rows);
        let m = merit_of(pt, id, bucket, risk, agent_rows, sim_by_agent.get(id).unwrap_or(&no_sim), ew, half_life);
        let (mut sp, mut src) = (pt.speed(id), Some("AA"));
        if sp.is_none() {
            sp = measured.get(id).copied();
            src = Some("measured");
        }
        let draw = rng.betavariate(m.a, m.b);
        cands.push(Cand {
            agent_id: id.to_string(),
            isolation: a["isolation"].as_str().unwrap_or("worktree").to_string(),
            p_accept: round_to(m.p, 4),
            sample: round_to(draw * (1.0 - SPEED_WEIGHT * (1.0 - sp.unwrap_or(0.5))), 4),
            aa_speed: sp.map(|s| round_to(s, 3)),
            speed_source: sp.and(src),
            tier: tier_of(a),
            coverage: agent_rows.len() as i64,
            verified_runs: m.exact,
            similar_evidence: m.similar,
            local: local.contains(id),
            cost: costs.remove(id).unwrap_or_else(|| weights.iter().map(|(d, _)| (d.clone(), None)).collect()),
            expected_cost: None,
            econ: None,
        });
    }
    let eco_rows: Vec<EcoRow> = cands.iter().map(|c| EcoRow { id: &c.agent_id, p_accept: c.p_accept, cost: &c.cost }).collect();
    let scores = economic_scores_of(&eco_rows, &weights);
    let disc = pol["locality_discount"].as_f64().unwrap_or(0.9);
    for (c, s) in cands.iter_mut().zip(scores) {
        c.expected_cost = s.map(|s| round_to(s * if c.local { disc } else { 1.0 }, 4));
    }

    let busy = o.busy.filter(|b| !b.is_empty());
    let top = cands.iter().map(|c| c.p_accept).fold(f64::NEG_INFINITY, f64::max);
    let near: Vec<usize> = (0..cands.len()).filter(|i| cands[*i].p_accept >= top - EXPLORE_GAP).collect(); // bounded gap: the bottom of the board is never sampled
    let slot_wait = || RouteError::SlotWait(format!("every leader within {} p_accept of the best is busy", db::py_float_repr(EXPLORE_GAP)));
    if let Some(busy) = busy {
        if near.iter().all(|i| busy.contains(&cands[*i].agent_id)) {
            // decide to wait before any tie-break call or decision row
            let (pin_id, locked) = routerpolicy::pin_for(&pol, bucket);
            let usable = locked && pin_id.as_ref().is_some_and(|p| !busy.contains(p) && cands.iter().any(|c| &c.agent_id == p));
            if !usable {
                return Err(slot_wait());
            }
        }
    }
    // frontier tier is an escalation path, never an exploration target
    let under: Vec<usize> = near.iter().copied().filter(|i| cands[*i].verified_runs < MIN_SAMPLES && cands[*i].tier < FRONTIER_TIER && cands[*i].similar_evidence.is_empty()).collect();
    let proven: Vec<usize> = (0..cands.len())
        .filter(|i| cands[*i].similar_evidence.iter().any(|r| sim_by_agent.get(cands[*i].agent_id.as_str()).and_then(|m| m.get(r)).copied().unwrap_or(false)))
        .collect();
    let in_scope = flag(&cfg, "router.economic") && risk == Some("low") && economics::size(fp) == "S" && fp.get("mutates").is_some_and(truthy);
    let mut exploration = risk == Some("low") && !in_scope && !under.is_empty() && proven.is_empty()
        && exploration_share(conn, pol["exploration_window"].as_i64().unwrap_or(20))? < pol["exploration_rate"].as_f64().unwrap_or(0.35);
    let q: Vec<usize> = near.iter().copied().filter(|i| cands[*i].p_accept >= QUALITY_FLOOR).collect();
    let qualified = if q.is_empty() { near.clone() } else { q };
    let w = pol["cost_weight"].as_f64();
    let thompson = flag(&cfg, "router.thompson");
    let rank = if let Some(w) = w {
        let known: Vec<f64> = qualified.iter().filter_map(|i| cands[*i].expected_cost).collect();
        let (lo, hi) = if known.is_empty() { (0.0, 0.0) } else { (known.iter().copied().fold(f64::INFINITY, f64::min), known.iter().copied().fold(f64::NEG_INFINITY, f64::max)) };
        Rank::Blend { w, lo, hi }
    } else if thompson && risk == Some("high") {
        Rank::HighRisk
    } else if thompson {
        Rank::Thompson
    } else {
        Rank::CostFirst
    };
    let econ = if in_scope { economic(conn, &mut cands, &near, !proven.is_empty(), fp, &pol)? } else { None };
    let mut tie_note = String::new();
    let (mut pick, mut why): (usize, String);
    if let Some((p, wy, expl)) = econ {
        (pick, why, exploration) = (p, wy, expl);
    } else if exploration {
        // coverage debt first: the agent with the least evidence anywhere gets the opportunity
        pick = first_min_by(under.iter().copied(), |a, b| {
            let (x, y) = (&cands[*a], &cands[*b]);
            x.verified_runs.cmp(&y.verified_runs).then(x.coverage.cmp(&y.coverage)).then(x.tier.cmp(&y.tier)).then(x.non_native().cmp(&y.non_native())).then_with(|| x.agent_id.cmp(&y.agent_id))
        }).unwrap();
        why = format!("exploration: {} verified {bucket} runs < {MIN_SAMPLES} on low-risk work", cands[pick].verified_runs);
    } else {
        // a semantically similar task this agent already passed under verification is exploited, not re-sampled
        let from_proven: Vec<usize> = qualified.iter().copied().filter(|i| proven.contains(i)).collect();
        let pool = if from_proven.is_empty() { &qualified } else { &from_proven };
        pick = first_min_by(pool.iter().copied(), |a, b| rank.cmp(&cands[*a], &cands[*b])).unwrap();
        if let Some(tb) = o.tiebreak {
            let qv: Vec<Value> = qualified.iter().map(|i| cands[*i].to_value()).collect();
            let agents: Map<String, Value> = candidates.iter().map(|a| (str_of(a, "agent_id").to_string(), a.clone())).collect();
            if let Some(swap) = tb(&qv, &cands[pick].to_value(), &agents)? {
                if swap != cands[pick].agent_id {
                    // the decision model's choice (agentrouter: pool or tied scope)
                    if let Some(i) = qualified.iter().copied().find(|i| cands[*i].agent_id == swap) {
                        tie_note = format!("; decision model chose it over the ranker's {}", cands[pick].agent_id);
                        pick = i;
                    }
                }
            }
        }
        let p = &cands[pick];
        let basis = if w.is_some() {
            format!("Sovereign cost blend, expected cost {}", fo(p.expected_cost))
        } else if !thompson {
            format!("cost-first (Thompson off), expected cost {}", fo(p.expected_cost))
        } else if risk == Some("high") {
            "high risk: best mean merit, no sampling".into()
        } else {
            format!("Thompson draw {} best of {} qualified", db::py_float_repr(p.sample), qualified.len())
                + &p.aa_speed.map_or(String::new(), |s| format!(" ({} speed {})", p.speed_source.unwrap_or(""), db::py_float_repr(s)))
        };
        why = format!("p_accept {} ({} {bucket} runs", db::py_float_repr(p.p_accept), p.verified_runs);
        if !p.similar_evidence.is_empty() {
            why += &format!(", similar verified tasks {}", p.similar_evidence.iter().take(2).cloned().collect::<Vec<_>>().join(", "));
        }
        why += &format!("); {basis}");
    }
    let mut fell_back = false;
    let (mut pin, locked) = routerpolicy::pin_for(&pol, bucket);
    if let Some(pn) = pin.clone() {
        // a pin can only choose among candidates that already passed every gate
        if let Some(pc) = cands.iter().position(|c| c.agent_id == pn) {
            if !locked && cands[pc].p_accept < top - routerpolicy::PIN_GAP {
                // stale pin: surfaced, not silently used
                why += &format!("; stale pin {pn} ignored: p_accept {} trails the best {} by more than {} (add {bucket} to locked_pins to force it)",
                                db::py_float_repr(cands[pc].p_accept), db::py_float_repr(top), db::py_float_repr(routerpolicy::PIN_GAP));
                pin = None;
                fell_back = true;
            } else {
                pick = pc;
                exploration = false;
                tie_note.clear();
                why = format!("pinned by Sovereign policy for {bucket} (p_accept {}, cost tier {})", db::py_float_repr(cands[pc].p_accept), cands[pc].tier);
            }
        } else {
            let reason = excluded.get(&pn).map(py_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "not eligible (unhealthy, missing permission/role, or breaker tripped)".into());
            why += &format!("; pin {pn} ignored: {reason}");
            fell_back = true;
        }
    }
    if let Some(busy) = busy.filter(|b| b.contains(&cands[pick].agent_id)) {
        // busy-aware fallback: next-best ELIGIBLE agent with a free slot, only among the leaders (same EXPLORE_GAP band as
        // sampling): a busy board never hands work to its bottom; if every leader is busy the job waits for a slot instead
        let mut inq: Vec<usize> = near.iter().copied().filter(|i| qualified.contains(i)).collect();
        let mut outq: Vec<usize> = near.iter().copied().filter(|i| !qualified.contains(i)).collect();
        inq.sort_by(|a, b| rank.cmp(&cands[*a], &cands[*b]));
        outq.sort_by(|a, b| rank.cmp(&cands[*a], &cands[*b]));
        let order: Vec<usize> = std::iter::once(pick).chain(inq.into_iter().chain(outq).filter(|c| *c != pick)).collect();
        let Some(pos) = order.iter().position(|i| !busy.contains(&cands[*i].agent_id)) else { return Err(slot_wait()) };
        let nxt = order[pos];
        let kind = if pin.as_deref() == Some(cands[pick].agent_id.as_str()) { "pinned agent" } else { "best" };
        why = format!("{kind} {} busy -> chose {} ({}); p_accept {}", cands[pick].agent_id, cands[nxt].agent_id, ordinal(pos + 1), db::py_float_repr(cands[nxt].p_accept));
        (pick, exploration) = (nxt, false);
        tie_note.clear();
        fell_back = true;
    }
    if let (Some(cw), None) = (pol.get("cost_weight").filter(|v| !v.is_null()), &pin) {
        why += &format!("; Sovereign cost_weight {}", py_str(cw));
    }
    if cands[pick].local {
        why += "; warm on this project";
    }
    why += &tie_note;
    why += &format!("; {} isolation; {} eligible", cands[pick].isolation, cands.len());
    if !excluded.is_empty() {
        why += &format!(", {} excluded", excluded.len());
    }

    let shadow_on = flag(&cfg, "router.economic_shadow") && risk == Some("medium") && fp.get("mutates").is_some_and(truthy);
    let shadow = if !in_scope && shadow_on {
        // recorded only; the pick above is final
        let w = Weights::from_value(&pol["cost_weights"]).unwrap_or(Weights { input_fresh_tokens: 0.4, output_tokens: 0.8, cache_read_tokens: 0.05 });
        let vals: Vec<Value> = cands.iter().map(Cand::to_value).collect();
        Some(economics::shadow_pick(conn, &vals, fp, &w, QUALITY_FLOOR, &cands[pick].agent_id)?)
    } else {
        None
    };

    let p = &cands[pick];
    let cand_values: Vec<Value> = cands.iter().map(Cand::to_value).collect();
    let mut decision = json!({
        "routing_id": db::new_id("rte"), "task_id": task_id, "selected_agent_id": p.agent_id, "shadow_agent_id": null,
        "exploration": exploration, "task_fingerprint": fp, "candidates": cand_values,
        "rationale": format!("{}: {why}", p.agent_id), "estimated_total_cost": p.expected_cost, "estimated_acceptance_probability": p.p_accept,
    });
    mandate::validate_with(&decision, &ROUTING_DECISION_SCHEMA)?;
    let mut stored = decision["candidates"].as_array().cloned().unwrap_or_default();
    stored.push(json!({"excluded": excluded}));
    if let Some(s) = &shadow {
        stored.push(json!({"econ_shadow": s}));
    }
    conn.prepare_cached(
        "INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, shadow_agent_id, exploration, fingerprint,
           candidates, rationale, estimated_total_cost, estimated_acceptance_probability, policy_version, created_at)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?)")?
        .execute(rusqlite::params![
            decision["routing_id"].as_str(), task_id, p.agent_id, None::<String>, exploration as i64, db::dumps(fp), db::dumps(&Value::Array(stored)),
            decision["rationale"].as_str(), p.expected_cost, p.p_accept, POLICY_VERSION, db::now()])?;
    decision["isolation"] = json!(p.isolation);
    Ok((decision, fell_back))
}

/// Task-specific standings: no global winner exists.
pub fn leaderboard(conn: &Connection, pt: &PriorTable, bucket: Option<&str>) -> Result<Vec<Value>> {
    let mut st = conn.prepare_cached(
        "SELECT t.bucket, r.agent_id,
                SUM(CASE WHEN e.counts_for_merit=1 THEN 1 ELSE 0 END) AS samples,
                SUM(CASE WHEN e.counts_for_merit=1 AND e.passed=1 THEN 1 ELSE 0 END) AS wins,
                COUNT(DISTINCT r.run_id) AS runs,
                COUNT(DISTINCT CASE WHEN r.accepted=1 THEN r.run_id END) AS accepted,
                AVG(json_extract(r.cost, '$.wall_time_s')) AS wall_s,
                AVG(json_extract(r.cost, '$.total_tokens')) AS tokens
         FROM runs r JOIN tasks t ON t.task_id=r.task_id LEFT JOIN evaluations e ON e.run_id=r.run_id
         WHERE r.ended_at IS NOT NULL AND (? IS NULL OR t.bucket=?)
         GROUP BY t.bucket, r.agent_id")?;
    type Row = (String, String, i64, i64, i64, i64, Option<f64>, Option<f64>);
    let rows: Vec<Row> = st
        .query_map(rusqlite::params![bucket, bucket], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get::<_, Option<i64>>(3)?.unwrap_or(0), r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut out: Vec<(String, f64, f64, Value)> = rows
        .into_iter()
        .map(|(b, agent, samples, wins, runs, accepted, wall, tokens)| {
            let p0 = prior_for(pt, &agent, Some(&b));
            let (a, be) = (p0.0 + wins as f64, p0.1 + (samples - wins) as f64);
            let p = round_to(a / (a + be), 3);
            let wall_r = wall.map(|w| round_to(w, 1));
            let key_wall = wall_r.filter(|w| *w != 0.0).unwrap_or(1e9);
            let row = json!({"bucket": b, "agent_id": agent, "p_accept": p, "verified_samples": samples, "wins": wins, "runs": runs, "accepted": accepted,
                             "mean_wall_s": wall_r, "mean_tokens": tokens.map(|t| t as i64)});
            (b, p, key_wall, row)
        })
        .collect();
    out.sort_by(|x, y| x.0.cmp(&y.0).then(fcmp(y.1, x.1)).then(fcmp(x.2, y.2)));
    Ok(out.into_iter().map(|x| x.3).collect())
}

/// A compiled workflow's agent, still eligible, reused without recomputing the routing.
pub fn route_cached(conn: &Connection, pt: &PriorTable, task_id: &str, fp: &Value, candidate: &Value, wf: &Value) -> Result<Value> {
    let (al, be, n) = merit(conn, pt, str_of(candidate, "agent_id"), str_of(fp, "bucket"))?;
    let p = round_to(al / (al + be), 4);
    let sig: String = str_of(wf, "signature").chars().take(10).collect();
    let mut decision = json!({
        "routing_id": db::new_id("rte"), "task_id": task_id, "selected_agent_id": candidate["agent_id"], "shadow_agent_id": null, "exploration": false,
        "task_fingerprint": fp, "candidates": [{"agent_id": candidate["agent_id"], "p_accept": p, "verified_runs": n}],
        "rationale": format!("{}: workflow cache hit {sig} ({} verified successes, similarity {}); {} isolation", str_of(candidate, "agent_id"),
                             py_str(&wf["successes"]), py_str(&wf["similarity"]), str_of(candidate, "isolation")),
        "estimated_total_cost": null, "estimated_acceptance_probability": p,
    });
    mandate::validate_with(&decision, &ROUTING_DECISION_SCHEMA)?;
    conn.prepare_cached(
        "INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, fingerprint, candidates,
           rationale, estimated_acceptance_probability, policy_version, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)")?
        .execute(rusqlite::params![decision["routing_id"].as_str(), task_id, str_of(candidate, "agent_id"), 0, db::dumps(fp), db::dumps(&decision["candidates"]),
                                   decision["rationale"].as_str(), p, format!("{POLICY_VERSION}+workflow"), db::now()])?;
    decision["isolation"] = candidate["isolation"].clone();
    Ok(decision)
}

/// Router health for the daemon's health payload: decision volume and mix, in-process latency, flags, current leaders.
/// `board` = `leaderboard` rows (the caller already has them for `routerpolicy`).
pub fn status(conn: &Connection, board: &[Value]) -> Result<Value> {
    let (total, explored, last): (i64, i64, Option<String>) = conn
        .prepare_cached("SELECT count(*), COALESCE(sum(exploration),0), max(created_at) FROM routing_decisions")?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let mut by = Map::new();
    let mut st = conn.prepare_cached("SELECT policy_version, count(*) FROM routing_decisions GROUP BY policy_version")?;
    for r in st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, i64>(1)?)))? {
        let (v, n) = r?;
        by.insert(v, json!(n));
    }
    let cfg = db::get_configs(conn, &["router.thompson", "router.economic", "router.economic_shadow"])?;
    let mut leaders = Map::new();
    for r in board {
        let b = str_of(r, "bucket");
        if !leaders.contains_key(b) {
            leaders.insert(b.to_string(), json!({"agent_id": r["agent_id"], "p_accept": r["p_accept"]}));
        }
    }
    Ok(json!({"policy_version": POLICY_VERSION, "decisions": total, "explored": explored, "last_decision_at": last, "by_policy_version": by,
              "live": STATS.snapshot(), "flags": {"thompson": flag(&cfg, "router.thompson"), "economic": flag(&cfg, "router.economic"),
                                                  "economic_shadow": flag(&cfg, "router.economic_shadow")},
              "board": {"cells": board.len(), "leaders": leaders},
              "breaker": {"open_circuits": crate::routerstats::open_circuits(conn)?}}))
}
