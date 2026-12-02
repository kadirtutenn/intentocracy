//! Adaptive Execution Router: reasoning-effort selection and attempt-level escalation / de-escalation (port of
//! execrouter.py; mechanism notes: jev-opus, codex-jev-router).
//!
//! Effort is re-decided as evidence arrives: a failing check raises it relative to what was already tried on that
//! failure, environment blockers hold it, lowering needs positive evidence. Every decision is versioned and recorded
//! with its arm; a holdout share keeps the control policy alive even when enforced. The only Ollaya call is a
//! failure-nature triage for failures the deterministic patterns cannot classify.
use crate::db;
use crate::error::Result;
use crate::plane::{self, choice, AskOpts, Finding, Judge, Preset};
use crate::routerstats::{self, Stats};
use crate::util::{py_str, round_to};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::LazyLock;

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
pub const POLICY_VERSION: &str = "effort/1";
/// Decision counters of this router.
pub static STATS: Stats = Stats::new();

/// `SUPPORTED`: opencode / agy expose no effort control (runtime default).
pub fn supported_efforts(adapter: Option<&str>) -> &'static [&'static str] {
    match adapter {
        Some("claude") => &EFFORTS,
        Some("codex") => &EFFORTS[..4],
        _ => &[],
    }
}

pub fn default_bounds() -> Value {
    json!({"min": "low", "max": "high"}) // xhigh / max only when the Sovereign raises the ceiling
}

pub fn default_config() -> Value {
    json!({"bounds": default_bounds(), "holdout_pct": 20, "min_samples": 5, "quality_floor": 0.7})
}

/// complexity (Ollaya task-router score 0..3) -> starting effort
const BASE: [&str; 4] = ["low", "low", "medium", "high"];
fn cap_of(bucket: &str) -> Option<&'static str> {
    match bucket {
        "research" | "extraction" | "other" => Some("medium"),
        "code_small_edit" => Some("high"),
        _ => None,
    }
}
fn floor_of(bucket: &str) -> Option<&'static str> {
    match bucket {
        "debugging" | "architecture" | "planning" | "authorized_reverse_engineering" | "code_repo_change" => Some("medium"),
        _ => None,
    }
}

pub static FAILURE_KIND: LazyLock<Preset> = LazyLock::new(|| {
    plane::register(Preset::new("failure-nature", "1", json!({"nature": choice(
        "What kind of problem does this failing check output show?",
        json!({"environment": "missing tool, network, permission, credential or service problem unrelated to the code",
               "logic_bug": "the code behaves wrongly: assertion mismatch, wrong result, exception from the code under test",
               "build_error": "the project does not compile, type-check or import",
               "flaky_or_timing": "nondeterministic, timing or ordering related failure",
               "missing_context": "the agent evidently lacked information about the project or the requirement"}))})))
});

fn res(ps: &[&str]) -> Vec<Regex> {
    ps.iter().map(|p| Regex::new(&format!("(?i){p}")).unwrap()).collect()
}

// deterministic classification of failure text, conservative: a real code failure is never called environmental
static ENVIRONMENT: LazyLock<Vec<Regex>> = LazyLock::new(|| res(&[
    r"\bE(?:NOTFOUND|CONNREFUSED|CONNRESET|TIMEDOUT|AI_AGAIN|HOSTUNREACH|NETUNREACH)\b",
    r"could not resolve host|temporary failure in name resolution|connection (?:refused|reset|timed out)|no route to host",
    r"\b(?:EACCES|EPERM)\b|permission denied|operation not permitted",
    r"command not found|is not recognized as|no such command|missing binary",
    r"invalid (?:api[ _-]?key|access token|credentials?)|authentication (?:failed|error)|credentials? (?:missing|expired)",
    r"rate limit(?:ed)?|too many requests|service unavailable|bad gateway|quota"]));
static BUILD: LazyLock<Vec<Regex>> = LazyLock::new(|| res(&[
    r"\bSyntaxError\b", r"\bModuleNotFoundError\b|\bImportError\b", r"error TS\d{4,}", r"^error(?:\[E\d+\])?: ",
    r"cannot find symbol|undefined reference|compilation failed"]));
static FLAKY: LazyLock<Vec<Regex>> = LazyLock::new(|| res(&[r"\btimed? ?out\b", r"flaky|intermittent|race condition", r"passed on rerun"]));
static LOGIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"AssertionError|assert |FAILED|\d+ failed|Expected|expected .* (?:got|but)").unwrap());

/// 'environment' | 'build_error' | 'flaky_or_timing' | 'logic_bug' | 'unknown' from the failure text alone.
pub fn failure_kind(tail: Option<&str>) -> &'static str {
    let t = tail.unwrap_or("");
    if ENVIRONMENT.iter().any(|p| p.is_match(t)) {
        "environment"
    } else if BUILD.iter().any(|p| p.is_match(t)) {
        "build_error"
    } else if FLAKY.iter().any(|p| p.is_match(t)) {
        "flaky_or_timing"
    } else if LOGIC.is_match(t) {
        "logic_bug"
    } else {
        "unknown"
    }
}

/// Index in `EFFORTS`; an unknown name is rank 0 (Python raises ValueError; configs are validated upstream).
pub fn rank(e: &str) -> usize {
    EFFORTS.iter().position(|x| *x == e).unwrap_or(0)
}

/// Defaults overlaid (shallow, like `{**DEFAULT_CONFIG, **stored}`) with `execrouter.config`.
pub fn merge_config(stored: Option<&Value>) -> Value {
    let mut cfg = default_config();
    if let Some(Value::Object(m)) = stored {
        for (k, v) in m {
            cfg[k] = v.clone();
        }
    }
    cfg
}

pub fn config(conn: &Connection) -> Result<Value> {
    Ok(merge_config(db::get_config(conn, "execrouter.config")?.as_ref()))
}

fn supported(agent: &Value) -> &'static [&'static str] {
    supported_efforts(agent.get("adapter").and_then(Value::as_str))
}

/// Within the Sovereign's bounds and what this runtime can actually be told. None = runtime default (no control).
pub fn clamp(effort: &str, agent: &Value, bounds: &Value) -> Option<&'static str> {
    let sup = supported(agent);
    let last = sup.last()?;
    let (a, b) = (rank(bounds["min"].as_str().unwrap_or("low")), rank(bounds["max"].as_str().unwrap_or("high")));
    let (lo, hi) = (a.min(b), a.max(b));
    let r = rank(effort).max(lo).min(hi).min(rank(last));
    Some(EFFORTS[r])
}

/// Starting effort from the task's own evidence: difficulty, bucket, stakes.
pub fn initial(fp: &Value) -> (&'static str, Vec<String>) {
    let comp = fp.get("complexity").and_then(|c| c.as_i64().or_else(|| c.as_f64().map(|f| f as i64))).unwrap_or(0).clamp(0, 3) as usize;
    let mut r = rank(BASE[comp]);
    let mut why = vec![format!("complexity {comp} -> {}", EFFORTS[r])];
    let bucket = fp.get("bucket").and_then(Value::as_str).unwrap_or("");
    if let Some(cap) = cap_of(bucket) {
        if r > rank(cap) {
            r = rank(cap);
            why.push(format!("{bucket} capped at {cap}"));
        }
    }
    if let Some(fl) = floor_of(bucket) {
        if comp >= 1 && r < rank(fl) {
            r = rank(fl);
            why.push(format!("{bucket} floor {fl}"));
        }
    }
    let risk = fp.get("risk").and_then(Value::as_str);
    if matches!(risk, Some("high" | "critical")) {
        r = (r + 1).max(rank("medium"));
        why.push(format!("{} risk -> +1", risk.unwrap()));
    }
    (EFFORTS[r.min(rank("xhigh"))], why)
}

fn history_text(h: &Value) -> String {
    let tails: Vec<String> = h.get("checks").and_then(Value::as_array).map(|a| a.iter().map(|c| c.get("tail").filter(|t| crate::security::truthy(t)).map_or(String::new(), py_str)).collect()).unwrap_or_default();
    let unmet: Vec<String> = h.get("unmet").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    format!("{} {}", tails.join(" "), unmet.join(" "))
}

/// Effort for the next attempt. `history` = this mission's failed attempts (orchestrator failure evidence plus the effort
/// each ran at). Failures escalate relative to what was already tried on THEM, environment blockers hold, a repeated
/// identical failure jumps and asks for a stronger executor.
pub fn escalate(history: &[Value], base: &str, current: Option<&str>, kinds: Option<&[String]>) -> Value {
    let owned: Vec<String>;
    let kinds = match kinds {
        Some(k) => k,
        None => {
            owned = history.iter().map(|h| failure_kind(Some(&history_text(h))).to_string()).collect();
            &owned
        }
    };
    let cur = rank(current.filter(|c| !c.is_empty()).unwrap_or(base));
    if history.is_empty() {
        return json!({"effort": EFFORTS[cur], "reasons": ["first attempt"], "stronger_executor": false, "stalled": false});
    }
    let (last, kind) = (&history[history.len() - 1], kinds[kinds.len() - 1].as_str());
    let tried: Vec<usize> = history.iter().filter_map(|h| h.get("effort").and_then(Value::as_str).filter(|e| EFFORTS.contains(e)).map(rank)).collect();
    let sig = |h: &Value| h.get("signature").cloned().unwrap_or(Value::Null);
    let stalled = history.len() >= 2 && sig(&history[history.len() - 1]) == sig(&history[history.len() - 2]);
    let mut r = cur;
    let mut why: Vec<String> = vec![];
    let execution = last.get("execution").filter(|e| !e.is_null());
    if kind == "environment" {
        why.push("environment blocker -> hold effort".into());
    } else if execution.is_some_and(|e| e.as_str() != Some("completed")) {
        why.push(format!("execution {} (contract/format, not reasoning) -> hold effort", py_str(execution.unwrap())));
    } else {
        let t = tried.iter().max().copied();
        r = cur.max(t.unwrap_or(cur) + 1);
        why.push(format!("failure lost at {} -> {}", EFFORTS[t.unwrap_or(cur)], EFFORTS[r.min(4)]));
        if stalled {
            r = r.max(cur + 2);
            why.push("same failure signature twice -> jump".into());
        }
    }
    if kind == "flaky_or_timing" && !stalled {
        r = r.min(cur);
        why.push("flaky/timing failure: more thinking is not the remedy -> hold".into());
    }
    json!({"effort": EFFORTS[r.min(4)], "reasons": why, "stronger_executor": stalled && kind != "environment", "stalled": stalled})
}

/// De-escalation by evidence: the cheapest effort at which this agent has a verified accept rate in this bucket at or
/// above the floor, with enough samples. Beta(2,2) prior so a few lucky runs cannot lower the effort.
pub fn learned(conn: &Connection, agent_id: &str, bucket: &str, bounds: &Value, cfg: &Value) -> Result<(Option<&'static str>, Value)> {
    let mut st = conn.prepare_cached(
        "SELECT json_extract(r.metadata,'$.effort.applied') AS e, r.accepted FROM runs r JOIN tasks t ON t.task_id=r.task_id
         WHERE r.agent_id=? AND t.bucket=? AND r.verified=1 AND r.accepted IS NOT NULL AND r.mode='primary'
           AND json_extract(r.metadata,'$.effort.applied') IS NOT NULL")?;
    let rows = st.query_map([agent_id, bucket], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut by: HashMap<String, (i64, i64)> = HashMap::new(); // effort -> (n, wins)
    for r in rows {
        let (e, acc) = r?;
        let c = by.entry(e).or_default();
        c.0 += 1;
        c.1 += (acc != 0) as i64;
    }
    let mut stats = Map::new();
    let mut ok: Vec<&'static str> = vec![];
    let (min_samples, floor) = (cfg["min_samples"].as_f64().unwrap_or(5.0), cfg["quality_floor"].as_f64().unwrap_or(0.7));
    let (lo, hi) = (rank(bounds["min"].as_str().unwrap_or("low")), rank(bounds["max"].as_str().unwrap_or("high")));
    for (e, (n, wins)) in &by {
        let p = round_to((2 + wins) as f64 / (4 + n) as f64, 3);
        stats.insert(e.clone(), json!({"n": n, "p": p}));
        if let Some(eff) = EFFORTS.iter().find(|x| **x == e.as_str()) {
            if *n as f64 >= min_samples && p >= floor && lo <= rank(eff) && rank(eff) <= hi {
                ok.push(eff);
            }
        }
    }
    Ok((ok.into_iter().min_by_key(|e| rank(e)), Value::Object(stats)))
}

/// Deterministic control assignment: stable for a given intent, ~pct% of intents.
pub fn holdout(key: &str, pct: f64) -> bool {
    let d = Sha256::digest(key.as_bytes());
    let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
    ((n % 100) as f64) < pct
}

fn py_dict_stats(s: &Value) -> String {
    // `{'n': 5, 'p': 0.714}` (a Python dict repr inside the reason text)
    format!("{{'n': {}, 'p': {}}}", py_str(&s["n"]), py_str(&s["p"]))
}

/// The router's decision for one attempt. `applied` is what the executor is told (None = runtime default); `recommended`
/// is what the policy wants. They differ in shadow mode and for the holdout arm.
pub fn decide(conn: &Connection, pl: Option<&dyn Judge>, agent: &Value, fp: &Value, history: &[Value], intent_id: &str, run_id: Option<&str>,
              _text: &str) -> Result<Value> {
    let t0 = std::time::Instant::now();
    // one round trip for the two tunables the decision reads
    let cfgs = db::get_configs(conn, &["plane.mode.adaptive_router", "execrouter.config"])?;
    let mode = cfgs.get("plane.mode.adaptive_router").filter(|v| crate::security::truthy(v)).and_then(Value::as_str).map(String::from)
        .unwrap_or_else(|| plane::default_mode("adaptive_router").to_string());
    let cfg = merge_config(cfgs.get("execrouter.config"));
    let mut out = json!({"policy": POLICY_VERSION, "mode": mode, "recommended": null, "applied": null, "arm": "control",
                         "reasons": [], "stronger_executor": false, "learned": null});
    if mode == "off" || supported(agent).is_empty() {
        let why = if mode == "off" { "router off".to_string() } else { format!("{} exposes no effort control", agent.get("adapter").map_or("None".to_string(), py_str)) };
        out["reasons"] = json!([why]);
        STATS.record(t0.elapsed(), true);
        return Ok(out);
    }
    let bounds = cfg["bounds"].clone();
    let bucket = fp["bucket"].as_str().unwrap_or("");
    let (base, mut why) = initial(fp);
    let mut cur = base.to_string();
    let (best, stats) = learned(conn, agent["agent_id"].as_str().unwrap_or(""), bucket, &bounds, &cfg)?;
    if let Some(b) = best {
        if history.is_empty() && rank(b) < rank(base) {
            why.push(format!("verified evidence: {b} is enough for this agent in {bucket} {}", py_dict_stats(&stats[b])));
            cur = b.to_string();
            out["learned"] = json!({"effort": b, "stats": stats});
        }
    }
    if !history.is_empty() {
        let mut kinds: Vec<String> = Vec::with_capacity(history.len());
        for h in history {
            let mut k = failure_kind(Some(&history_text(h))).to_string();
            let checks = h.get("checks").and_then(Value::as_array).filter(|c| !c.is_empty());
            if let (true, Some(pl), Some(checks)) = (k == "unknown", pl, checks) {
                // the one place a semantic judgment is needed
                let text: Vec<String> = checks.iter().take(2).map(|c| {
                    let t = c.get("tail").filter(|t| crate::security::truthy(t)).map_or(String::new(), py_str);
                    crate::util::suffix(&t, 600)
                }).collect();
                let d = pl.try_ask(&FAILURE_KIND, &json!(text.join("\n")), &AskOpts::new("adaptive_router"))?;
                k = d.map_or("unknown".to_string(), |d| py_str(&d["nature"].value));
            }
            kinds.push(k);
        }
        let prev = history[history.len() - 1].get("effort").filter(|e| crate::security::truthy(e)).and_then(Value::as_str).unwrap_or(base);
        let step = escalate(history, base, Some(prev), Some(&kinds));
        cur = step["effort"].as_str().unwrap_or(base).to_string();
        why.extend(step["reasons"].as_array().unwrap().iter().map(py_str));
        out["stronger_executor"] = step["stronger_executor"].clone();
    }
    let rec = clamp(&cur, agent, &bounds);
    let treat = mode == "enforce" && !(history.is_empty() && holdout(intent_id, cfg["holdout_pct"].as_f64().unwrap_or(20.0)));
    let arm = if treat { "treatment" } else if mode == "enforce" { "holdout" } else { "shadow" };
    let applied = if treat { rec } else { None };
    out["recommended"] = json!(rec);
    out["reasons"] = json!(why);
    out["arm"] = json!(arm);
    out["applied"] = json!(applied);
    let verdict = format!("effort={}", rec.unwrap_or("None"));
    let det = json!({"base": base, "recommended": rec, "applied": applied, "arm": arm, "reasons": why, "policy": POLICY_VERSION,
                     "attempt": history.len() + 1, "agent": agent["agent_id"], "bucket": fp["bucket"]});
    let ref_ = run_id.map(|r| ("run", r));
    plane::record_finding(conn, "adaptive_router", ref_, &Finding {
        verdict: &verdict, would_block: false, enforced: treat, deterministic: Some(&det), mode: Some(if mode == "enforce" { "enforce" } else { "shadow" }),
        ..Default::default()
    })?;
    STATS.record(t0.elapsed(), rec.is_none());
    Ok(out)
}

/// Router health: mode and config, arm split (treatment / holdout / shadow), escalation volume, the learned
/// de-escalation evidence (cells with enough verified samples) and persisted + in-process decision latency.
pub fn status(conn: &Connection) -> Result<Value> {
    let cfg = config(conn)?;
    let mut st = conn.prepare_cached("SELECT json_extract(deterministic,'$.arm'), json_extract(deterministic,'$.attempt'), verdict FROM gate_findings WHERE subsystem='adaptive_router'")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, String>(2)?)))?;
    let (mut arms, mut total, mut escalations, mut default_effort) = (Map::new(), 0i64, 0i64, 0i64);
    for r in rows {
        let (arm, attempt, verdict) = r?;
        total += 1;
        escalations += (attempt.unwrap_or(1) > 1) as i64;
        default_effort += (verdict == "effort=None") as i64;
        let n = arms.entry(arm.unwrap_or_else(|| "unknown".into())).or_insert(json!(0));
        *n = json!(n.as_i64().unwrap_or(0) + 1);
    }
    let mut ev = conn.prepare_cached(
        "SELECT r.agent_id, t.bucket, json_extract(r.metadata,'$.effort.applied') AS e, count(*), sum(r.accepted)
         FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.verified=1 AND r.accepted IS NOT NULL AND r.mode='primary'
           AND json_extract(r.metadata,'$.effort.applied') IS NOT NULL GROUP BY r.agent_id, t.bucket, e")?;
    let (mut cells, mut ready) = (0i64, 0i64);
    let (min_samples, floor) = (cfg["min_samples"].as_f64().unwrap_or(5.0), cfg["quality_floor"].as_f64().unwrap_or(0.7));
    for r in ev.query_map([], |r| Ok((r.get::<_, i64>(3)?, r.get::<_, Option<i64>>(4)?.unwrap_or(0))))? {
        let (n, wins) = r?;
        cells += 1;
        ready += (n as f64 >= min_samples && round_to((2 + wins) as f64 / (4 + n) as f64, 3) >= floor) as i64;
    }
    Ok(json!({
        "mode": plane::mode(conn, "adaptive_router")?, "policy": POLICY_VERSION, "config": cfg,
        "decisions": total, "arms": arms, "escalations": escalations, "runtime_default": default_effort,
        "prior": {"evidence_cells": cells, "ready_cells": ready, "min_samples": min_samples, "quality_floor": floor},
        "reward": {"quality": plane::findings_report(conn, "adaptive_router")?},
        "latency": routerstats::persisted_latency(conn, &["failure-nature"])?,
        "live": STATS.snapshot(),
        "breaker": {"open_circuits": routerstats::open_circuits(conn)?},
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::{DecisionPlane, Local};
    use crate::testutil::{agent, mem, scripted::*, verified_run};

    fn claude() -> Value {
        json!({"agent_id": "claude:default@sonnet", "adapter": "claude"})
    }
    fn codex() -> Value {
        json!({"agent_id": "codex:default@gpt-5.6-luna", "adapter": "codex"})
    }
    fn opencode() -> Value {
        json!({"agent_id": "opencode:build@x", "adapter": "opencode"})
    }
    fn fp() -> Value {
        json!({"bucket": "debugging", "risk": "medium", "complexity": 2})
    }
    fn h(effort: &str, sig: &str, tail: &str, execution: &str) -> Value {
        json!({"effort": effort, "signature": sig, "execution": execution, "run_id": "r", "unmet": [], "checks": [{"cmd": "pytest", "tail": tail}]})
    }
    fn h1(effort: &str) -> Value {
        h(effort, "s1", "1 failed: AssertionError", "completed")
    }

    #[test]
    fn initial_effort_from_task_evidence() {
        assert_eq!(initial(&json!({"bucket": "research", "risk": "low", "complexity": 3})).0, "medium");
        assert_eq!(initial(&json!({"bucket": "debugging", "risk": "low", "complexity": 1})).0, "medium");
        assert_eq!(initial(&json!({"bucket": "code_small_edit", "risk": "low", "complexity": 0})).0, "low");
        assert_eq!(initial(&json!({"bucket": "code_repo_change", "risk": "high", "complexity": 2})).0, "high");
        let (e, why) = initial(&json!({"bucket": "code_repo_change", "risk": "critical", "complexity": 3}));
        assert!(e == "xhigh" && why.iter().any(|w| w.contains("critical")));
    }

    #[test]
    fn clamp_respects_bounds_and_runtime_capability() {
        let b = json!({"min": "low", "max": "high"});
        assert_eq!(clamp("xhigh", &claude(), &b), Some("high"));
        assert_eq!(clamp("low", &claude(), &b), Some("low"));
        assert_eq!(clamp("max", &codex(), &json!({"min": "low", "max": "max"})), Some("xhigh"));
        assert_eq!(clamp("high", &opencode(), &b), None);
        assert_eq!(clamp("low", &claude(), &json!({"min": "high", "max": "low"})), Some("low"));
    }

    #[test]
    fn failure_escalates_relative_to_what_was_tried() {
        let r = escalate(&[h1("low")], "low", Some("low"), None);
        assert!(r["effort"] == "medium" && r["stalled"] == false);
        let r = escalate(&[h("medium", "a", "1 failed: AssertionError", "completed"), h("medium", "b", "1 failed: AssertionError", "completed")], "low", Some("medium"), None);
        assert_eq!(r["effort"], "high"); // one above the highest tried, not above the initial estimate
    }

    #[test]
    fn repeated_identical_failure_jumps_and_asks_for_a_stronger_executor() {
        let r = escalate(&[h("low", "same", "1 failed: AssertionError", "completed"), h("medium", "same", "1 failed: AssertionError", "completed")], "low", Some("medium"), None);
        assert!(r["stalled"] == true && r["stronger_executor"] == true && rank(r["effort"].as_str().unwrap()) >= rank("high"));
    }

    #[test]
    fn environment_blockers_hold_and_never_escalate() {
        let r = escalate(&[h("low", "s1", "npm ERR! code ENOTFOUND registry.npmjs.org", "completed")], "low", Some("low"), None);
        assert!(r["effort"] == "low" && r["stronger_executor"] == false);
        assert!(r["reasons"].as_array().unwrap().iter().any(|x| x.as_str().unwrap().contains("environment")));
    }

    #[test]
    fn format_failures_are_not_a_reasoning_problem() {
        assert_eq!(escalate(&[h("low", "s1", "1 failed: AssertionError", "unparsed")], "low", Some("low"), None)["effort"], "low");
    }

    #[test]
    fn failure_kind_is_conservative() {
        assert_eq!(failure_kind(Some("E   AssertionError: 3 != 4")), "logic_bug");
        assert_eq!(failure_kind(Some("bash: pytest: command not found")), "environment");
        assert_eq!(failure_kind(Some("ModuleNotFoundError: No module named x")), "build_error");
        assert_eq!(failure_kind(Some("something odd")), "unknown");
        assert_eq!(failure_kind(None), "unknown");
    }

    fn set_effort(conn: &Connection, rid: &str, e: &str) {
        conn.execute("UPDATE runs SET mode='primary', metadata=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"effort": {"applied": e}})), rid]).unwrap();
    }

    #[test]
    fn learned_deescalation_needs_verified_samples() {
        let conn = mem();
        let id = "claude:default@sonnet";
        agent(&conn, id, 0);
        for _ in 0..5 {
            let rid = verified_run(&conn, id, "debugging", true, None, 1, None);
            set_effort(&conn, &rid, "low");
        }
        let b = json!({"min": "low", "max": "high"});
        let (best, stats) = learned(&conn, id, "debugging", &b, &config(&conn).unwrap()).unwrap();
        assert!(best == Some("low") && stats["low"]["n"] == 5);
        for _ in 0..4 {
            let rid = verified_run(&conn, id, "debugging", true, None, 1, None);
            set_effort(&conn, &rid, "medium"); // four lucky runs at "medium" are not enough
        }
        assert_eq!(learned(&conn, id, "debugging", &b, &config(&conn).unwrap()).unwrap().0, Some("low"));
    }

    #[test]
    fn learned_reason_text_matches_the_python_repr() {
        let conn = mem();
        let id = "claude:default@sonnet";
        agent(&conn, id, 0);
        for _ in 0..5 {
            let rid = verified_run(&conn, id, "debugging", true, None, 1, None);
            set_effort(&conn, &rid, "low");
        }
        let d = decide(&conn, None, &claude(), &fp(), &[], "int_1", None, "").unwrap();
        assert!(d["reasons"].as_array().unwrap().iter().any(|r| r.as_str().unwrap().ends_with("is enough for this agent in debugging {'n': 5, 'p': 0.778}")));
        assert_eq!(d["recommended"], "low");
    }

    #[test]
    fn shadow_records_but_never_applies() {
        let conn = mem();
        let d = decide(&conn, None, &claude(), &fp(), &[], "int_1", Some("run_1"), "").unwrap();
        assert!(d["mode"] == "shadow" && d["recommended"] == "medium" && d["applied"].is_null() && d["arm"] == "shadow");
        let f: (i64, String, String) = conn.query_row("SELECT enforced, verdict, ref_id FROM gate_findings WHERE subsystem='adaptive_router'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(f, (0, "effort=medium".into(), "run_1".into()));
    }

    #[test]
    fn enforce_applies_with_a_control_holdout() {
        let conn = mem();
        plane::set_mode(&conn, "adaptive_router", "enforce", "calibrated").unwrap();
        let arms: Vec<String> = (0..200).map(|i| decide(&conn, None, &claude(), &fp(), &[], &format!("int_{i}"), None, "").unwrap()["arm"].as_str().unwrap().to_string()).collect();
        let hold = arms.iter().filter(|a| *a == "holdout").count() as f64 / 200.0;
        assert!(hold > 0.1 && hold < 0.3 && arms.iter().filter(|a| *a == "treatment").count() + (hold * 200.0) as usize == 200);
        let d = decide(&conn, None, &claude(), &fp(), &[], "int_0", None, "").unwrap();
        assert_eq!(d["applied"].is_null(), d["arm"] == "holdout"); // stable per intent
        let st = status(&conn).unwrap();
        assert_eq!(st["decisions"], 201);
        assert_eq!(st["arms"]["holdout"].as_i64().unwrap() + st["arms"]["treatment"].as_i64().unwrap(), 201);
    }

    #[test]
    fn retries_are_always_treated_in_enforce() {
        let conn = mem();
        plane::set_mode(&conn, "adaptive_router", "enforce", "x").unwrap();
        let d = decide(&conn, None, &claude(), &fp(), &[h1("medium")], "int_0", None, "").unwrap();
        assert!(d["arm"] == "treatment" && d["applied"] == "high");
        assert_eq!(status(&conn).unwrap()["escalations"], 1);
    }

    #[test]
    fn no_effort_control_means_runtime_default() {
        let conn = mem();
        plane::set_mode(&conn, "adaptive_router", "enforce", "x").unwrap();
        let d = decide(&conn, None, &opencode(), &fp(), &[], "i", None, "").unwrap();
        assert!(d["applied"].is_null() && d["recommended"].is_null());
        assert_eq!(d["reasons"][0], "opencode exposes no effort control");
    }

    #[test]
    fn off_is_inert() {
        let conn = mem();
        plane::set_mode(&conn, "adaptive_router", "off", "rollback").unwrap();
        assert!(decide(&conn, None, &claude(), &fp(), &[], "i", None, "").unwrap()["recommended"].is_null());
        let n: i64 = conn.query_row("SELECT count(*) FROM gate_findings", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    fn nature(label: &'static str, other: &'static str) -> std::sync::Arc<Scripted> {
        Scripted::new(move |_, _| {
            let mut m = serde_json::Map::new();
            m.insert(label.into(), json!(0.8));
            m.insert(other.into(), json!(0.2));
            json!({"nature": choice_ans(label, Value::Object(m))})
        })
    }

    #[test]
    fn unclassifiable_failure_gets_one_semantic_triage_call() {
        let conn = mem();
        plane::set_mode(&conn, "adaptive_router", "enforce", "x").unwrap();
        let c = nature("environment", "logic_bug");
        let pl = DecisionPlane::new(Local(&conn), Some(c.clone()), true);
        let hist = [h("low", "s1", "weird opaque failure xyz", "completed")];
        let d = decide(&conn, Some(&pl), &claude(), &fp(), &hist, "i", None, "").unwrap();
        assert!(c.n_calls() == 1 && d["applied"] == "low" && d["stronger_executor"] == false); // triaged as environment: hold
        let c2 = nature("logic_bug", "environment");
        let pl2 = DecisionPlane::new(Local(&conn), Some(c2), true);
        let hist2 = [h("low", "s1", "another opaque failure abc", "completed")];
        assert_eq!(decide(&conn, Some(&pl2), &claude(), &fp(), &hist2, "i", None, "").unwrap()["applied"], "medium");
    }

    #[test]
    fn config_merge_is_shallow_like_python() {
        let c = merge_config(Some(&json!({"bounds": {"min": "medium", "max": "max"}, "holdout_pct": 50})));
        assert_eq!(c["bounds"], json!({"min": "medium", "max": "max"}));
        assert_eq!(c["holdout_pct"], 50);
        assert_eq!(c["min_samples"], 5);
    }
}
