//! Port of swarm.py: progressive swarm for genuinely frontier problems: scale promising branches, not agent counts.
//!
//! seed diverse hypotheses (small budgets) -> score (Ollaya frontier-gate + evidence density) -> prune duplicates and dead
//! ends -> expand the best branch -> deterministic synthesis packet -> independent verification (checks or the Sovereign).
//! Enabled only after empirical single-agent routing is reliable. The orchestrator's `archive_raw` is injected (`Archive`).
use crate::adapters::{execute, ExecResult, Runner};
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::lanes::{JobLane, LaneError};
use crate::plane::PlaneClient;
use crate::util::{char_slice, py_str};
use crate::{autocompact, db, mandate as mandates, memory, ollaya, router, verify};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub const SEEDS: usize = 3;
/// seeds + expansions
pub const MAX_AGENTS: usize = 5;
/// seed round + one expansion round
pub const MAX_DEPTH: usize = 2;
pub const SEED_TIMEOUT_S: i64 = 300;
pub const DEFAULT_TOKEN_BUDGET: i64 = 400_000;
pub const UNKNOWN_USAGE_ESTIMATE: i64 = 100_000;
pub const READY_MIN_RUNS: usize = 10;
pub const READY_MIN_ACCEPT: f64 = 0.7;
pub const KEEP: [&str; 3] = ["promising", "novel", "needs_more_compute"];
pub const BRANCH_FIELDS: [&str; 1] = ["HYPOTHESIS"];

/// `orchestrator.archive_raw(conn, settings, res) -> artifacts list`.
pub type Archive<'a> = dyn Fn(&Connection, &Settings, &ExecResult) -> Result<Value> + 'a;

/// None when single-agent empirical routing is reliable enough to justify Agent Tax; else the reason.
pub fn readiness(conn: &Connection) -> Result<Option<String>> {
    let rows: Vec<i64> = conn
        .prepare_cached(
            "SELECT r.accepted FROM runs r JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
             WHERE r.mode='primary' AND r.verified=1 AND r.accepted IS NOT NULL AND rd.exploration=0")?
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if rows.len() < READY_MIN_RUNS {
        return Ok(Some(format!("only {} verified exploitation runs (< {READY_MIN_RUNS})", rows.len())));
    }
    let rate = rows.iter().sum::<i64>() as f64 / rows.len() as f64;
    if rate < READY_MIN_ACCEPT {
        return Ok(Some(format!("exploitation acceptance {rate:.2} < {}", db::py_float_repr(READY_MIN_ACCEPT))));
    }
    let measured: i64 = conn
        .prepare_cached("SELECT count(*) FROM (SELECT r.agent_id FROM evaluations e JOIN runs r ON r.run_id=e.run_id WHERE e.counts_for_merit=1 GROUP BY r.agent_id HAVING count(*) >= ?)")?
        .query_row([router::MIN_SAMPLES as i64], |r| r.get(0))?;
    if measured < 2 {
        return Ok(Some(format!("only {measured} agents with >= {} verified samples", router::MIN_SAMPLES)));
    }
    Ok(None)
}

/// Swarm only for frontier work: the Sovereign asked, or hard + spawn-controller confidently says yes.
pub fn frontier(conn: &Connection, client: Option<&Arc<dyn PlaneClient>>, text: &str, fp: &Value, requested: bool, intent_id: Option<&str>) -> Result<(bool, String)> {
    if requested {
        return Ok((true, "requested by the Sovereign".into()));
    }
    let Some(client) = client.filter(|_| fp["complexity"].as_f64().unwrap_or(0.0) >= 3.0) else { return Ok((false, "not a frontier task".into())) };
    let d = match ollaya::consult(conn, client, "spawn-controller", text, intent_id, None) {
        Ok(d) => d,
        Err(Error::Unavailable(_)) => return Ok((false, "spawn-controller unavailable".into())),
        Err(e) => return Err(e),
    };
    let (yes, conf) = d.get("spawn").map(|(v, c)| (crate::security::truthy(v), *c)).unwrap_or((false, 0.0));
    Ok((yes && conf >= 0.6, format!("spawn-controller {} ({conf:.2})", if yes { "yes" } else { "no" })))
}

/// Different runtimes first (diversity of hypotheses), cheapest tier within each, never frontier tier.
pub fn diverse(agents: &[Value], k: usize) -> Vec<Value> {
    let tier = |a: &Value| a["metadata"]["tier"].as_i64().unwrap_or(2);
    let mut pool: Vec<&Value> = agents.iter().filter(|a| a["enforces"].as_array().is_some_and(|e| e.iter().any(|x| x == "read")) && tier(a) < router::FRONTIER_TIER).collect();
    pool.sort_by(|a, b| tier(a).cmp(&tier(b)).then_with(|| py_str(&a["agent_id"]).cmp(&py_str(&b["agent_id"]))));
    let (mut picked, mut seen): (Vec<&Value>, Vec<String>) = (vec![], vec![]);
    for a in &pool {
        let ad = py_str(&a["adapter"]);
        if !seen.contains(&ad) {
            seen.push(ad);
            picked.push(a);
        }
    }
    let rest: Vec<&Value> = pool.iter().filter(|a| !picked.iter().any(|p| std::ptr::eq(*p, **a))).copied().collect();
    picked.extend(rest);
    picked.into_iter().take(k).cloned().collect()
}

#[derive(Debug, Clone)]
pub struct Branch {
    pub task_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub ret: Option<Value>,
    pub failure: Option<String>,
    pub tokens: i64,
    pub output_chars: usize,
    pub evidence_density: f64,
    pub verdict: Option<String>,
}

impl Branch {
    pub fn to_value(&self) -> Value {
        json!({"task_id": self.task_id, "run_id": self.run_id, "agent_id": self.agent_id, "return": self.ret, "failure": self.failure, "tokens": self.tokens,
               "output_chars": self.output_chars, "evidence_density": self.evidence_density, "verdict": self.verdict})
    }

    fn kept(&self) -> bool {
        self.verdict.as_deref().is_some_and(|v| KEEP.contains(&v))
    }

    fn hypothesis(&self) -> Value {
        let r = self.ret.clone().unwrap_or_else(|| json!({}));
        let found = [&r["HYPOTHESIS"], &r["RESULT"]].into_iter().find(|v| crate::security::truthy(v)).cloned();
        found.unwrap_or(Value::Null)
    }
}

struct Ctx<'a> {
    conn: &'a Connection,
    settings: &'a Settings,
    mission_id: &'a str,
    intent: &'a Value,
    fp: &'a Value,
    project_path: &'a str,
    run: Option<&'a Runner<'a>>,
    archive: &'a Archive<'a>,
}

fn branch(cx: &Ctx, parent_task: &str, agent: &Value, text: &str, depth: usize, idx: usize, budget: i64) -> Result<Branch> {
    let conn = cx.conn;
    let (tid, rid) = (db::new_id("tsk"), db::new_id("run"));
    let desc = if depth == 0 { text.to_string() } else { format!("Develop and test this hypothesis further: {text}") };
    conn.execute("INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?,?)",
                 rusqlite::params![tid, cx.mission_id, parent_task, cx.fp["bucket"].as_str(), desc, db::dumps(cx.fp), db::now()])?;
    let mut intent = cx.intent.clone();
    intent["desired_outcome"] = json!(desc);
    let mut m = mandates::build_mandate(mandates::MandateArgs {
        intent, mission_id: cx.mission_id, task_id: &tid, fingerprint: cx.fp.clone(), write: false, verify_cmds: vec![], lessons: vec![], timeout_s: budget, ..Default::default()
    })?;
    m["constraints"].as_array_mut().ok_or_else(|| Error::Value("constraints".into()))?.push(json!("Propose ONE concrete hypothesis or approach, with checkable evidence; say so if it is a dead end"));
    m["return_contract"]["fields"] = json!(mandates::RETURN_FIELDS.iter().chain(BRANCH_FIELDS.iter()).collect::<Vec<_>>());
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 rusqlite::params![m["mandate_id"].as_str(), tid, db::dumps(&m), mandates::digest(&m)?, db::now()])?;
    let rte = db::new_id("rte");
    let aid = py_str(&agent["agent_id"]);
    conn.execute(
        "INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, fingerprint, candidates, rationale, policy_version, created_at) VALUES (?,?,?,?,?,?,?,?,?)",
        rusqlite::params![rte, tid, aid, 0, db::dumps(cx.fp), "[]", format!("{aid}: swarm {} {idx} (runtime diversity, depth {depth})", if depth == 0 { "seed" } else { "expansion" }), "swarm/1", db::now()])?;
    let workdir = Path::new(cx.project_path);
    conn.execute(
        "INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version, workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![rid, cx.mission_id, tid, m["mandate_id"].as_str(), aid, agent["model"].as_str(), agent["provider"].as_str(), "primary", mandates::PROMPT_VERSION,
                          cx.project_path, db::now(), "running", db::dumps(&json!({"routing_id": rte, "swarm": {"depth": depth, "index": idx}}))])?;
    let res = execute(agent, &autocompact::render(conn, &m)?, workdir, false, budget, cx.run, None, &[])?;
    let wr = mandates::parse_worker_return(res.final_text.as_deref());
    let failure = verify::attribute(&res, wr.as_ref(), None, false, &[], false, false);
    let cost = verify::cost_vector(&res, "", 0.0, 0, 0);
    let status = if res.error.as_deref().is_some_and(|e| !e.is_empty()) { "error".to_string() } else { wr.as_ref().and_then(|w| w["STATUS"].as_str()).unwrap_or("unparsed").to_lowercase() };
    let artifacts = (cx.archive)(conn, cx.settings, &res)?;
    conn.execute(
        "UPDATE runs SET ended_at=?, status=?, failure_type=?, worker_return=?, usage=?, cost=?, execution_status=?, verification_status='not_run', metadata=json_set(metadata, '$.artifacts', json(?)) WHERE run_id=?",
        rusqlite::params![db::now(), status, failure, db::dumps(&wr.clone().unwrap_or(Value::Null)), db::dumps(&res.usage), db::dumps(&cost), verify::execution_status(&res, wr.as_ref()),
                          db::dumps(&artifacts), rid])?;
    // unknown usage is budgeted pessimistically, never as free
    let tokens = cost["total_tokens"].as_f64().map_or(UNKNOWN_USAGE_ESTIMATE, |t| t as i64);
    Ok(Branch { task_id: tid, run_id: rid, agent_id: aid, ret: wr, failure: failure.map(String::from), tokens, output_chars: res.final_text.as_deref().map_or(0, |t| t.chars().count()),
                evidence_density: 0.0, verdict: None })
}

fn score(conn: &Connection, client: Option<&Arc<dyn PlaneClient>>, text: &str, bs: &mut [Branch], i: usize, intent_id: Option<&str>) -> Result<()> {
    let b = &bs[i];
    let empty = json!({});
    let wr = b.ret.as_ref().filter(|w| crate::security::truthy(w)).unwrap_or(&empty);
    let evidence: Vec<&Value> = wr["EVIDENCE"].as_array().into_iter().flatten().filter(|e| !py_str(e).trim().is_empty()).collect();
    let density = crate::util::round_to(evidence.len() as f64 / (b.output_chars as f64 / 1000.0).max(1.0), 3);
    let mut verdict: Option<String> = None;
    let mut decided = false;
    if b.failure.is_some() || b.ret.as_ref().is_none_or(|w| !crate::security::truthy(w)) {
        verdict = Some("dead_end".into());
        decided = true;
    } else if wr["STATUS"].as_str().is_some_and(|s| verify::HONEST_UNCERTAINTY.contains(&s)) {
        verdict = Some("needs_more_compute".into());
        decided = true;
    }
    if !decided {
        let hyp = py_str(&b.hypothesis());
        let prior: String = bs.iter().enumerate().filter(|(j, o)| *j != i && o.ret.as_ref().is_some_and(crate::security::truthy))
            .map(|(_, o)| char_slice(&py_str(&o.hypothesis()), 0, 200)).collect::<Vec<_>>().join(" | ");
        let state = format!("Problem: {text}\nBranch hypothesis: {}\nEvidence items: {}\nOther branches: {}", char_slice(&hyp, 0, 600), evidence.len(), char_slice(&prior, 0, 800));
        let asked = match client {
            Some(c) => match ollaya::consult(conn, c, "frontier-gate", &state, intent_id, None) {
                Ok(d) => d.get("branch").and_then(|(v, _)| v.as_str().map(String::from)),
                Err(Error::Unavailable(_)) => None,
                Err(e) => return Err(e),
            },
            None => None,
        };
        // deterministic fallback: evidence decides
        let mut v = asked.unwrap_or_else(|| if evidence.is_empty() { "needs_more_compute" } else { "promising" }.into());
        if v == "duplicate" && !bs.iter().enumerate().any(|(j, o)| j != i && o.kept()) {
            v = "promising".into(); // the first of a set of duplicates is still the idea
        }
        verdict = Some(v);
    }
    bs[i].evidence_density = density;
    bs[i].verdict = verdict;
    Ok(())
}

/// `candidates` are the spine's eligible agents (grants, unfiltered lane, open circuits already applied).
pub struct RunArgs<'a> {
    pub text: &'a str,
    pub project_path: &'a str,
    pub intent: &'a Value,
    pub fp: &'a Value,
    pub mission_id: &'a str,
    pub root_task: &'a str,
    pub candidates: &'a [Value],
    pub ollaya: Option<Arc<dyn PlaneClient>>,
    pub run: Option<&'a Runner<'a>>,
    pub intent_id: Option<&'a str>,
    pub lanes: Option<&'a JobLane<'a>>,
}

fn claim(conn: &Connection, lanes: Option<&JobLane>, agent: &Value) -> Result<()> {
    if let Some(l) = lanes {
        // branches run one at a time: the job's single slot moves to each branch's agent
        let id = py_str(&agent["agent_id"]);
        l.route(conn, std::slice::from_ref(&id), |_| Ok(Some(json!({"selected_agent_id": id})))).map_err(|e| match e {
            LaneError::Db(e) => e,
            other => Error::Value(format!("{other:?}")),
        })?;
    }
    Ok(())
}

pub fn run(conn: &Connection, settings: &Settings, a: &RunArgs, archive: &Archive) -> Result<Value> {
    let budget_tokens = db::get_config(conn, "swarm.max_tokens")?.and_then(|v| v.as_i64()).unwrap_or(DEFAULT_TOKEN_BUDGET);
    let agents = diverse(a.candidates, SEEDS);
    if agents.len() < 2 {
        return Ok(json!({"state": "skipped", "reason": "fewer than two diverse read-enforcing agents"}));
    }
    let cx = Ctx { conn, settings, mission_id: a.mission_id, intent: a.intent, fp: a.fp, project_path: a.project_path, run: a.run, archive };
    let (mut spent, mut branches): (i64, Vec<Branch>) = (0, vec![]);
    for (i, ag) in agents.iter().enumerate() {
        if spent >= budget_tokens || branches.len() >= MAX_AGENTS {
            break;
        }
        claim(conn, a.lanes, ag)?;
        let b = branch(&cx, a.root_task, ag, a.text, 0, i, SEED_TIMEOUT_S)?;
        spent += b.tokens;
        branches.push(b);
    }
    for i in 0..branches.len() {
        score(conn, a.ollaya.as_ref(), a.text, &mut branches, i, a.intent_id)?;
    }
    let mut kept: Vec<usize> = (0..branches.len()).filter(|i| branches[*i].kept()).collect();
    kept.sort_by(|x, y| (branches[*x].verdict.as_deref() != Some("promising")).cmp(&(branches[*y].verdict.as_deref() != Some("promising")))
        .then(branches[*y].evidence_density.partial_cmp(&branches[*x].evidence_density).unwrap_or(std::cmp::Ordering::Equal)));
    let mut expansions: Vec<Branch> = vec![];
    if let Some(&bi) = kept.first().filter(|_| spent < budget_tokens && branches.len() < MAX_AGENTS && MAX_DEPTH > 1) {
        let best = branches[bi].clone();
        let agent = agents.iter().find(|x| x["agent_id"] == best.agent_id.as_str()).ok_or_else(|| Error::KeyNotFound(best.agent_id.clone()))?;
        claim(conn, a.lanes, agent)?;
        let hyp = py_str(&best.hypothesis());
        let e = branch(&cx, &best.task_id, agent, &format!("{}\nHypothesis: {}", a.text, char_slice(&hyp, 0, 800)), 1, 0, settings.run_timeout_s)?;
        spent += e.tokens;
        let mut all = branches.clone();
        all.push(e);
        let last = all.len() - 1;
        score(conn, a.ollaya.as_ref(), a.text, &mut all, last, a.intent_id)?;
        expansions.push(all.pop().unwrap());
    }
    let allb: Vec<&Branch> = branches.iter().chain(expansions.iter()).collect();
    let ret = |b: &Branch| b.ret.clone().unwrap_or_else(|| json!({}));
    let mut packet = json!({
        "useful_findings": allb.iter().filter(|b| b.kept()).map(|b| char_slice(&py_str(&ret(b)["RESULT"]), 0, 500)).collect::<Vec<_>>(),
        "rejected_paths": allb.iter().filter(|b| !b.kept()).map(|b| json!({"agent": b.agent_id, "verdict": b.verdict, "hypothesis": char_slice(&py_str(&b.hypothesis()), 0, 200)})).collect::<Vec<_>>(),
        "open_questions": allb.iter().flat_map(|b| ret(b)["RISKS"].as_array().cloned().unwrap_or_default()).take(8).collect::<Vec<_>>(),
        "recommended_branches": kept.iter().take(2).map(|i| branches[*i].run_id.clone()).collect::<Vec<_>>(),
        "artifact_refs": allb.iter().flat_map(|b| ret(b)["ARTIFACT_REFS"].as_array().cloned().unwrap_or_default()).take(10).collect::<Vec<_>>(),
        "tokens_spent": spent, "agents_used": allb.len(), "budget_tokens": budget_tokens,
    });
    packet["artifact"] = json!(memory::store_artifact(conn, &settings.home, db::dumps(&packet).as_bytes(), None, "application/json", Some(&format!("swarm synthesis for {}", a.mission_id)))?);
    db::record_event(conn, "swarm.synthesis", Some(&json!({"agents": allb.len(), "kept": kept.len(), "tokens": spent})), &db::EventRefs { mission_id: Some(a.mission_id), ..Default::default() }, true)?;
    let branch_values: Vec<Value> = allb.iter().map(|b| b.to_value()).collect();
    Ok(json!({"state": "synthesized", "packet": packet, "branches": branch_values}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{Captured, RunSpec};
    use crate::testutil::{agent, git_repo, mem, scripted::*, task, verified_run};
    use std::collections::HashMap;

    /// Reply per runtime: results maps adapter name -> (status, hypothesis, evidence).
    fn branch_runner(results: HashMap<&'static str, (&'static str, &'static str, Vec<&'static str>)>, tokens: Option<i64>) -> Box<Runner<'static>> {
        Box::new(move |s: &RunSpec| {
            let cmd: Vec<&str> = if s.cmd[0] == "sandbox-exec" { s.cmd[3..].iter().map(String::as_str).collect() } else { s.cmd.iter().map(String::as_str).collect() };
            let name = cmd[0];
            let (status, hyp, ev) = results.get(name).cloned().unwrap_or(("DONE", "idea", vec!["app.py:1"]));
            let hyp = if hyp == "idea" { format!("{name} idea") } else { hyp.to_string() };
            let wr = json!({"STATUS": status, "RESULT": format!("{name} result"), "HYPOTHESIS": hyp, "EVIDENCE": ev, "RISKS": [format!("{name} risk")]});
            let out = match (name, tokens) {
                ("claude", Some(t)) => json!({"result": wr.to_string(), "usage": {"input_tokens": t, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0}}),
                ("claude", None) => json!({"result": wr.to_string()}),
                ("agy", Some(t)) => json!({"status": "SUCCESS", "response": wr.to_string(), "usage": {"input_tokens": t, "output_tokens": 0, "cache_read_tokens": 0, "total_tokens": t}}),
                ("agy", None) => json!({"status": "SUCCESS", "response": wr.to_string()}),
                _ => return Ok(Captured { code: 1, stdout: String::new(), stderr: "unsupported in test".into() }),
            };
            Ok(Captured { code: 0, stdout: out.to_string(), stderr: String::new() })
        })
    }

    /// frontier-gate: verdict by whose hypothesis the state quotes; spawn-controller always yes.
    fn gate(verdicts: Vec<(&'static str, &'static str)>) -> Arc<dyn PlaneClient> {
        Scripted::new(move |state, q| {
            if q.get("branch").is_some() {
                let s = state.as_str().unwrap_or("");
                let own = s.split("Branch hypothesis:").nth(1).unwrap_or("").split('\n').next().unwrap_or("");
                let v = verdicts.iter().find(|(k, _)| own.contains(k)).map_or("promising", |(_, v)| *v);
                return json!({"branch": {"type": "choice", "choice": v, "confidence": 0.8}});
            }
            if q.get("spawn").is_some() {
                return json!({"spawn": noul_ans(0.95)});
            }
            json!({})
        })
    }

    struct Env {
        c: Connection,
        tmp: tempfile::TempDir,
        settings: Settings,
        project: String,
        ids: (String, String),
        cands: Vec<Value>,
    }

    fn env() -> Env {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let repo = git_repo(&tmp.path().join("p"));
        let h = tmp.path().join("home").to_string_lossy().into_owned();
        let settings = crate::config::load_settings_from(|k| (k == "INTENTOCRACY_HOME").then(|| h.clone())).unwrap();
        let mk = |id: &str, adapter: &str, model: &str| {
            agent(&c, id, 0);
            json!({"agent_id": id, "adapter": adapter, "model": model, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}})
        };
        let cands = vec![mk("claude:default@haiku", "claude", "haiku"), mk("agy:default@default", "agy", "default")];
        let ids = task(&c, "research");
        Env { c, tmp, settings, project: repo.to_string_lossy().into_owned(), ids, cands }
    }

    fn make_ready(c: &Connection) {
        for i in 0..12 {
            let rid = verified_run(c, "claude:default@haiku", "research", true, None, 1, None);
            let rte = db::new_id("rte");
            let tid: String = c.query_row("SELECT task_id FROM runs WHERE run_id=?", [&rid], |r| r.get(0)).unwrap();
            c.execute("INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, rationale, created_at) VALUES (?,?,?,0,?,?)", rusqlite::params![rte, tid, "claude:default@haiku", "x", db::now()]).unwrap();
            c.execute("UPDATE runs SET metadata=json_set(metadata, '$.routing_id', ?), mode='primary' WHERE run_id=?", rusqlite::params![rte, rid]).unwrap();
            let _ = i;
        }
        for _ in 0..3 {
            verified_run(c, "agy:default@default", "research", true, None, 1, None);
        }
    }

    fn swarm(e: &Env, run: &Runner, ollaya: Option<Arc<dyn PlaneClient>>) -> Value {
        let intent = json!({"intent_id": "int_x", "desired_outcome": "x", "success_criteria": [], "constraints": []});
        let fp = json!({"bucket": "research", "risk": "medium", "complexity": 3, "mutates": false});
        let archive: &Archive = &|_c, _s, _r| Ok(json!([]));
        super::run(&e.c, &e.settings, &RunArgs { text: "find a novel approach to the cache design", project_path: &e.project, intent: &intent, fp: &fp, mission_id: &e.ids.0,
                                                  root_task: &e.ids.1, candidates: &e.cands, ollaya, run: Some(run), intent_id: None, lanes: None }, archive).unwrap()
    }

    #[test]
    fn swarm_disabled_before_reliable_routing_and_enabled_after() {
        let e = env();
        assert!(readiness(&e.c).unwrap().unwrap().starts_with("only 0 verified exploitation runs"));
        make_ready(&e.c);
        assert_eq!(readiness(&e.c).unwrap(), None);
        let _ = &e.tmp;
    }

    #[test]
    fn frontier_gate_requested_or_hard_and_confident() {
        let e = env();
        let fp = |c: i64| json!({"complexity": c});
        assert_eq!(frontier(&e.c, None, "t", &fp(1), true, None).unwrap(), (true, "requested by the Sovereign".into()));
        assert_eq!(frontier(&e.c, None, "t", &fp(1), false, None).unwrap(), (false, "not a frontier task".into()));
        let g = gate(vec![]);
        assert_eq!(frontier(&e.c, Some(&g), "t", &fp(2), false, None).unwrap().1, "not a frontier task");
        let (ok, why) = frontier(&e.c, Some(&g), "a hard problem", &fp(3), false, None).unwrap();
        assert!(ok && why.starts_with("spawn-controller yes ("), "{why}");
    }

    #[test]
    fn swarm_prunes_and_synthesizes() {
        let e = env();
        make_ready(&e.c);
        let run = branch_runner(HashMap::from([("claude", ("DONE", "claude idea: use LRU", vec!["cache.py:10"])), ("agy", ("DONE", "agy idea: rewrite everything", vec![]))]), Some(1000));
        let out = swarm(&e, &*run, Some(gate(vec![("agy idea", "dead_end"), ("claude idea", "promising")])));
        assert_eq!(out["state"], "synthesized");
        let p = &out["packet"];
        assert_eq!(p["rejected_paths"].as_array().unwrap().iter().map(|r| r["verdict"].as_str().unwrap()).collect::<Vec<_>>(), ["dead_end"]);
        assert_eq!(p["agents_used"], 3); // two seeds + one expansion of the promising branch
        assert!(!p["useful_findings"].as_array().unwrap().is_empty() && !p["open_questions"].as_array().unwrap().is_empty());
        let art: String = e.c.query_row("SELECT path FROM artifacts ORDER BY created_at DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(art).unwrap()).unwrap();
        assert_eq!(saved["agents_used"], 3);
        let (n, children): (i64, i64) = e.c.query_row("SELECT count(*), count(parent_task_id) FROM tasks WHERE mission_id=?", [&e.ids.0], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, children), (4, 3)); // root + 2 seeds (children of root) + expansion (child of best seed)
    }

    #[test]
    fn swarm_budget_bounded() {
        let e = env();
        make_ready(&e.c);
        db::set_config(&e.c, "swarm.max_tokens", &json!(1500), "test", "active").unwrap();
        let out = swarm(&e, &*branch_runner(HashMap::new(), Some(1000)), Some(gate(vec![])));
        let p = &out["packet"];
        assert!(p["agents_used"] == 2 && p["tokens_spent"] == 2000); // stops expanding once the budget is spent
        assert!(p["agents_used"].as_u64().unwrap() <= MAX_AGENTS as u64);
    }

    #[test]
    fn unknown_usage_is_not_free() {
        let e = env();
        make_ready(&e.c);
        db::set_config(&e.c, "swarm.max_tokens", &json!(150_000), "test", "active").unwrap();
        let out = swarm(&e, &*branch_runner(HashMap::new(), None), Some(gate(vec![])));
        assert_eq!(out["packet"]["agents_used"], 2); // two unknown-usage seeds already exhaust the budget: no expansion
    }

    #[test]
    fn fewer_than_two_diverse_agents_skips() {
        let e = env();
        let intent = json!({"intent_id": "i", "desired_outcome": "x", "success_criteria": [], "constraints": []});
        let fp = json!({"bucket": "research", "risk": "medium"});
        let archive: &Archive = &|_c, _s, _r| Ok(json!([]));
        let one = &e.cands[..1];
        let out = super::run(&e.c, &e.settings, &RunArgs { text: "t", project_path: &e.project, intent: &intent, fp: &fp, mission_id: &e.ids.0, root_task: &e.ids.1, candidates: one, ollaya: None,
                                                           run: None, intent_id: None, lanes: None }, archive).unwrap();
        assert_eq!(out["state"], "skipped");
        // frontier tier and write-only agents never seed
        let a = vec![json!({"agent_id": "a", "adapter": "x", "enforces": ["read"], "metadata": {"tier": 4}}), json!({"agent_id": "b", "adapter": "y", "enforces": ["write"], "metadata": {}})];
        assert!(diverse(&a, 3).is_empty());
    }
}
