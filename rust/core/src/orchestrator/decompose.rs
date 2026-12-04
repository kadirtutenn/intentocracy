//! Temporary manager (orchestrator.py `_decomposed`, ADR-018): plan with a read-only planner, run the atomic tasks as
//! child intents in parallel wherever dependencies and touched files allow (each from the integrated branch so far),
//! merge finished branches in topological order, then verify the integrated result with the Sovereign's own checks.
use super::*;
use crate::lanes::Lanes;
use crate::workspace::GitOut;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

/// Everything `_decomposed` takes besides the connection, environment and outcome.
pub struct Plan<'a> {
    pub text: &'a str,
    pub project: &'a Value,
    pub intent: &'a Value,
    pub fpd: &'a Value,
    pub agents: &'a [Value],
    pub write: bool,
    pub read_only: bool,
    pub approve: bool,
    pub explicit_checks: &'a [String],
    pub base_ref: &'a str,
    pub depth: i64,
    pub retry_history: &'a [Value],
}

type SubResult = std::result::Result<Outcome, String>;

fn git(wd: &Path, args: &[&str]) -> Result<GitOut> {
    workspace::git(args, Some(wd)) // the pointer-checked path: wd is a worktree an agent could write
}

fn head_of(wd: &Path) -> Result<String> {
    Ok(git(wd, &["rev-parse", "HEAD"])?.stdout.trim().to_string())
}

pub(crate) fn changed_between(wd: &Path, base: &str, branch: &str) -> Result<Vec<String>> {
    Ok(git(wd, &["diff", "--name-only", &format!("{base}...{branch}")])?.stdout.lines().filter(|p| !p.is_empty()).map(String::from).collect())
}

pub(crate) fn merge(wd: &Path, branch: &str, message: &str) -> Result<bool> {
    let r = git(wd, &["-c", "user.name=Intentocracy", "-c", "user.email=intentocracy@localhost", "merge", "--no-ff", "-q", "-m", message, branch])?;
    if r.code != 0 {
        git(wd, &["merge", "--abort"])?;
    }
    Ok(r.code == 0)
}

/// Nothing left to do (a verification-only task, or a sibling already did it) and its check passes.
fn noop(o: &Outcome) -> bool {
    let e = &o.evidence;
    o.failure_type.as_deref() == Some("VERIFICATION") && e["changed"] == 0 && !security::truthy(&e["checks"]) && e["execution"] == "completed"
}

fn files_of(t: &Value) -> Vec<String> {
    t["files"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default()
}

pub(super) fn decomposed(conn: &Connection, env: &Env, mut out: Outcome, p: &Plan) -> Result<Outcome> {
    let settings = env.settings;
    let (text, project, intent, fpd) = (p.text, p.project, p.intent, p.fpd);
    let proj = Project::from_value(project);
    let intent_id = py_str(&intent["intent_id"]);
    let (mission_id, task_id) = (out.mission_id.clone(), out.task_id.clone().unwrap_or_default());
    let mrefs = EventRefs { mission_id: Some(&mission_id), intent_id: Some(&intent_id), ..Default::default() };
    let risk = py_str(&fpd["risk"]);
    let (planners0, _ex) = router::eligible(p.agents, &risk, false, Some((conn, "planning")))?;
    if planners0.is_empty() {
        return block(conn, out, "no agent can plan read-only at this risk", None);
    }
    let (mut planners, floor) = manager::orchestrators(conn, env.pt, &planners0)?;
    if floor.starts_with("no ") {
        out.degraded.push(floor);
    }
    let mut plan_fp = fpd.clone();
    plan_fp["bucket"] = json!("planning");
    let plan_task = db::new_id("tsk"); // the planner is measured in its own bucket, as a child of the root task
    conn.execute("INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?,?)",
                 params![plan_task, mission_id, task_id, "planning", format!("plan: {text}"), db::dumps(&plan_fp), db::now()])?;
    let route_planner = |planners: &[Value]| -> Result<Value> {
        // the planner occupies the job's slot
        route_in_lane(conn, env.lanes, &agent_ids(planners), |busy| {
            router::route(conn, env.pt, &plan_task, &plan_fp, planners, &mut Map::new(),
                          &RouteOpts { busy: Some(busy), enforce_policy: false, ..Default::default() }).map(Some).map_err(LaneError::from)
        })
    };
    let mut decision = route_planner(&planners)?;
    let pick = |planners: &[Value], d: &Value| -> Result<Value> {
        planners.iter().find(|a| a["agent_id"] == d["selected_agent_id"]).cloned().ok_or_else(|| Error::KeyNotFound(py_str(&d["selected_agent_id"])))
    };
    let mut planner = pick(&planners, &decision)?;
    // the mission's context is compiled ONCE: lessons now (the planner reads them), skills/notes only once a plan is valid
    let mut co = context::CompileOpts::new(text, project);
    co.embedder = env.embedder;
    co.ollaya = env.ollaya.clone();
    co.intent_id = Some(&intent_id);
    co.with_skills = false;
    co.vault_root = env.vault_root;
    let mut mctx = context::compile_context(conn, &co)?;
    out.degraded.extend(mctx["degraded"].as_array().into_iter().flatten().map(py_str));
    let lessons: Vec<String> = mctx["lessons"].as_array().into_iter().flatten().map(py_str).collect();
    let extra_inputs = if p.retry_history.is_empty() { vec![] } else {
        vec![json!({"type": "retry", "text": format!("{}{}", retry_text(p.retry_history), done_text(p.retry_history))})]
    };
    let base = mandate::build_mandate(MandateArgs {
        intent: intent.clone(), mission_id: &mission_id, task_id: &plan_task, fingerprint: fpd.clone(), write: false, verify_cmds: vec![],
        lessons, timeout_s: settings.run_timeout_s, extra_inputs, ..Default::default() })?;
    let trusted = manager::atoms(p.explicit_checks);
    let mut errors: Option<Vec<String>> = None;
    let (mut attempt, mut fallbacks) = (0, 0);
    let mut plan: Option<Vec<Value>>;
    let mut run_id;
    let mut last_error: Option<String>;
    loop {
        // a plan breaking the deterministic rules goes back once with the reasons (ADR-020)
        let mut m = manager::planner_mandate(&base, &trusted, errors.as_deref().filter(|e| !e.is_empty()));
        m["mandate_id"] = json!(db::new_id("mdt"));
        conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                     params![py_str(&m["mandate_id"]), plan_task, db::dumps(&m), mandate::digest(&m)?, db::now()])?;
        run_id = db::new_id("run");
        let workdir = match workspace::prepare(&proj, &run_id, false, &py_str(&decision["isolation"]), &settings.worktrees(), true, p.base_ref) {
            Ok(w) => w,
            Err(Error::Workspace(e)) => return block(conn, out, &format!("workspace: {e}"), None),
            Err(e) => return Err(e),
        };
        conn.execute(
            "INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                              workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![run_id, mission_id, plan_task, py_str(&m["mandate_id"]), py_str(&planner["agent_id"]), planner["model"].as_str(),
                    planner["provider"].as_str(), "primary", mandate::PROMPT_VERSION, workdir.to_string_lossy(), db::now(), "running",
                    db::dumps(&json!({"routing_id": decision["routing_id"], "role": "planner"}))])?;
        let res = execute(&planner, &autocompact::render(conn, &m)?, &workdir, false, settings.run_timeout_s, env.runner(), None, &[])?;
        let wr = mandate::parse_worker_return(res.final_text.as_deref());
        plan = if res.error.is_none() { manager::parse_plan(wr.as_ref(), &trusted) } else { None };
        errors = Some(match plan.as_deref().filter(|p| !p.is_empty()) {
            Some(pl) => manager::validate(pl, if p.retry_history.is_empty() { 2 } else { 1 }),
            None => vec![],
        });
        conn.execute(
            "UPDATE runs SET ended_at=?, status=?, worker_return=?, usage=?, cost=?, execution_status=?,
                    verification_status='not_run', metadata=json_set(metadata, '$.artifacts', json(?)) WHERE run_id=?",
            params![db::now(), status_str(wr.as_ref(), &res), db::dumps(&wr.clone().unwrap_or(Value::Null)), db::dumps(&res.usage),
                    db::dumps(&verify::cost_vector(&res, "", 0.0, 0, 0)), verify::execution_status(&res, wr.as_ref()),
                    db::dumps(&archive_raw(conn, settings, &res)?), run_id])?;
        ctxtel::observe(conn, &run_id, Some(&res.usage), Some(&run_id))?;
        manager::judge_plan(conn, &run_id, plan.as_deref(), errors.as_deref().unwrap_or(&[]))?;
        if workdir != Path::new(&proj.path) {
            workspace::release(&proj, &workdir)?;
        }
        last_error = res.error.clone();
        if res.error.is_some() && fallbacks < 3 && planners.len() > 1 {
            // provider failure (capacity, auth): another planner, not a rule retry
            fallbacks += 1;
            let failed_id = planner["agent_id"].clone();
            planners.retain(|x| x["agent_id"] != failed_id);
            ev(conn, "decompose.planner_failed", json!({"run_id": run_id, "agent_id": failed_id, "error": char_slice(&py_str(&json!(res.error)), 0, 200)}), &mrefs)?;
            decision = route_planner(&planners)?;
            planner = pick(&planners, &decision)?;
            continue;
        }
        attempt += 1;
        if plan.is_none() || errors.as_deref().is_none_or(<[String]>::is_empty) || attempt >= 2 {
            break;
        }
        let violations: Vec<&String> = errors.as_deref().unwrap_or(&[]).iter().take(12).collect();
        ev(conn, "decompose.plan_rejected", json!({"run_id": run_id, "violations": violations}), &mrefs)?;
    }
    let errors = errors.unwrap_or_default();
    out.agent_id = Some(py_str(&planner["agent_id"]));
    out.run_id = Some(run_id.clone());
    let plan = match plan {
        Some(pl) if errors.is_empty() => pl,
        other => {
            let why = match (&last_error, errors.is_empty()) {
                (Some(e), _) => e.clone(),
                (None, false) => format!("plan breaks the decomposition rules twice: {}", errors.iter().take(6).cloned().collect::<Vec<_>>().join("; ")),
                (None, true) => "no usable TASKS in the plan".into(),
            };
            let _ = other;
            tr(conn, &mission_id, "FAILED", "planner returned no usable plan", json!({"run_id": run_id}))?;
            out.state = "FAILED".into();
            out.failure_type = Some("DECOMPOSITION".into());
            out.message = why;
            return Ok(out);
        }
    };
    let rationale = py_str(&decision["rationale"]);
    tr(conn, &mission_id, "PLANNED", &format!("{} atomic tasks", plan.len()), json!({"plan": plan.iter().map(|t| {
        let mut m = Map::new();
        for k in ["key", "description", "deps", "bucket", "size", "files"] {
            m.insert(k.into(), t[k].clone());
        }
        Value::Object(m)
    }).collect::<Vec<_>>()}))?;
    tr(conn, &mission_id, "BUDGETED", &format!("parallel DAG within agent lanes, max {} tasks", manager::MAX_TASKS), Value::Null)?;
    tr(conn, &mission_id, "READY", &rationale, Value::Null)?;
    tr(conn, &mission_id, "RUNNING", "executing the plan", Value::Null)?;
    context::earn(conn, &mut mctx, &co)?;
    // a resume: what earlier agents integrated, and why
    let prior: Vec<Value> = p.retry_history.last().and_then(|h| h["handoffs"].as_array().cloned()).unwrap_or_default();
    let brief = context::shared_block(text, &plan, &mctx, &prior);
    ev(conn, "context.shared", json!({"tasks": plan.len(), "tokens": plane::est_tokens(&json!(brief)),
        "skills": mctx["skills"].as_array().into_iter().flatten().map(|s| s["name"].clone()).collect::<Vec<_>>(),
        "lessons": mctx["lessons"].as_array().map_or(0, Vec::len)}), &mrefs)?;
    let ancestors = manager::ancestors(&plan); // plan is topological
    let mut notes: HashMap<String, Value> = HashMap::new();
    let task_shared = |t: &Value, notes: &HashMap<String, Value>| -> Value {
        let mut sh = context::for_task(&mctx, t, &plan);
        sh["ctx"] = mctx.clone();
        sh["text"] = json!(brief);
        sh["handoffs"] = json!(context::handoffs_for(t, &plan, notes, &ancestors));
        sh
    };
    for t in &plan {
        conn.execute("INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, acceptance, scope, created_at) VALUES (?,?,?,?,?,?,?,?)",
                     params![db::new_id("tsk"), mission_id, task_id, t["bucket"].as_str(), py_str(&t["description"]),
                             db::dumps(&if security::truthy(&t["check"]) { json!([t["check"]]) } else { json!([]) }), t["size"].as_str(), db::now()])?;
    }
    if let Some(l) = env.lanes {
        l.release(); // the parent holds no executor slot while its own subtasks queue for the lanes (ADR-017)
    }
    let local = Lanes::new();
    let shared: &Lanes = env.lanes.map_or(&local, |l| l.lanes());
    let integ = match workspace::prepare(&proj, &format!("{mission_id}-dag"), true, "worktree", &settings.worktrees(), true, p.base_ref) {
        Ok(w) => w,
        Err(Error::Workspace(e)) => return block(conn, out, &format!("workspace: {e}"), None),
        Err(e) => return Err(e),
    };
    let integ_branch = format!("intentocracy/{mission_id}-dag");
    let stop = AtomicBool::new(false); // set on the first failure: subtasks still queued for a lane are cancelled

    // one thread per subtask, each with its own sqlite connection (daemon pool pattern)
    let sub = |t: &Value, base: &str, verify_cmds: Option<&[String]>, mshared: Value| -> SubResult {
        let tconn = db::connect(&settings.db_path().to_string_lossy()).map_err(|e| format!("{e:?}"))?;
        let lane = shared.job(&db::new_id("job"), || stop.load(Ordering::SeqCst) || env.lanes.is_some_and(JobLane::cancelled));
        let sub_env = Env { lanes: Some(&lane), observe: None, ..env.clone() };
        let check = if security::truthy(&t["check"]) { vec![py_str(&t["check"])] } else { vec![] };
        let r = run_intent(&tconn, &sub_env, &manager::scoped_text(t), Some(&proj.path), &Opts {
            allow_write: p.write, read_only: p.read_only, approve: p.approve,
            verify_cmds: verify_cmds.map_or(check, <[String]>::to_vec), base_ref: Some(base.into()),
            parent_intent_id: Some(intent_id.clone()), parent_mission_id: Some(mission_id.clone()), depth: p.depth + 1,
            planned: manager::fingerprint(t, &py_str(&t["description"]), p.write, &risk), shared: Some(mshared), ..Default::default() });
        lane.release();
        r.map_err(|e| char_slice(&format!("{e:?}"), 0, 200))
    };

    let order: HashMap<String, usize> = plan.iter().enumerate().map(|(i, t)| (py_str(&t["key"]), i)).collect();
    let (mut merged, mut started, mut retried): (HashSet<String>, HashSet<String>, HashSet<String>) = Default::default();
    let mut running: HashMap<String, Value> = HashMap::new();
    let mut results: HashMap<String, Value> = HashMap::new();
    let mut bases: HashMap<String, String> = HashMap::new();
    let mut failed: Option<(Value, Option<String>, Option<Outcome>)> = None;
    let mut integrated = false;
    let (tx, rx) = mpsc::channel::<(String, SubResult)>();
    let sched: Result<()> = std::thread::scope(|s| {
        let spawn = |t: &Value, base: String, sh: Value| {
            let (t, tx, key) = (t.clone(), tx.clone(), py_str(&t["key"]));
            let sub = &sub;
            s.spawn(move || {
                let r = sub(&t, &base, None, sh);
                let _ = tx.send((key, r));
            });
        };
        loop {
            if failed.is_none() {
                let head = head_of(&integ)?;
                let now: Vec<Value> = running.values().cloned().collect();
                for t in manager::ready(&plan, &merged, &now, &started) {
                    let key = py_str(&t["key"]);
                    started.insert(key.clone());
                    bases.insert(key.clone(), head.clone());
                    running.insert(key, t.clone());
                    spawn(&t, head.clone(), task_shared(&t, &notes));
                }
            }
            if running.is_empty() {
                break;
            }
            let mut fin = vec![rx.recv().map_err(|e| Error::Value(format!("subtask channel closed: {e}")))?];
            while let Ok(x) = rx.try_recv() {
                fin.push(x);
            }
            fin.sort_by_key(|(k, _)| order[k]); // topological: deps merged before start
            for (key, res) in fin {
                let t = running.remove(&key).unwrap_or(Value::Null);
                let desc = py_str(&t["description"]);
                let (mut o, mut r, mut why): (Option<Outcome>, Value, Option<String>) = match res {
                    Ok(o) => {
                        let why = if o.state == "ARCHIVED" { None } else { Some(format!("{}: {}", o.state, if o.message.is_empty() { py_str(&json!(o.failure_type)) } else { o.message.clone() })) };
                        let r = json!({"key": key, "task": desc, "state": o.state, "agent": o.agent_id, "run": o.run_id});
                        (Some(o), r, why)
                    }
                    // transport/lane failure: the subtask failed, the scheduler does not crash
                    Err(e) => (None, json!({"key": key, "task": desc, "state": "FAILED"}), Some(e)),
                };
                if let (Some(_), Some(o)) = (&why, &o) {
                    if noop(o) {
                        // the integrated result is still verified with the Sovereign's checks
                        why = None;
                        r["state"] = json!("NO_CHANGE");
                        ev(conn, "decompose.noop", json!({"key": key, "run_id": o.run_id}), &mrefs)?;
                    }
                }
                if let (None, Some(oo)) = (&why, o.as_mut()) {
                    if let Some(br) = oo.branch.clone() {
                        let extra = manager::scope_violation(&changed_between(&integ, &bases[&key], &br)?, &files_of(&t));
                        if !extra.is_empty() {
                            // an agent that touched files its task does not own breaks the plan's no-collision guarantee
                            let shown: Vec<&String> = extra.iter().take(8).collect();
                            why = Some(format!("SCOPE: changed files outside its task: {}", py_repr_list(&shown)));
                            r["state"] = json!("SCOPE");
                            let rid = py_str(&json!(oo.run_id));
                            verify::record_evaluation(conn, &rid, "deterministic", false, &EvalOpts {
                                evidence: Some(&json!({"undeclared": extra, "owned": files_of(&t)})), failure_type: Some("MODEL"), counts_for_merit: true,
                                evaluator_id: Some("scope-check"), score: None })?;
                            ev(conn, "decompose.scope_violation", json!({"key": key, "files": extra.iter().take(20).collect::<Vec<_>>()}),
                               &EventRefs { run_id: oo.run_id.as_deref(), ..mrefs })?;
                            oo.evidence = failure_evidence(&rid, &py_str(&json!(oo.agent_id)), Some(&br), "MODEL", "completed", Some("DONE"), None, None,
                                                           &[format!("changed files its task does not own: {}", py_repr_list(&shown))], None, 0);
                        }
                    }
                }
                results.insert(key.clone(), r);
                if why.is_some() || failed.is_some() {
                    if failed.is_none() {
                        failed = Some((t, why, o));
                    }
                    stop.store(true, Ordering::SeqCst);
                    continue;
                }
                let branch = o.as_ref().and_then(|o| o.branch.clone());
                if let Some(br) = branch {
                    let ok = workspace::with_wt(|| merge(&integ, &br, &format!("intentocracy {mission_id}: {key}")))?; // merges move refs while sibling threads add worktrees
                    if !ok && retried.contains(&key) {
                        results.get_mut(&key).unwrap()["state"] = json!("MERGE_CONFLICT");
                        failed = Some((t, Some("MERGE_CONFLICT: still conflicts after a rerun on the integrated branch".into()), None));
                        stop.store(true, Ordering::SeqCst);
                        continue;
                    }
                    if !ok {
                        // once: rerun the task on top of what is integrated now
                        retried.insert(key.clone());
                        // validated plans own disjoint files, so a conflict is a planning defect: the planner pays for it
                        verify::record_evaluation(conn, &run_id, "deterministic", false, &EvalOpts {
                            evidence: Some(&json!({"merge_conflict": key})), failure_type: Some("DECOMPOSITION"), counts_for_merit: true,
                            evaluator_id: Some("merge-conflict"), score: None })?;
                        ev(conn, "decompose.merge_conflict", json!({"key": key, "branch": br}), &mrefs)?;
                        let head = head_of(&integ)?;
                        bases.insert(key.clone(), head.clone());
                        running.insert(key.clone(), t.clone());
                        spawn(&t, head, task_shared(&t, &notes));
                        continue;
                    }
                    integrated = true;
                }
                if let Some(h) = context::handoff(conn, &key, o.as_ref().and_then(|o| o.run_id.as_deref()))? {
                    notes.insert(key.clone(), h);
                }
                merged.insert(key);
            }
        }
        Ok(())
    });
    if let Err(e) = sched {
        let _ = workspace::release(&proj, &integ);
        return Err(e);
    }
    let mut results: Vec<Value> = plan.iter().filter_map(|t| results.remove(&py_str(&t["key"]))).collect();
    let mut branch = integrated.then(|| integ_branch.clone());
    if let Some((t, why, o)) = failed {
        workspace::release(&proj, &integ)?;
        let why = why.unwrap_or_default();
        let key = py_str(&t["key"]);
        tr(conn, &mission_id, "FAILED", &format!("task {key} ended {}", why.split(':').next().unwrap_or("")), Value::Null)?;
        out.state = "FAILED".into();
        out.message = format!("task {key} ({}/{}) ended {why}", order[&key] + 1, plan.len());
        out.result = Some(db::dumps(&json!(results)));
        out.branch = branch.clone();
        if let Some(o) = o.filter(|o| security::truthy(&o.evidence)) {
            // attributable: the Steward re-plans the rest on top of what is integrated
            out.accepted = Some(false);
            let mut e = o.evidence.clone();
            let mut unmet = vec![json!(format!("subtask {key} ({}) failed", char_slice(&py_str(&t["description"]), 0, 120)))];
            unmet.extend(o.evidence["unmet"].as_array().cloned().unwrap_or_default());
            e["branch"] = json!(branch);
            e["resume"] = json!(true);
            e["unmet"] = json!(unmet);
            e["integrated"] = json!(plan.iter().filter(|x| merged.contains(&py_str(&x["key"]))).map(|x| char_slice(&py_str(&x["description"]), 0, 160)).collect::<Vec<_>>());
            let mut hs = prior.clone();
            hs.extend(plan.iter().filter_map(|x| notes.get(&py_str(&x["key"])).cloned()));
            e["handoffs"] = json!(hs);
            out.evidence = e;
        }
        return Ok(out);
    }
    tr(conn, &mission_id, "VERIFYING", "integrated result", Value::Null)?;
    // the Sovereign's own acceptance criteria, on the integrated branch
    let mut final_ = if p.explicit_checks.is_empty() { None } else { Some(verify::run_checks(p.explicit_checks, &integ, 900, None, false)?) };
    let head = head_of(&integ)?;
    workspace::release(&proj, &integ)?;
    if final_.as_ref().is_some_and(|f| f["passed"] != true) {
        let f = final_.clone().unwrap();
        verify::record_evaluation(conn, &run_id, "deterministic", false, &EvalOpts {
            evidence: Some(&json!({"integration": f})), failure_type: Some("DECOMPOSITION"), counts_for_merit: true,
            evaluator_id: Some("integration-checks"), score: None })?;
        // every part passed its own check: one targeted repair on the integrated head, not a whole re-plan (ADR-020)
        let bad: Vec<&Value> = f["results"].as_array().into_iter().flatten().filter(|x| x["exit_code"].as_i64() != Some(0)).collect();
        let failing = bad.iter().map(|x| format!("- `{}` exit {}: {}", py_str(&x["cmd"]), py_str(&x["exit_code"]), crate::util::suffix(&py_str(&x["tail"]), 400)))
            .collect::<Vec<_>>().join("\n");
        ev(conn, "decompose.repair", json!({"failing": bad.iter().map(|x| x["cmd"].clone()).collect::<Vec<_>>()}), &mrefs)?;
        let repair = json!({"key": "repair", "files": [], "description": format!(
            "The parts of this task were each implemented and merged, but the integrated result fails its acceptance checks. Make the smallest change \
             that makes them pass, without rewriting the parts.\nTask: {}\nFailing checks:\n{failing}", char_slice(text, 0, 1500)),
            "check": null, "bucket": null, "size": "S"});
        let fix = sub(&repair, &head, Some(p.explicit_checks), task_shared(&repair, &notes)).map_err(Error::Value)?;
        results.push(json!({"key": "repair", "task": "repair the integrated result", "state": fix.state, "agent": fix.agent_id, "run": fix.run_id}));
        if fix.state == "ARCHIVED" && fix.branch.is_some() {
            branch = fix.branch.clone();
            final_ = None;
        }
    }
    if final_.as_ref().is_some_and(|f| f["passed"] != true) {
        tr(conn, &mission_id, "FAILED", "integrated result fails the Sovereign's checks", Value::Null)?;
        out.state = "FAILED".into();
        out.failure_type = Some("DECOMPOSITION".into());
    } else {
        for st in ["ACCEPTED", "LEARNING", "ARCHIVED"] {
            tr(conn, &mission_id, st, "", json!({"run_id": run_id}))?;
        }
        out.state = "ARCHIVED".into();
        out.accepted = Some(true);
    }
    out.rationale = Some(format!("decomposed into {} tasks by {rationale}", plan.len()));
    out.result = Some(db::dumps(&json!(results)));
    out.branch = branch;
    Ok(out)
}
