//! Port of reviewer.py: bounded verification escalation for work no deterministic check covers. The Sovereign is the last
//! resort, not the default: grounded evidence (deterministic) -> one independent read-only review by a different agent ->
//! only then a gate. A model's verdict is evidence for medium risk; it never accepts high/critical work and never counts
//! for merit.
use crate::adapters::{execute, Runner};
use crate::config::Settings;
use crate::error::{Error, Result};
use crate::lanes::{JobLane, LaneError};
use crate::router::{self, PriorTable, RouteOpts};
use crate::util::{char_slice, py_repr, py_repr_list, py_str};
use crate::workspace::{self, Project};
use crate::{autocompact, db, mandate as mandates, verify};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::LazyLock;

static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*`?([\w./@+-]+\.\w+)(?::(\d+)(?:-\d+)?)?").unwrap());

fn line_count(bytes: &[u8]) -> usize {
    // universal newlines, like iterating a text-mode file
    let t = String::from_utf8_lossy(bytes).replace("\r\n", "\n").replace('\r', "\n");
    t.split_inclusive('\n').count()
}

fn lexical_clean(p: &Path) -> std::path::PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Deterministic: every cited path[:line] exists inside the workspace (and the line is inside the file).
pub fn grounded(worker_return: Option<&Value>, workdir: &Path) -> (bool, Vec<String>) {
    let empty = json!({});
    let wr = worker_return.filter(|w| crate::security::truthy(w)).unwrap_or(&empty);
    let root = lexical_clean(workdir);
    let refs: Vec<String> = ["EVIDENCE", "ARTIFACT_REFS"].iter().flat_map(|k| wr[*k].as_array().into_iter().flatten().map(py_str)).collect();
    let (mut cited, mut bad) = (0, vec![]);
    for r in refs {
        let Some(m) = REF.captures(&r) else { continue };
        cited += 1;
        let f = lexical_clean(&root.join(&m[1]));
        let ok = f.starts_with(&root) && f.is_file() && match m.get(2) {
            None => true,
            Some(n) => std::fs::read(&f).map(|b| n.as_str().parse::<usize>().unwrap_or(usize::MAX) <= line_count(&b)).unwrap_or(false),
        };
        if !ok {
            bad.push(r);
        }
    }
    let why = if !bad.is_empty() { bad } else if cited > 0 { vec![] } else { vec!["no file:line references cited".to_string()] };
    (cited > 0 && why.is_empty(), why)
}

/// Eligible reviewers: any other agent that can read at this risk, preferring a different MODEL than the executor's (another
/// variant of the executor's own model is not a second opinion; used only if nothing else is).
pub fn candidates(agents: &[Value], executor: &Value, risk: &str) -> Result<Vec<Value>> {
    let others: Vec<Value> = agents.iter().filter(|a| a["agent_id"] != executor["agent_id"]).cloned().collect();
    let (cands, _) = router::eligible(&others, risk, false, None)?;
    let model = |a: &Value| py_str(&a["agent_id"]).rsplit('@').next().unwrap_or("").to_string();
    let em = model(executor);
    let diff: Vec<Value> = cands.iter().filter(|c| model(c) != em).cloned().collect();
    Ok(if diff.is_empty() { cands } else { diff })
}

pub struct ReviewArgs<'a> {
    pub executor: &'a Value,
    pub agents: &'a [Value],
    pub project: &'a Project,
    pub intent: &'a Value,
    pub text: &'a str,
    pub fpd: &'a Value,
    pub mission_id: &'a str,
    pub task_id: &'a str,
    pub worker_return: Option<&'a Value>,
    pub workdir: &'a Path,
    pub changed: &'a [String],
    pub run: Option<&'a Runner<'a>>,
    pub lanes: Option<&'a JobLane<'a>>,
}

fn lane_err(e: LaneError) -> Error {
    match e {
        LaneError::Db(e) => e,
        LaneError::Cancelled(j) => Error::Value(format!("job cancelled: {j}")),
        LaneError::SlotWait => Error::Value("waiting for a slot".into()),
    }
}

/// One independent read-only review by a different eligible agent, routed like any other work. Returns
/// {accepted, agent_id, run_id, reason}, or None when no independent reviewer could give a usable verdict.
pub fn review(conn: &Connection, pt: &PriorTable, settings: &Settings, a: &ReviewArgs) -> Result<Option<Value>> {
    let cands = candidates(a.agents, a.executor, a.fpd["risk"].as_str().unwrap_or(""))?;
    if cands.is_empty() {
        return Ok(None);
    }
    let mut vfp = a.fpd.clone();
    vfp["bucket"] = json!("verification");
    let vtask = db::new_id("tsk");
    conn.execute("INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?,?)",
                 rusqlite::params![vtask, a.mission_id, a.task_id, "verification", format!("review: {}", a.text), db::dumps(&vfp), db::now()])?;
    let route = |busy: &std::collections::HashSet<String>| -> std::result::Result<Value, router::RouteError> {
        router::route(conn, pt, &vtask, &vfp, &cands, &mut Map::new(), &RouteOpts { busy: Some(busy), enforce_policy: false, ..Default::default() })
    };
    let decision = match a.lanes {
        // the job's slot moves from executor to reviewer
        Some(l) => l.route(conn, &cands.iter().map(|c| py_str(&c["agent_id"])).collect::<Vec<_>>(), |busy| route(busy).map(Some).map_err(LaneError::from)).map_err(lane_err)?,
        None => route(&Default::default())?,
    };
    let reviewer = cands.iter().find(|c| c["agent_id"] == decision["selected_agent_id"]).ok_or_else(|| Error::KeyNotFound("reviewer".into()))?;
    let diff = if a.changed.is_empty() { String::new() } else { char_slice(&workspace::git(&["diff", "HEAD"], Some(a.workdir))?.stdout, 0, 6000) };
    let empty = json!({});
    let wr = a.worker_return.filter(|w| crate::security::truthy(w)).unwrap_or(&empty);
    let material = format!("MISSION: {}\nWORKER RESULT: {}\nWORKER EVIDENCE: {}\nCHANGED FILES: {}\n{}{}", a.text, char_slice(&py_str(&wr["RESULT"]), 0, 800),
                           py_repr(&wr["EVIDENCE"]), py_repr_list(&a.changed[..a.changed.len().min(30)]), if diff.is_empty() { String::new() } else { format!("DIFF:\n{diff}\n") },
                           "Reply STATUS DONE with RESULT beginning 'ACCEPT:' if the mission is satisfied, or 'REJECT:' followed by the concrete gap. Reply STATUS INSUFFICIENT_EVIDENCE if you cannot tell.");
    let mut vint = a.intent.clone();
    vint["desired_outcome"] = json!(format!("Independently review whether this mission was accomplished: {}", a.text));
    vint["success_criteria"] = json!(["RESULT starts with ACCEPT or REJECT and gives the reason"]);
    let m = mandates::build_mandate(mandates::MandateArgs {
        intent: vint, mission_id: a.mission_id, task_id: &vtask, fingerprint: a.fpd.clone(), write: false, verify_cmds: vec![], lessons: vec![],
        timeout_s: settings.run_timeout_s, extra_inputs: vec![json!({"type": "review", "text": material})], ..Default::default()
    })?;
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 rusqlite::params![m["mandate_id"].as_str(), vtask, db::dumps(&m), mandates::digest(&m)?, db::now()])?;
    let rid = db::new_id("run");
    let wd = match workspace::prepare(a.project, &rid, false, decision["isolation"].as_str().unwrap_or("native"), &settings.worktrees(), false, "HEAD") {
        Ok(w) => w,
        Err(Error::Workspace(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    conn.execute(
        "INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version, workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![rid, a.mission_id, vtask, m["mandate_id"].as_str(), py_str(&reviewer["agent_id"]), reviewer["model"].as_str(), reviewer["provider"].as_str(), "verification",
                          mandates::PROMPT_VERSION, wd.to_string_lossy(), db::now(), "running", db::dumps(&json!({"routing_id": decision["routing_id"], "role": "independent_reviewer"}))])?;
    let prompt = autocompact::render(conn, &m)?;
    let res = execute(reviewer, &prompt, &wd, false, settings.run_timeout_s, a.run, None, &[])?;
    let out = mandates::parse_worker_return(res.final_text.as_deref());
    let verdict = out.as_ref().map(|o| if crate::security::truthy(&o["RESULT"]) { py_str(&o["RESULT"]) } else { String::new() }).unwrap_or_default().trim().to_uppercase();
    let ok = res.error.as_deref().is_none_or(str::is_empty) && out.as_ref().is_some_and(|o| o["STATUS"] == "DONE") && (verdict.starts_with("ACCEPT") || verdict.starts_with("REJECT"));
    let status = if res.error.as_deref().is_some_and(|e| !e.is_empty()) {
        "error".to_string()
    } else {
        out.as_ref().and_then(|o| o["STATUS"].as_str()).filter(|s| !s.is_empty()).unwrap_or("unparsed").to_lowercase()
    };
    let failure = if ok { None } else { verify::attribute(&res, out.as_ref(), None, false, &[], false, false) };
    conn.execute(
        "UPDATE runs SET ended_at=?, status=?, worker_return=?, usage=?, cost=?, execution_status=?, verification_status='not_run', failure_type=? WHERE run_id=?",
        rusqlite::params![db::now(), status, db::dumps(&out.clone().unwrap_or(Value::Null)), db::dumps(&res.usage), db::dumps(&verify::cost_vector(&res, &prompt, 0.0, 0, 0)),
                          verify::execution_status(&res, out.as_ref()), failure, rid])?;
    workspace::release(a.project, &wd)?;
    if !ok {
        return Ok(None); // reviewer infrastructure failure or no verdict: never held against the executor
    }
    let out = out.unwrap();
    Ok(Some(json!({"accepted": verdict.starts_with("ACCEPT"), "agent_id": reviewer["agent_id"], "run_id": rid, "reason": char_slice(&py_str(&out["RESULT"]), 0, 400)})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{Captured, RunSpec};
    use crate::testutil::{agent, git_repo, mem, task};

    fn mk(id: &str, enforces: &[&str]) -> Value {
        json!({"agent_id": id, "enforces": enforces, "unfiltered": 0, "metadata": {}})
    }

    #[test]
    fn reviewer_is_a_different_model() {
        let agents = vec![mk("claude:default@haiku", &["read", "write"]), mk("claude:plan@haiku", &["read", "write"]), mk("codex:default@gpt-x", &["read", "write"])];
        let c = candidates(&agents, &agents[0], "low").unwrap();
        // the plan variant of the same model is not a second opinion
        assert_eq!(c.iter().map(|x| x["agent_id"].as_str().unwrap()).collect::<Vec<_>>(), ["codex:default@gpt-x"]);
        // nothing else: the same-model variant is used as a last resort
        let only = vec![agents[0].clone(), agents[1].clone()];
        assert_eq!(candidates(&only, &only[0], "low").unwrap().len(), 1);
        assert!(candidates(&only[..1], &only[0], "low").unwrap().is_empty());
        // an agent that cannot enforce read-only is out above low risk
        let weak = vec![agents[0].clone(), mk("x:y@z", &[])];
        assert!(candidates(&weak, &weak[0], "medium").unwrap().is_empty());
    }

    #[test]
    fn grounded_checks_paths_inside_the_workspace_and_lines_inside_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.py"), "x\ny\nz\n").unwrap();
        let wr = |ev: Value| json!({"EVIDENCE": ev, "ARTIFACT_REFS": []});
        assert_eq!(grounded(Some(&wr(json!(["a.py:3"]))), tmp.path()), (true, vec![]));
        assert_eq!(grounded(Some(&wr(json!(["a.py:4"]))), tmp.path()), (false, vec!["a.py:4".to_string()]));
        assert!(!grounded(Some(&wr(json!(["../etc/passwd.x"]))), tmp.path()).0);
        assert!(!grounded(Some(&wr(json!(["nope.py"]))), tmp.path()).0);
        assert_eq!(grounded(Some(&wr(json!(["not a ref"]))), tmp.path()), (false, vec!["no file:line references cited".to_string()]));
        assert_eq!(grounded(None, tmp.path()).1, ["no file:line references cited"]);
    }

    fn settings(tmp: &Path) -> Settings {
        let h = tmp.join("home").to_string_lossy().into_owned();
        crate::config::load_settings_from(|k| (k == "INTENTOCRACY_HOME").then(|| h.clone())).unwrap()
    }

    fn claude_says(result: Value) -> Box<Runner<'static>> {
        Box::new(move |_s: &RunSpec| {
            let out = json!({"type": "result", "is_error": false, "result": result.to_string(), "total_cost_usd": 0.01, "num_turns": 1,
                             "usage": {"input_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 5}, "permission_denials": []});
            Ok(Captured { code: 0, stdout: out.to_string(), stderr: String::new() })
        })
    }

    fn setup() -> (Connection, tempfile::TempDir, Project, Vec<Value>, (String, String)) {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let repo = git_repo(&tmp.path().join("proj"));
        let project = Project { path: repo.to_string_lossy().into_owned(), is_git: true, git_sha: Some("x".into()) };
        let agents: Vec<Value> = ["claude:default@haiku", "claude:default@sonnet"].iter().map(|a| {
            agent(&c, a, 0);
            json!({"agent_id": a, "adapter": "claude", "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}, "model": "m", "provider": "anthropic"})
        }).collect();
        let (mid, tid) = task(&c, "research");
        (c, tmp, project, agents, (mid, tid))
    }

    fn go(c: &Connection, tmp: &Path, project: &Project, agents: &[Value], ids: &(String, String), run: &Runner) -> Option<Value> {
        let intent = json!({"intent_id": "int_x", "desired_outcome": "x", "success_criteria": [], "constraints": []});
        let fpd = json!({"bucket": "research", "risk": "medium", "complexity": 1, "mutates": false});
        let wr = json!({"RESULT": "it greets", "EVIDENCE": ["app.py:1"]});
        review(c, &PriorTable::empty(), &settings(tmp), &ReviewArgs { executor: &agents[0], agents, project, intent: &intent, text: "add greet", fpd: &fpd, mission_id: &ids.0,
                                                                         task_id: &ids.1, worker_return: Some(&wr), workdir: Path::new(&project.path), changed: &[], run: Some(run), lanes: None }).unwrap()
    }

    #[test]
    fn an_independent_verdict_is_recorded_as_a_non_merit_verification_run() {
        let (c, tmp, project, agents, ids) = setup();
        let run = claude_says(json!({"STATUS": "DONE", "RESULT": "ACCEPT: the mission is satisfied", "EVIDENCE": ["app.py:1"]}));
        let v = go(&c, tmp.path(), &project, &agents, &ids, &*run).expect("verdict");
        assert!(v["accepted"] == true && v["agent_id"] == "claude:default@sonnet" && v["reason"].as_str().unwrap().starts_with("ACCEPT"));
        let (mode, status, vs): (String, String, String) = c.query_row("SELECT mode, status, verification_status FROM runs WHERE run_id=?", [v["run_id"].as_str()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((mode.as_str(), status.as_str(), vs.as_str()), ("verification", "done", "not_run"));
        let n: i64 = c.query_row("SELECT count(*) FROM evaluations", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0); // a model's verdict never counts for merit
        let rej = claude_says(json!({"STATUS": "DONE", "RESULT": "REJECT: no test", "EVIDENCE": []}));
        assert_eq!(go(&c, tmp.path(), &project, &agents, &ids, &*rej).unwrap()["accepted"], false);
    }

    #[test]
    fn no_usable_verdict_is_never_held_against_the_executor() {
        let (c, tmp, project, agents, ids) = setup();
        let unsure = claude_says(json!({"STATUS": "INSUFFICIENT_EVIDENCE", "RESULT": "cannot tell", "EVIDENCE": []}));
        assert!(go(&c, tmp.path(), &project, &agents, &ids, &*unsure).is_none());
        let mumble = claude_says(json!({"STATUS": "DONE", "RESULT": "looks fine", "EVIDENCE": []}));
        assert!(go(&c, tmp.path(), &project, &agents, &ids, &*mumble).is_none());
        let failures: i64 = c.query_row("SELECT count(*) FROM runs WHERE mode='verification' AND status IN ('insufficient_evidence','done')", [], |r| r.get(0)).unwrap();
        assert_eq!(failures, 2);
    }
}
