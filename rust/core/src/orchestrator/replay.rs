//! Probe (execution health) and shadow/replay/benchmark execution (orchestrator.py `probe`, `execute_replay`).
use super::*;
use crate::adapters::Runner;

pub const PROBE_PROMPT: &str = r#"Reply with only this JSON object and nothing else: {"STATUS": "DONE", "RESULT": "probe ok"}"#;

/// Execution health: one tiny read-only round trip per agent. Model/account problems surface here.
/// `run = None` runs the real CLIs (and then only agents that are actually installed are probed).
pub fn probe(conn: &Connection, agent_ids: Option<&[String]>, run: Option<&SyncRunner>, timeout_s: i64, workers: usize) -> Result<Value> {
    let mut agents: Vec<Value> = registry::all_agents(conn)?.into_iter()
        .filter(|a| !a["version"].is_null() && security::truthy(&a["last_seen"])
            && agent_ids.is_none_or(|ids| ids.iter().any(|i| *i == py_str(&a["agent_id"]))))
        .collect();
    if run.is_none() {
        let observed: HashSet<String> = registry::Ctx::with_system(registry::observe).into_iter().map(|f| f.agent_id).collect();
        agents.retain(|a| observed.contains(&py_str(&a["agent_id"])));
    }
    let one = |a: &Value| -> (String, bool, Value) {
        let (mut ok, mut r, mut attempt) = (false, ExecResult::default(), 0);
        for n in 1..=2 {
            // one non-compliant reply is noise; a runtime/provider error is not retried
            attempt = n;
            let dir = std::env::temp_dir().join(format!("intentocracy-probe-{}", db::new_id("p")));
            let _ = std::fs::create_dir_all(&dir);
            let res = execute(a, PROBE_PROMPT, &dir, false, timeout_s, run.map(|r| r as &Runner), None, &[]);
            let _ = std::fs::remove_dir_all(&dir);
            r = res.unwrap_or_else(|e| ExecResult { error: Some(format!("{e:?}")), usage: json!({}), ..Default::default() });
            ok = r.error.is_none() && mandate::parse_worker_return(r.final_text.as_deref()).is_some_and(|w| w["STATUS"] == "DONE");
            if ok || r.error.is_some() {
                break;
            }
        }
        let error = match (&r.error, ok) {
            (Some(e), _) => json!(e),
            (None, true) => Value::Null,
            (None, false) => json!(format!("contract not honored: {}", char_slice(&r.final_text.clone().unwrap_or_else(|| "None".into()), 0, 120))),
        };
        (py_str(&a["agent_id"]), ok, json!({"error": error, "wall_time_s": (r.wall_time_s * 100.0).round() / 100.0, "usage": r.usage, "attempts": attempt}))
    };
    let queue = std::sync::Mutex::new(agents.iter().enumerate().collect::<Vec<_>>().into_iter());
    let mut results: Vec<(usize, (String, bool, Value))> = vec![];
    std::thread::scope(|s| {
        let hs: Vec<_> = (0..workers.max(1).min(agents.len().max(1))).map(|_| s.spawn(|| {
            let mut mine = vec![];
            loop {
                let next = queue.lock().unwrap().next();
                let Some((i, a)) = next else { break };
                mine.push((i, one(a)));
            }
            mine
        })).collect();
        for h in hs {
            results.extend(h.join().unwrap_or_default());
        }
    });
    results.sort_by_key(|(i, _)| *i);
    let mut out = Map::new();
    for (_, (aid, ok, detail)) in results {
        registry::record_probe(conn, &aid, ok, &detail)?;
        out.insert(aid, json!([ok, detail]));
    }
    Ok(Value::Object(out))
}

/// Shadow / replay / benchmark: the source mandate re-executed by another agent in a detached worktree.
/// The result is evidence only: it is never applied. Only verifiable (deterministic-check) work is replayed.
pub fn execute_replay(conn: &Connection, settings: &Settings, pt: &PriorTable, replay_id: &str, run: Option<&Runner>) -> Result<Value> {
    let claimed = conn.execute("UPDATE night_replay_queue SET status='running', updated_at=? WHERE replay_id=? AND status='queued'",
                               params![db::now(), replay_id])?;
    if claimed == 0 {
        return Ok(json!({"replay_id": replay_id, "status": "not_claimed", "reason": "already taken or finished"}));
    }
    let q = query_map(conn, "SELECT * FROM night_replay_queue WHERE replay_id=?", [replay_id])?.ok_or_else(|| Error::KeyNotFound(replay_id.into()))?;
    let src = query_map(conn, "SELECT r.*, t.bucket, m.project_id, md.body AS mandate FROM runs r JOIN tasks t ON t.task_id=r.task_id
                               JOIN missions m ON m.mission_id=r.mission_id JOIN mandates md ON md.mandate_id=r.mandate_id
                               WHERE r.run_id=?", [py_str(&q["source_run_id"])])?;
    let q_agent = py_str(&q["agent_id"]);
    let agent = registry::healthy_agents(conn)?.into_iter().find(|a| py_str(&a["agent_id"]) == q_agent);
    let finish = |status: &str, result_run: Option<&str>, info: Value| -> Result<Value> {
        conn.execute("UPDATE night_replay_queue SET status=?, result_run_id=?, updated_at=? WHERE replay_id=?",
                     params![status, result_run, db::now(), replay_id])?;
        let mut payload = info.as_object().cloned().unwrap_or_default();
        payload.insert("replay_id".into(), json!(replay_id));
        ev(conn, &format!("replay.{status}"), Value::Object(payload.clone()), &EventRefs { run_id: result_run, agent_id: Some(&q_agent), ..Default::default() })?;
        payload.insert("status".into(), json!(status));
        payload.insert("run_id".into(), json!(result_run));
        Ok(Value::Object(payload))
    };
    let m = match &src { Some(s) => db::loads(s["mandate"].as_str())?, None => None };
    let checks: Vec<String> = m.as_ref().and_then(|m| m["verification"]["commands"].as_array())
        .map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    let (Some(src), Some(agent), Some(m), false) = (&src, &agent, &m, checks.is_empty()) else {
        return finish("skipped", None, json!({"reason": if agent.is_none() { "agent unhealthy" } else { "source has no deterministic check" }}));
    };
    let proj = query_map(conn, "SELECT * FROM projects WHERE project_id=?", [py_str(&src["project_id"])])?
        .ok_or_else(|| Error::KeyNotFound(py_str(&src["project_id"])))?;
    let meta = db::loads(proj["metadata"].as_str())?.unwrap_or_else(|| json!({}));
    let project = Project { path: py_str(&proj["path"]), git_sha: proj["git_sha"].as_str().map(String::from),
                            is_git: meta["is_git"].as_bool().unwrap_or(false) };
    let write = m["authority"]["may_edit_repository"].as_bool().unwrap_or(false);
    let run_id = db::new_id("run");
    let src_env = db::loads(src["environment"].as_str())?.unwrap_or_else(|| json!({}));
    let src_sha = src_env["git_sha"].as_str().filter(|s| !s.is_empty());
    // same code as the source
    let base = match src_sha { Some(s) if workspace::has_commit(&project.path, s)? => s.to_string(), _ => "HEAD".into() };
    let workdir = match workspace::prepare(&project, &run_id, write, "worktree", &settings.worktrees(), false, &base) {
        Ok(w) => w,
        Err(Error::Workspace(e)) => return finish("skipped", None, json!({"reason": format!("workspace: {e}")})),
        Err(e) => return Err(e),
    };
    let prompt = autocompact::render(conn, m)?;
    conn.execute(
        "INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version, workdir,
                          started_at, status, environment, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![run_id, py_str(&src["mission_id"]), py_str(&src["task_id"]), py_str(&src["mandate_id"]), py_str(&agent["agent_id"]),
                agent["model"].as_str(), agent["provider"].as_str(), py_str(&q["mode"]), mandate::PROMPT_VERSION, workdir.to_string_lossy(),
                db::now(), "running", db::dumps(&json!({"git_sha": project.git_sha, "source_git_sha": src_env["git_sha"]})),
                db::dumps(&json!({"source_run_id": src["run_id"], "replay_id": replay_id, "mandate_digest": mandate::digest(m)?, "checks": checks}))])?;
    let res = execute(agent, &prompt, &workdir, write, settings.run_timeout_s, run, None, &[])?;
    let worker_return = mandate::parse_worker_return(res.final_text.as_deref());
    let changed = workspace::changes(&workdir)?;
    let chk = if res.error.is_none() { Some(verify::run_checks(&checks, &workdir, 900, None, false)?) } else { None };
    let mut failure = verify::attribute(&res, worker_return.as_ref(), chk.as_ref(), write, &changed, false, false);
    if !write && !changed.is_empty() {
        failure = Some("PERMISSION");
    }
    let execution = verify::execution_status(&res, worker_return.as_ref());
    let verification = verify::verification_status(chk.as_ref());
    let passed = failure.is_none() && execution == "completed" && worker_return.as_ref().is_some_and(|w| w["STATUS"] == "DONE") && verification == "passed";
    if failure.is_some() || chk.is_some() {
        verify::record_evaluation(conn, &run_id, if chk.is_some() { "deterministic" } else { "runtime" }, passed, &EvalOpts {
            evidence: Some(&json!({"checks": chk, "changed_files": changed.iter().take(50).collect::<Vec<_>>(), "mode": q["mode"]})),
            failure_type: failure, counts_for_merit: passed || verify::counts_for_merit(failure, chk.as_ref()), ..Default::default() })?;
    }
    let secs = chk.as_ref().and_then(|c| c["seconds"].as_f64()).unwrap_or(0.0);
    let cost = verify::cost_vector(&res, &prompt, secs, 0, 0);
    let decided = passed || failure.is_some();
    conn.execute(
        "UPDATE runs SET ended_at=?, status=?, exit_code=?, accepted=?, verified=?, failure_type=?, worker_return=?,
                usage=?, cost=?, execution_status=?, verification_status=?, acceptance_source=?,
                metadata=json_set(metadata, '$.artifacts', json(?)) WHERE run_id=?",
        params![db::now(), status_str(worker_return.as_ref(), &res), res.exit_code, if decided { Some(passed as i64) } else { None },
                chk.is_some() as i64, failure, db::dumps(&worker_return.clone().unwrap_or(Value::Null)), db::dumps(&res.usage), db::dumps(&cost),
                execution, verification, if decided { Some("deterministic") } else { None },
                db::dumps(&archive_raw(conn, settings, &res)?), run_id])?;
    ctxtel::observe(conn, &run_id, Some(&res.usage), Some(&run_id))?;
    workspace::release(&project, &workdir)?; // never applied
    let bucket = py_str(&src["bucket"]);
    let change = champions::update(conn, pt, &bucket)?;
    finish(if res.error.is_none() { "done" } else { "failed" }, Some(&run_id), json!({"passed": passed, "failure_type": failure, "champion": change}))
}
