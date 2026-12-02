//! Port of ctxecon.py: context economics: what each executor's tokens, calls and seconds bought, per ACCEPTED outcome.
//!
//! Pure read of `runs` (usage/2 + cost + evaluations) and, for model-call counts the live row lacks, the archived raw output.
//! Nothing is imputed: a missing figure stays unknown and a ratio is only taken over the runs where BOTH its numerator and
//! denominator were measured (`n_measured` says how many). Definitions (one meaning each; tests pin them):
//! - tokens (run): fresh + cache_read + cache_write + output. cache_write unreported by the runtime (codex, agy) makes it a
//!   lower bound (class `core`); no usable component and no total = class `none`, counted, never summed.
//! - cache_hit_rate: cache_read / (fresh + cache_read + cache_write) over runs that report both fresh and cache_read.
//! - verified accept: accepted AND (verification passed, or a human/known-answer verdict).
//! - per accepted: sum(metric over measured runs) / verified accepts among those same runs; None when there are none.
//! - non-accepted: tokens spent by attempts that did not end accepted, split by the layer a rule can attribute them to.
use crate::error::Result;
use crate::util::round_to;
use crate::{backfill, db};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

/// one attempt making >= this many model calls without being accepted
pub const LOOP_CALLS: i64 = 30;
/// a task needing >= this many attempts without ever being accepted
pub const LOOP_ATTEMPTS: usize = 3;
pub const MIN_ATTEMPTS: usize = 5;
pub const MIN_ACCEPTED: usize = 3;
pub const MIN_COVERAGE: f64 = 0.6;
pub const AVOIDABLE: [&str; 4] = ["EXECUTOR", "CONTEXT", "TOOL", "ROUTING"];
static ENV_DENIAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)operation not permitted|permission denied|not permitted|sandbox").unwrap());

fn int(v: Option<&Value>) -> Option<i64> {
    v.filter(|x| x.is_i64() || x.is_u64()).and_then(Value::as_i64)
}

fn div(a: f64, b: f64) -> Option<f64> {
    (b != 0.0).then(|| round_to(a / b, 3))
}

#[derive(Debug, Clone)]
pub struct Run {
    class: &'static str,
    tokens: Option<i64>,
    fresh: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    output: Option<i64>,
    partial: bool,
    calls: Option<i64>,
    peak_ctx: Option<i64>,
    run_id: String,
    task_id: String,
    agent: String,
    accepted: bool,
    failure_type: Option<String>,
    origin: Option<String>,
    execution: String,
    verified: bool,
    wall: Option<f64>,
    checks: Option<String>,
    bucket: String,
    risk: String,
    stage: String,
}

/// Read-time normalization of a stored usage/2 dict; historical rows are corrected by the measured provider semantics
/// instead of being rewritten.
fn usage(u: &Value, agent_id: &str) -> Run {
    let empty = json!({});
    let u = if u["telemetry"] == "usage/2" { u } else { &empty };
    let g = |k: &str| u.get(k);
    let (mut f, cr, cw, o, tot) = (int(g("input_fresh_tokens")), int(g("cache_read_tokens")), int(g("cache_write_tokens")), int(g("output_tokens")), int(g("total_tokens")));
    // agy input excludes cache reads (cache_read > input in 186/191 runs): total - output = fresh
    if agent_id.starts_with("agy:") && f.is_none() {
        if let (Some(t), Some(o), Some(_)) = (tot, o, cr) {
            f = Some(t - o);
        }
    }
    let class = if f.is_some() && cr.is_some() && cw.is_some() && o.is_some() { "complete" }
        else if f.is_some() && cr.is_some() && o.is_some() { "core" }
        else if tot.is_some() { "total_only" } else { "none" };
    let tokens = match class {
        "complete" | "core" => Some(f.unwrap() + cr.unwrap() + cw.unwrap_or(0) + o.unwrap()),
        "total_only" => tot,
        _ => None,
    };
    let calls = int(g("model_calls")).or_else(|| if agent_id.starts_with("claude:") { int(g("turns")) } else { None });
    Run {
        class, tokens, fresh: f, cache_read: cr, cache_write: cw, output: o, partial: g("usage_partial").is_some_and(crate::security::truthy), calls,
        peak_ctx: int(g("peak_context_tokens")), run_id: String::new(), task_id: String::new(), agent: String::new(), accepted: false, failure_type: None,
        origin: None, execution: String::new(), verified: false, wall: None, checks: None, bucket: String::new(), risk: String::new(), stage: String::new(),
    }
}

/// opencode only: one step_finish per model request in the archived raw output (None when nothing is archived).
fn archived_steps(conn: &Connection, meta: &Value) -> Result<Option<i64>> {
    Ok(backfill::raw_stdout(conn, meta)?.map(|raw| raw.matches("\"type\":\"step_finish\"").count() as i64))
}

/// (layer, basis) for a run that was not accepted. Only rules with a recorded fact fire; competence is never inferred from
/// an infrastructure failure, and ROUTING needs counterfactual evidence this history does not hold.
pub fn attribute(row: &Run, shared: bool) -> (&'static str, String) {
    match row.execution.as_str() {
        "interrupted" => return ("ENVIRONMENT", "run interrupted (daemon restart / kill)".into()),
        "timeout" => {
            return if shared { ("ENVIRONMENT", "the same checks were never accepted by any of several agents".into()) } else { ("EXECUTOR", "wall cap reached while still working".into()) }
        }
        _ => {}
    }
    let (ft, origin) = (row.failure_type.as_deref(), row.origin.as_deref());
    match ft {
        Some("ENVIRONMENT") => ("ENVIRONMENT", format!("failure_type ENVIRONMENT (origin {})", origin.unwrap_or("unknown"))),
        Some("TOOL") => ("TOOL", "failure_type TOOL".into()),
        Some("VERIFICATION") => ("VERIFICATION", format!("verification {}", origin.unwrap_or("unproven"))),
        Some(f @ ("CONTEXT" | "PROMPT" | "SKILL")) => ("CONTEXT", format!("failure_type {f}")),
        Some("MODEL") => ("EXECUTOR", format!("model failure ({})", origin.unwrap_or("unspecified"))),
        _ => ("UNKNOWN", "no failure attribution recorded".into()),
    }
}

pub fn runs(conn: &Connection, since: Option<&str>) -> Result<Vec<Run>> {
    let mut ev: HashMap<String, HashMap<String, Value>> = HashMap::new();
    let mut st = conn.prepare_cached("SELECT run_id, evaluator_type, evidence FROM evaluations")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
        let (rid, ty, evid) = r?;
        let v = db::loads(evid.as_deref())?.filter(crate::security::truthy).unwrap_or_else(|| json!({}));
        ev.entry(rid).or_default().insert(ty, v);
    }
    let mut out = vec![];
    let mut st = conn.prepare_cached(
        "SELECT r.run_id, r.task_id, r.agent_id, r.status, r.accepted, r.failure_type, r.execution_status,
                r.verification_status, r.acceptance_source, r.usage, r.cost, r.metadata, r.started_at, r.ended_at,
                t.bucket, COALESCE(json_extract(rd.fingerprint,'$.risk'), t.risk) AS risk, p.stage FROM runs r JOIN tasks t ON t.task_id=r.task_id
                LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata,'$.routing_id')
                JOIN missions m ON m.mission_id=r.mission_id LEFT JOIN projects p ON p.project_id=m.project_id
                WHERE r.mode='primary' AND r.ended_at IS NOT NULL AND (? IS NULL OR r.started_at>=?)
                ORDER BY r.started_at")?;
    type Raw = (String, String, String, String, Option<i64>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>,
                Option<String>, Option<String>, Option<String>);
    let rows: Vec<Raw> = st
        .query_map(rusqlite::params![since, since], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(14)?,
                r.get::<_, Option<rusqlite::types::Value>>(15)?.and_then(|v| if let rusqlite::types::Value::Text(s) = v { Some(s) } else { None }), r.get(16)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let obj = |t: &Option<String>| -> Result<Value> { Ok(db::loads(t.as_deref())?.filter(crate::security::truthy).unwrap_or_else(|| json!({}))) };
    for (run_id, task_id, agent, status, accepted, failure, exec, ver, acc_src, usage_t, cost_t, meta_t, bucket, risk, stage) in rows {
        let meta = obj(&meta_t)?;
        let cost = obj(&cost_t)?;
        let mut u = usage(&obj(&usage_t)?, &agent);
        if u.calls.is_none() && agent.starts_with("opencode:") {
            u.calls = archived_steps(conn, &meta)?;
        }
        let checks = meta.get("checks").filter(|c| crate::security::truthy(c));
        let origin = ev.get(&run_id).and_then(|m| m.get("deterministic")).and_then(|d| d.get("origin")).and_then(Value::as_str).map(String::from);
        out.push(Run {
            run_id, task_id, agent, accepted: accepted == Some(1), failure_type: failure, origin,
            execution: exec.filter(|e| !e.is_empty()).unwrap_or(status),
            verified: accepted == Some(1) && (ver.as_deref() == Some("passed") || matches!(acc_src.as_deref(), Some("human" | "known_answer"))),
            wall: cost.get("wall_time_s").and_then(Value::as_f64),
            checks: checks.map(|c| Sha1::digest(db::dumps(c).as_bytes()).iter().take(5).map(|b| format!("{b:02x}")).collect()),
            bucket: bucket.filter(|b| !b.is_empty()).unwrap_or_else(|| "?".into()),
            risk: risk.filter(|b| !b.is_empty()).unwrap_or_else(|| "?".into()),
            stage: stage.filter(|b| !b.is_empty()).unwrap_or_else(|| "?".into()),
            ..u
        });
    }
    Ok(out)
}

/// Check sets that >= 2 distinct agents ran and that no attempt ever got accepted: the tasks, not the agents, are the suspect.
fn shared_failures(rows: &[Run]) -> HashSet<String> {
    let mut by: HashMap<&str, Vec<&Run>> = HashMap::new();
    for r in rows {
        if let Some(c) = &r.checks {
            by.entry(c).or_default().push(r);
        }
    }
    by.into_iter().filter(|(_, v)| v.iter().map(|r| &r.agent).collect::<HashSet<_>>().len() >= 2 && !v.iter().any(|r| r.accepted)).map(|(k, _)| k.to_string()).collect()
}

fn per_accepted(rs: &[&Run], key: impl Fn(&Run) -> Option<f64>) -> Value {
    let m: Vec<(&Run, f64)> = rs.iter().filter_map(|r| key(r).map(|v| (*r, v))).collect();
    let acc = m.iter().filter(|(r, _)| r.verified).count();
    json!({"value": div(m.iter().map(|(_, v)| v).sum(), acc as f64), "n_measured": m.len(), "verified_accepted_in_measured": acc})
}

fn group(rs: &[&Run], shared: &HashSet<String>) -> Value {
    let n = rs.len();
    let acc = rs.iter().filter(|r| r.accepted).count();
    let mut cls: BTreeMap<&str, usize> = BTreeMap::new();
    for r in rs {
        *cls.entry(r.class).or_default() += 1;
    }
    let known: Vec<&&Run> = rs.iter().filter(|r| r.tokens.is_some()).collect();
    let cache: Vec<&&Run> = rs.iter().filter(|r| r.fresh.is_some() && r.cache_read.is_some()).collect();
    let inp: i64 = cache.iter().map(|r| r.fresh.unwrap() + r.cache_read.unwrap() + r.cache_write.unwrap_or(0)).sum();
    let (mut by_layer, mut basis): (BTreeMap<&str, i64>, Map<String, Value>) = (BTreeMap::new(), Map::new());
    let mut na_unknown = 0;
    for r in rs {
        if r.accepted {
            continue;
        }
        let (layer, why) = attribute(r, r.checks.as_ref().is_some_and(|c| shared.contains(c)));
        basis.insert(layer.into(), json!(why));
        match r.tokens {
            None => na_unknown += 1,
            Some(t) => *by_layer.entry(layer).or_default() += t,
        }
    }
    let na_tokens: i64 = by_layer.values().sum();
    let calls_cov = div(rs.iter().filter(|r| r.calls.is_some()).count() as f64, n as f64);
    let token_cov = div(known.len() as f64, n as f64);
    let mut flags: Vec<&str> = vec![];
    if n < MIN_ATTEMPTS || acc < MIN_ACCEPTED {
        flags.push("insufficient_sample");
    }
    if token_cov.unwrap_or(0.0) < MIN_COVERAGE {
        flags.push("low_usage_coverage");
    }
    let c = |k: &str| cls.get(k).copied().unwrap_or(0);
    if c("core") > 0 || c("complete") < known.len() {
        flags.push("cache_write_unreported_lower_bound");
    }
    if calls_cov.is_none_or(|x| x == 0.0) {
        flags.push("calls_unavailable");
    }
    if rs.iter().any(|r| r.partial) {
        flags.push("partial_usage_on_killed_runs");
    }
    if by_layer.get("EXECUTOR").is_some_and(|e| *e != 0 && (*e as f64) > na_tokens as f64 / 2.0) {
        flags.push("non_accepted_dominated_by_wall_cap");
    }
    let verified = rs.iter().filter(|r| r.verified).count();
    let known_total: i64 = known.iter().map(|r| r.tokens.unwrap()).sum();
    let confidence = if flags.is_empty() && acc >= 10 { "high" } else if !flags.contains(&"insufficient_sample") && !flags.contains(&"low_usage_coverage") { "medium" } else { "low" };
    json!({"attempts": n, "accepted": acc, "verified_accepted": verified,
        "usage_coverage": {"tokens": token_cov, "calls": calls_cov, "wall": div(rs.iter().filter(|r| r.wall.is_some()).count() as f64, n as f64), "classes": cls},
        "tokens": {"known_total": known_total, "fresh": cache.iter().map(|r| r.fresh.unwrap()).sum::<i64>(),
                   "cache_read": cache.iter().map(|r| r.cache_read.unwrap()).sum::<i64>(),
                   "cache_write": cache.iter().map(|r| r.cache_write.unwrap_or(0)).sum::<i64>(),
                   "output": rs.iter().filter_map(|r| r.output).sum::<i64>(),
                   "cache_hit_rate": div(cache.iter().map(|r| r.cache_read.unwrap()).sum::<i64>() as f64, inp as f64), "cache_runs": cache.len()},
        "per_verified_accepted": {"tokens": per_accepted(rs, |r| r.tokens.map(|t| t as f64)), "calls": per_accepted(rs, |r| r.calls.map(|t| t as f64)),
                                  "wall_s": per_accepted(rs, |r| r.wall)},
        "calls": {"total": rs.iter().filter_map(|r| r.calls).sum::<i64>(), "peak_context": rs.iter().filter_map(|r| r.peak_ctx).max()},
        "non_accepted": {"tokens": na_tokens, "share_of_known": div(na_tokens as f64, known_total as f64), "unknown_usage_attempts": na_unknown,
                         "by_layer": by_layer, "basis": basis,
                         "avoidable_candidate_tokens": AVOIDABLE.iter().map(|k| by_layer.get(k).copied().unwrap_or(0)).sum::<i64>()},
        "confidence": confidence, "flags": flags})
}

/// task signature (bucket) x agent x risk x project stage. Comparisons between agents inside one cell are flagged invalid
/// when they rest on unequal measurements.
pub fn baseline(conn: &Connection, since: Option<&str>) -> Result<Value> {
    let rows = runs(conn, since)?;
    let shared = shared_failures(&rows);
    let mut cells: BTreeMap<(&str, &str, &str, &str), Vec<&Run>> = BTreeMap::new();
    for r in &rows {
        cells.entry((&r.bucket, &r.agent, &r.risk, &r.stage)).or_default().push(r);
    }
    let out: Vec<(Value, (String, String, String))> = cells
        .iter()
        .map(|(k, v)| {
            let mut g = group(v, &shared);
            let o = g.as_object_mut().unwrap();
            o.insert("signature".into(), json!(k.0));
            o.insert("agent".into(), json!(k.1));
            o.insert("risk".into(), json!(k.2));
            o.insert("stage".into(), json!(k.3));
            (g, (k.0.into(), k.2.into(), k.3.into()))
        })
        .collect();
    let mut comp: Vec<((String, String, String), Vec<&Value>)> = vec![];
    for (g, k) in &out {
        match comp.iter_mut().find(|(ck, _)| ck == k) {
            Some((_, v)) => v.push(g),
            None => comp.push((k.clone(), vec![g])),
        }
    }
    let mut invalid = vec![];
    for (k, gs) in &comp {
        if gs.len() < 2 {
            continue;
        }
        let mut why: Vec<String> = gs.iter().flat_map(|g| g["flags"].as_array().unwrap().iter().filter_map(Value::as_str))
            .filter(|f| ["insufficient_sample", "low_usage_coverage", "calls_unavailable"].contains(f)).map(String::from).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        if gs.iter().map(|g| g["usage_coverage"]["classes"]["complete"].as_i64().unwrap_or(0) > 0).collect::<HashSet<_>>().len() > 1 {
            why.push("mixed_cache_write_reporting".into());
        }
        if !why.is_empty() {
            invalid.push(json!({"cell": [k.0, k.1, k.2], "agents": gs.iter().map(|g| g["agent"].clone()).collect::<Vec<_>>(), "reasons": why}));
        }
    }
    Ok(json!({"cells": out.into_iter().map(|x| x.0).collect::<Vec<_>>(), "invalid_comparisons": invalid, "shared_failure_check_sets": shared.len()}))
}

pub fn report(conn: &Connection, since: Option<&str>) -> Result<Value> {
    let rows = runs(conn, since)?;
    let shared = shared_failures(&rows);
    let mut by: BTreeMap<&str, Vec<&Run>> = BTreeMap::new();
    let mut tasks: Vec<(&str, Vec<bool>)> = vec![];
    for r in &rows {
        by.entry(&r.agent).or_default().push(r);
        match tasks.iter_mut().find(|(t, _)| *t == r.task_id) {
            Some((_, v)) => v.push(r.accepted),
            None => tasks.push((&r.task_id, vec![r.accepted])),
        }
    }
    let agents: Vec<Value> = by
        .iter()
        .map(|(a, rs)| {
            let mut g = group(rs, &shared);
            let o = g.as_object_mut().unwrap();
            o.insert("agent".into(), json!(a));
            o.insert("wall_s".into(), json!(round_to(rs.iter().map(|r| r.wall.unwrap_or(0.0)).sum::<f64>(), 1)));
            g
        })
        .collect();
    let loops: Vec<Value> = rows.iter().filter(|r| r.calls.is_some_and(|c| c >= LOOP_CALLS) && !r.accepted)
        .map(|r| json!({"run_id": r.run_id, "agent": r.agent, "calls": r.calls, "tokens": r.tokens})).collect();
    let stuck: Vec<&str> = tasks.iter().filter(|(_, v)| v.len() >= LOOP_ATTEMPTS && !v.iter().any(|x| *x)).map(|(t, _)| *t).collect();
    let last20 = |v: Vec<Value>| -> Vec<Value> { v[v.len().saturating_sub(20)..].to_vec() };
    Ok(json!({"by_agent": agents,
              "loops": {"long_unaccepted_attempts": last20(loops), "tasks_without_accept": last20(stuck.iter().map(|s| json!(s)).collect())},
              "thresholds": {"loop_calls": LOOP_CALLS, "loop_attempts": LOOP_ATTEMPTS}}))
}

/// Where one opencode run's tokens went, from its archived raw output (compact: counts and hashes, no transcript).
pub fn diagnose_opencode(raw: &str) -> Value {
    let (mut steps, mut tools, mut cmds): (Vec<(i64, i64)>, Vec<(String, i64)>, HashMap<String, i64>) = (vec![], vec![], HashMap::new());
    let (mut outs, mut denials, mut shell_timeouts, mut big) = (0i64, 0i64, 0i64, vec![]);
    let num = |v: &Value| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0);
    for line in raw.lines().filter(|l| l.starts_with('{')) {
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let part = e.get("part").filter(|p| crate::security::truthy(p)).cloned().unwrap_or_else(|| json!({}));
        match e["type"].as_str() {
            Some("step_finish") => {
                let t = &part["tokens"];
                let c = &t["cache"];
                steps.push((num(&t["input"]) + num(&c["read"]) + num(&c["write"]), num(&t["total"])));
            }
            Some("tool_use") => {
                let st = &part["state"];
                let name = part["tool"].as_str().map_or("null".to_string(), String::from);
                match tools.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, c)) => *c += 1,
                    None => tools.push((name.clone(), 1)),
                }
                let o = st["output"].as_str().unwrap_or("");
                outs += o.chars().count() as i64;
                big.push(o.chars().count() as i64);
                denials += ENV_DENIAL.is_match(o) as i64;
                shell_timeouts += o.contains("exceeding timeout") as i64;
                if name == "bash" {
                    let cmd = st["input"]["command"].as_str().map_or_else(|| if st["input"].get("command").is_some() { crate::util::py_str(&st["input"]["command"]) } else { String::new() }, String::from);
                    *cmds.entry(Sha1::digest(cmd.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect()).or_default() += 1;
                }
            }
            _ => {}
        }
    }
    if steps.is_empty() {
        return json!({});
    }
    let (first, peak, total) = (steps[0].0, steps.iter().map(|s| s.0).max().unwrap(), steps.iter().map(|s| s.1).sum::<i64>());
    tools.sort_by_key(|t| std::cmp::Reverse(t.1)); // most_common: stable, ties keep first-seen order
    big.sort_by_key(|b| std::cmp::Reverse(*b));
    let last = raw.trim_end().lines().last().unwrap_or("");
    json!({"model_calls": steps.len(), "tool_calls": tools.iter().map(|t| t.1).sum::<i64>(),
           "tools": tools.iter().take(6).map(|(k, v)| (k.clone(), json!(v))).collect::<Map<String, Value>>(),
           "first_request_tokens": first, "peak_context_tokens": peak, "context_growth_x": div(peak as f64, first as f64),
           "fixed_prefix_share": div((first * steps.len() as i64) as f64, total as f64), "tool_output_chars": outs,
           "largest_tool_outputs": big.iter().take(3).collect::<Vec<_>>(),
           "repeated_bash_commands": cmds.values().filter(|v| **v > 1).map(|v| v - 1).sum::<i64>(),
           "environment_denials": denials, "shell_timeouts": shell_timeouts, "total_tokens": total, "last_step_unfinished": last.contains("\"step_start\"")})
}

/// Per non-accepted opencode run of the named models, with its layer and the measured causes (archive only; no model runs).
pub fn diagnose(conn: &Connection, since: Option<&str>, agents: &[&str], limit: usize) -> Result<Vec<Value>> {
    let rows = runs(conn, since)?;
    let shared = shared_failures(&rows);
    let mut out: Vec<(i64, Value)> = vec![];
    for r in &rows {
        if r.accepted || !r.agent.starts_with("opencode:") || !agents.iter().any(|a| r.agent.contains(a)) {
            continue;
        }
        let meta: Option<String> = conn.prepare_cached("SELECT metadata FROM runs WHERE run_id=?")?.query_row([&r.run_id], |x| x.get(0))?;
        let meta = db::loads(meta.as_deref())?.filter(crate::security::truthy).unwrap_or_else(|| json!({}));
        let raw = backfill::raw_stdout(conn, &meta)?.filter(|s| !s.is_empty());
        let mut d = raw.map_or_else(|| json!({}), |r| diagnose_opencode(&r));
        let (layer, why) = attribute(r, r.checks.as_ref().is_some_and(|c| shared.contains(c)));
        let o = d.as_object_mut().unwrap();
        o.insert("run_id".into(), json!(r.run_id));
        o.insert("agent".into(), json!(r.agent));
        o.insert("layer".into(), json!(layer));
        o.insert("basis".into(), json!(why));
        o.insert("tokens".into(), json!(r.tokens));
        out.push((-r.tokens.unwrap_or(0), d));
    }
    out.sort_by_key(|x| x.0);
    Ok(out.into_iter().take(limit).map(|x| x.1).collect())
}

pub fn default_diagnose_agents() -> [&'static str; 4] {
    ["mimo", "space-bunny", "longcat", "big-pickle"]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{usage2, U2};
    use crate::testutil::{agent, mem, task};

    fn run(c: &Connection, agent_id: &str, accepted: i64, usage: &Value, ids: Option<(String, String)>, execution: &str, failure: Option<&str>) -> (String, String) {
        let (mid, tid) = ids.unwrap_or_else(|| task(c, "implement"));
        let t = db::now();
        c.execute(
            "INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, usage, cost, execution_status, verification_status, failure_type)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            rusqlite::params![db::new_id("run"), mid, tid, agent_id, t, t, "done", accepted, db::dumps(usage), db::dumps(&json!({"wall_time_s": 10.0})), execution,
                              if accepted != 0 { "passed" } else { "failed" }, failure]).unwrap();
        (mid, tid)
    }

    fn u(fresh: i64, cr: i64, cw: Option<i64>, out: i64, calls: Option<i64>) -> Value {
        usage2(U2 { fresh: json!(fresh), cache_read: json!(cr), cache_write: json!(cw), output: json!(out), extra: vec![("model_calls", json!(calls))], ..Default::default() })
    }

    fn simple(c: &Connection, a: &str, acc: i64, usage: &Value) {
        run(c, a, acc, usage, None, "completed", None);
    }

    fn cell(c: &Connection, a: &str) -> Value {
        report(c, None).unwrap()["by_agent"].as_array().unwrap().iter().find(|g| g["agent"] == a).unwrap().clone()
    }

    #[test]
    fn per_verified_accepted_definitions() {
        let c = mem();
        agent(&c, "a", 0);
        simple(&c, "a", 1, &u(100, 900, Some(0), 100, Some(4)));
        simple(&c, "a", 0, &u(100, 0, Some(0), 100, Some(40)));
        simple(&c, "a", 1, &u(50, 50, Some(0), 0, Some(2)));
        let g = cell(&c, "a");
        assert_eq!((g["attempts"].as_i64(), g["accepted"].as_i64(), g["verified_accepted"].as_i64()), (Some(3), Some(2), Some(2)));
        assert_eq!(g["tokens"]["known_total"], 1100 + 200 + 100);
        assert_eq!(g["tokens"]["cache_hit_rate"], round_to(950.0 / 1200.0, 3)); // cache_read 950 over fresh+cache_read 1200
        let t = &g["per_verified_accepted"];
        assert!(t["tokens"]["value"] == 700.0 && t["calls"]["value"] == 23.0); // 1400/2, 46/2: the failed attempt is charged
        assert!(g["non_accepted"]["tokens"] == 200 && g["non_accepted"]["share_of_known"] == round_to(200.0 / 1400.0, 3));
    }

    #[test]
    fn unknown_stays_unknown_and_never_enters_ratios() {
        let c = mem();
        agent(&c, "a", 0);
        simple(&c, "a", 1, &u(100, 900, Some(0), 100, Some(4)));
        simple(&c, "a", 1, &json!({})); // no telemetry at all
        simple(&c, "a", 1, &usage2(U2 { cache_read: json!(5), ..Default::default() })); // nothing usable
        let g = cell(&c, "a");
        assert_eq!(g["usage_coverage"]["tokens"], round_to(1.0 / 3.0, 3));
        assert_eq!(g["usage_coverage"]["classes"], json!({"complete": 1, "none": 2}));
        assert_eq!(g["per_verified_accepted"]["tokens"], json!({"value": 1100.0, "n_measured": 1, "verified_accepted_in_measured": 1}));
        assert!(g["flags"].as_array().unwrap().contains(&json!("low_usage_coverage")) && g["confidence"] == "low");
    }

    #[test]
    fn missing_cache_write_is_a_lower_bound_not_unknown_not_zero() {
        // codex/agy never report cache_write: the run still counts (class core), flagged as a lower bound.
        let c = mem();
        agent(&c, "codex:x", 0);
        simple(&c, "codex:x", 1, &u(100, 900, None, 100, None));
        let g = cell(&c, "codex:x");
        assert!(g["usage_coverage"]["classes"] == json!({"core": 1}) && g["tokens"]["known_total"] == 1100);
        let f = g["flags"].as_array().unwrap();
        assert!(f.contains(&json!("cache_write_unreported_lower_bound")) && f.contains(&json!("calls_unavailable")));
        assert!(g["per_verified_accepted"]["calls"]["value"].is_null()); // unknown calls are not 0 calls
    }

    #[test]
    fn agy_historical_row_fresh_is_derived_from_total_minus_output() {
        let c = mem();
        agent(&c, "agy:x", 0);
        let old = usage2(U2 { cache_read: json!(3000), output: json!(40), total: json!(340), total_source: Some("reported"), ..Default::default() }); // pre-fix row shape
        simple(&c, "agy:x", 1, &old);
        let g = cell(&c, "agy:x");
        assert!(g["tokens"]["fresh"] == 300 && g["tokens"]["known_total"] == 300 + 3000 + 40);
    }

    #[test]
    fn cumulative_never_double_counted_in_aggregates() {
        let c = mem();
        agent(&c, "a", 0);
        for i in 0..3 {
            simple(&c, "a", 1, &u(10 + i, 100 * (i + 1), Some(1), 5, Some(1)));
        }
        let t = &cell(&c, "a")["tokens"];
        let s = |k: &str| t[k].as_i64().unwrap();
        assert_eq!(s("fresh") + s("cache_read") + s("cache_write") + s("output"), s("known_total"));
        assert_eq!(s("known_total"), (0..3).map(|i| 10 + i + 100 * (i + 1) + 1 + 5).sum::<i64>());
    }

    #[test]
    fn attribution_does_not_blame_the_agent_for_infrastructure() {
        let c = mem();
        agent(&c, "a", 0);
        let us = u(10, 90, Some(0), 0, Some(1));
        run(&c, "a", 0, &us, None, "timeout", None);
        run(&c, "a", 0, &us, None, "interrupted", Some("ENVIRONMENT"));
        run(&c, "a", 0, &us, None, "completed", Some("MODEL"));
        run(&c, "a", 0, &us, None, "completed", None);
        let na = cell(&c, "a")["non_accepted"].clone();
        assert_eq!(na["by_layer"], json!({"EXECUTOR": 200, "ENVIRONMENT": 100, "UNKNOWN": 100}));
        assert_eq!(na["avoidable_candidate_tokens"], 200); // ENVIRONMENT/UNKNOWN are never called avoidable
    }

    #[test]
    fn same_checks_failing_for_several_agents_blames_the_task_not_the_agent() {
        let c = mem();
        for a in ["a", "b"] {
            agent(&c, a, 0);
            let ids = task(&c, "implement");
            run(&c, a, 0, &u(10, 90, Some(0), 0, Some(1)), Some(ids.clone()), "timeout", None);
            c.execute("UPDATE runs SET metadata=? WHERE task_id=?", rusqlite::params![db::dumps(&json!({"checks": ["swift build"]})), ids.1]).unwrap();
        }
        for a in ["a", "b"] {
            assert_eq!(cell(&c, a)["non_accepted"]["by_layer"], json!({"ENVIRONMENT": 100}));
        }
    }

    #[test]
    fn baseline_flags_invalid_comparison_and_small_samples() {
        let c = mem();
        agent(&c, "claude:a", 0);
        agent(&c, "agy:b", 0);
        simple(&c, "claude:a", 1, &u(1, 1, Some(1), 1, Some(2)));
        simple(&c, "agy:b", 1, &u(1, 1, None, 1, None));
        let b = baseline(&c, None).unwrap();
        let cells = b["cells"].as_array().unwrap();
        assert!(cells.len() == 2 && cells.iter().all(|g| g["flags"].as_array().unwrap().contains(&json!("insufficient_sample"))));
        assert!(b["invalid_comparisons"][0]["reasons"].as_array().unwrap().contains(&json!("mixed_cache_write_reporting")));
    }

    #[test]
    fn loops_use_known_calls_only() {
        let c = mem();
        agent(&c, "a", 0);
        simple(&c, "a", 0, &u(100, 0, Some(0), 10, Some(40)));
        simple(&c, "a", 0, &u(100, 0, Some(0), 10, None));
        let l = report(&c, None).unwrap()["loops"]["long_unaccepted_attempts"].clone();
        assert_eq!(l.as_array().unwrap().iter().map(|x| x["calls"].as_i64().unwrap()).collect::<Vec<_>>(), [40]);
    }

    #[test]
    fn task_with_repeated_attempts_and_no_accept_is_stuck() {
        let c = mem();
        agent(&c, "a", 0);
        let us = u(100, 0, Some(0), 10, Some(1));
        let ids = run(&c, "a", 0, &us, None, "completed", None);
        run(&c, "a", 0, &us, Some(ids.clone()), "completed", None);
        run(&c, "a", 0, &us, Some(ids.clone()), "completed", None);
        assert_eq!(report(&c, None).unwrap()["loops"]["tasks_without_accept"], json!([ids.1]));
    }

    #[test]
    fn diagnose_opencode_measures_prefix_growth_and_repeats() {
        let step = |inp: i64, read: i64| json!({"type": "step_finish", "part": {"tokens": {"total": inp + read + 10, "input": inp, "output": 10, "reasoning": 0, "cache": {"read": read, "write": 0}}}});
        let tool = |cmd: &str, o: &str| json!({"type": "tool_use", "part": {"tool": "bash", "state": {"input": {"command": cmd}, "output": o}}});
        let raw = [tool("ls", "Operation not permitted"), step(1000, 0), tool("ls", "x"), step(100, 1000), step(100, 2000)].iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n");
        let d = diagnose_opencode(&raw);
        assert_eq!((d["model_calls"].as_i64(), d["tool_calls"].as_i64(), d["first_request_tokens"].as_i64(), d["peak_context_tokens"].as_i64()), (Some(3), Some(2), Some(1000), Some(2100)));
        assert!(d["context_growth_x"] == 2.1 && d["repeated_bash_commands"] == 1 && d["environment_denials"] == 1);
        assert_eq!(d["fixed_prefix_share"], round_to(3.0 * 1000.0 / d["total_tokens"].as_f64().unwrap(), 3));
    }
}
