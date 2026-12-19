//! Sovereign-editable routing policy + the router's mechanism catalogue (port of routerpolicy.py;
//! GET /router/overview, POST /router/policy).
//!
//! Stored as one versioned config key (`router.operator_policy`), so every change is reversible and also an event. The
//! policy can only STEER choices among agents that already passed the constitutional, permission, health and breaker
//! gates; it never widens eligibility.
//!
//! Decision path (U5): `router.route` (U6) reads the policy ONCE per route (`get`, or the short-TTL `PolicyCache`) and
//! hands that snapshot to the `*_with` variants (`apply_with`, `drop_excluded_with`, `category_filter_with`,
//! `pin_for`), so a route costs one config query instead of one per helper. The `conn`-taking functions below keep the
//! Python signatures and read the policy themselves.
use crate::db;
use crate::error::{Error, Result};
use crate::ollaya;
use crate::plane;
use crate::registry;
use crate::routerstats::Stats;
use crate::security::truthy;
use crate::util::{py_repr, py_repr_list, py_str};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const KEY: &str = "router.operator_policy";
/// a (soft) pin whose p_accept trails the best eligible candidate by more than this is stale and ignored
pub const PIN_GAP: f64 = 0.15;
/// Decision counters of the policy layer (routes that consulted it; `fallbacks` = category filters that emptied the pool).
pub static STATS: Stats = Stats::new();

/// The one task type -> broad category table. Order is display order.
pub const CATEGORIES: [(&str, &str, &[&str]); 6] = [
    ("coding", "Coding", &["code_repo_change", "code_small_edit", "debugging", "testing", "devops", "code_review", "implementation"]),
    ("architecture", "Architecture", &["architecture", "planning"]),
    ("research", "Research", &["research", "extraction", "data_analysis"]),
    ("writing", "Writing", &["writing"]),
    ("security", "Security", &["authorized_reverse_engineering"]),
    ("reasoning", "Intelligence / reasoning", &["other", "verification"]),
];
pub const FAMILIES: [(&str, &str); 4] = [("claude", "Claude"), ("codex", "Codex"), ("opencode", "OpenCode"), ("agy", "Antigravity")];

pub fn defaults() -> Map<String, Value> {
    let Value::Object(m) = json!({"pinned": {}, "excluded_agents": [], "exploration_rate": null, "cost_weight": null,
                                  "category_exclusions": {}, "category_pins": {}, "locked_pins": []}) else { unreachable!() };
    m
}

/// `NoEligible` (the policy removed every candidate; carries the human reason) or a database error.
#[derive(Debug)]
pub enum PolicyError {
    NoEligible(String),
    Db(Error),
}

impl From<Error> for PolicyError {
    fn from(e: Error) -> Self {
        PolicyError::Db(e)
    }
}

impl From<PolicyError> for Error {
    fn from(e: PolicyError) -> Self {
        match e {
            PolicyError::NoEligible(m) => Error::Policy(m),
            PolicyError::Db(e) => e,
        }
    }
}

pub fn category_of(bucket: &str) -> &'static str {
    CATEGORIES.iter().find(|(_, _, tt)| tt.contains(&bucket)).map_or("reasoning", |(c, _, _)| c)
}

pub fn family_of(agent_id: &str) -> &str {
    agent_id.split(':').next().unwrap_or(agent_id)
}

fn is_bucket(x: &str) -> bool {
    ollaya::BUCKETS.iter().any(|(b, _)| *b == x)
}
fn bucket_names() -> Vec<&'static str> {
    let mut v: Vec<&str> = ollaya::BUCKETS.iter().map(|(b, _)| *b).collect();
    v.sort();
    v
}
fn category_ids() -> Vec<&'static str> {
    let mut v: Vec<&str> = CATEGORIES.iter().map(|(c, _, _)| *c).collect();
    v.sort();
    v
}
fn is_category(x: &str) -> bool {
    CATEGORIES.iter().any(|(c, _, _)| *c == x)
}

fn check_cat(name: &str, v: &Value) -> Result<()> {
    let Some(m) = v.as_object() else {
        return Err(Error::Value(format!("{name} must be an object {{category: ...}}")));
    };
    let bad: Vec<&String> = m.keys().filter(|c| !is_category(c)).collect();
    if !bad.is_empty() {
        return Err(Error::Value(format!("unknown category {}; known: {}", py_repr_list(&bad), py_repr_list(&category_ids()))));
    }
    Ok(())
}

/// The stored policy over the defaults (`{**DEFAULTS, **stored}`), as one object.
pub fn merge(stored: Option<&Value>) -> Value {
    let mut out = defaults();
    if let Some(Value::Object(m)) = stored.filter(|v| truthy(v)) {
        out.extend(m.clone());
    }
    Value::Object(out)
}

pub fn get(conn: &Connection) -> Result<Value> {
    Ok(merge(db::get_config(conn, KEY)?.as_ref()))
}

/// Short-TTL snapshot of the policy for a hot routing path: one config query per `ttl` instead of one per route.
/// `set_policy` through `set_policy_cached` invalidates it; policy edits made behind its back (another process) are
/// visible after at most `ttl`.
pub struct PolicyCache {
    ttl: Duration,
    slot: Mutex<Option<(Instant, Value)>>,
}

impl PolicyCache {
    pub fn new(ttl: Duration) -> PolicyCache {
        PolicyCache { ttl, slot: Mutex::new(None) }
    }

    pub fn get(&self, conn: &Connection) -> Result<Value> {
        let mut s = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = s.as_ref() {
            if at.elapsed() < self.ttl {
                return Ok(v.clone());
            }
        }
        let v = get(conn)?;
        *s = Some((Instant::now(), v.clone()));
        Ok(v)
    }

    pub fn invalidate(&self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn set_policy_cached(&self, conn: &Connection, body: &Value) -> Result<Value> {
        let out = set_policy(conn, body);
        self.invalidate();
        out
    }
}

fn str_list(v: &Value) -> Option<Vec<&str>> {
    v.as_array()?.iter().map(Value::as_str).collect()
}

/// Returns the normalized subset to merge; `Error::Value` carries the clear message.
pub fn validate(conn: &Connection, body: &Value) -> Result<Map<String, Value>> {
    let empty = Map::new();
    let body = body.as_object().unwrap_or(&empty);
    let defs = defaults();
    let unknown: Vec<&String> = body.keys().filter(|k| !defs.contains_key(*k)).collect();
    if !unknown.is_empty() {
        let mut allowed: Vec<&String> = defs.keys().collect();
        allowed.sort();
        return Err(Error::Value(format!("unknown field(s): {}; allowed: {}", py_repr_list(&unknown), py_repr_list(&allowed))));
    }
    let agents: BTreeSet<String> = registry::all_agents(conn)?.iter().filter_map(|a| a["agent_id"].as_str().map(String::from)).collect();
    let mut out = Map::new();
    if let Some(p) = body.get("pinned") {
        let Some(p) = p.as_object() else { return Err(Error::Value("pinned must be an object {bucket: agent_id}".into())) };
        for (b, a) in p {
            if !is_bucket(b) {
                return Err(Error::Value(format!("unknown bucket {}; known: {}", py_repr(&json!(b)), py_repr_list(&bucket_names()))));
            }
            if !a.as_str().is_some_and(|a| agents.contains(a)) {
                return Err(Error::Value(format!("unknown agent {} pinned for bucket {}", py_repr(a), py_repr(&json!(b)))));
            }
        }
        out.insert("pinned".into(), Value::Object(p.clone()));
    }
    if let Some(e) = body.get("excluded_agents") {
        let Some(list) = str_list(e) else { return Err(Error::Value("excluded_agents must be a list of agent ids".into())) };
        let bad: Vec<&&str> = list.iter().filter(|x| !agents.contains(**x)).collect();
        if !bad.is_empty() {
            return Err(Error::Value(format!("unknown agent(s) in excluded_agents: {}", py_repr_list(&bad))));
        }
        out.insert("excluded_agents".into(), json!(list.into_iter().collect::<BTreeSet<_>>()));
    }
    if let Some(ce) = body.get("category_exclusions") {
        check_cat("category_exclusions", ce)?;
        let mut norm = Map::new();
        for (c, v) in ce.as_object().unwrap() {
            let shape = || Error::Value(format!("category_exclusions[{}] must be {{families: [...], agents: [...]}}", py_repr(&json!(c))));
            let Some(vm) = v.as_object().filter(|m| m.keys().all(|k| k == "families" || k == "agents")) else { return Err(shape()) };
            let get_list = |k: &str| -> Option<Vec<&str>> { match vm.get(k).filter(|x| truthy(x)) { None => Some(vec![]), Some(x) => str_list(x) } };
            let (Some(fam), Some(ag)) = (get_list("families"), get_list("agents")) else {
                return Err(Error::Value(format!("category_exclusions[{}]: families/agents must be lists of strings", py_repr(&json!(c)))));
            };
            let bad: Vec<&&str> = fam.iter().filter(|f| !FAMILIES.iter().any(|(id, _)| id == *f)).collect();
            if !bad.is_empty() {
                let known: Vec<&str> = { let mut k: Vec<&str> = FAMILIES.iter().map(|(i, _)| *i).collect(); k.sort(); k };
                return Err(Error::Value(format!("unknown family {}; known: {}", py_repr_list(&bad), py_repr_list(&known))));
            }
            let bad: Vec<&&str> = ag.iter().filter(|x| !agents.contains(**x)).collect();
            if !bad.is_empty() {
                return Err(Error::Value(format!("unknown agent(s) in category_exclusions[{}]: {}", py_repr(&json!(c)), py_repr_list(&bad))));
            }
            if !fam.is_empty() || !ag.is_empty() {
                norm.insert(c.clone(), json!({"families": fam.into_iter().collect::<BTreeSet<_>>(), "agents": ag.into_iter().collect::<BTreeSet<_>>()}));
            }
        }
        out.insert("category_exclusions".into(), Value::Object(norm));
    }
    if let Some(cp) = body.get("category_pins") {
        check_cat("category_pins", cp)?;
        for (c, a) in cp.as_object().unwrap() {
            if !a.as_str().is_some_and(|a| agents.contains(a)) {
                return Err(Error::Value(format!("unknown agent {} pinned for category {}", py_repr(a), py_repr(&json!(c)))));
            }
        }
        out.insert("category_pins".into(), cp.clone());
    }
    if let Some(lp) = body.get("locked_pins") {
        let ok = lp.as_array().filter(|l| l.iter().all(|x| x.as_str().is_some_and(|x| is_bucket(x) || is_category(x))));
        let Some(l) = ok else {
            return Err(Error::Value("locked_pins must be a list of bucket or category ids (a locked pin is used even when its merit is low)".into()));
        };
        out.insert("locked_pins".into(), json!(l.iter().filter_map(Value::as_str).collect::<BTreeSet<_>>()));
    }
    for (k, lo, hi) in [("exploration_rate", 0.0, 0.5), ("cost_weight", 0.0, 1.0)] {
        if let Some(v) = body.get(k) {
            let ok = v.is_null() || v.as_f64().is_some_and(|f| lo <= f && f <= hi);
            if !ok {
                return Err(Error::Value(format!("{k} must be a number in [{}, {}] or null", py_str(&json!(lo)), py_str(&json!(hi)))));
            }
            out.insert(k.into(), v.clone());
        }
    }
    Ok(out)
}

pub fn set_policy(conn: &Connection, body: &Value) -> Result<Value> {
    let change = validate(conn, body)?;
    let before = get(conn)?;
    let mut after = before.clone();
    after.as_object_mut().unwrap().extend(change);
    db::set_config(conn, KEY, &after, "set by the Sovereign", "active")?;
    db::record_event(conn, "router.policy_changed", Some(&json!({"before": before, "after": after})), &db::EventRefs::default(), true)?;
    Ok(after)
}

/// Router weights with the operator's overrides (`op` = a `get`/cache snapshot); also carries the pins for route().
pub fn apply_with(op: &Value, pol: &Value) -> Value {
    let mut out = pol.as_object().cloned().unwrap_or_default();
    for k in ["pinned", "category_pins", "locked_pins"] {
        out.insert(k.into(), op[k].clone());
    }
    if !op["exploration_rate"].is_null() {
        out.insert("exploration_rate".into(), op["exploration_rate"].clone());
        out.insert("econ_exploration_rate".into(), op["exploration_rate"].clone());
    }
    out.insert("cost_weight".into(), op["cost_weight"].clone());
    Value::Object(out)
}

pub fn apply(conn: &Connection, pol: &Value) -> Result<Value> {
    Ok(apply_with(&get(conn)?, pol))
}

/// Operator exclusions, applied after the safety gates (they can only remove candidates).
pub fn drop_excluded_with(op: &Value, candidates: &[Value], excluded: &mut Map<String, Value>) -> Vec<Value> {
    let ex: BTreeSet<&str> = op["excluded_agents"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    for c in candidates {
        let id = c["agent_id"].as_str().unwrap_or("");
        if ex.contains(id) {
            excluded.insert(id.to_string(), json!("excluded by Sovereign routing policy"));
        }
    }
    candidates.iter().filter(|c| !ex.contains(c["agent_id"].as_str().unwrap_or(""))).cloned().collect()
}

pub fn drop_excluded(conn: &Connection, candidates: &[Value], excluded: &mut Map<String, Value>) -> Result<Vec<Value>> {
    Ok(drop_excluded_with(&get(conn)?, candidates, excluded))
}

/// Hard filter, before any scoring: per-category family/agent exclusions. `NoEligible` with the reason if nothing is left.
pub fn category_filter_with(op: &Value, bucket: &str, candidates: &[Value], mut excluded: Option<&mut Map<String, Value>>)
                            -> std::result::Result<Vec<Value>, PolicyError> {
    let cat = category_of(bucket);
    let ce = op["category_exclusions"].get(cat).filter(|v| truthy(v)).cloned().unwrap_or_else(|| json!({}));
    let set = |k: &str| -> BTreeSet<String> { ce.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default() };
    let (fam, ag) = (set("families"), set("agents"));
    let mut keep = vec![];
    for c in candidates {
        let id = c["agent_id"].as_str().unwrap_or("");
        if ag.contains(id) || fam.contains(family_of(id)) {
            if let Some(ex) = excluded.as_deref_mut() {
                ex.insert(id.to_string(), json!(format!("excluded for {cat} tasks by Sovereign category policy")));
            }
        } else {
            keep.push(c.clone());
        }
    }
    if !candidates.is_empty() && keep.is_empty() {
        STATS.record(Duration::ZERO, true);
        return Err(PolicyError::NoEligible(format!(
            "every eligible agent is excluded for {cat} tasks by the Sovereign category policy (families {}, agents {}); edit via POST /router/policy category_exclusions",
            py_repr_list(&fam.iter().collect::<Vec<_>>()), py_repr_list(&ag.iter().collect::<Vec<_>>()))));
    }
    Ok(keep)
}

pub fn category_filter(conn: &Connection, bucket: &str, candidates: &[Value], excluded: Option<&mut Map<String, Value>>)
                       -> std::result::Result<Vec<Value>, PolicyError> {
    category_filter_with(&get(conn)?, bucket, candidates, excluded)
}

/// (pinned agent, locked) for a task type: the bucket pin wins over its category pin.
pub fn pin_for(op: &Value, bucket: &str) -> (Option<String>, bool) {
    let cat = category_of(bucket);
    let locked = |k: &str| op["locked_pins"].as_array().is_some_and(|l| l.iter().any(|x| x.as_str() == Some(k)));
    if let Some(a) = op["pinned"].get(bucket).and_then(Value::as_str).filter(|a| !a.is_empty()) {
        return (Some(a.to_string()), locked(bucket));
    }
    if let Some(a) = op["category_pins"].get(cat).and_then(Value::as_str).filter(|a| !a.is_empty()) {
        return (Some(a.to_string()), locked(cat));
    }
    (None, false)
}

/// Every pin with its health and merit gap, so a stale or unhealthy pin is visible instead of silently used. `board` =
/// `router.leaderboard` rows (`bucket`, `agent_id`, `p_accept`); with an empty board nothing is judged stale.
pub fn pin_status(conn: &Connection, board: &[Value]) -> Result<Vec<Value>> {
    let op = get(conn)?;
    pin_status_with(&op, &registry::all_agents(conn)?, board)
}

pub fn pin_status_with(op: &Value, agents: &[Value], board: &[Value]) -> Result<Vec<Value>> {
    let mut by_bucket: std::collections::HashMap<&str, Vec<(&str, f64)>> = Default::default();
    for r in board {
        if let (Some(b), Some(a), Some(p)) = (r["bucket"].as_str(), r["agent_id"].as_str(), r["p_accept"].as_f64()) {
            let v = by_bucket.entry(b).or_default();
            match v.iter_mut().find(|(x, _)| *x == a) {
                Some(e) => e.1 = p,
                None => v.push((a, p)),
            }
        }
    }
    let health: std::collections::HashMap<&str, &str> = agents.iter().filter_map(|a| Some((a["agent_id"].as_str()?, a["status"].as_str()?))).collect();
    let locked = |k: &str| op["locked_pins"].as_array().is_some_and(|l| l.iter().any(|x| x.as_str() == Some(k)));
    let mut pins: Vec<(&str, &str, &str, Option<&str>)> = vec![];
    for (b, a) in op["pinned"].as_object().into_iter().flatten() {
        pins.push(("bucket", b, a.as_str().unwrap_or(""), Some(b)));
    }
    for (c, a) in op["category_pins"].as_object().into_iter().flatten() {
        pins.push(("category", c, a.as_str().unwrap_or(""), None));
    }
    let excluded = |a: &str| op["excluded_agents"].as_array().is_some_and(|l| l.iter().any(|x| x.as_str() == Some(a)));
    let mut out = vec![];
    for (scope, key, agent, bucket) in pins {
        let bs: Vec<&str> = match bucket {
            Some(b) => vec![b],
            None => CATEGORIES.iter().find(|(c, _, _)| *c == key).map(|(_, _, t)| t.to_vec()).unwrap_or_default(),
        };
        let rows: Vec<&Vec<(&str, f64)>> = bs.iter().filter_map(|b| by_bucket.get(b)).filter(|r| !r.is_empty()).collect();
        let best = rows.iter().flat_map(|r| r.iter().map(|(_, p)| *p)).fold(None, |m: Option<f64>, p| Some(m.map_or(p, |m| m.max(p))));
        let mine = rows.iter().flat_map(|r| r.iter().filter(|(a, _)| *a == agent).map(|(_, p)| *p)).fold(None, |m: Option<f64>, p| Some(m.map_or(p, |m| m.max(p))));
        let lk = locked(key);
        let status = health.get(agent).copied();
        let (state, why): (&str, Option<String>) = if status != Some("healthy") {
            ("unhealthy", Some(format!("pinned agent is {}; the router falls back", status.unwrap_or("unknown"))))
        } else if excluded(agent) {
            ("excluded", Some("pinned agent is also in excluded_agents".into()))
        } else if !lk && best.zip(mine).is_some_and(|(b, m)| m < b - PIN_GAP) {
            ("stale", Some(format!("p_accept {} trails the best {} by more than {}; ignored unless locked", py_str(&json!(mine)), py_str(&json!(best)), py_str(&json!(PIN_GAP)))))
        } else {
            ("ok", None)
        };
        out.push(json!({"scope": scope, "key": key, "agent_id": agent, "state": state, "detail": why, "locked": lk, "p_accept": mine, "best_p_accept": best}));
    }
    Ok(out)
}

pub fn categories(conn: &Connection) -> Result<Value> {
    categories_with(&get(conn)?, &registry::all_agents(conn)?)
}

fn categories_with(op: &Value, agents: &[Value]) -> Result<Value> {
    let fams: Vec<Value> = FAMILIES.iter().map(|(f, lbl)| {
        let mine = agents.iter().filter(|a| family_of(a["agent_id"].as_str().unwrap_or("")) == *f);
        json!({"id": f, "label": lbl, "agents": mine.clone().count(), "healthy": mine.filter(|a| a["status"] == "healthy").count()})
    }).collect();
    let cats: Vec<Value> = CATEGORIES.iter().map(|(c, lbl, tt)| {
        let mut exclude = json!({"families": [], "agents": []});
        if let Some(Value::Object(m)) = op["category_exclusions"].get(*c) {
            for (k, v) in m {
                exclude[k] = v.clone();
            }
        }
        json!({"id": c, "label": lbl, "task_types": tt, "exclude": exclude, "pin": op["category_pins"].get(*c).cloned().unwrap_or(Value::Null),
               "locked": op["locked_pins"].as_array().is_some_and(|l| l.iter().any(|x| x.as_str() == Some(c)))})
    }).collect();
    Ok(json!({"categories": cats, "families": fams}))
}

#[allow(clippy::too_many_arguments)]
fn mech(id: &str, name: &str, kind: &str, module: &str, description: &str, inputs: &[&str], outputs: &[&str], enabled: bool, editable: bool) -> Value {
    json!({"id": id, "name": name, "kind": kind, "module": module, "description": description, "inputs": inputs, "outputs": outputs,
           "enabled": enabled, "editable": editable})
}

/// GET /router/overview. `board` = router.leaderboard rows for pin staleness (empty: nothing is judged stale).
pub fn overview(conn: &Connection, board: &[Value]) -> Result<Value> {
    // one pass over the tables the page needs: policy, agents, flags
    let op = get(conn)?;
    let agents = registry::all_agents(conn)?;
    let on = |key: &str| -> Result<bool> { Ok(db::get_config(conn, key)?.is_none_or(|v| truthy(&v))) };
    let m = mech;
    let mechs = vec![
        m("classify", "Classification", "classifier", "classify.py",
          "Deterministic EN+TR rules set the risk floor and bucket; Ollaya only fills in above a confidence threshold, else conservative medium.",
          &["intent text"], &["bucket", "risk", "complexity"], true, false),
        m("gates", "Authority gates", "safety gate", "gates.py / security.py",
          "Risk approval, write authority, privileged-capability grants and spend budget. Never bypassable by routing policy.",
          &["risk", "capabilities", "grants"], &["allow | block"], true, false),
        m("eligibility", "Eligibility filters", "filter", "router.py / registry.py / breakers.py",
          "Only healthy agents with a closed circuit that can enforce the needed mode (read/write, role, unfiltered lane) survive; identical-failure breakers drop agents per mandate.",
          &["agents", "risk", "write"], &["eligible agents", "exclusion reasons"], true, false),
        m("exclusions", "Operator exclusions", "filter", "routerpolicy.py",
          "Agents the Sovereign excluded are removed after the safety gates.", &["excluded_agents"], &["eligible agents"], true, true),
        m("pin", "Bucket pin", "override", "router.py",
          "A pinned agent wins its bucket only if it is still eligible; otherwise the router falls back and records why.",
          &["pinned", "eligible agents"], &["selected agent"], true, true),
        m("merit", "Merit (Beta scoring)", "scorer", "router.py / priors.py",
          "Partially pooled Beta evidence of verified outcomes per bucket and risk, similar tasks weighted up, with family and external benchmark priors for unmeasured agents.",
          &["verified evaluations", "similar outcomes", "priors"], &["p_accept"], true, false),
        m("cost", "Cost tier and expected cost", "scorer", "router.py / economics.py",
          "Min-max normalized cost dimensions (known-for-all only) divided by p_accept give expected cost per accepted outcome; ties fall to cost tier.",
          &["cost vectors", "p_accept"], &["expected_cost"], true, true),
        m("exploration", "Exploration", "explorer", "router.py",
          "Low-risk work may go to an under-measured non-frontier agent while the recent exploration share is below the rate.",
          &["verified runs", "exploration share"], &["exploration pick"], true, true),
        m("economic", "Economic routing (S work)", "scorer", "economics.py",
          "Low-risk small implementation work is routed on expected cost per accepted outcome with bounded cheap-tier exploration.",
          &["cost evidence"], &["pick"], on("router.economic")?, false),
        m("agentrouter", "Agent tie-break", "tie-break", "agentrouter.py",
          "Ollaya is asked only to separate candidates the ranker cannot tell apart; shadow by default.",
          &["tied candidates"], &["pick or abstain"], plane::mode(conn, "agent_router")? != "off", false),
        m("execrouter", "Execution effort", "escalation", "execrouter.py",
          "Chooses reasoning effort per attempt and escalates after failed verification, with a holdout control arm.",
          &["complexity", "failure nature"], &["effort"], true, false),
        m("skillrouter", "Skill selection", "selector", "skillrouter.py",
          "Shortlists skills by retrieval and verified evidence, optionally judged by Ollaya.", &["intent text", "bucket"], &["skills"],
          plane::mode(conn, "skill_router")? != "off", false),
        m("champions", "Champions and shadow", "evidence", "champions.py",
          "Tracks the champion per bucket and queues shadow challengers on medium-risk work; evidence only, never changes the pick.",
          &["verified outcomes"], &["champion", "shadow agent"], true, false),
        m("shadow_econ", "Economic shadow (M work)", "evidence", "economics.py",
          "Records what economic routing would have picked on medium-risk work; never applied (ADR-013).",
          &["cost evidence"], &["econ_shadow"], on("router.economic_shadow")?, false),
        m("acceptance_router", "Acceptance authority", "router", "acceptrouter.py",
          "For results the evidence left open: auto, independent reviewer or the Sovereign, by expected cost plus the loss of \
           a wrong acceptance. Auto-accept needs a threshold certified on a random audit sample (>= 5%, a gate rule).",
          &["verified merit", "audited verdicts", "review cost"], &["authority", "audit draw"],
          plane::mode(conn, "acceptance_router")? != "off", false),
        m("verification", "Verification gate", "safety gate", "verify.py",
          "Deterministic checks decide acceptance; only verified outcomes count for merit.", &["checks", "worker result"], &["accepted", "merit evidence"], true, false),
    ];
    let cats = categories_with(&op, &agents)?;
    let (pinned, cpins) = (op["pinned"].as_object().map_or(0, |m| m.len()), op["category_pins"].as_object().map_or(0, |m| m.len()));
    let mut ids: Vec<&str> = agents.iter().filter_map(|a| a["agent_id"].as_str()).collect();
    ids.sort();
    let mut out = json!({"mechanisms": mechs, "policy": op, "buckets": bucket_names(),
                         "pins": {"count": pinned + cpins, "bucket_pins": pinned, "category_pins": cpins, "task_types": ollaya::BUCKETS.len(),
                                  "status": pin_status_with(&op, &agents, board)?},
                         "agents": ids});
    for (k, v) in cats.as_object().unwrap() {
        out[k] = v.clone();
    }
    Ok(out)
}

/// Router-policy health: what the Sovereign has set (pins, exclusions, locked pins, overridden constants), the state of
/// every pin (ok / stale / unhealthy / excluded) and how often the policy emptied a candidate pool.
pub fn status(conn: &Connection, board: &[Value]) -> Result<Value> {
    let op = get(conn)?;
    let agents = registry::all_agents(conn)?;
    let pins = pin_status_with(&op, &agents, board)?;
    let mut states = Map::new();
    for p in &pins {
        let n = states.entry(p["state"].as_str().unwrap_or("ok").to_string()).or_insert(json!(0));
        *n = json!(n.as_i64().unwrap_or(0) + 1);
    }
    let len = |k: &str| op[k].as_array().map_or(0, |a| a.len());
    let open: Vec<&str> = agents.iter().filter(|a| crate::breakers::circuit_open(a)).filter_map(|a| a["agent_id"].as_str()).collect();
    Ok(json!({
        "pins": {"count": pins.len(), "states": states, "locked": len("locked_pins")},
        "excluded_agents": len("excluded_agents"),
        "category_exclusions": op["category_exclusions"].as_object().map_or(0, |m| m.len()),
        "overrides": {"exploration_rate": op["exploration_rate"], "cost_weight": op["cost_weight"]},
        "breaker": {"open_circuits": open, "no_eligible": STATS.snapshot()["fallbacks"]},
        "live": STATS.snapshot(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem};

    const A: &str = "claude:default@haiku";
    const B: &str = "codex:default@gpt-x";
    const CL: &str = "claude:default@sonnet";
    const OC: &str = "opencode:build@opencode/nemo-free";
    const AG: &str = "agy:default@gem";

    fn cand(id: &str) -> Value {
        json!({"agent_id": id, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}})
    }

    #[test]
    fn overview_contract() {
        let c = mem();
        agent(&c, A, 0);
        agent(&c, B, 0);
        let o = overview(&c, &[]).unwrap();
        for k in ["mechanisms", "policy", "buckets", "agents", "categories", "families", "pins"] {
            assert!(o.get(k).is_some(), "{k}");
        }
        let m0 = o["mechanisms"][0].as_object().unwrap();
        let mut keys: Vec<&str> = m0.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["description", "editable", "enabled", "id", "inputs", "kind", "module", "name", "outputs"]);
        assert_eq!(o["policy"], json!({"pinned": {}, "excluded_agents": [], "exploration_rate": null, "cost_weight": null,
                                       "category_exclusions": {}, "category_pins": {}, "locked_pins": []}));
        assert_eq!(o["pins"]["count"], 0);
        assert!(o["buckets"].as_array().unwrap().contains(&json!("debugging")) && o["agents"].as_array().unwrap().contains(&json!(A)));
    }

    #[test]
    fn validation_errors_and_audit() {
        let c = mem();
        agent(&c, A, 0);
        agent(&c, B, 0);
        for bad in [json!({"pinned": {"nope": A}}), json!({"pinned": {"debugging": "x:y@z"}}), json!({"excluded_agents": ["ghost"]}),
                    json!({"exploration_rate": 0.9}), json!({"cost_weight": -1}), json!({"bogus": 1})] {
            assert!(matches!(set_policy(&c, &bad), Err(Error::Value(_))), "{bad}");
        }
        let res = set_policy(&c, &json!({"pinned": {"debugging": A}, "exploration_rate": 0.1})).unwrap();
        assert!(res["pinned"] == json!({"debugging": A}) && res["exploration_rate"] == 0.1 && res["cost_weight"].is_null());
        let payload: String = c.query_row("SELECT payload FROM events WHERE kind='router.policy_changed'", [], |r| r.get(0)).unwrap();
        let ev = db::loads(Some(&payload)).unwrap().unwrap();
        assert!(ev["before"]["pinned"] == json!({}) && ev["after"]["pinned"] == json!({"debugging": A}));
        assert_eq!(overview(&c, &[]).unwrap()["policy"], res);
        let e = validate(&c, &json!({"bogus": 1})).unwrap_err().to_string();
        assert_eq!(e, "unknown field(s): ['bogus']; allowed: ['category_exclusions', 'category_pins', 'cost_weight', 'excluded_agents', 'exploration_rate', 'locked_pins', 'pinned']");
        assert_eq!(validate(&c, &json!({"cost_weight": -1})).unwrap_err().to_string(), "cost_weight must be a number in [0.0, 1.0] or null");
    }

    #[test]
    fn exclusion_respected() {
        let c = mem();
        agent(&c, A, 0);
        agent(&c, B, 0);
        set_policy(&c, &json!({"excluded_agents": [A]})).unwrap();
        let mut ex = Map::new();
        let left = drop_excluded(&c, &[cand(A), cand(B)], &mut ex).unwrap();
        assert_eq!(left.iter().map(|x| x["agent_id"].as_str().unwrap()).collect::<Vec<_>>(), [B]);
        assert!(ex[A].as_str().unwrap().contains("Sovereign"));
    }

    #[test]
    fn constants_replaced() {
        let c = mem();
        agent(&c, A, 0);
        let pol = json!({"exploration_rate": 0.35, "econ_exploration_rate": 0.35});
        assert_eq!(apply(&c, &pol).unwrap()["exploration_rate"], 0.35);
        set_policy(&c, &json!({"exploration_rate": 0.05, "cost_weight": 0.7})).unwrap();
        let p = apply(&c, &pol).unwrap();
        assert!(p["exploration_rate"] == 0.05 && p["econ_exploration_rate"] == 0.05 && p["cost_weight"] == 0.7);
        set_policy(&c, &json!({"exploration_rate": null})).unwrap();
        assert_eq!(apply(&c, &pol).unwrap()["exploration_rate"], 0.35);
    }

    #[test]
    fn category_table_is_complete_and_unique() {
        let seen: Vec<&str> = CATEGORIES.iter().flat_map(|(_, _, t)| t.iter().copied()).collect();
        assert_eq!(seen.len(), seen.iter().collect::<BTreeSet<_>>().len());
        assert!(ollaya::BUCKETS.iter().all(|(b, _)| seen.contains(b)));
        assert_eq!((category_of("writing"), category_of("debugging"), category_of("planning"), category_of("mystery")), ("writing", "coding", "architecture", "reasoning"));
    }

    #[test]
    fn excluded_family_never_survives_the_category_filter() {
        let c = mem();
        for i in [CL, B, OC, AG] {
            agent(&c, i, 0);
        }
        set_policy(&c, &json!({"category_exclusions": {"writing": {"families": ["claude", "codex"], "agents": [AG]}}})).unwrap();
        let pool: Vec<Value> = [CL, B, OC, AG].iter().map(|i| cand(i)).collect();
        for bucket in CATEGORIES.iter().find(|(c, _, _)| *c == "writing").unwrap().2 {
            let mut ex = Map::new();
            let left = category_filter(&c, bucket, &pool, Some(&mut ex)).unwrap();
            assert_eq!(left.iter().map(|x| x["agent_id"].as_str().unwrap()).collect::<Vec<_>>(), [OC]);
            assert_eq!(ex.len(), 3);
        }
        assert_eq!(category_filter(&c, "debugging", &pool, None).unwrap().len(), 4); // other categories untouched
    }

    #[test]
    fn category_exclusion_empty_pool_fails_visibly() {
        let c = mem();
        agent(&c, CL, 0);
        agent(&c, B, 0);
        set_policy(&c, &json!({"category_exclusions": {"writing": {"families": ["claude", "codex"]}}})).unwrap();
        let before = STATS.snapshot()["fallbacks"].as_u64().unwrap();
        match category_filter(&c, "writing", &[cand(CL), cand(B)], None) {
            Err(PolicyError::NoEligible(m)) => assert!(m.contains("writing") && m.contains("families ['claude', 'codex']")),
            other => panic!("{other:?}"),
        }
        assert!(STATS.snapshot()["fallbacks"].as_u64().unwrap() > before);
        assert!(category_filter(&c, "writing", &[], None).unwrap().is_empty()); // nothing to filter is not an error
    }

    #[test]
    fn category_pin_and_bucket_pin_precedence() {
        let c = mem();
        agent(&c, CL, 0);
        agent(&c, OC, 0);
        set_policy(&c, &json!({"category_pins": {"coding": OC}})).unwrap();
        assert_eq!(pin_for(&get(&c).unwrap(), "debugging"), (Some(OC.into()), false));
        set_policy(&c, &json!({"pinned": {"debugging": CL}, "locked_pins": ["debugging"]})).unwrap();
        assert_eq!(pin_for(&get(&c).unwrap(), "debugging"), (Some(CL.into()), true));
        assert_eq!(pin_for(&get(&c).unwrap(), "writing"), (None, false));
    }

    #[test]
    fn policy_validation_and_backward_compat() {
        let c = mem();
        agent(&c, CL, 0);
        for bad in [json!({"category_exclusions": {"nope": {}}}), json!({"category_exclusions": {"writing": {"families": ["gpt"]}}}),
                    json!({"category_exclusions": {"writing": {"agents": ["ghost"]}}}), json!({"category_pins": {"writing": "ghost"}}),
                    json!({"locked_pins": ["nope"]})] {
            assert!(matches!(validate(&c, &bad), Err(Error::Value(_))), "{bad}");
        }
        assert_eq!(get(&c).unwrap()["pinned"], json!({}));
        db::set_config(&c, KEY, &json!({"pinned": {"debugging": CL}, "excluded_agents": []}), "old", "active").unwrap();
        assert_eq!(get(&c).unwrap()["category_exclusions"], json!({})); // old-shape stored policy still loads
    }

    #[test]
    fn stale_pin_and_lock_and_unhealthy() {
        let c = mem();
        agent(&c, CL, 0);
        agent(&c, OC, 0);
        set_policy(&c, &json!({"pinned": {"debugging": OC}})).unwrap();
        let board = vec![json!({"bucket": "debugging", "agent_id": CL, "p_accept": 0.9}), json!({"bucket": "debugging", "agent_id": OC, "p_accept": 0.1})];
        let st = |c: &Connection| pin_status(c, &board).unwrap().into_iter().find(|s| s["agent_id"] == OC).unwrap();
        let s = st(&c);
        assert_eq!(s["state"], "stale");
        assert_eq!(s["detail"], "p_accept 0.1 trails the best 0.9 by more than 0.15; ignored unless locked");
        set_policy(&c, &json!({"locked_pins": ["debugging"]})).unwrap();
        assert_eq!(st(&c)["state"], "ok");
        registry::set_status(&c, OC, "quota_unavailable", "This API key has expired").unwrap();
        assert_eq!(st(&c)["state"], "unhealthy");
        assert_eq!(pin_status(&c, &[]).unwrap().len(), 1);
    }

    #[test]
    fn categories_and_overview_report_real_pins() {
        let c = mem();
        agent(&c, CL, 0);
        agent(&c, OC, 0);
        set_policy(&c, &json!({"pinned": {"debugging": CL, "testing": CL}, "category_pins": {"writing": OC},
                               "category_exclusions": {"writing": {"families": ["claude"]}}})).unwrap();
        let o = overview(&c, &[]).unwrap();
        assert!(o["pins"]["count"] == 3 && o["pins"]["bucket_pins"] == 2);
        let w = o["categories"].as_array().unwrap().iter().find(|x| x["id"] == "writing").unwrap();
        assert!(w["exclude"] == json!({"families": ["claude"], "agents": []}) && w["pin"] == OC && w["task_types"] == json!(["writing"]));
        let cl = o["families"].as_array().unwrap().iter().find(|f| f["id"] == "claude").unwrap();
        assert_eq!((cl["agents"].as_i64(), cl["healthy"].as_i64()), (Some(1), Some(1)));
        let st = status(&c, &[]).unwrap();
        assert_eq!(st["pins"]["count"], 3);
        assert_eq!(st["pins"]["states"]["ok"], 3);
    }

    #[test]
    fn policy_cache_serves_within_ttl_and_invalidates_on_set() {
        let c = mem();
        agent(&c, A, 0);
        let cache = PolicyCache::new(Duration::from_secs(60));
        assert_eq!(cache.get(&c).unwrap()["excluded_agents"], json!([]));
        db::set_config(&c, KEY, &json!({"excluded_agents": [A]}), "behind the cache", "active").unwrap();
        assert_eq!(cache.get(&c).unwrap()["excluded_agents"], json!([])); // stale until TTL: no DB round trip
        cache.set_policy_cached(&c, &json!({"excluded_agents": [A]})).unwrap();
        assert_eq!(cache.get(&c).unwrap()["excluded_agents"], json!([A]));
    }

    #[test]
    fn writing_and_data_rules() {
        for (text, bucket) in [("write a blog post about the launch", Some("writing")), ("translate this paragraph to Turkish", Some("writing")),
                               ("draft an email to the team", Some("writing")), ("update the README with install steps", Some("writing")),
                               ("write unit tests for the parser", Some("testing")), ("fix the crash on startup", Some("debugging")),
                               ("analyze the csv data for outliers", Some("data_analysis")), ("do the thing", None)] {
            assert_eq!(crate::classify::rule_bucket(text), bucket, "{text}");
        }
    }

    #[test]
    fn agent_health_reasons() {
        let c = mem();
        agent(&c, CL, 0);
        registry::set_status(&c, CL, "unhealthy", "Failed to authenticate: OAuth session expired and could not be refreshed").unwrap();
        let row = registry::all_agents(&c).unwrap().into_iter().find(|a| a["agent_id"] == CL).unwrap();
        let h = registry::health(&row);
        assert!(h["status_reason"].as_str().unwrap().contains("login expired") && !h["status_at"].is_null() && h.get("probe_age_s").is_some());
        for (status, raw, word) in [("quota_unavailable", "This API key has expired", "API key"), ("unsupported", "opencode no longer offers this variant", "not offered"),
                                    ("temporarily_failed", "probe timed out after 240s", "timed out"), ("unhealthy", "weird failure xyz", "unhealthy: weird")] {
            let r = registry::health(&json!({"status": status, "status_reason": raw, "status_at": null, "metadata": {}}));
            assert!(r["status_reason"].as_str().unwrap().contains(word), "{status}: {r}");
        }
        assert!(registry::health(&json!({"status": "healthy", "status_reason": "ok", "status_at": null, "metadata": {}}))["status_reason"].is_null());
    }

    #[test]
    fn repr_matches_python() {
        assert_eq!(py_repr_list(&["a", "b'c"]), "['a', \"b'c\"]");
    }
}
