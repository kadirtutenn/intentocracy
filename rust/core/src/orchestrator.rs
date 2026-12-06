//! Port of orchestrator.py: the execution spine. intent -> project -> classification -> eligibility -> routing ->
//! mandate -> execution -> verification -> evaluation -> learning. Every step is recorded; nothing is hidden state.
//!
//! The outside world is injected through `Env` (agent CLI runner, Ollaya client, embedder, lanes, prior table,
//! vault root); time is `Instant`. Router decisions read the operator policy ONCE per attempt (`routerpolicy::*_with`).
mod decompose;
mod replay;

pub use replay::{execute_replay, probe, PROBE_PROMPT};

use crate::adapters::{execute, Captured, ExecResult, RunError, RunSpec};
use crate::classify::{self, Fingerprint};
use crate::config::Settings;
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::lanes::{JobLane, LaneError};
use crate::mandate::{self, MandateArgs};
use crate::memory::{self, Embedder};
use crate::plane::{self, DecisionPlane, Judge, Local, PlaneClient};
use crate::router::{self, PriorTable, RouteOpts};
use crate::util::{char_slice, py_repr, py_repr_list, py_str, query_map};
use crate::verify::{self, EvalOpts};
use crate::workspace::{self, Project};
use crate::{acceptrouter, autocompact, breakers, champions, context, ctxtel, drift, gates, ingress, intent as intents, manager, ollaya, outadmit,
            registry, reviewer, routerpolicy, security, skills as skillmod, states, swarm, workflows};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::cell::OnceCell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

/// without deterministic checks, only low-risk results are accepted on supporting evidence
pub const AUTO_ACCEPT_RISKS: [&str; 1] = ["low"];
pub const RETRY_TEXT_MAX: usize = 1500;
const RE_PATTERN: &str = r"reverse[- ]engineer\w*|decompil\w*|disassembl\w*|tersine mühendislik\w*";
static RE_REQUESTED: LazyLock<Regex> = LazyLock::new(|| classify::word(RE_PATTERN));
static ONLY_FILES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"ONLY these files: ([^.]+)\.").unwrap());

/// The agent CLI runner shared with sibling threads (decomposition runs subtasks in parallel).
pub type SyncRunner<'a> = dyn Fn(&RunSpec) -> std::result::Result<Captured, RunError> + Send + Sync + 'a;

/// Everything outside the ledger the spine may touch. `run = None` runs the real agent CLIs.
#[derive(Clone)]
pub struct Env<'a> {
    pub settings: &'a Settings,
    pub pt: &'a PriorTable,
    pub ollaya: Option<Arc<dyn PlaneClient>>,
    pub embedder: Option<&'a dyn Embedder>,
    pub run: Option<&'a SyncRunner<'a>>,
    /// this job's slot in the agent lanes (None = unbounded)
    pub lanes: Option<&'a JobLane<'a>>,
    /// the control plane learns which mission this job owns
    pub observe: Option<&'a (dyn Fn(&str) + Sync)>,
    /// vault to read notes from (the daemon resolves `vault::root`); None = no vault
    pub vault_root: Option<&'a Path>,
}

impl<'a> Env<'a> {
    pub fn new(settings: &'a Settings, pt: &'a PriorTable) -> Self {
        Env { settings, pt, ollaya: None, embedder: None, run: None, lanes: None, observe: None, vault_root: None }
    }
    pub(crate) fn runner(&self) -> Option<&'a crate::adapters::Runner<'a>> {
        self.run.map(|r| r as &crate::adapters::Runner)
    }
    fn judge<'c>(&self, conn: &'c Connection) -> Option<DecisionPlane<Local<'c>>> {
        self.ollaya.as_ref().map(|c| DecisionPlane::new(Local(conn), Some(c.clone()), true))
    }
}

/// Keyword arguments of `run_intent` / `_run_once`.
#[derive(Clone, Default)]
pub struct Opts {
    pub allow_write: bool,
    pub read_only: bool,
    pub approve: bool,
    pub verify_cmds: Vec<String>,
    pub re_target: Option<String>,
    pub re_basis: Option<String>,
    pub re_purpose: Option<String>,
    pub frontier: bool,
    pub decompose: bool,
    /// default "HEAD"
    pub base_ref: Option<String>,
    pub parent_intent_id: Option<String>,
    pub parent_mission_id: Option<String>,
    pub depth: i64,
    /// 0 = first attempt
    pub attempt: i64,
    pub retry_history: Vec<Value>,
    pub follow_up_of: Option<String>,
    pub artifact_refs: Vec<Value>,
    pub origin: Option<String>,
    pub project_how: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    /// the planner's fingerprint (ADR-018) replaces classification
    pub planned: Option<Value>,
    pub material_ref: Option<String>,
    pub intent_id: Option<String>,
    pub mission_id: Option<String>,
    pub max_attempts: Option<usize>,
    /// a subtask of a decomposition: the parent's one compiled context ({ctx, text, skills, skill_fragments, notes,
    /// handoffs}), used instead of a retrieval of its own
    pub shared: Option<Value>,
}

impl Opts {
    pub fn base(&self) -> &str {
        self.base_ref.as_deref().unwrap_or("HEAD")
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub intent_id: String,
    pub mission_id: String,
    pub state: String,
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub agent_id: Option<String>,
    pub accepted: Option<bool>,
    pub result: Option<String>,
    pub rationale: Option<String>,
    pub failure_type: Option<String>,
    pub branch: Option<String>,
    pub message: String,
    pub degraded: Vec<String>,
    pub fingerprint: Value,
    pub attempt: i64,
    /// why a failed attempt failed: verification facts, not opinions
    pub evidence: Value,
    pub attempts: Vec<Value>,
    /// identity of the machine-verifiable contract this run was judged by
    pub acceptance_contract_digest: Option<String>,
    /// what the worker SAID (evidence for calibration, never authority)
    pub executor_report: Option<String>,
    /// what the evidence DECIDED: accepted | rejected | pending | already_satisfied
    pub acceptance_state: Option<String>,
}

impl Outcome {
    pub fn new(intent_id: &str, mission_id: &str, state: &str) -> Outcome {
        Outcome { intent_id: intent_id.into(), mission_id: mission_id.into(), state: state.into(), attempt: 1, fingerprint: json!({}),
                  evidence: json!({}), ..Default::default() }
    }
    pub fn to_value(&self) -> Value {
        json!({"intent_id": self.intent_id, "mission_id": self.mission_id, "state": self.state, "task_id": self.task_id,
               "run_id": self.run_id, "agent_id": self.agent_id, "accepted": self.accepted, "result": self.result,
               "rationale": self.rationale, "failure_type": self.failure_type, "branch": self.branch, "message": self.message,
               "degraded": self.degraded, "fingerprint": self.fingerprint, "attempt": self.attempt, "evidence": self.evidence,
               "attempts": self.attempts, "acceptance_contract_digest": self.acceptance_contract_digest,
               "executor_report": self.executor_report, "acceptance_state": self.acceptance_state})
    }
}

// ---- small helpers ----------------------------------------------------------------------------------------------------

fn tr(conn: &Connection, mid: &str, to: &str, reason: &str, payload: Value) -> Result<()> {
    states::transition(conn, mid, to, reason, payload.as_object())
}

fn ev(conn: &Connection, kind: &str, payload: Value, refs: &EventRefs) -> Result<()> {
    db::record_event(conn, kind, Some(&payload), refs, true)?;
    Ok(())
}

fn nz(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

fn sha16(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn status_str(wr: Option<&Value>, res: &ExecResult) -> String {
    if res.error.is_some() { "error".into() } else { wr.and_then(|w| w["STATUS"].as_str()).unwrap_or("unparsed").to_lowercase() }
}

fn tagged(ty: &str, v: &Value) -> Value {
    let mut m = v.as_object().cloned().unwrap_or_default();
    m.insert("type".into(), json!(ty));
    Value::Object(m)
}

/// Pause for the Sovereign only at a genuine Human Authority Gate. A non-gate stop inside an autonomous retry
/// is a bounded failure, never an approval request.
fn block(conn: &Connection, mut out: Outcome, reason: &str, gate: Option<&str>) -> Result<Outcome> {
    if gate.is_none() && out.attempt > 1 {
        tr(conn, &out.mission_id, "FAILED", &format!("retry stopped: {reason}"), Value::Null)?;
        out.state = "FAILED".into();
        out.message = format!("retry stopped: {reason}");
        return Ok(out);
    }
    tr(conn, &out.mission_id, "BLOCKED", reason, gate.map_or(Value::Null, |g| json!({"gate": g})))?;
    if let Some(g) = gate {
        gates::raise_gate(conn, &out.mission_id, g, reason, None)?;
    }
    out.state = "BLOCKED".into();
    out.message = reason.into();
    Ok(out)
}

/// Route through the job's lane when it has one, else decide immediately with nobody busy.
pub(crate) fn route_in_lane(conn: &Connection, lanes: Option<&JobLane>, ids: &[String],
                            mut f: impl FnMut(&HashSet<String>) -> std::result::Result<Option<Value>, LaneError>) -> Result<Value> {
    match lanes {
        Some(l) => Ok(l.route(conn, ids, f)?),
        None => match f(&HashSet::new())? {
            Some(d) => Ok(d),
            None => Err(Error::Value("routing produced no decision".into())),
        },
    }
}

fn agent_ids(c: &[Value]) -> Vec<String> {
    c.iter().map(|a| py_str(&a["agent_id"])).collect()
}

// ---- the spine ---------------------------------------------------------------------------------------------------------

/// The goal and fingerprint a follow-up continues: the parent's compiled goal, never its authority.
fn parent_work(conn: &Connection, mission_id: &str) -> Result<Option<(String, Fingerprint)>> {
    let row: Option<(String, Option<String>)> = conn
        .prepare_cached("SELECT i.desired_outcome, t.fingerprint FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                         JOIN tasks t ON t.mission_id=m.mission_id WHERE m.mission_id=? ORDER BY t.created_at LIMIT 1")?
        .query_row([mission_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((goal, Some(f))) = row else { return Ok(None) };
    let f = db::loads(Some(&f))?.unwrap_or(Value::Null);
    let confidence = f["confidence"].as_object().map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect()).unwrap_or_default();
    Ok(Some((goal, Fingerprint {
        bucket: py_str(&f["bucket"]), risk: py_str(&f["risk"]), complexity: f["complexity"].as_i64().unwrap_or(1),
        mutates: security::truthy(&f["mutates"]), needs_repository: f["needs_repository"].as_bool(),
        degraded: security::truthy(&f["degraded"]), sources: [("all".to_string(), format!("follow_up:{mission_id}"))].into(), confidence,
    })))
}

fn run_once(conn: &Connection, env: &Env, text: &str, project_path: Option<&str>, o: &Opts) -> Result<Outcome> {
    let t_start = Instant::now();
    let settings = env.settings;
    let project = match project_path {
        Some(p) => intents::resolve_project(conn, p)?,
        None => intents::no_project(&settings.home)?,
    };
    let intent_id = o.intent_id.clone().unwrap_or_else(|| db::new_id("int"));
    let explicit_checks = o.verify_cmds.clone();
    let attempt = o.attempt.max(1);
    let carried = nz(&o.follow_up_of).is_some() || !o.artifact_refs.is_empty(); // context changes the work: no shortcut keyed on the text alone
    if attempt == 1 && !explicit_checks.is_empty() && !o.decompose && !carried {
        if let Some(done) = already_satisfied(conn, settings, text, &project, &explicit_checks, o.base(), &intent_id,
                                              nz(&o.parent_intent_id), nz(&o.parent_mission_id), nz(&o.mission_id))? {
            return Ok(done);
        }
    }
    let project_dir = py_str(&project["path"]);
    let write_ok = o.allow_write && !o.read_only;
    let will_check = if !explicit_checks.is_empty() { explicit_checks.clone() } else if write_ok { verify::infer_checks(Path::new(&project_dir)) } else { vec![] };
    let wf = if carried { None } else {
        workflows::lookup(conn, text, &project, write_ok, &will_check, env.embedder, o.material_ref.as_deref().unwrap_or(o.base()))?
    };
    let consult = env.ollaya.clone().map(ollaya::consult_with);
    let mut fp: Fingerprint = if let Some(c) = o.planned.as_ref().or(wf.as_ref().map(|w| &w["fingerprint"])) {
        // the planner's shape (ADR-018) or a compiled workflow replaces classification: no Ollaya calls
        let src = if o.planned.is_some() { "planner".to_string() } else { format!("workflow:{}", py_str(&wf.as_ref().unwrap()["signature"])) };
        let fpv = Fingerprint {
            bucket: py_str(&c["bucket"]), risk: py_str(&c["risk"]), complexity: c.get("complexity").and_then(Value::as_i64).unwrap_or(1),
            mutates: c.get("mutates").is_some_and(security::truthy),
            needs_repository: match c.get("needs_repository") { None => Some(true), Some(v) => v.as_bool() },
            degraded: false, sources: [("all".to_string(), src)].into(), confidence: Default::default(),
        };
        if let Some(w) = &wf {
            ev(conn, "workflow.hit", json!({"signature": w["signature"], "similarity": w["similarity"]}),
               &EventRefs { intent_id: Some(&intent_id), ..Default::default() })?;
        }
        fpv
    } else {
        classify::classify(conn, text, consult.as_ref().map(|c| c as &classify::Consult), Some(&intent_id))?
    };
    let mut goal_text = text.to_string();
    let mut inherited = false;
    if let Some(f) = nz(&o.follow_up_of).filter(|_| o.planned.is_none() && !fp.sources.values().any(|s| s == "rule")) {
        // the text names no task of its own ("approved", "continue"): it continues the parent's work, never widens it
        if let Some((g, pf)) = parent_work(conn, f)? {
            (goal_text, fp, inherited) = (g, pf, true);
        }
    }
    let mut read_only = o.read_only;
    let re_requested = nz(&o.re_target).is_some() || RE_REQUESTED.is_match(text);
    if re_requested {
        fp.bucket = "authorized_reverse_engineering".into();
        fp.mutates = false;
        read_only = true;
        fp.sources.insert("bucket".into(), "rule".into());
    }
    let fpd = fp.to_value();
    let intent = intents::create_intent(conn, &intent_id, text, &fp.risk, &project, &explicit_checks, Some(&goal_text))?;

    let t = db::now();
    let mission_id = o.mission_id.clone().unwrap_or_else(|| db::new_id("mis"));
    let task_id = db::new_id("tsk");
    let pid = project["project_id"].as_str();
    conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, parent_mission_id, created_at, updated_at)
                  VALUES (?,?,?,?,?,?,?)
                  ON CONFLICT(mission_id) DO UPDATE SET project_id=excluded.project_id,
                    parent_mission_id=excluded.parent_mission_id, updated_at=excluded.updated_at",
                 params![mission_id, intent_id, pid, "NEW", nz(&o.parent_mission_id), t, t])?;
    let refs = EventRefs { intent_id: Some(&intent_id), mission_id: Some(&mission_id), ..Default::default() };
    if let Some(f) = nz(&o.follow_up_of) {
        // a new mission linked to the prior one; the prior mission and its mandate are never modified
        conn.execute("UPDATE missions SET follow_up_of=? WHERE mission_id=?", params![f, mission_id])?;
        ev(conn, "intent.follow_up", json!({"follow_up_of": f, "inherits_goal": inherited}), &refs)?;
    }
    if let Some(origin) = nz(&o.origin) {
        conn.execute("UPDATE intents SET origin=? WHERE intent_id=?", params![origin, intent_id])?;
    }
    if nz(&o.title).is_some() || nz(&o.summary).is_some() {
        // caller-provided at intake: titler never overwrites it
        let clip = |s: &Option<String>, n: usize| Some(char_slice(s.as_deref().unwrap_or("").trim(), 0, n)).filter(|s| !s.is_empty());
        conn.execute("UPDATE intents SET title=?, summary=?, title_source='caller' WHERE intent_id=?",
                     params![clip(&o.title, 120), clip(&o.summary, 400), intent_id])?;
    }
    if let Some(how) = nz(&o.project_how) {
        ev(conn, "intent.project_resolved", json!({"how": how, "project": project["path"]}), &refs)?;
    }
    ingress::link_artifacts(conn, &intent_id, &o.artifact_refs)?;
    if let Some(p) = nz(&o.parent_intent_id) {
        // Article XII: every sub-intent stays traceable to the human's intent
        conn.execute("UPDATE intents SET parent_intent_id=? WHERE intent_id=?", params![p, intent_id])?;
    }
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, acceptance, fingerprint, created_at) VALUES (?,?,?,?,?,?,?)",
                 params![task_id, mission_id, fp.bucket, text, db::dumps(&intent["success_criteria"]), db::dumps(&fpd), t])?;
    if let Some(obs) = env.observe {
        obs(&mission_id); // the control plane learns which mission this job owns
    }
    let mut out = Outcome::new(&intent_id, &mission_id, "NEW");
    out.task_id = Some(task_id.clone());
    out.fingerprint = fpd.clone();
    out.attempt = attempt;
    if fp.degraded {
        out.degraded.push("ollaya unavailable: deterministic classification only".into());
    }
    tr(conn, &mission_id, "CLASSIFIED", &format!("{}/{}", fp.bucket, fp.risk), json!({"fingerprint": fpd}))?;

    // --- sovereignty gates: authority comes from the human's flags, never from a model ---
    // Task type is what the human ASKED for; write permission is what the agent MAY do. Two facts, two gates.
    let task_type = if fp.mutates { "change" } else { "question" };
    let has_project = !project["project_id"].is_null();
    if !has_project {
        fp.needs_repository = Some(false);
    }
    let write = o.allow_write && !read_only && has_project;
    let verdict = if task_type == "change" && ((!o.allow_write && !read_only) || !has_project) { "BLOCKED" } else { "ALLOWED" };
    ev(conn, "intent.compiled", json!({
        "raw_intent": security::redact(text), "goal": intent["desired_outcome"], "task_type": task_type,
        "project": if has_project { project["path"].clone() } else { Value::Null },
        "project_resolution": nz(&o.project_how).unwrap_or(if has_project { "explicit" } else { "none" }),
        "requires_write": task_type == "change", "write_permission": write, "decision": verdict,
        "brief_version": mandate::PROMPT_VERSION}), &refs)?;
    if task_type == "change" && !has_project {
        return block(conn, out, "REQUESTED_TASK_TYPE: change; PROJECT: none. Name the project this change is for", None);
    }
    if task_type == "change" && !o.allow_write && !read_only {
        return block(conn, out, "REQUESTED_TASK_TYPE: change; REQUIRES_WRITE: true; WRITE_PERMISSION: false. \
                                 Grant write with --allow-write (or force a read-only attempt with --read-only)", Some("write_authority"));
    }
    if gates::needs_risk_approval(&fp.risk) && !o.approve {
        return block(conn, out, &format!("{}-risk intent needs explicit human approval (--approve)", fp.risk), Some("risk_approval"));
    }
    let mut re_block = None;
    if re_requested {
        match security::reverse_engineering_block(nz(&o.re_target), nz(&o.re_basis), nz(&o.re_purpose), text) {
            Ok(b) => re_block = Some(b),
            Err(Error::Policy(m)) => return block(conn, out, &m, Some("policy_violation")),
            Err(Error::Value(m)) => return block(conn, out, &m, Some("authorization_incomplete")),
            Err(e) => return Err(e),
        }
    }
    if let Some(why) = breakers::budget_exhausted(conn, Some(&mission_id))? {
        return block(conn, out, &why, Some("spend_authority"));
    }

    let caps = security::required_capabilities(text);
    let mut agents: Vec<Value> = registry::healthy_agents(conn)?.into_iter().filter(|a| !breakers::circuit_open(a)).collect();
    if !caps.is_empty() {
        // privileged work: only agents holding an active, in-scope human grant for every capability
        let mut keep = vec![];
        for a in agents {
            if !a.get("unfiltered").is_some_and(security::truthy) && security::missing(conn, &caps, &project_dir, a["agent_id"].as_str())?.is_empty() {
                keep.push(a);
            }
        }
        agents = keep;
        if agents.is_empty() {
            let need = security::missing(conn, &caps, &project_dir, None)?;
            let shown = if need.is_empty() { py_repr_list(&caps) } else { need.join(", ") };
            return block(conn, out, &format!("needs privileged capabilities without an active grant: {shown}; grant with \
                                              `intentocracy permit <agent|*> <capability> --scope <path>`"), Some("privileged_capability"));
        }
    }
    let (mut candidates, mut excluded) = router::eligible(&agents, &fp.risk, write, Some((conn, &fp.bucket)))?;
    let op = routerpolicy::get(conn)?; // the operator policy, read once for exclusions, category filter and pin
    candidates = routerpolicy::drop_excluded_with(&op, &candidates, &mut excluded);
    match routerpolicy::category_filter_with(&op, &fp.bucket, &candidates, Some(&mut excluded)) {
        Ok(c) => candidates = c,
        Err(routerpolicy::PolicyError::NoEligible(m)) => return block(conn, out, &m, Some("category_policy")),
        Err(routerpolicy::PolicyError::Db(e)) => return Err(e),
    }
    if candidates.is_empty() {
        let shown = if excluded.is_empty() { "none discovered; run `intentocracy discover`".to_string() } else { py_repr(&Value::Object(excluded.clone())) };
        return block(conn, out, &format!("no eligible agent ({shown})"), None);
    }

    // --- progressive swarm: frontier work only, and only once single-agent routing has proven itself ---
    if o.frontier || fp.complexity >= 3 {
        let (is_frontier, why) = swarm::frontier(conn, env.ollaya.as_ref(), text, &fpd, o.frontier, Some(&intent_id))?;
        let not_ready = if is_frontier { swarm::readiness(conn)? } else { None };
        if is_frontier && (not_ready.is_some() || write) {
            out.degraded.push(format!("swarm not used ({}); single executor", not_ready.as_deref().unwrap_or("swarm explores read-only")));
        } else if is_frontier {
            for st in ["PLANNED", "BUDGETED", "READY", "RUNNING"] {
                tr(conn, &mission_id, st, &format!("progressive swarm: {why}"), Value::Null)?;
            }
            let res = swarm::run(conn, settings, &swarm::RunArgs {
                text, project_path: &project_dir, intent: &intent, fp: &fpd, mission_id: &mission_id, root_task: &task_id,
                candidates: &candidates, ollaya: env.ollaya.clone(), run: env.runner(), intent_id: Some(&intent_id), lanes: env.lanes },
                &|c, s, r| archive_raw(c, s, r))?;
            if res["state"] == "skipped" {
                out.degraded.push(format!("swarm skipped: {}", py_str(&res["reason"])));
                tr(conn, &mission_id, "FAILED", &py_str(&res["reason"]), Value::Null)?;
                out.state = "FAILED".into();
                return Ok(out);
            }
            tr(conn, &mission_id, "VERIFYING", "swarm synthesis ready", Value::Null)?;
            let p = &res["packet"];
            let branches = res["branches"].as_array().cloned().unwrap_or_default();
            let rec = p["recommended_branches"].as_array().and_then(|a| a.first()).cloned()
                .or_else(|| branches.first().map(|b| b["run_id"].clone())).unwrap_or(Value::Null);
            out.run_id = rec.as_str().map(String::from);
            out.state = "VERIFYING".into();
            out.agent_id = branches.iter().find(|b| b["run_id"] == rec).map(|b| py_str(&b["agent_id"]));
            out.rationale = Some(format!("progressive swarm ({why}): {} agents, {} tokens", py_str(&p["agents_used"]), py_str(&p["tokens_spent"])));
            let findings: Vec<String> = p["useful_findings"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
            out.result = Some(char_slice(&if findings.is_empty() { "no branch survived pruning".to_string() } else { findings.join(" | ") }, 0, 1500));
            out.message = format!("synthesis packet artifact {}; frontier work awaits the Sovereign's verdict", char_slice(&py_str(&p["artifact"]), 0, 12));
            return Ok(out);
        }
    }

    let mut decompose = o.decompose;
    if write && !decompose && o.depth < manager::MAX_DEPTH {
        let why = match manager::too_big(conn, text, pid)? {
            Some(w) => Some(w),
            None => manager::multi_part(text),
        };
        if let Some(why) = why {
            decompose = true;
            ev(conn, "decompose.upfront", json!({"reason": why}), &refs)?;
        }
    }
    // --- temporary manager: decomposition into a DAG of atomic tasks, independent ones in parallel (ADR-018) ---
    if decompose {
        if o.depth >= manager::MAX_DEPTH {
            out.degraded.push("nested decomposition refused (spawn depth limit)".into());
        } else {
            return decompose::decomposed(conn, env, out, &decompose::Plan {
                text, project: &project, intent: &intent, fpd: &fpd, agents: &agents, write, read_only, approve: o.approve,
                explicit_checks: &explicit_checks, base_ref: o.base(), depth: o.depth, retry_history: &o.retry_history });
        }
    }

    // --- context: earned, compact ---
    let mut ctx = if let Some(sh) = &o.shared {
        // a subtask: the parent's one compiled context, not a retrieval of its own (it rides in the shared block)
        let mut c = sh["ctx"].clone();
        c["lessons"] = json!([]);
        c["degraded"] = json!([]);
        for k in ["skills", "skill_fragments", "notes"] {
            c[k] = if sh[k].is_array() { sh[k].clone() } else { json!([]) };
        }
        context::tally(&mut c);
        // what THIS subtask carries: the shared block, its own bodies and handoffs (not the whole mission's pool)
        let carried: String = std::iter::once(py_str(&sh["text"])).chain(sh["handoffs"].as_array().into_iter().flatten().map(|h| py_str(&h["text"]))).collect();
        c["tokens_estimate"] = json!(c["tokens_estimate"].as_i64().unwrap_or(0) + plane::est_tokens(&json!(carried)));
        c
    } else {
        let mut co = context::CompileOpts::new(&goal_text, &project);
        co.embedder = env.embedder;
        co.ollaya = env.ollaya.clone();
        co.intent_id = Some(&intent_id);
        co.with_skills = wf.is_none();
        co.vault_root = env.vault_root;
        context::compile_context(conn, &co)?
    };
    if let Some(w) = &wf {
        for sid in w["skills"].as_array().into_iter().flatten() {
            let row = query_map(conn, "SELECT * FROM skills WHERE skill_id=? AND healthy=1", [py_str(sid)])?;
            if let Some(row) = row {
                let rv = Value::Object(row);
                let frag = skillmod::fragment(&rv, skillmod::MAX_FRAGMENT);
                if !frag.is_empty() {
                    ctx["skills"].as_array_mut().unwrap().push(json!({"skill_id": sid, "name": rv["name"], "digest": rv["digest"], "path": rv["path"]}));
                    ctx["skill_fragments"].as_array_mut().unwrap().push(json!({"name": rv["name"], "text": frag}));
                }
            }
        }
    }
    let list = |k: &str| ctx[k].as_array().cloned().unwrap_or_default();
    out.degraded.extend(list("degraded").iter().map(py_str));
    let ctx_skills = list("skills");
    let ctx_lessons: Vec<String> = list("lessons").iter().map(py_str).collect();
    tr(conn, &mission_id, "PLANNED", &format!("{} lessons, {} skills", ctx_lessons.len(), ctx_skills.len()),
       json!({"context_tokens": ctx["tokens_estimate"], "skills": ctx_skills.iter().map(|s| s["skill_id"].clone()).collect::<Vec<_>>()}))?;

    let contract_checks = explicit_checks.clone(); // the Sovereign's own acceptance contract; a cached workflow never lends authority
    let contract_digest = (!contract_checks.is_empty()).then(|| {
        let mut sorted = contract_checks.clone();
        sorted.sort();
        sha16(&db::dumps(&json!(sorted)))
    });
    let weak = verify::weak_checks(&contract_checks); // a check that cannot fail is not a contract
    let authoritative = !contract_checks.is_empty() && weak.is_empty(); // fully machine-verifiable: passing checks accept, whatever the worker says
    if !weak.is_empty() {
        ev(conn, "contract.weak_check", json!({"checks": weak}), &refs)?;
    }
    let checks_planned: Vec<String> = if !contract_checks.is_empty() { contract_checks.clone() }
                                      else if write { verify::infer_checks(Path::new(&project_dir)) } else { vec![] };
    let verify_permission = db::get_config(conn, "worker.verify_permission")?.is_none_or(|v| security::truthy(&v));
    let may_run = if write && verify_permission { mandate::admitted_commands(&checks_planned) } else { vec![] };
    let mut extra: Vec<Value> = vec![];
    if let Some(sh) = &o.shared {
        extra.push(json!({"type": "shared", "text": sh["text"]}));
        extra.extend(sh["handoffs"].as_array().cloned().unwrap_or_default());
    }
    if has_project {
        extra.push(json!({"type": "project_state", "text": ctx["project_state"]}));
    }
    extra.extend(list("skill_fragments").iter().map(|f| tagged("skill", f)));
    extra.extend(list("notes").iter().map(|n| tagged("knowledge", n)));
    extra.extend(ingress::context(conn, nz(&o.follow_up_of), &o.artifact_refs, !inherited)?);
    if let Some(h) = o.retry_history.last().filter(|h| !matches!(h["failure_type"].as_str(), Some("ENVIRONMENT" | "TOOL"))) {
        let _ = h;
        extra.push(json!({"type": "retry", "text": retry_text(&o.retry_history)}));
    }
    extra.extend(autocompact::inputs(conn, nz(&o.parent_mission_id))?);
    let m = mandate::build_mandate(MandateArgs {
        intent: intent.clone(), mission_id: &mission_id, task_id: &task_id, fingerprint: fpd.clone(), write, verify_cmds: checks_planned.clone(),
        worker_may_run: may_run.clone(), lessons: ctx_lessons.clone(), timeout_s: settings.run_timeout_s,
        skills: ctx_skills.iter().map(|s| s["name"].clone()).collect(), task_type: Some(task_type.into()), raw_intent: Some(text.into()),
        extra_inputs: extra, privileged: caps.clone(), reverse_engineering: re_block,
        artifact_refs: o.artifact_refs.iter().map(|r| r["artifact_id"].clone()).collect(), ..Default::default() })?;
    let digest = mandate::digest(&m)?;
    let mandate_id = py_str(&m["mandate_id"]);
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 params![mandate_id, task_id, db::dumps(&m), digest, db::now()])?;
    tr(conn, &mission_id, "BUDGETED", &format!("timeout {}s", settings.run_timeout_s), Value::Null)?;

    // --- routing with circuit breaker on repeated identical failures ---
    let mut tripped = Map::new();
    for c in &candidates {
        let id = py_str(&c["agent_id"]);
        if let Some(why) = breakers::blocked_reason(conn, &digest, &id)? {
            tripped.insert(id, json!(why));
        }
    }
    candidates.retain(|c| !tripped.contains_key(&py_str(&c["agent_id"])));
    // reroute: an agent whose own attempt in this chain failed on competence (MODEL) does not get the same task again
    // while another eligible agent exists; a repair of its own defective change is the exception (it starts from it)
    if let Some(last) = o.retry_history.last().filter(|h| h.get("origin").and_then(Value::as_str) != Some("implementation_defect")) {
        let _ = last;
        let failed_here: HashSet<String> = o.retry_history.iter()
            .filter(|h| h["failure_type"].as_str().is_some_and(|f| verify::MERIT_FAILURES.contains(&f))).map(|h| py_str(&h["agent_id"])).collect();
        let rest: Vec<Value> = candidates.iter().filter(|c| !failed_here.contains(&py_str(&c["agent_id"]))).cloned().collect();
        if !rest.is_empty() && rest.len() < candidates.len() {
            for aid in &failed_here {
                tripped.insert(aid.clone(), json!("already failed this intent in this retry chain (MODEL)"));
            }
            candidates = rest;
        }
    }
    if candidates.is_empty() {
        if attempt > 1 {
            // inside an autonomous retry the breaker simply ends the chain
            return block(conn, out, "every eligible agent tripped the identical-failure breaker", None);
        }
        tr(conn, &mission_id, "QUARANTINED", "every eligible agent tripped the identical-failure breaker", json!({"tripped": tripped}))?;
        out.state = "QUARANTINED".into();
        out.message = "identical mandate keeps failing; needs a human or a different plan".into();
        return Ok(out);
    }
    let pin = routerpolicy::pin_for(&op, &fp.bucket).0;
    let cached = wf.as_ref().and_then(|w| candidates.iter().find(|c| c["agent_id"] == w["agent_id"] && pin.as_deref().is_none_or(|p| c["agent_id"] == p)));
    let similar_cell: OnceCell<Vec<Value>> = OnceCell::new();
    let similar = |_: ()| -> Result<&Vec<Value>> {
        if similar_cell.get().is_none() {
            let _ = similar_cell.set(memory::similar_outcomes(conn, text, env.embedder, pid, 5)?);
        }
        Ok(similar_cell.get().unwrap())
    };
    if cached.is_none() {
        similar(())?;
    }
    let tb_cell: OnceCell<crate::agentrouter::Tiebreak> = OnceCell::new();
    let cand_ids = agent_ids(&candidates);
    let decision = route_in_lane(conn, env.lanes, &cand_ids, |busy| {
        // a busy cached agent falls back to normal, busy-aware routing
        if let (Some(c), Some(w)) = (cached, wf.as_ref()) {
            if !busy.contains(&py_str(&c["agent_id"])) {
                return router::route_cached(conn, env.pt, &task_id, &fpd, c, w).map(Some).map_err(LaneError::from);
            }
        }
        let sim = similar(())?;
        if tb_cell.get().is_none() {
            let tb = crate::agentrouter::make_tiebreak(conn, env.ollaya.clone(), text, Some(("task".into(), task_id.clone())), Some(intent_id.clone()))?;
            let _ = tb_cell.set(tb);
        }
        let tb = tb_cell.get().unwrap();
        let mut ex = excluded.clone();
        ex.extend(tripped.clone());
        router::route(conn, env.pt, &task_id, &fpd, &candidates, &mut ex,
                      &RouteOpts { similar: sim, project_id: pid, tiebreak: Some(&**tb), busy: Some(busy), enforce_policy: true })
            .map(Some).map_err(LaneError::from)
    })?;
    let agent = candidates.iter().find(|c| c["agent_id"] == decision["selected_agent_id"]).cloned()
        .ok_or_else(|| Error::KeyNotFound(py_str(&decision["selected_agent_id"])))?;
    let agent_id = py_str(&agent["agent_id"]);
    let shadow = if checks_planned.is_empty() { None } else { champions::pick_shadow(conn, env.pt, &candidates, &agent_id, &fpd)? };
    let mut rationale = py_str(&decision["rationale"]);
    if let Some(s) = &shadow {
        conn.execute("UPDATE routing_decisions SET shadow_agent_id=? WHERE routing_id=?", params![s, py_str(&decision["routing_id"])])?;
        rationale += &format!("; shadow challenger {s} queued");
    }
    out.agent_id = Some(agent_id.clone());
    out.rationale = Some(rationale.clone());
    tr(conn, &mission_id, "READY", &rationale, json!({"routing_id": decision["routing_id"]}))?;

    // --- workspace boundary ---
    let run_id = db::new_id("run");
    out.run_id = Some(run_id.clone());
    let proj = Project::from_value(&project);
    let workdir = match workspace::prepare(&proj, &run_id, write, &py_str(&decision["isolation"]), &settings.worktrees(), true, o.base()) {
        Ok(w) => w,
        Err(Error::Workspace(e)) => return block(conn, out, &format!("workspace: {e}"), None),
        Err(e) => return Err(e),
    };

    let prompt = autocompact::render(conn, &m)?;
    let skill_ids: Vec<Value> = ctx_skills.iter().map(|s| s["skill_id"].clone()).collect();
    let mut grants = vec![];
    for c in &caps {
        grants.push(json!(security::active(conn, &agent_id, c, &project_dir)?));
    }
    conn.execute(
        "INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                          workdir, started_at, status, environment, metadata)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![run_id, mission_id, task_id, mandate_id, agent_id, agent["model"].as_str(), agent["provider"].as_str(), "primary",
                mandate::PROMPT_VERSION, workdir.to_string_lossy(), db::now(), "running",
                db::dumps(&json!({"git_sha": project["git_sha"], "agent_version": agent["version"], "resources": registry::resources()})),
                db::dumps(&json!({"mandate_digest": digest, "routing_id": decision["routing_id"], "isolation": decision["isolation"],
                                  "exploration": decision["exploration"], "skills": skill_ids,
                                  "skill_versions": ctx_skills.iter().map(|s| (py_str(&s["skill_id"]), json!(char_slice(&py_str(&s["digest"]), 0, 12))))
                                      .collect::<Map<String, Value>>(),
                                  "grants": grants}))])?;
    let scope_files: Vec<String> = ONLY_FILES.captures(text).map(|c| c[1].split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
    let (short_prompt, _) = autocompact::fit(&prompt, 4000);
    let run_refs = EventRefs { run_id: Some(&run_id), agent_id: Some(&agent_id), mission_id: Some(&mission_id), task_id: Some(&task_id), intent_id: Some(&intent_id) };
    ev(conn, "run.brief", json!({
        "run_id": run_id, "agent_id": agent_id, "prompt": short_prompt, "prompt_tokens": plane::est_tokens(&json!(short_prompt)),
        "skills": ctx_skills.iter().map(|s| s["name"].clone()).collect::<Vec<_>>(), "lessons": ctx_lessons,
        "vault": list("notes").iter().map(|n| json!(py_str(&n["name"]).trim_start_matches("vault:"))).collect::<Vec<_>>(),
        "files": scope_files, "checks": checks_planned, "project_path": project["path"]}), &run_refs)?;
    tr(conn, &mission_id, "RUNNING", &agent_id, json!({"run_id": run_id}))?;
    let orchestration_ms = t_start.elapsed().as_millis() as i64;

    let isolated = workdir != Path::new(&project_dir);
    let baseline = if write && fp.mutates && !checks_planned.is_empty() && isolated {
        run_baseline(conn, settings, &proj, &checks_planned, o.base(), &run_id, &intent_id, &mission_id)?
    } else { None };
    if !may_run.is_empty() && agent["adapter"] == "claude" {
        ev(conn, "mandate.worker_verification_admitted", json!({"commands": may_run, "workdir_isolated": isolated}), &run_refs)?;
    }
    let allow: &[String] = if isolated { &may_run } else { &[] };
    let mut res = execute(&agent, &prompt, &workdir, write, settings.run_timeout_s, env.runner(), None, allow)?;

    // --- verification: deterministic first ---
    tr(conn, &mission_id, "VERIFYING", "", json!({"run_id": run_id}))?;
    res.final_text = res.final_text.as_deref().map(security::redact);
    res.stdout = security::redact(&res.stdout);
    res.stderr = security::redact(&res.stderr);
    let worker_return = mandate::parse_worker_return(res.final_text.as_deref());
    let changed = if isolated { workspace::changes(&workdir)? } else { vec![] };
    if write && !changed.is_empty() {
        // advisory: did the run touch things the task neither names nor implies? (shadow records only)
        let pl = env.judge(conn);
        let dr = drift::evaluate(conn, pl.as_ref().map(|p| p as &dyn Judge), text, &changed, Some(("run", &run_id)), Some(&intent_id))?;
        if dr["enforced"].as_bool().unwrap_or(false) {
            // never changes acceptance by itself: a non-merit evaluation that review can read
            verify::record_evaluation(conn, &run_id, "ollaya_scope_drift_gate", false, &EvalOpts { evidence: Some(&dr), ..Default::default() })?;
        }
    }
    let mut checks = if !checks_planned.is_empty() && res.error.is_none() {
        Some(verify::run_checks(&checks_planned, &workdir, 900, None, true)?)
    } else { None };
    if let Some(c) = checks.as_mut() {
        outadmit::admit_checks(conn, env.ollaya.clone(), c, text, Some(("run", &run_id)), Some(&intent_id))?;
    }
    let require_change = write && fp.mutates && isolated;
    let mut failure = verify::attribute(&res, worker_return.as_ref(), checks.as_ref(), write, &changed, authoritative, require_change);
    let strength = evidence_strength(checks.as_ref(), baseline.as_ref(), &weak);
    let origin = verify::origin(failure, checks.as_ref(), &changed);
    if require_change && changed.is_empty() && failure == Some("VERIFICATION") && baseline.as_ref().is_some_and(|b| b["passed"] == true) {
        ev(conn, "intent.already_satisfied_suspected", json!({"checks": checks_planned}), &run_refs)?; // untouched tree + checks green before AND after
    }
    let status = worker_return.as_ref().and_then(|w| w["STATUS"].as_str()).map(String::from);
    let status_s = status.as_deref();
    if !write && !changed.is_empty() {
        failure = Some("PERMISSION"); // read-only mandate produced changes inside its disposable worktree
    }
    let evidence = json!({"status": status, "changed_files": changed.iter().take(50).collect::<Vec<_>>(), "checks": checks, "error": res.error,
                          "evidence_strength": strength, "origin": origin, "unchanged_tree": require_change && changed.is_empty(),
                          "worker_evidence": worker_return.as_ref().map(|w| w["EVIDENCE"].clone())});
    let gate = classify::completion_gate(conn, consult.as_ref().map(|c| c as &classify::Consult), text, worker_return.as_ref(), checks.as_ref(), &changed, Some(&intent_id))?;
    if let Some(g) = gate {
        verify::record_evaluation(conn, &run_id, "ollaya_completion_gate", g >= 0.5,
                                  &EvalOpts { score: Some(g), evidence: Some(&json!({"probability_complete": g})), ..Default::default() })?;
    }

    let execution = verify::execution_status(&res, worker_return.as_ref());
    let verification = verify::verification_status(checks.as_ref());
    // a low-risk source question is not self-accepted: the Answer Evidence Gate below decides (mutations are untouched)
    let low = AUTO_ACCEPT_RISKS.contains(&fp.risk.as_str());
    let answer_gate = low && !fp.mutates && fp.needs_repository != Some(false) && verification == "not_run";
    let (mut accepted, mut source) = verify::acceptance(execution, verification, failure, status_s, low && !answer_gate, authoritative && failure.is_none());
    let mut esc_unmet: Vec<String> = vec![];
    if accepted.is_none() && failure.is_none() && answer_gate && status_s == Some("DONE") {
        // deterministic only: cited files/lines resolve. This proves the source basis, not that the answer is correct.
        let (ok, bad) = reviewer::grounded(worker_return.as_ref(), &workdir);
        verify::record_evaluation(conn, &run_id, "grounding", ok, &EvalOpts { evidence: Some(&json!({"unresolved": bad, "gate": "answer_evidence"})), ..Default::default() })?;
        if ok {
            accepted = Some(true);
            source = Some("answer_evidence");
        }
    }
    let mut source: Option<String> = source.map(String::from);
    // who may accept what the evidence left open (or only self-reported): shadow records, enforce routes. Never consulted
    // for deterministic or grounded acceptance, and an auto-accept here records no merit vote (no self-reward loop).
    let ar = if failure.is_none() && gates::ROUTABLE_ACCEPTANCE_RISKS.contains(&fp.risk.as_str())
        && (accepted.is_none() || source.as_deref() == Some("self_report")) {
        let mut r = crate::pyrandom::PyRandom::seeded(&db::new_id("rnd"));
        Some(acceptrouter::decide(conn, env.pt, &acceptrouter::Decide { agent_id: agent["agent_id"].as_str().unwrap_or(""), fp: &fpd, limit_pressure: 0.0,
                                                                         run_id: Some(&run_id), intent_id: Some(&intent_id) }, &mut || r.random())?)
    } else {
        None
    };
    let route_to: Option<String> = ar.as_ref().filter(|a| a["mode"] == "enforce").and_then(|a| a["action"].as_str()).map(String::from);
    match route_to.as_deref() {
        Some("auto") => (accepted, source) = (Some(true), Some("acceptance_router".into())),
        Some(_) => (accepted, source) = (None, None),
        None => {}
    }
    if accepted.is_none() && failure.is_none() && route_to.as_deref() != Some("human")
        && (fp.risk == "medium" || answer_gate || route_to.as_deref() == Some("reviewer")) {
        // bounded escalation before any Sovereign gate
        let (a, s, f, u) = escalate(conn, env, &agent, &agents, &proj, &intent, text, &fpd, &mission_id, &task_id, &run_id,
                                    worker_return.as_ref(), &workdir, &changed, verification == "passed")?;
        accepted = a;
        source = s.map(String::from);
        failure = f;
        esc_unmet = u;
    }
    if verify::report_conflict(status_s, verification, accepted) {
        // self-report vs evidence: kept for calibration
        ev(conn, "executor_report_conflict", json!({"executor_report": status_s.unwrap_or("UNPARSED"), "verification": verification,
                                                    "accepted": accepted, "authoritative": authoritative}), &run_refs)?;
    }
    if let Some(f) = failure {
        verify::record_evaluation(conn, &run_id, if checks.is_some() { "deterministic" } else { "runtime" }, false,
                                  &EvalOpts { evidence: Some(&evidence), failure_type: Some(f), counts_for_merit: verify::counts_for_merit(Some(f), checks.as_ref()), ..Default::default() })?;
    } else if status_s.is_some_and(|s| verify::HONEST_UNCERTAINTY.contains(&s)) && !(accepted == Some(true) && source.as_deref() == Some("deterministic")) {
        verify::record_evaluation(conn, &run_id, "self_report", false, &EvalOpts { evidence: Some(&evidence), ..Default::default() })?; // honest: not punished
    } else if let Some(c) = &checks {
        // verification result is recorded either way; it moves merit only for a completed run
        verify::record_evaluation(conn, &run_id, "deterministic", c["passed"] == true,
                                  &EvalOpts { evidence: Some(&evidence), counts_for_merit: accepted == Some(true) && strength != "non_discriminating", ..Default::default() })?;
    } else if accepted == Some(true) {
        verify::record_evaluation(conn, &run_id, "self_report", true, &EvalOpts { evidence: Some(&evidence), ..Default::default() })?; // supporting evidence only
    }

    let mut branch = None;
    if write && res.error.is_none() && workspace::commit_all(&workdir, &format!("intentocracy {run_id}: {}", char_slice(text, 0, 60)))?.is_some() {
        branch = Some(format!("intentocracy/{run_id}"));
    }
    let cost = verify::cost_vector(&res, &prompt, checks.as_ref().and_then(|c| c["seconds"].as_f64()).unwrap_or(0.0), orchestration_ms, 0);
    let mut artifacts = vec![];
    if !res.stdout.is_empty() || !res.stderr.is_empty() {
        // raw output is evidence: archived, never embedded
        let raw = format!("{}{}", res.stdout, if res.stderr.is_empty() { String::new() } else { format!("\n--stderr--\n{}", res.stderr) });
        artifacts.push(memory::store_artifact(conn, &settings.home, raw.as_bytes(), None, "text/plain", Some(&format!("raw output of {run_id}")))?);
    }
    let acceptance_state = match accepted { None => "pending", Some(true) => "accepted", Some(false) => "rejected" };
    conn.execute(
        "UPDATE runs SET ended_at=?, status=?, exit_code=?, accepted=?, verified=?, failure_type=?, worker_return=?,
                         usage=?, cost=?, execution_status=?, verification_status=?, acceptance_source=?,
                         metadata=json_set(metadata, '$.branch', ?, '$.changed', ?, '$.checks', json(?),
                         '$.artifacts', json(?), '$.executor_report', ?, '$.acceptance_state', ?,
                         '$.acceptance_contract_digest', ?, '$.evidence_strength', ?, '$.failure_origin', ?) WHERE run_id=?",
        params![db::now(), status_str(worker_return.as_ref(), &res), res.exit_code, accepted.map(|a| a as i64), checks.is_some() as i64, failure,
                db::dumps(&worker_return.clone().unwrap_or(Value::Null)), db::dumps(&res.usage), db::dumps(&cost), execution, verification, source,
                branch, changed.len() as i64, db::dumps(&json!(checks_planned)), db::dumps(&json!(artifacts)), status, acceptance_state,
                contract_digest, strength, origin, run_id])?;
    ctxtel::observe(conn, &run_id, Some(&res.usage), Some(&run_id))?;
    if isolated {
        workspace::release(&proj, &workdir)?;
    }

    out.accepted = accepted;
    out.failure_type = failure.map(String::from);
    out.branch = branch.clone();
    out.executor_report = status.clone();
    out.acceptance_contract_digest = contract_digest.clone();
    out.acceptance_state = Some(acceptance_state.into());
    if let (Some(false), Some(failure)) = (accepted, failure) {
        out.evidence = failure_evidence(&run_id, &agent_id, branch.as_deref(), failure, execution, status_s, worker_return.as_ref(), checks.as_ref(),
                                        &esc_unmet, origin.as_deref(), changed.len());
        ev(conn, "run.autonomous_reject", json!({"failure_type": out.evidence["failure_type"], "signature": out.evidence["signature"], "unmet": out.evidence["unmet"]}), &run_refs)?;
    }
    if let (Some(a), true) = (accepted, checks.is_some()) {
        // verified truth for every shadow/enforce finding that cites this run
        for r in [("run", run_id.as_str()), ("task", task_id.as_str()), ("intent", intent_id.as_str())] {
            plane::record_outcome(conn, r, &json!({"bad": !a, "verified": true, "accepted": a}), None)?;
        }
    }
    if let Some(a) = accepted {
        classify::record_outcome(conn, &intent_id, &json!({"accepted": a, "verified": checks.is_some(), "write": write, "changed": changed.len(), "failure_type": failure}))?;
    }
    let wr_result = worker_return.as_ref().map(|w| &w["RESULT"]).filter(|v| security::truthy(v)).map(py_str);
    out.result = wr_result.or_else(|| res.final_text.clone().filter(|t| !t.is_empty())).or_else(|| res.error.clone());
    champions::update(conn, env.pt, &fp.bucket)?;
    // provider/runtime trouble changes availability, never competence; our own time budget running out says the task
    // was too big, not that the agent is down (ADR-018: it triggers decomposition instead)
    if failure == Some("ENVIRONMENT") && origin.as_deref() == Some("provider") && !res.timed_out {
        let kind = registry::classify_failure(res.error.as_deref());
        if ["unsupported", "quota_unavailable", "temporarily_failed"].contains(&kind) {
            registry::set_pool_status(conn, &agent_id, kind, &format!("run {run_id}: {}", res.error.as_deref().unwrap_or("None")))?;
        }
        let adapter = py_str(&agent["adapter"]);
        if breakers::provider_storm(conn, &adapter)? {
            breakers::open_circuit(conn, &adapter)?;
        }
    }
    breakers::cost_spike(conn, &run_id)?;
    if let (Some(a), true) = (accepted, checks.is_some()) {
        workflows::record(conn, &run_id, &project, &fpd, text, a, o.material_ref.as_deref().unwrap_or(o.base()))?;
    }
    if let (Some(s), true) = (&shadow, res.error.is_none()) {
        champions::enqueue(conn, &run_id, s, "shadow", &format!("medium-risk challenger for {}", fp.bucket))?;
    }
    if accepted == Some(true) {
        accept(conn, &mission_id, &run_id, env.embedder)?;
        out.state = "ARCHIVED".into();
    } else if accepted == Some(false) {
        tr(conn, &mission_id, "FAILED", failure.or(status_s).unwrap_or("not accepted"), json!({"run_id": run_id}))?;
        if failure.is_some() {
            memory::learn_from_failure(conn, &run_id, env.embedder)?;
        }
        out.state = "FAILED".into();
    } else {
        out.state = "VERIFYING".into();
        out.message = format!("{}awaiting the Sovereign's verdict: {} {}",
            if route_to.is_some() && ar.as_ref().is_some_and(|a| a["audit"] == true) { "random acceptance audit: " } else { "" },
            if verification == "passed" { "deterministic checks passed but the worker reported PARTIAL, and" } else { "no deterministic check exists and" },
            if fp.risk == "medium" { "independent verification could not resolve it".to_string() } else { format!("{}-risk work cannot be accepted on model evidence", fp.risk) });
        gates::raise_gate(conn, &mission_id, "acceptance_authority", &out.message, json!({"run_id": run_id}).as_object())?;
    }
    Ok(out)
}

/// The same checks on the UNCHANGED base tree, before the executor touches anything. What fails here and passes
/// afterwards is the only evidence that separates the requested change from the status quo.
fn run_baseline(conn: &Connection, settings: &Settings, project: &Project, checks: &[String], base_ref: &str, run_id: &str, intent_id: &str,
                mission_id: &str) -> Result<Option<Value>> {
    let wd = match workspace::prepare(project, &format!("{run_id}_base"), false, "worktree", &settings.worktrees(), false, base_ref) {
        Ok(w) => w,
        Err(Error::Workspace(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let res = verify::run_checks(checks, &wd, 900, None, false);
    let _ = workspace::release(project, &wd);
    let res = res?;
    let codes: Map<String, Value> = res["results"].as_array().into_iter().flatten().map(|r| (py_str(&r["cmd"]), r["exit_code"].clone())).collect();
    ev(conn, "verification.baseline", json!({"exit_codes": codes, "seconds": res["seconds"]}),
       &EventRefs { run_id: Some(run_id), intent_id: Some(intent_id), mission_id: Some(mission_id), ..Default::default() })?;
    Ok(Some(res))
}

/// discriminating = some check failed on the baseline and passes now; non_discriminating = every check already
/// passed on the untouched tree (green proves no regression, not the change); none = no usable check; unknown = no baseline.
fn evidence_strength(checks: Option<&Value>, baseline: Option<&Value>, weak: &[String]) -> &'static str {
    let Some(c) = checks.filter(|c| c["passed"] == true && weak.len() != c["results"].as_array().map_or(0, Vec::len)) else { return "none" };
    if baseline.is_none() {
        return "unknown";
    }
    if verify::discriminating(baseline, Some(c)).is_empty() { "non_discriminating" } else { "discriminating" }
}

/// Work no deterministic check covers: grounded evidence, then one independent read-only review. Returns
/// (accepted | None, source, failure, unmet); None means only the Sovereign can responsibly decide.
fn escalate(conn: &Connection, env: &Env, executor: &Value, agents: &[Value], project: &Project, intent: &Value, text: &str, fpd: &Value,
            mission_id: &str, task_id: &str, run_id: &str, worker_return: Option<&Value>, workdir: &Path, changed: &[String], verified: bool)
            -> Result<(Option<bool>, Option<&'static str>, Option<&'static str>, Vec<String>)> {
    if fpd.get("needs_repository") != Some(&Value::Bool(false)) && !verified {
        // deterministic checks already passed: grounding is moot
        let (ok, bad) = reviewer::grounded(worker_return, workdir);
        verify::record_evaluation(conn, run_id, "grounding", ok, &EvalOpts { evidence: Some(&json!({"unresolved": bad})), ..Default::default() })?;
        if !ok {
            return Ok((Some(false), Some("evidence"), Some("MODEL"), vec![format!("cited evidence does not resolve: {}", char_slice(&bad.join(", "), 0, 200))]));
        }
    }
    let rv = reviewer::review(conn, env.pt, env.settings, &reviewer::ReviewArgs {
        executor, agents, project, intent, text, fpd, mission_id, task_id, worker_return, workdir, changed, run: env.runner(), lanes: env.lanes })?;
    let Some(rv) = rv else { return Ok((None, None, None, vec![])) };
    verify::record_evaluation(conn, run_id, "independent_verifier", rv["accepted"] == true,
                              &EvalOpts { evidence: Some(&rv), evaluator_id: rv["agent_id"].as_str(), ..Default::default() })?;
    if rv["accepted"] == true {
        return Ok((Some(true), Some("independent_verifier"), None, vec![]));
    }
    Ok((Some(false), Some("independent_verifier"), Some("MODEL"), vec![format!("independent review rejected it: {}", py_str(&rv["reason"]))]))
}

/// Structured, redacted facts about a rejected attempt. The verifier reports; it never rewrites the mission.
pub(crate) fn failure_evidence(run_id: &str, agent_id: &str, branch: Option<&str>, failure: &str, execution: &str, status: Option<&str>,
                               worker_return: Option<&Value>, checks: Option<&Value>, extra: &[String], origin: Option<&str>, changed: usize) -> Value {
    let failing: Vec<Value> = checks.and_then(|c| c["results"].as_array()).into_iter().flatten().filter(|r| r["exit_code"].as_i64() != Some(0))
        .map(|r| {
            let mut m = json!({"cmd": r["cmd"], "exit_code": r["exit_code"], "tail": r["tail"]});
            if let Some(b) = r.get("brief") {
                m["brief"] = b.clone();
            }
            m
        }).collect();
    let mut unmet: Vec<String> = failing.iter().map(|r| format!("check failed: {} (exit {})", py_str(&r["cmd"]), py_str(&r["exit_code"]))).collect();
    let wr = |k: &str| worker_return.map(|w| w[k].clone()).filter(security::truthy);
    if execution != "completed" {
        unmet.push(if execution == "unparsed" { "final reply lacked the required JSON result object".into() } else { format!("execution {execution}") });
    } else if status != Some("DONE") {
        let tail = wr("NEXT_ACTION").or_else(|| wr("RESULT")).map(|v| py_str(&v)).unwrap_or_default();
        unmet.push(char_slice(&format!("worker reported {}: {tail}", status.unwrap_or("None")), 0, 300));
    }
    unmet.extend(extra.iter().cloned());
    let sig_in = json!([failure, execution, status, failing.iter().map(|f| json!([f["cmd"], f["exit_code"], stable(&crate::util::suffix(&py_str(&f["tail"]), 300))])).collect::<Vec<_>>()]);
    json!({"run_id": run_id, "agent_id": agent_id, "branch": branch, "failure_type": failure, "execution": execution, "worker_status": status,
           "unmet": unmet, "checks": failing, "signature": sha16(&db::dumps(&sig_in)), "origin": origin, "changed": changed})
}

/// Timings, counts and addresses differ between otherwise identical failures; they are not new evidence.
fn stable(tail: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"0x[0-9a-f]+|\d+(\.\d+)?").unwrap());
    RE.replace_all(tail, "#").into_owned()
}

/// Compact failure evidence + required correction only: never the previous transcript or raw tool output.
pub fn retry_text(history: &[Value]) -> String {
    let h = &history[history.len() - 1];
    let repair = h["origin"] == "implementation_defect";
    let mut lines = vec![format!("attempt {} by {} failed ({}{}). Required correction: make these true:", history.len(), py_str(&h["agent_id"]), py_str(&h["failure_type"]),
                                 if repair { "; its change is already in the tree: REPAIR it, do not start over" } else { "" })];
    lines.extend(h["unmet"].as_array().into_iter().flatten().take(5).map(|u| format!("- {}", char_slice(&py_str(u), 0, 300))));
    for c in h["checks"].as_array().into_iter().flatten().take(3) {
        let body = match c.get("brief").filter(|b| security::truthy(b)) { Some(b) => py_str(b), None => crate::util::suffix(&py_str(&c["tail"]), 400) };
        lines.push(format!("  output of `{}`: {body}", py_str(&c["cmd"])));
    }
    char_slice(&lines.join("\n"), 0, RETRY_TEXT_MAX)
}

pub(crate) fn done_text(history: &[Value]) -> String {
    let done: Vec<String> = history.last().and_then(|h| h["integrated"].as_array()).into_iter().flatten().map(py_str).collect();
    if done.is_empty() { String::new() } else {
        format!("\nAlready integrated in this tree (plan only the remaining work):\n{}", done.iter().map(|d| format!("- {d}")).collect::<Vec<_>>().join("\n"))
    }
}

/// Preflight for a REPEATED intent: if the desired state is already present (the Sovereign's own acceptance checks
/// pass on the current code), complete it with zero executor calls. Returns an Outcome, or None to run normally.
fn already_satisfied(conn: &Connection, settings: &Settings, text: &str, project: &Value, checks: &[String], base_ref: &str, intent_id: &str,
                     parent_intent_id: Option<&str>, parent_mission_id: Option<&str>, mission_id: Option<&str>) -> Result<Option<Outcome>> {
    if parent_intent_id.is_some() || !project["is_git"].as_bool().unwrap_or(false) || project["git_sha"].as_str().is_none_or(str::is_empty) {
        return Ok(None);
    }
    let seen = conn.query_row("SELECT 1 FROM intents i JOIN missions m ON m.intent_id=i.intent_id JOIN runs r ON r.mission_id=m.mission_id
                               WHERE i.project_id=? AND i.raw_request=? AND r.accepted=1 LIMIT 1",
                              params![project["project_id"].as_str(), security::redact(text)], |_| Ok(())).is_ok();
    if !seen {
        return Ok(None); // never accepted before: a passing check on an untouched tree proves nothing (it may not discriminate)
    }
    let proj = Project::from_value(project);
    let wd = match workspace::prepare(&proj, &db::new_id("chk"), false, "worktree", &settings.worktrees(), false, base_ref) {
        Ok(w) => w,
        Err(Error::Workspace(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let res = verify::run_checks(checks, &wd, 900, None, false);
    let _ = workspace::release(&proj, &wd);
    let res = res?;
    if res["passed"] != true {
        return Ok(None);
    }
    let fp = classify::classify(conn, text, None, Some(intent_id))?; // deterministic: no model call
    let fpd = fp.to_value();
    intents::create_intent(conn, intent_id, text, &fp.risk, project, checks, None)?;
    let t = db::now();
    let mission_id = mission_id.map(String::from).unwrap_or_else(|| db::new_id("mis"));
    conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, parent_mission_id, created_at, updated_at)
                  VALUES (?,?,?,?,?,?,?)
                  ON CONFLICT(mission_id) DO UPDATE SET project_id=excluded.project_id,
                    parent_mission_id=excluded.parent_mission_id, updated_at=excluded.updated_at",
                 params![mission_id, intent_id, project["project_id"].as_str(), "NEW", parent_mission_id, t, t])?;
    let mut out = Outcome::new(intent_id, &mission_id, "NEW");
    out.fingerprint = fpd.clone();
    out.accepted = Some(true);
    out.acceptance_state = Some("already_satisfied".into());
    out.message = "already satisfied: the acceptance checks pass on the current code; no executor was invoked".into();
    tr(conn, &mission_id, "CLASSIFIED", &format!("{}/{}", fp.bucket, fp.risk), json!({"fingerprint": fpd}))?;
    for st in ["PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "ACCEPTED", "LEARNING", "ARCHIVED"] {
        tr(conn, &mission_id, st, "already_satisfied", Value::Null)?;
    }
    ev(conn, "intent.already_satisfied", json!({"checks": checks, "seconds": res["seconds"]}),
       &EventRefs { mission_id: Some(&mission_id), intent_id: Some(intent_id), ..Default::default() })?;
    out.state = "ARCHIVED".into();
    Ok(Some(out))
}

/// One autonomous execution of an intent. After the Sovereign's authority gates are passed, a failed verification
/// is the Steward's to handle: attribute -> persist evidence -> reject -> reroute -> run again, until accepted, a
/// genuine Human Authority Gate, or a breaker/budget bound ends it as a bounded failure.
pub fn run_intent(conn: &Connection, env: &Env, text: &str, project_path: Option<&str>, opts: &Opts) -> Result<Outcome> {
    let t0 = Instant::now();
    let (mut history, mut chain): (Vec<Value>, Vec<Value>) = (vec![], vec![]);
    let base0 = opts.base().to_string();
    let mut first = opts.clone();
    first.material_ref = Some(base0.clone()); // a repair's base is not the intent's
    let mut out = run_once(conn, env, text, project_path, &first)?;
    let mut kw = opts.clone();
    kw.intent_id = None; // pre-allocated ids name attempt 1 only
    kw.mission_id = None;
    loop {
        chain.push(json!({"attempt": out.attempt, "mission_id": out.mission_id, "run_id": out.run_id, "agent_id": out.agent_id,
                          "state": out.state, "failure_type": out.failure_type}));
        if !(out.state == "FAILED" && out.accepted == Some(false) && security::truthy(&out.evidence)) {
            break; // accepted, awaiting a gate, blocked, or nothing attributable to retry
        }
        history.push(out.evidence.clone());
        let mut stop = breakers::retry_stop_reason(conn, &history, t0.elapsed().as_secs_f64())?;
        if let Some(max) = opts.max_attempts.filter(|m| history.len() >= *m) {
            let _ = max;
            stop = stop.or_else(|| Some(format!("retry limit reached ({} attempts)", history.len())));
        }
        if let Some(stop) = stop {
            out.message = format!("bounded failure after {} attempt(s): {stop}", history.len());
            ev(conn, "retry.stopped", json!({"reason": stop, "attempts": history.len()}),
               &EventRefs { mission_id: Some(&out.mission_id), intent_id: Some(&out.intent_id), ..Default::default() })?;
            break;
        }
        ev(conn, "retry.scheduled", json!({"from_run": out.run_id, "attempt": history.len() + 1, "failure_type": out.failure_type, "unmet": out.evidence["unmet"]}),
           &EventRefs { mission_id: Some(&out.mission_id), intent_id: Some(&out.intent_id), ..Default::default() })?;
        kw.parent_intent_id = nz(&kw.parent_intent_id).map(String::from).or_else(|| Some(out.intent_id.clone()));
        kw.parent_mission_id = nz(&kw.parent_mission_id).map(String::from).or_else(|| Some(out.mission_id.clone()));
        let prev = out;
        // a repairable defect is repaired ON the failed attempt's branch (its change is the starting point); anything else restarts from the base
        // a decomposition resumes from its integrated branch: finished subtasks are not redone (ADR-018 phase 2)
        let repair = (prev.evidence["origin"] == "implementation_defect" || security::truthy(&prev.evidence["resume"])) && prev.branch.is_some();
        if prev.evidence["execution"] == "timeout" && !kw.decompose && kw.depth < manager::MAX_DEPTH {
            // too big for one agent's time budget: another agent on the same whole task would time out too (ADR-018)
            kw.decompose = true;
            ev(conn, "retry.decompose", json!({"from_run": prev.run_id}), &EventRefs { mission_id: Some(&prev.mission_id), intent_id: Some(&prev.intent_id), ..Default::default() })?;
        }
        let mut next = kw.clone();
        next.attempt = history.len() as i64 + 1;
        next.retry_history = history.clone();
        next.material_ref = Some(base0.clone());
        next.base_ref = Some(if repair { prev.branch.clone().unwrap() } else { base0.clone() });
        out = run_once(conn, env, text, project_path, &next)?;
        if out.run_id.is_none() || out.state == "BLOCKED" {
            // the retry could not even start: keep the real attempt's result
            let mut keep = prev;
            keep.message = format!("bounded failure after {} attempt(s): retry not possible ({})", history.len(), out.message);
            ev(conn, "retry.stopped", json!({"reason": out.message, "attempts": history.len()}),
               &EventRefs { mission_id: Some(&keep.mission_id), intent_id: Some(&keep.intent_id), ..Default::default() })?;
            chain.push(json!({"attempt": out.attempt, "mission_id": out.mission_id, "run_id": null, "agent_id": null, "state": out.state, "failure_type": null}));
            out = keep;
            break;
        }
    }
    out.attempts = chain;
    Ok(out)
}

/// Raw runtime output is evidence (telemetry can be re-derived from it): archived, never embedded.
pub fn archive_raw(conn: &Connection, settings: &Settings, res: &ExecResult) -> Result<Value> {
    if res.stdout.is_empty() && res.stderr.is_empty() {
        return Ok(json!([]));
    }
    let raw = format!("{}{}", res.stdout, if res.stderr.is_empty() { String::new() } else { format!("\n--stderr--\n{}", res.stderr) });
    Ok(json!([memory::store_artifact(conn, &settings.home, raw.as_bytes(), None, "text/plain", Some("raw runtime output"))?]))
}

pub(crate) fn accept(conn: &Connection, mission_id: &str, run_id: &str, embedder: Option<&dyn Embedder>) -> Result<()> {
    let p = json!({"run_id": run_id});
    tr(conn, mission_id, "ACCEPTED", "", p.clone())?;
    tr(conn, mission_id, "LEARNING", "", p.clone())?;
    memory::learn_from_run(conn, run_id, embedder)?;
    tr(conn, mission_id, "ARCHIVED", "", p)
}

pub fn human_verdict(conn: &Connection, pt: &PriorTable, run_id: &str, accepted: bool, reason: &str, failure_type: &str,
                     embedder: Option<&dyn Embedder>) -> Result<String> {
    let Some(row) = query_map(conn, "SELECT r.mission_id, m.state FROM runs r JOIN missions m ON m.mission_id=r.mission_id WHERE run_id=?", [run_id])? else {
        return Err(Error::KeyNotFound(run_id.into()));
    };
    let mission_id = py_str(&row["mission_id"]);
    if conn.query_row("SELECT 1 FROM evaluations WHERE run_id=? AND evaluator_type='human'", [run_id], |_| Ok(())).is_ok() {
        return Err(Error::Value(format!("a verdict for {run_id} is already recorded")));
    }
    let ft = if accepted { None } else { Some(failure_type) };
    verify::record_evaluation(conn, run_id, "human", accepted, &EvalOpts {
        evidence: Some(&json!({"reason": reason})), failure_type: ft,
        counts_for_merit: accepted || ft.is_some_and(|f| verify::MERIT_FAILURES.contains(&f)), evaluator_id: Some("sovereign"), score: None })?;
    conn.execute("UPDATE runs SET accepted=?, verified=1, acceptance_source='human', failure_type=COALESCE(?, failure_type),
                  cost=json_set(cost, '$.human_attention', COALESCE(json_extract(cost, '$.human_attention'), 0) + 1) WHERE run_id=?",
                 params![accepted as i64, ft, run_id])?;
    let intent_id: String = conn.query_row("SELECT intent_id FROM missions WHERE mission_id=?", [&mission_id], |r| r.get(0))?;
    conn.execute("UPDATE ollaya_decisions SET verified_outcome=NULL WHERE intent_id=?", [&intent_id])?;
    let meta: Option<String> = conn.query_row("SELECT metadata FROM runs WHERE run_id=?", [run_id], |r| r.get(0))?;
    let meta = db::loads(meta.as_deref())?.filter(security::truthy).unwrap_or_else(|| json!({}));
    let changed = meta.get("changed").filter(|c| security::truthy(c)).cloned().unwrap_or(json!(0));
    classify::record_outcome(conn, &intent_id, &json!({
        "accepted": accepted, "verified": true, "human": true,
        "write": meta.get("branch").is_some_and(|b| !b.is_null()) || security::truthy(&changed), "changed": changed, "failure_type": ft}))?;
    let bucket: String = conn.query_row("SELECT t.bucket FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.run_id=?", [run_id], |r| r.get(0))?;
    champions::update(conn, pt, &bucket)?;
    if row["state"] == "VERIFYING" {
        if accepted {
            accept(conn, &mission_id, run_id, embedder)?;
        } else {
            tr(conn, &mission_id, "FAILED", if reason.is_empty() { "rejected by the Sovereign" } else { reason }, json!({"run_id": run_id}))?;
            memory::learn_from_failure(conn, run_id, embedder)?;
        }
    }
    Ok(conn.query_row("SELECT state FROM missions WHERE mission_id=?", [&mission_id], |r| r.get(0))?)
}

/// Concise operational rationale for a run or mission.
pub fn explain(conn: &Connection, ref_: &str) -> Result<String> {
    let row = query_map(conn,
        "SELECT r.run_id, r.agent_id, r.accepted, r.failure_type, rd.rationale, rd.exploration, rd.candidates, t.bucket,
                t.fingerprint FROM runs r JOIN tasks t ON t.task_id=r.task_id
         LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
         WHERE r.run_id=? OR r.mission_id=? ORDER BY r.started_at DESC LIMIT 1", [ref_, ref_])?;
    let Some(row) = row else {
        let m: Option<String> = conn.query_row("SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition' ORDER BY ts DESC LIMIT 1",
                                               [ref_], |r| r.get(0)).ok();
        let last = match db::loads(m.as_deref())? { Some(v) => py_repr(&v), None => "unknown".into() };
        return Ok(format!("{ref_}: no run; last transition {last}"));
    };
    let fp = db::loads(row["fingerprint"].as_str())?.unwrap_or_else(|| json!({}));
    let outcome = match row["accepted"].as_i64() {
        Some(1) => "accepted".to_string(),
        Some(0) => format!("not accepted ({})", row["failure_type"].as_str().filter(|f| !f.is_empty()).unwrap_or("uncertain")),
        _ => "awaiting verdict".into(),
    };
    let n = db::loads(row["candidates"].as_str())?.and_then(|c| c.as_array().map(|a| a.iter().filter(|c| c.get("agent_id").is_some()).count())).unwrap_or(0);
    Ok(format!("{} [{}/{}] -> {}{}; {n} candidates considered; outcome: {outcome}", py_str(&row["run_id"]), py_str(&row["bucket"]), py_str(&fp["risk"]),
               py_str(&row["rationale"]), if security::truthy(&row["exploration"]) { " [exploration]" } else { "" }))
}
