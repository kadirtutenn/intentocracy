"""The execution spine: intent -> project -> classification -> eligibility -> routing -> mandate ->
execution -> verification -> evaluation -> learning. Every step is recorded; nothing is hidden state."""
import hashlib
import re
import subprocess
import threading
import time
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from dataclasses import asdict, dataclass, field
from pathlib import Path

from . import acceptrouter, autocompact, lanes as lanesmod, agentrouter, drift, breakers, ctxtel, outadmit, plane, champions, gates, reviewer, manager, security, swarm, classify, context, skills as skillmod, workflows, db, intent as intents, ingress, mandate as mandates, memory, registry, router, routerpolicy, states, verify, workspace
from .adapters import execute
from .config import Settings
from .ollaya import OllayaClient

AUTO_ACCEPT_RISKS = {"low"}
RE_PATTERN = r"reverse[- ]engineer\w*|decompil\w*|disassembl\w*|tersine mühendislik\w*"  # without deterministic checks, only low-risk results are accepted on supporting evidence


@dataclass
class Outcome:
    intent_id: str
    mission_id: str
    state: str
    task_id: str | None = None
    run_id: str | None = None
    agent_id: str | None = None
    accepted: bool | None = None
    result: str | None = None
    rationale: str | None = None
    failure_type: str | None = None
    branch: str | None = None
    message: str = ""
    degraded: list = field(default_factory=list)
    fingerprint: dict = field(default_factory=dict)
    attempt: int = 1
    evidence: dict = field(default_factory=dict)  # why a failed attempt failed: verification facts, not opinions
    attempts: list = field(default_factory=list)
    acceptance_contract_digest: str | None = None  # identity of the machine-verifiable contract this run was judged by
    executor_report: str | None = None  # what the worker SAID (evidence for calibration, never authority)
    acceptance_state: str | None = None  # what the evidence DECIDED: accepted | rejected | pending | already_satisfied

    def to_dict(self) -> dict:
        return asdict(self)


def _block(conn, out: Outcome, reason: str, gate: str | None = None) -> Outcome:
    """Pause for the Sovereign only at a genuine Human Authority Gate. A non-gate stop inside an autonomous retry
    is a bounded failure, never an approval request."""
    if gate is None and out.attempt > 1:
        states.transition(conn, out.mission_id, "FAILED", f"retry stopped: {reason}")
        out.state, out.message = "FAILED", f"retry stopped: {reason}"
        return out
    states.transition(conn, out.mission_id, "BLOCKED", reason, **({"gate": gate} if gate else {}))
    if gate:
        gates.raise_gate(conn, out.mission_id, gate, reason)
    out.state, out.message = "BLOCKED", reason
    return out


def _run_once(conn, settings: Settings, text: str, project_path, *, allow_write: bool = False, read_only: bool = False,
               approve: bool = False, verify_cmds: list[str] | None = None, ollaya: OllayaClient | None = None,
               embedder=None, run=subprocess.run, re_target: str | None = None, re_basis: str | None = None,
               re_purpose: str | None = None, frontier: bool = False, observe=None, decompose: bool = False,
               base_ref: str = "HEAD", parent_intent_id: str | None = None, parent_mission_id: str | None = None,
               depth: int = 0, attempt: int = 1, retry_history: list | None = None, follow_up_of: str | None = None,
               artifact_refs: list | None = None, origin: str | None = None, project_how: str | None = None, title: str | None = None,
               summary: str | None = None, lanes=None, planned: dict | None = None,
               material_ref: str | None = None, intent_id: str | None = None, mission_id: str | None = None,
               agent: str | None = None, shared: dict | None = None) -> Outcome:
    t_start = time.monotonic()
    project = intents.resolve_project(conn, project_path) if project_path else intents.no_project(settings.home)
    intent_id = intent_id or db.new_id("int")
    explicit_checks = list(verify_cmds or [])
    carried = bool(follow_up_of or artifact_refs)  # context changes the work: no shortcut keyed on the text alone
    if attempt == 1 and explicit_checks and not decompose and not carried and (done := _already_satisfied(
            conn, settings, text, project, explicit_checks, base_ref, intent_id, parent_intent_id, parent_mission_id, mission_id)):
        return done
    will_check = explicit_checks or (verify.infer_checks(Path(project["path"])) if allow_write and not read_only else [])
    wf = None if carried else workflows.lookup(conn, text, project, write=allow_write and not read_only,
                                               checks=will_check, embedder=embedder, ref=material_ref or base_ref)
    if planned or wf:  # the planner's shape (ADR-018) or a compiled workflow replaces classification: no Ollaya calls
        c = planned or wf["fingerprint"]
        fp = classify.Fingerprint(c["bucket"], c["risk"], c.get("complexity", 1), bool(c.get("mutates")),
                                  c.get("needs_repository", True),
                                  sources={"all": "planner" if planned else f"workflow:{wf['signature']}"})
        if wf:
            db.record_event(conn, "workflow.hit", {"signature": wf["signature"], "similarity": wf["similarity"]},
                            intent_id=intent_id)
    else:
        fp = classify.classify(conn, text, ollaya, intent_id=intent_id)
    goal_text, inherited = text, None
    if follow_up_of and not planned and "rule" not in fp.sources.values() and (inherited := _parent_work(conn, follow_up_of)):
        # the text names no task of its own ("approved", "continue"): it continues the parent's work, never widens it
        goal_text, fp = inherited
    re_requested = bool(re_target) or classify._match(RE_PATTERN, text)
    if re_requested:
        fp.bucket, fp.mutates, read_only = "authorized_reverse_engineering", False, True
        fp.sources["bucket"] = "rule"
    fpd = fp.to_dict()
    intent = intents.create_intent(conn, intent_id, text, fp.risk, project, explicit_checks, goal=goal_text)

    t = db.now()
    mission_id, task_id = mission_id or db.new_id("mis"), db.new_id("tsk")
    conn.execute("""INSERT INTO missions(mission_id, intent_id, project_id, state, parent_mission_id, created_at, updated_at)
                    VALUES (?,?,?,?,?,?,?)
                    ON CONFLICT(mission_id) DO UPDATE SET project_id=excluded.project_id,
                      parent_mission_id=excluded.parent_mission_id, updated_at=excluded.updated_at""",
                 (mission_id, intent_id, project["project_id"], "NEW", parent_mission_id, t, t))
    if follow_up_of:  # a new mission linked to the prior one; the prior mission and its mandate are never modified
        conn.execute("UPDATE missions SET follow_up_of=? WHERE mission_id=?", (follow_up_of, mission_id))
        db.record_event(conn, "intent.follow_up", {"follow_up_of": follow_up_of, "inherits_goal": bool(inherited)},
                        intent_id=intent_id, mission_id=mission_id)
    if origin:
        conn.execute("UPDATE intents SET origin=? WHERE intent_id=?", (origin, intent_id))
    if title or summary:  # caller-provided at intake: titler never overwrites it
        conn.execute("UPDATE intents SET title=?, summary=?, title_source='caller' WHERE intent_id=?",
                     ((title or "").strip()[:120] or None, (summary or "").strip()[:400] or None, intent_id))
    if project_how:
        db.record_event(conn, "intent.project_resolved", {"how": project_how, "project": project["path"]},
                        intent_id=intent_id, mission_id=mission_id)
    ingress.link_artifacts(conn, intent_id, artifact_refs or [])
    if parent_intent_id:  # Article XII: every sub-intent stays traceable to the human's intent
        conn.execute("UPDATE intents SET parent_intent_id=? WHERE intent_id=?", (parent_intent_id, intent_id))
    conn.execute("""INSERT INTO tasks(task_id, mission_id, bucket, description, acceptance, fingerprint, created_at)
                    VALUES (?,?,?,?,?,?,?)""",
                 (task_id, mission_id, fp.bucket, text, db.dumps(intent["success_criteria"]), db.dumps(fpd), t))
    conn.commit()
    if observe:
        observe(mission_id)  # the control plane learns which mission this job owns
    out = Outcome(intent_id, mission_id, "NEW", task_id=task_id, fingerprint=fpd, attempt=attempt,
                  degraded=["ollaya unavailable: deterministic classification only"] if fp.degraded else [])
    states.transition(conn, mission_id, "CLASSIFIED", f"{fp.bucket}/{fp.risk}", fingerprint=fpd)

    # --- sovereignty gates: authority comes from the human's flags, never from a model ---
    # Task type is what the human ASKED for; write permission is what the agent MAY do. Two facts, two gates.
    task_type = "change" if fp.mutates else "question"
    has_project = project["project_id"] is not None
    if not has_project:
        fp.needs_repository = False
    write = allow_write and not read_only and has_project
    verdict = ("BLOCKED" if task_type == "change" and ((not allow_write and not read_only) or not has_project) else "ALLOWED")
    db.record_event(conn, "intent.compiled", {
        "raw_intent": security.redact(text), "goal": intent["desired_outcome"],
        "task_type": task_type, "project": project["path"] if has_project else None,
        "project_resolution": project_how or ("explicit" if has_project else "none"),
        "requires_write": task_type == "change", "write_permission": write, "decision": verdict,
        "brief_version": mandates.PROMPT_VERSION}, intent_id=intent_id, mission_id=mission_id)
    if task_type == "change" and not has_project:
        return _block(conn, out, "REQUESTED_TASK_TYPE: change; PROJECT: none. Name the project this change is for")
    if task_type == "change" and not allow_write and not read_only:
        return _block(conn, out, "REQUESTED_TASK_TYPE: change; REQUIRES_WRITE: true; WRITE_PERMISSION: false. "
                                 "Grant write with --allow-write (or force a read-only attempt with --read-only)",
                      "write_authority")
    if gates.needs_risk_approval(fp.risk) and not approve:
        return _block(conn, out, f"{fp.risk}-risk intent needs explicit human approval (--approve)", "risk_approval")
    re_block = None
    if re_requested:
        try:
            re_block = security.reverse_engineering_block(re_target, re_basis, re_purpose, text)
        except security.PolicyViolation as e:
            return _block(conn, out, str(e), "policy_violation")
        except ValueError as e:
            return _block(conn, out, str(e), "authorization_incomplete")
    if (why := breakers.budget_exhausted(conn, mission_id)):
        return _block(conn, out, why, "spend_authority")

    caps = security.required_capabilities(text)
    agents = [a for a in registry.healthy_agents(conn) if not breakers.circuit_open(a)]
    if caps:  # privileged work: only agents holding an active, in-scope human grant for every capability
        agents = [a for a in agents if not a.get("unfiltered")
                  and not security.missing(conn, caps, project["path"], a["agent_id"])]
        if not agents:
            need = security.missing(conn, caps, project["path"])
            return _block(conn, out, f"needs privileged capabilities without an active grant: {', '.join(need) or caps}; "
                                     f"grant with `intentocracy permit <agent|*> <capability> --scope <path>`", "privileged_capability")
    candidates, excluded = router.eligible(agents, fp.risk, write, conn=conn, bucket=fp.bucket)
    candidates = routerpolicy.drop_excluded(conn, candidates, excluded)
    try:
        candidates = routerpolicy.category_filter(conn, fp.bucket, candidates, excluded)
    except routerpolicy.NoEligible as e:
        return _block(conn, out, str(e), "category_policy")
    if not candidates:
        return _block(conn, out, f"no eligible agent ({excluded or 'none discovered; run `intentocracy discover`'})")
    if agent:   # the Sovereign named the worker: it still has to be eligible, and it works alone
        if not (candidates := [c for c in candidates if c["agent_id"] == agent]):
            return _block(conn, out, f"{agent} is not eligible for this task: {excluded.get(agent, 'not discovered or not healthy')}")

    # --- progressive swarm: frontier work only, and only once single-agent routing has proven itself ---
    if not agent and (frontier or fp.complexity >= 3):
        is_frontier, why = swarm.frontier(conn, ollaya, text, fpd, frontier, intent_id=intent_id)
        not_ready = swarm.readiness(conn) if is_frontier else None
        if is_frontier and (not_ready or write):
            out.degraded.append(f"swarm not used ({not_ready or 'swarm explores read-only'}); single executor")
        elif is_frontier:
            for st in ("PLANNED", "BUDGETED", "READY", "RUNNING"):
                states.transition(conn, mission_id, st, f"progressive swarm: {why}")
            res = swarm.run(conn, settings, text=text, project=project, intent=intent, fp=fpd, mission_id=mission_id,
                            root_task=task_id, candidates=candidates, ollaya=ollaya, run=run, intent_id=intent_id,
                            lanes=lanes)
            if res["state"] == "skipped":
                out.degraded.append(f"swarm skipped: {res['reason']}")
                states.transition(conn, mission_id, "FAILED", res["reason"])
                out.state = "FAILED"
                return out
            states.transition(conn, mission_id, "VERIFYING", "swarm synthesis ready")
            p = res["packet"]
            rec = (p["recommended_branches"] or [b["run_id"] for b in res["branches"]])[0]
            out.run_id, out.state = rec, "VERIFYING"
            out.agent_id = next(b["agent_id"] for b in res["branches"] if b["run_id"] == rec)
            out.rationale = f"progressive swarm ({why}): {p['agents_used']} agents, {p['tokens_spent']} tokens"
            out.result = " | ".join(p["useful_findings"])[:1500] or "no branch survived pruning"
            out.message = f"synthesis packet artifact {p['artifact'][:12]}; frontier work awaits the Sovereign's verdict"
            return out

    if write and not decompose and depth < manager.MAX_DEPTH and (why := manager.too_big(conn, text, project["project_id"]) or manager.multi_part(text)):
        decompose = True
        db.record_event(conn, "decompose.upfront", {"reason": why}, intent_id=intent_id, mission_id=mission_id)
    # --- temporary manager: decomposition into a DAG of atomic tasks, independent ones in parallel (ADR-018) ---
    if decompose:
        if depth >= manager.MAX_DEPTH:
            out.degraded.append("nested decomposition refused (spawn depth limit)")
        else:
            return _decomposed(conn, settings, out, text=text, project=project, intent=intent, fpd=fpd, agents=agents,
                               write=write, read_only=read_only, approve=approve, explicit_checks=explicit_checks,
                               ollaya=ollaya, embedder=embedder, run=run, base_ref=base_ref, depth=depth, lanes=lanes,
                               retry_history=retry_history)

    # --- context: earned, compact ---
    if shared:   # a subtask: the parent's one compiled context, not a retrieval of its own (it rides in the shared block)
        ctx = {**shared["ctx"], "lessons": [], "degraded": [], "skills": list(shared.get("skills", [])),
               "skill_fragments": list(shared.get("skill_fragments", [])), "notes": list(shared.get("notes", []))}
        # what THIS subtask carries: the shared block, its own bodies and handoffs (not the whole mission's pool)
        ctx["tokens_estimate"] = context._tally(ctx)["tokens_estimate"] + plane.est_tokens(
            shared["text"] + "".join(h["text"] for h in shared.get("handoffs", [])))
    else:
        ctx = context.compile_context(conn, text=goal_text, project=project, embedder=embedder, ollaya=ollaya, intent_id=intent_id,
                                      with_skills=wf is None)
    if wf:
        for sid in wf["skills"]:
            row = conn.execute("SELECT * FROM skills WHERE skill_id=? AND healthy=1", (sid,)).fetchone()
            if row and (frag := skillmod.fragment(dict(row))):
                ctx["skills"].append({"skill_id": sid, "name": row["name"], "digest": row["digest"], "path": row["path"]})
                ctx["skill_fragments"].append({"name": row["name"], "text": frag})
    out.degraded += ctx["degraded"]
    states.transition(conn, mission_id, "PLANNED", f"{len(ctx['lessons'])} lessons, {len(ctx['skills'])} skills",
                      context_tokens=ctx["tokens_estimate"], skills=[s["skill_id"] for s in ctx["skills"]])

    contract_checks = explicit_checks  # the Sovereign's own acceptance contract; a cached workflow never lends authority
    contract_digest = hashlib.sha256(db.dumps(sorted(contract_checks)).encode()).hexdigest()[:16] if contract_checks else None
    weak = verify.weak_checks(contract_checks)   # a check that cannot fail is not a contract
    authoritative = bool(contract_checks) and not weak  # fully machine-verifiable: passing checks accept, whatever the worker says
    if weak:
        db.record_event(conn, "contract.weak_check", {"checks": weak}, intent_id=intent_id, mission_id=mission_id)
    checks_planned = contract_checks or (verify.infer_checks(Path(project["path"])) if write else [])
    may_run = mandates.admitted_commands(checks_planned) if write and db.get_config(conn, "worker.verify_permission", True) else []
    m = mandates.build_mandate(intent=intent, mission_id=mission_id, task_id=task_id, fingerprint=fpd, write=write,
                               verify_cmds=checks_planned, worker_may_run=may_run, lessons=ctx["lessons"], timeout_s=settings.run_timeout_s,
                               skills=[s["name"] for s in ctx["skills"]],
                               task_type=task_type, raw_intent=text,
                               extra_inputs=([{"type": "shared", "text": shared["text"]}] + shared.get("handoffs", [])
                                             if shared else [])
                               + ([{"type": "project_state", "text": ctx["project_state"]}] if has_project else [])
                               + [{"type": "skill", **f} for f in ctx["skill_fragments"]]
                               + [{"type": "knowledge", **n} for n in ctx.get("notes", [])]
                               + ingress.context(conn, follow_up_of, artifact_refs or [], request=not inherited)
                               + ([{"type": "retry", "text": _retry_text(retry_history)}]
                                  if retry_history and retry_history[-1]["failure_type"] not in ("ENVIRONMENT", "TOOL") else [])
                               + autocompact.inputs(conn, parent_mission_id),
                               privileged=caps, reverse_engineering=re_block,
                               artifact_refs=[r["artifact_id"] for r in artifact_refs or []])
    digest = mandates.digest(m)
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 (m["mandate_id"], task_id, db.dumps(m), digest, db.now()))
    states.transition(conn, mission_id, "BUDGETED", f"timeout {settings.run_timeout_s}s")

    # --- routing with circuit breaker on repeated identical failures ---
    tripped = {}
    for c in candidates:
        if (why := breakers.blocked_reason(conn, digest, c["agent_id"])):
            tripped[c["agent_id"]] = why
    candidates = [c for c in candidates if c["agent_id"] not in tripped]
    # reroute: an agent whose own attempt in this chain failed on competence (MODEL) does not get the same task again
    # while another eligible agent exists; a repair of its own defective change is the exception (it starts from it)
    if retry_history and retry_history[-1].get("origin") != "implementation_defect":
        lost = [h for h in retry_history if h.get("failure_type") in verify.MERIT_FAILURES or h.get("budget_cut")]
        failed_here = {h["agent_id"] for h in lost}
        if (rest := [c for c in candidates if c["agent_id"] not in failed_here]) and len(rest) < len(candidates):
            tripped.update({aid: "already failed this intent in this retry chain (MODEL)" for aid in failed_here})
            candidates = rest
        # cascade: the tier that lost is not tried again with another agent while a higher tier is eligible
        floor = max((h.get("tier", 0) for h in lost), default=0)
        if (up := [c for c in candidates if _tier(c) > floor]) and len(up) < len(candidates):
            tripped.update({c["agent_id"]: f"tier {_tier(c)} already failed this intent: escalating" for c in candidates if c not in up})
            candidates = up
    if not candidates:
        if attempt > 1:  # inside an autonomous retry the breaker simply ends the chain
            return _block(conn, out, "every eligible agent tripped the identical-failure breaker")
        states.transition(conn, mission_id, "QUARANTINED", "every eligible agent tripped the identical-failure breaker",
                          tripped=tripped)
        out.state, out.message = "QUARANTINED", "identical mandate keeps failing; needs a human or a different plan"
        return out
    pin = routerpolicy.pin_for(routerpolicy.get(conn), fpd["bucket"])[0]
    cached = next((c for c in candidates if wf and c["agent_id"] == wf["agent_id"] and pin in (None, c["agent_id"])), None)
    similar = None if cached else memory.similar_outcomes(conn, text, embedder=embedder, project_id=project["project_id"])

    def do_route(busy):   # a busy cached agent falls back to normal, busy-aware routing
        if cached and cached["agent_id"] not in busy:
            return router.route_cached(conn, task_id, fpd, cached, wf)
        sim = similar if similar is not None else memory.similar_outcomes(conn, text, embedder=embedder, project_id=project["project_id"])
        return router.route(conn, task_id, fpd, candidates, {**excluded, **tripped}, similar=sim,
                            project_id=project["project_id"], busy=busy,
                            tiebreak=agentrouter.make_tiebreak(conn, ollaya, text, ref=("task", task_id), intent_id=intent_id))
    decision = lanes.route(conn, candidates, do_route) if lanes else do_route(set())
    agent = next(c for c in candidates if c["agent_id"] == decision["selected_agent_id"])
    shadow = champions.pick_shadow(conn, candidates, agent["agent_id"], fpd) if checks_planned else None
    if shadow:
        conn.execute("UPDATE routing_decisions SET shadow_agent_id=? WHERE routing_id=?", (shadow, decision["routing_id"]))
        decision["rationale"] += f"; shadow challenger {shadow} queued"
    out.agent_id, out.rationale = agent["agent_id"], decision["rationale"]
    states.transition(conn, mission_id, "READY", decision["rationale"], routing_id=decision["routing_id"])

    # --- workspace boundary ---
    run_id = db.new_id("run")
    out.run_id = run_id
    try:
        workdir = workspace.prepare(project, run_id, write=write, isolation=decision["isolation"],
                                    root=settings.worktrees, base=base_ref)
    except workspace.WorkspaceError as e:
        return _block(conn, out, f"workspace: {e}")

    prompt = autocompact.render(conn, m)
    conn.execute(
        """INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                            workdir, started_at, status, environment, metadata)
           VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        (run_id, mission_id, task_id, m["mandate_id"], agent["agent_id"], agent.get("model"), agent.get("provider"),
         "primary", mandates.PROMPT_VERSION, str(workdir), db.now(), "running",
         db.dumps({"git_sha": project["git_sha"], "agent_version": agent.get("version"),
                   "resources": registry.resources()}),
         db.dumps({"mandate_digest": digest, "routing_id": decision["routing_id"], "isolation": decision["isolation"],
                   "exploration": decision["exploration"], "skills": [s["skill_id"] for s in ctx["skills"]],
                   "skill_versions": {s["skill_id"]: s["digest"][:12] for s in ctx["skills"]},
                   "grants": [security.active(conn, agent["agent_id"], c, project["path"]) for c in caps]})),
    )
    conn.commit()
    _scope_files = []
    _fm = re.search(r"ONLY these files: ([^.]+)\.", text)
    if _fm:
        _scope_files = [x.strip() for x in _fm.group(1).split(",") if x.strip()]
    _short_prompt, _ = autocompact.fit(prompt, 4000)
    db.record_event(conn, "run.brief", {
        "run_id": run_id,
        "agent_id": agent["agent_id"],
        "prompt": _short_prompt,
        "prompt_tokens": plane.est_tokens(_short_prompt),
        "skills": [s["name"] for s in ctx["skills"]],
        "lessons": list(ctx["lessons"]),
        "vault": [n["name"].removeprefix("vault:") for n in ctx["notes"]],
        "files": _scope_files,
        "checks": checks_planned,
        "project_path": project["path"],
    }, run_id=run_id, agent_id=agent["agent_id"], mission_id=mission_id, task_id=task_id, intent_id=intent_id)
    states.transition(conn, mission_id, "RUNNING", agent["agent_id"], run_id=run_id)
    orchestration_ms = int((time.monotonic() - t_start) * 1000)

    isolated = Path(workdir) != Path(project["path"])
    baseline = _baseline(conn, settings, project, checks_planned, base_ref, run_id, intent_id, mission_id) \
        if write and fp.mutates and checks_planned and isolated else None
    if may_run and agent["adapter"] == "claude":
        db.record_event(conn, "mandate.worker_verification_admitted", {"commands": may_run, "workdir_isolated": isolated},
                        run_id=run_id, agent_id=agent["agent_id"], mission_id=mission_id, intent_id=intent_id)
    timeout_s = min(settings.run_timeout_s, max(1, int(decision.get("budget_s") or settings.run_timeout_s)))
    res = execute(agent, prompt, workdir, write=write, timeout_s=timeout_s, run=run,
                  allow=may_run if isolated else ())
    cut = res.timed_out and timeout_s < settings.run_timeout_s   # the router's budget ended it, not the task's time limit

    # --- verification: deterministic first ---
    states.transition(conn, mission_id, "VERIFYING", run_id=run_id)
    res.final_text, res.stdout, res.stderr = (security.redact(res.final_text), security.redact(res.stdout),
                                              security.redact(res.stderr))
    worker_return = mandates.parse_worker_return(res.final_text)
    changed = workspace.changes(workdir) if isolated else []
    if write and changed:   # advisory: did the run touch things the task neither names nor implies? (shadow records only)
        dr = drift.evaluate(conn, plane.DecisionPlane(conn, ollaya) if ollaya is not None else None, text, changed,
                            ref=("run", run_id), intent_id=intent_id)
        if dr["enforced"]:   # never changes acceptance by itself: a non-merit evaluation that review can read
            verify.record_evaluation(conn, run_id, "ollaya_scope_drift_gate", False, evidence=dr, counts_for_merit=False)
    checks = verify.run_checks(checks_planned, workdir, keep_raw=True) if (checks_planned and not res.error) else None
    outadmit.admit_checks(conn, ollaya, checks, text, ref=("run", run_id), intent_id=intent_id)
    require_change = write and fp.mutates and isolated
    failure = verify.attribute(res, worker_return, checks, write=write, changed=changed, authoritative=authoritative,
                               require_change=require_change)
    if cut:
        # tried a cheaper tier on a budget and it did not finish: escalate (not ENVIRONMENT, not decomposition). A cut is
        # a censored observation ("not accepted within budget_s"), never a merit vote: charging it would lower p, shrink
        # the next budget and cause more cuts
        failure = "ROUTING"
    strength = _evidence_strength(checks, baseline, weak)
    origin = verify.origin(failure, checks, changed=changed)
    if require_change and not changed and failure == "VERIFICATION" and baseline and baseline["passed"]:
        db.record_event(conn, "intent.already_satisfied_suspected",   # untouched tree + checks green before AND after
                        {"checks": checks_planned}, run_id=run_id, intent_id=intent_id, mission_id=mission_id)
    status = (worker_return or {}).get("STATUS")
    if not write and changed:
        failure = "PERMISSION"  # read-only mandate produced changes inside its disposable worktree
    evidence = {"status": status, "changed_files": changed[:50], "checks": checks, "error": res.error,
                "evidence_strength": strength, "origin": origin, "unchanged_tree": require_change and not changed,
                "worker_evidence": (worker_return or {}).get("EVIDENCE")}
    gate = classify.completion_gate(conn, ollaya, mission=text, worker_return=worker_return, checks=checks,
                                    changed=changed, intent_id=intent_id)
    if gate is not None:
        verify.record_evaluation(conn, run_id, "ollaya_completion_gate", gate >= 0.5, score=gate,
                                 evidence={"probability_complete": gate})

    execution = verify.execution_status(res, worker_return)
    verification = verify.verification_status(checks)
    # a low-risk source question is not self-accepted: the Answer Evidence Gate below decides (mutations are untouched)
    answer_gate = fp.risk in AUTO_ACCEPT_RISKS and not fp.mutates and fp.needs_repository is not False and verification == "not_run"
    accepted, source = verify.acceptance(execution=execution, verification=verification, failure=failure,
                                         worker_status=status, auto_accept=fp.risk in AUTO_ACCEPT_RISKS and not answer_gate,
                                         authoritative=authoritative and not failure)
    esc_unmet: list[str] = []
    if accepted is None and not failure and answer_gate and status == "DONE":
        # deterministic only: cited files/lines resolve. This proves the source basis, not that the answer is correct.
        ok, bad = reviewer.grounded(worker_return, workdir)
        verify.record_evaluation(conn, run_id, "grounding", ok, evidence={"unresolved": bad, "gate": "answer_evidence"})
        if ok:
            accepted, source = True, "answer_evidence"
    # who may accept what the evidence left open (or only self-reported): shadow records, enforce routes. Never consulted
    # for deterministic or grounded acceptance, and an auto-accept here records no merit vote (no self-reward loop).
    ar = acceptrouter.decide(conn, agent_id=agent["agent_id"], fp=fpd, run_id=run_id, intent_id=intent_id) \
        if not failure and fp.risk in gates.ROUTABLE_ACCEPTANCE_RISKS and (accepted is None or source == "self_report") else None
    route_to = ar["action"] if ar and ar["mode"] == "enforce" else None
    if route_to == "auto":
        accepted, source = True, "acceptance_router"
    elif route_to:
        accepted, source = None, None
    if accepted is None and not failure and route_to != "human" and (fp.risk == "medium" or answer_gate or route_to == "reviewer"):
        accepted, source, failure, esc_unmet = _escalate(
            conn, settings, executor=agent, agents=agents, project=project, intent=intent, text=text, fpd=fpd,
            mission_id=mission_id, task_id=task_id, run_id=run_id, worker_return=worker_return, workdir=workdir,
            changed=changed, run=run, verified=verification == "passed", lanes=lanes)
    if verify.report_conflict(status, verification, accepted):  # self-report vs evidence: kept for calibration
        db.record_event(conn, "executor_report_conflict",
                        {"executor_report": status or "UNPARSED", "verification": verification, "accepted": accepted,
                         "authoritative": authoritative}, run_id=run_id, agent_id=agent["agent_id"],
                        mission_id=mission_id, intent_id=intent_id)
    if failure:
        verify.record_evaluation(conn, run_id, "deterministic" if checks else "runtime", False, evidence=evidence,
                                 failure_type=failure, counts_for_merit=verify.counts_for_merit(failure, checks))
    elif status in verify.HONEST_UNCERTAINTY and not (accepted and source == "deterministic"):
        verify.record_evaluation(conn, run_id, "self_report", False, evidence=evidence)  # honest: not punished
    elif checks is not None:  # verification result is recorded either way; it moves merit only for a completed run
        verify.record_evaluation(conn, run_id, "deterministic", bool(checks["passed"]), evidence=evidence,
                                 counts_for_merit=accepted is True and strength != "non_discriminating")
    elif accepted:
        verify.record_evaluation(conn, run_id, "self_report", True, evidence=evidence)  # supporting evidence only

    branch = None
    if write and not res.error:
        if workspace.commit_all(workdir, f"intentocracy {run_id}: {text[:60]}"):
            branch = f"intentocracy/{run_id}"
    cost = verify.cost_vector(res, prompt=prompt, verification_s=(checks or {}).get("seconds", 0.0),
                              orchestration_ms=orchestration_ms)
    artifacts = []
    if (res.stdout or res.stderr):  # raw output is evidence: archived, never embedded
        artifacts.append(memory.store_artifact(conn, settings.home, res.stdout + ("\n--stderr--\n" + res.stderr if res.stderr else ""),
                                               run_id=None, media_type="text/plain", summary=f"raw output of {run_id}"))
    conn.execute(
        """UPDATE runs SET ended_at=?, status=?, exit_code=?, accepted=?, verified=?, failure_type=?, worker_return=?,
                           usage=?, cost=?, execution_status=?, verification_status=?, acceptance_source=?,
                           metadata=json_set(metadata, '$.branch', ?, '$.changed', ?, '$.checks', json(?),
                           '$.artifacts', json(?), '$.executor_report', ?, '$.acceptance_state', ?,
                           '$.acceptance_contract_digest', ?, '$.evidence_strength', ?, '$.failure_origin', ?,
                           '$.budget_s', ?, '$.budget_cut', ?) WHERE run_id=?""",
        (db.now(), "error" if res.error else (status or "unparsed").lower(), res.exit_code,
         None if accepted is None else int(accepted), int(checks is not None), failure, db.dumps(worker_return),
         db.dumps(res.usage), db.dumps(cost), execution, verification, source, branch, len(changed),
         db.dumps(checks_planned), db.dumps(artifacts), status,
         "pending" if accepted is None else ("accepted" if accepted else "rejected"), contract_digest, strength, origin,
         timeout_s if timeout_s < settings.run_timeout_s else None, int(cut), run_id),   # read by router.outcome_times
    )
    conn.commit()
    ctxtel.observe(conn, run_id, res.usage, run_id=run_id)
    if Path(workdir) != Path(project["path"]):
        workspace.release(project, workdir)

    out.accepted, out.failure_type, out.branch = accepted, failure, branch
    out.executor_report, out.acceptance_contract_digest = status, contract_digest
    out.acceptance_state = "pending" if accepted is None else ("accepted" if accepted else "rejected")
    if accepted is False and failure:
        out.evidence = _failure_evidence(run_id, agent["agent_id"], branch, failure, execution, status, worker_return, checks,
                                         esc_unmet, origin=origin, changed=len(changed))
        out.evidence["tier"] = _tier(agent)
        if cut:   # a cut at another tier is progress, not the same failure repeating
            out.evidence.update(budget_cut=True, signature=f"budget-cut:tier{_tier(agent)}")
        db.record_event(conn, "run.autonomous_reject", {k: out.evidence[k] for k in ("failure_type", "signature", "unmet")},
                        run_id=run_id, agent_id=agent["agent_id"], mission_id=mission_id, intent_id=intent_id)
    if accepted is not None and checks is not None:   # verified truth for every shadow/enforce finding that cites this run
        for ref in (("run", run_id), ("task", task_id), ("intent", intent_id)):
            plane.record_outcome(conn, ref, {"bad": not accepted, "verified": True, "accepted": accepted})
    if accepted is not None:
        classify.record_outcome(conn, intent_id, {"accepted": accepted, "verified": checks is not None,
                                                  "write": write, "changed": len(changed), "failure_type": failure})
    out.result = (worker_return or {}).get("RESULT") or res.final_text or res.error
    champions.update(conn, fp.bucket)
    # provider/runtime trouble changes availability, never competence; our own time budget running out says the task
    # was too big, not that the agent is down (ADR-018: it triggers decomposition instead)
    if failure == "ENVIRONMENT" and origin == "provider" and not res.timed_out:
        kind = registry.classify_failure(res.error)
        if kind in ("unsupported", "quota_unavailable", "temporarily_failed"):
            registry.set_pool_status(conn, agent["agent_id"], kind, f"run {run_id}: {res.error}")
        if breakers.provider_storm(conn, agent["adapter"]):
            breakers.open_circuit(conn, agent["adapter"])
    breakers.cost_spike(conn, run_id)
    if accepted is not None and checks is not None:
        workflows.record(conn, run_id, project, fpd, text, bool(accepted), material_ref or base_ref)
    if shadow and not res.error:
        champions.enqueue(conn, run_id, shadow, "shadow", f"medium-risk challenger for {fp.bucket}")
    if accepted:
        _accept(conn, mission_id, run_id, embedder)
        out.state = "ARCHIVED"
    elif accepted is False:
        states.transition(conn, mission_id, "FAILED", failure or status or "not accepted", run_id=run_id)
        if failure:
            memory.learn_from_failure(conn, run_id, embedder=embedder)
        out.state = "FAILED"
    else:
        out.state = "VERIFYING"
        out.message = ("random acceptance audit: " if route_to and ar["audit"] else "") + "awaiting the Sovereign's verdict: " + (
            "deterministic checks passed but the worker reported PARTIAL, and " if verification == "passed"
            else "no deterministic check exists and ") + (
            "independent verification could not resolve it" if fp.risk == "medium"
            else f"{fp.risk}-risk work cannot be accepted on model evidence")
        gates.raise_gate(conn, mission_id, "acceptance_authority", out.message, run_id=run_id)
    return out


def _baseline(conn, settings, project, checks, base_ref, run_id, intent_id, mission_id) -> dict | None:
    """The same checks on the UNCHANGED base tree, before the executor touches anything. What fails here and passes
    afterwards is the only evidence that separates the requested change from the status quo."""
    try:
        wd = workspace.prepare(project, f"{run_id}_base", write=False, isolation="worktree", root=settings.worktrees,
                               branch=False, base=base_ref)
    except workspace.WorkspaceError:
        return None
    try:
        res = verify.run_checks(checks, wd)
    finally:
        workspace.release(project, wd)
    db.record_event(conn, "verification.baseline", {"exit_codes": {r["cmd"]: r["exit_code"] for r in res["results"]},
                                                    "seconds": res["seconds"]}, run_id=run_id, intent_id=intent_id,
                    mission_id=mission_id)
    return res


def _evidence_strength(checks, baseline, weak) -> str:
    """discriminating = some check failed on the baseline and passes now; non_discriminating = every check already
    passed on the untouched tree (green proves no regression, not the change); none = no usable check; unknown = no baseline."""
    if checks is None or not checks["passed"] or len(weak) == len(checks["results"]):
        return "none"
    if baseline is None:
        return "unknown"
    return "discriminating" if verify.discriminating(baseline, checks) else "non_discriminating"


def _escalate(conn, settings, *, executor, agents, project, intent, text, fpd, mission_id, task_id, run_id, worker_return,
              workdir, changed, run, verified=False, lanes=None) -> tuple:
    """Work no deterministic check covers: grounded evidence, then one independent read-only review. Returns
    (accepted | None, source, failure, unmet); None means only the Sovereign can responsibly decide."""
    if fpd.get("needs_repository") is not False and not verified:  # deterministic checks already passed: grounding is moot
        ok, bad = reviewer.grounded(worker_return, workdir)
        verify.record_evaluation(conn, run_id, "grounding", ok, evidence={"unresolved": bad})
        if not ok:
            return False, "evidence", "MODEL", [f"cited evidence does not resolve: {', '.join(bad)[:200]}"]
    rv = reviewer.review(conn, settings, executor=executor, agents=agents, project=project, intent=intent, text=text,
                         fpd=fpd, mission_id=mission_id, task_id=task_id, worker_return=worker_return, workdir=workdir,
                         changed=changed, run=run, lanes=lanes)
    if rv is None:
        return None, None, None, []
    verify.record_evaluation(conn, run_id, "independent_verifier", rv["accepted"], evidence=rv, evaluator_id=rv["agent_id"])
    if rv["accepted"]:
        return True, "independent_verifier", None, []
    return False, "independent_verifier", "MODEL", [f"independent review rejected it: {rv['reason']}"]


def _tier(agent: dict) -> int:
    return (agent.get("metadata") or {}).get("tier", 2)


def _failure_evidence(run_id, agent_id, branch, failure, execution, status, worker_return, checks, extra=(), *,
                      origin=None, changed=0) -> dict:
    """Structured, redacted facts about a rejected attempt. The verifier reports; it never rewrites the mission."""
    failing = [{"cmd": r["cmd"], "exit_code": r["exit_code"], "tail": r["tail"], **({"brief": r["brief"]} if "brief" in r else {})}
               for r in (checks or {}).get("results", []) if r["exit_code"] != 0]
    unmet = [f"check failed: {r['cmd']} (exit {r['exit_code']})" for r in failing]
    if execution != "completed":
        unmet.append("final reply lacked the required JSON result object" if execution == "unparsed"
                     else f"execution {execution}")
    elif status != "DONE":
        unmet.append(f"worker reported {status}: {(worker_return or {}).get('NEXT_ACTION') or (worker_return or {}).get('RESULT') or ''}"[:300])
    unmet += list(extra)
    sig = hashlib.sha256(db.dumps([failure, execution, status, [(f["cmd"], f["exit_code"], _stable(f["tail"][-300:])) for f in failing]])
                         .encode()).hexdigest()[:16]
    return {"run_id": run_id, "agent_id": agent_id, "branch": branch, "failure_type": failure, "execution": execution,
            "worker_status": status, "unmet": unmet, "checks": failing, "signature": sig, "origin": origin,
            "changed": changed}


def _stable(tail: str) -> str:
    """Timings, counts and addresses differ between otherwise identical failures; they are not new evidence."""
    return re.sub(r"0x[0-9a-f]+|\d+(\.\d+)?", "#", tail)


RETRY_TEXT_MAX = 1500


def _retry_text(history: list[dict]) -> str:
    """Compact failure evidence + required correction only: never the previous transcript or raw tool output."""
    h = history[-1]
    repair = h.get("origin") == "implementation_defect"
    lines = [f"attempt {len(history)} by {h['agent_id']} failed ({h['failure_type']}"
             f"{'; its change is already in the tree: REPAIR it, do not start over' if repair else ''}). "
             "Required correction: make these true:"]
    lines += [f"- {u[:300]}" for u in h["unmet"][:5]]
    for c in h["checks"][:3]:
        lines.append(f"  output of `{c['cmd']}`: {c.get('brief') or c['tail'][-400:]}")
    return "\n".join(lines)[:RETRY_TEXT_MAX]


def _done_text(history: list[dict]) -> str:
    done = history[-1].get("integrated") or []
    return ("\nAlready integrated in this tree (plan only the remaining work):\n" + "\n".join(f"- {d}" for d in done)
            if done else "")


def _already_satisfied(conn, settings, text, project, checks, base_ref, intent_id, parent_intent_id, parent_mission_id,
                       mission_id=None):
    """Preflight for a REPEATED intent: if the desired state is already present (the Sovereign's own acceptance checks
    pass on the current code), complete it with zero executor calls. Returns an Outcome, or None to run normally."""
    if parent_intent_id or not project.get("is_git") or not project.get("git_sha"):
        return None
    if not conn.execute("""SELECT 1 FROM intents i JOIN missions m ON m.intent_id=i.intent_id JOIN runs r ON r.mission_id=m.mission_id
                           WHERE i.project_id=? AND i.raw_request=? AND r.accepted=1 LIMIT 1""",
                        (project["project_id"], security.redact(text))).fetchone():
        return None  # never accepted before: a passing check on an untouched tree proves nothing (it may not discriminate)
    vid = db.new_id("chk")
    try:
        wd = workspace.prepare(project, vid, write=False, isolation="worktree", root=settings.worktrees, branch=False,
                               base=base_ref)
    except workspace.WorkspaceError:
        return None
    try:
        res = verify.run_checks(checks, wd)
    finally:
        workspace.release(project, wd)
    if not res["passed"]:
        return None
    fp = classify.classify(conn, text, None, intent_id=intent_id)  # deterministic: no model call
    fpd = fp.to_dict()
    intents.create_intent(conn, intent_id, text, fp.risk, project, checks)
    t, mission_id = db.now(), mission_id or db.new_id("mis")
    conn.execute("""INSERT INTO missions(mission_id, intent_id, project_id, state, parent_mission_id, created_at, updated_at)
                    VALUES (?,?,?,?,?,?,?)
                    ON CONFLICT(mission_id) DO UPDATE SET project_id=excluded.project_id,
                      parent_mission_id=excluded.parent_mission_id, updated_at=excluded.updated_at""",
                 (mission_id, intent_id, project["project_id"], "NEW", parent_mission_id, t, t))
    conn.commit()
    out = Outcome(intent_id, mission_id, "NEW", fingerprint=fpd, accepted=True, acceptance_state="already_satisfied",
                  message="already satisfied: the acceptance checks pass on the current code; no executor was invoked")
    states.transition(conn, mission_id, "CLASSIFIED", f"{fp.bucket}/{fp.risk}", fingerprint=fpd)
    for st in ("PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "ACCEPTED", "LEARNING", "ARCHIVED"):
        states.transition(conn, mission_id, st, "already_satisfied")
    db.record_event(conn, "intent.already_satisfied", {"checks": checks, "seconds": res["seconds"]},
                    mission_id=mission_id, intent_id=intent_id)
    out.state = "ARCHIVED"
    return out


def _parent_work(conn, mission_id: str) -> tuple[str, classify.Fingerprint] | None:
    """The goal and fingerprint a follow-up continues: the parent's compiled goal, never its authority."""
    row = conn.execute("""SELECT i.desired_outcome, t.fingerprint FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                          JOIN tasks t ON t.mission_id=m.mission_id WHERE m.mission_id=? ORDER BY t.created_at LIMIT 1""",
                       (mission_id,)).fetchone()
    if not row or not row[1]:
        return None
    f = db.loads(row[1])
    return row[0], classify.Fingerprint(f["bucket"], f["risk"], f.get("complexity", 1), bool(f.get("mutates")), f.get("needs_repository"),
                                        f.get("degraded", False), {"all": f"follow_up:{mission_id}"}, f.get("confidence") or {})


def run_intent(conn, settings: Settings, text: str, project_path, *, max_attempts: int | None = None, **kw) -> Outcome:
    """One autonomous execution of an intent. After the Sovereign's authority gates are passed, a failed verification
    is the Steward's to handle: attribute -> persist evidence -> reject -> reroute -> run again, until accepted, a
    genuine Human Authority Gate, or a breaker/budget bound ends it as a bounded failure."""
    t0, history, chain, base0 = time.monotonic(), [], [], kw.get("base_ref", "HEAD")
    out = _run_once(conn, settings, text, project_path, material_ref=base0, **kw)   # a repair's base is not the intent's
    kw = {k: v for k, v in kw.items() if k not in ("intent_id", "mission_id")}   # pre-allocated ids name attempt 1 only
    while True:
        chain.append({"attempt": out.attempt, "mission_id": out.mission_id, "run_id": out.run_id, "agent_id": out.agent_id,
                      "state": out.state, "failure_type": out.failure_type})
        if not (out.state == "FAILED" and out.accepted is False and out.evidence):
            break  # accepted, awaiting a gate, blocked, or nothing attributable to retry
        history.append(out.evidence)
        stop = breakers.retry_stop_reason(conn, history, time.monotonic() - t0)
        if max_attempts is not None and len(history) >= max_attempts:
            stop = stop or f"retry limit reached ({len(history)} attempts)"
        if stop:
            out.message = f"bounded failure after {len(history)} attempt(s): {stop}"
            db.record_event(conn, "retry.stopped", {"reason": stop, "attempts": len(history)}, mission_id=out.mission_id,
                            intent_id=out.intent_id)
            break
        db.record_event(conn, "retry.scheduled", {"from_run": out.run_id, "attempt": len(history) + 1,
                                                  "failure_type": out.failure_type, "unmet": out.evidence["unmet"]},
                        mission_id=out.mission_id, intent_id=out.intent_id)
        kw = {**kw, "parent_intent_id": kw.get("parent_intent_id") or out.intent_id,
              "parent_mission_id": kw.get("parent_mission_id") or out.mission_id}
        prev = out
        # a repairable defect is repaired ON the failed attempt's branch (its change is the starting point); anything else restarts from the base
        # a decomposition resumes from its integrated branch: finished subtasks are not redone (ADR-018 phase 2)
        repair = (out.evidence.get("origin") == "implementation_defect" or out.evidence.get("resume")) and out.branch
        if out.evidence.get("execution") == "timeout" and not out.evidence.get("budget_cut") and not kw.get("decompose") and kw.get("depth", 0) < manager.MAX_DEPTH:
            # too big for one agent's time budget: another agent on the same whole task would time out too (ADR-018)
            kw = {**kw, "decompose": True}
            db.record_event(conn, "retry.decompose", {"from_run": out.run_id}, mission_id=out.mission_id, intent_id=out.intent_id)
        out = _run_once(conn, settings, text, project_path, attempt=len(history) + 1, retry_history=history, material_ref=base0,
                        **{**kw, "base_ref": prev.branch if repair else base0})
        if out.run_id is None or out.state == "BLOCKED":  # the retry could not even start: keep the real attempt's result
            prev.message = f"bounded failure after {len(history)} attempt(s): retry not possible ({out.message})"
            db.record_event(conn, "retry.stopped", {"reason": out.message, "attempts": len(history)},
                            mission_id=prev.mission_id, intent_id=prev.intent_id)
            chain.append({"attempt": out.attempt, "mission_id": out.mission_id, "run_id": None, "agent_id": None,
                          "state": out.state, "failure_type": None})
            out = prev
            break
    out.attempts = chain
    return out


def archive_raw(conn, settings, res) -> list[str]:
    """Raw runtime output is evidence (telemetry can be re-derived from it): archived, never embedded."""
    if not (res.stdout or res.stderr):
        return []
    return [memory.store_artifact(conn, settings.home, res.stdout + ("\n--stderr--\n" + res.stderr if res.stderr else ""),
                                  media_type="text/plain", summary="raw runtime output")]


def _accept(conn, mission_id: str, run_id: str, embedder=None) -> None:
    states.transition(conn, mission_id, "ACCEPTED", run_id=run_id)
    states.transition(conn, mission_id, "LEARNING", run_id=run_id)
    memory.learn_from_run(conn, run_id, embedder=embedder)
    states.transition(conn, mission_id, "ARCHIVED", run_id=run_id)


def human_verdict(conn, run_id: str, accepted: bool, reason: str = "", failure_type: str = "MODEL", embedder=None) -> str:
    row = conn.execute("SELECT r.mission_id, m.state FROM runs r JOIN missions m ON m.mission_id=r.mission_id WHERE run_id=?",
                       (run_id,)).fetchone()
    if row is None:
        raise KeyError(run_id)
    if conn.execute("SELECT 1 FROM evaluations WHERE run_id=? AND evaluator_type='human'", (run_id,)).fetchone():
        raise ValueError(f"a verdict for {run_id} is already recorded")
    ft = None if accepted else failure_type
    verify.record_evaluation(conn, run_id, "human", accepted, evidence={"reason": reason}, failure_type=ft,
                             counts_for_merit=accepted or ft in verify.MERIT_FAILURES, evaluator_id="sovereign")
    conn.execute("UPDATE runs SET accepted=?, verified=1, acceptance_source='human', failure_type=COALESCE(?, failure_type),"
                 " cost=json_set(cost, '$.human_attention', COALESCE(json_extract(cost, '$.human_attention'), 0) + 1)"
                 " WHERE run_id=?", (int(accepted), ft, run_id))
    conn.commit()
    intent_id = conn.execute("SELECT intent_id FROM missions WHERE mission_id=?", (row["mission_id"],)).fetchone()[0]
    conn.execute("UPDATE ollaya_decisions SET verified_outcome=NULL WHERE intent_id=?", (intent_id,))
    meta = db.loads(conn.execute("SELECT metadata FROM runs WHERE run_id=?", (run_id,)).fetchone()[0])
    classify.record_outcome(conn, intent_id, {"accepted": accepted, "verified": True, "human": True,
                                              "write": meta.get("branch") is not None or bool(meta.get("changed")),
                                              "changed": meta.get("changed") or 0, "failure_type": ft})
    bucket = conn.execute("SELECT t.bucket FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.run_id=?",
                          (run_id,)).fetchone()[0]
    champions.update(conn, bucket)
    if row["state"] == "VERIFYING":
        if accepted:
            _accept(conn, row["mission_id"], run_id, embedder)
        else:
            states.transition(conn, row["mission_id"], "FAILED", reason or "rejected by the Sovereign", run_id=run_id)
            memory.learn_from_failure(conn, run_id, embedder=embedder)
    return conn.execute("SELECT state FROM missions WHERE mission_id=?", (row["mission_id"],)).fetchone()[0]


def explain(conn, ref: str) -> str:
    """Concise operational rationale for a run or mission."""
    row = conn.execute(
        """SELECT r.run_id, r.agent_id, r.accepted, r.failure_type, rd.rationale, rd.exploration, rd.candidates, t.bucket,
                  t.fingerprint FROM runs r JOIN tasks t ON t.task_id=r.task_id
           LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
           WHERE r.run_id=? OR r.mission_id=? ORDER BY r.started_at DESC LIMIT 1""", (ref, ref)).fetchone()
    if row is None:
        m = conn.execute("""SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition'
                            ORDER BY ts DESC LIMIT 1""", (ref,)).fetchone()
        return f"{ref}: no run; last transition {db.loads(m[0]) if m else 'unknown'}"
    fp = db.loads(row["fingerprint"])
    outcome = {1: "accepted", 0: f"not accepted ({row['failure_type'] or 'uncertain'})", None: "awaiting verdict"}[row["accepted"]]
    n = len([c for c in db.loads(row["candidates"]) if "agent_id" in c])
    return (f"{row['run_id']} [{row['bucket']}/{fp.get('risk')}] -> {row['rationale']}"
            f"{' [exploration]' if row['exploration'] else ''}; {n} candidates considered; outcome: {outcome}")


PROBE_PROMPT = 'Reply with only this JSON object and nothing else: {"STATUS": "DONE", "RESULT": "probe ok"}'


def probe(conn, agent_ids: list[str] | None = None, run=subprocess.run, timeout_s: int = 240, workers: int = 4) -> dict:
    """Execution health: one tiny read-only round trip per agent. Model/account problems surface here."""
    import tempfile
    from concurrent.futures import ThreadPoolExecutor

    agents = [a for a in registry.all_agents(conn) if a["version"] is not None and a["last_seen"]
              and (agent_ids is None or a["agent_id"] in agent_ids)]
    observed = {a["agent_id"] for a in registry.observe()} if run is subprocess.run else None
    if observed is not None:
        agents = [a for a in agents if a["agent_id"] in observed]

    def one(a):
        for attempt in (1, 2):  # one non-compliant reply is noise; a runtime/provider error is not retried
            with tempfile.TemporaryDirectory(prefix="intentocracy-probe-") as d:
                r = execute(a, PROBE_PROMPT, Path(d), write=False, timeout_s=timeout_s, run=run)
            ok = r.error is None and (mandates.parse_worker_return(r.final_text) or {}).get("STATUS") == "DONE"
            if ok or r.error is not None:
                break
        detail = {"error": r.error or (None if ok else f"contract not honored: {str(r.final_text)[:120]}"),
                  "wall_time_s": round(r.wall_time_s, 2), "usage": r.usage, "attempts": attempt}
        return a["agent_id"], ok, detail

    with ThreadPoolExecutor(max_workers=workers) as pool:
        results = list(pool.map(one, agents))
    for agent_id, ok, detail in results:
        registry.record_probe(conn, agent_id, ok, detail)
    return {aid: (ok, d) for aid, ok, d in results}


def execute_replay(conn, settings: Settings, replay_id: str, run=subprocess.run) -> dict:
    """Shadow / replay / benchmark: the source mandate re-executed by another agent in a detached worktree.
    The result is evidence only — it is never applied. Only verifiable (deterministic-check) work is replayed."""
    claimed = conn.execute("UPDATE night_replay_queue SET status='running', updated_at=? WHERE replay_id=? AND status='queued'",
                           (db.now(), replay_id)).rowcount
    conn.commit()
    if not claimed:
        return {"replay_id": replay_id, "status": "not_claimed", "reason": "already taken or finished"}
    q = conn.execute("SELECT * FROM night_replay_queue WHERE replay_id=?", (replay_id,)).fetchone()
    src = conn.execute("""SELECT r.*, t.bucket, m.project_id, md.body AS mandate FROM runs r JOIN tasks t ON t.task_id=r.task_id
                          JOIN missions m ON m.mission_id=r.mission_id JOIN mandates md ON md.mandate_id=r.mandate_id
                          WHERE r.run_id=?""", (q["source_run_id"],)).fetchone()
    agent = next((a for a in registry.healthy_agents(conn) if a["agent_id"] == q["agent_id"]), None)

    def finish(status, result_run=None, **info):
        conn.execute("UPDATE night_replay_queue SET status=?, result_run_id=?, updated_at=? WHERE replay_id=?",
                     (status, result_run, db.now(), replay_id))
        db.record_event(conn, f"replay.{status}", {"replay_id": replay_id, **info}, run_id=result_run, agent_id=q["agent_id"])
        return {"replay_id": replay_id, "status": status, "run_id": result_run, **info}

    m = db.loads(src["mandate"]) if src else None
    checks = (m or {}).get("verification", {}).get("commands") or []
    if agent is None or not checks:
        return finish("skipped", reason="agent unhealthy" if agent is None else "source has no deterministic check")
    proj = conn.execute("SELECT * FROM projects WHERE project_id=?", (src["project_id"],)).fetchone()
    project = {"path": proj["path"], "git_sha": proj["git_sha"], "is_git": (db.loads(proj["metadata"]) or {}).get("is_git")}
    write = m["authority"].get("may_edit_repository", False)
    run_id = db.new_id("run")
    src_sha = (db.loads(src["environment"]) or {}).get("git_sha")
    base = src_sha if src_sha and workspace.has_commit(project["path"], src_sha) else "HEAD"  # same code as the source
    try:
        workdir = workspace.prepare(project, run_id, write=write, isolation="worktree", root=settings.worktrees,
                                    branch=False, base=base)
    except workspace.WorkspaceError as e:
        return finish("skipped", reason=f"workspace: {e}")
    prompt = autocompact.render(conn, m)
    conn.execute(
        """INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version, workdir,
                            started_at, status, environment, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        (run_id, src["mission_id"], src["task_id"], src["mandate_id"], agent["agent_id"], agent.get("model"),
         agent.get("provider"), q["mode"], mandates.PROMPT_VERSION, str(workdir), db.now(), "running",
         db.dumps({"git_sha": project["git_sha"], "source_git_sha": (db.loads(src["environment"]) or {}).get("git_sha")}),
         db.dumps({"source_run_id": src["run_id"], "replay_id": replay_id, "mandate_digest": mandates.digest(m),
                   "checks": checks})))
    conn.commit()
    res = execute(agent, prompt, workdir, write=write, timeout_s=settings.run_timeout_s, run=run)
    worker_return = mandates.parse_worker_return(res.final_text)
    changed = workspace.changes(workdir)
    chk = verify.run_checks(checks, workdir) if not res.error else None
    failure = verify.attribute(res, worker_return, chk, write=write, changed=changed)
    if not write and changed:
        failure = "PERMISSION"
    execution, verification = verify.execution_status(res, worker_return), verify.verification_status(chk)
    passed = (failure is None and execution == "completed" and (worker_return or {}).get("STATUS") == "DONE"
              and verification == "passed")
    if failure or chk is not None:
        verify.record_evaluation(conn, run_id, "deterministic" if chk else "runtime", passed,
                                 evidence={"checks": chk, "changed_files": changed[:50], "mode": q["mode"]},
                                 failure_type=failure, counts_for_merit=passed or verify.counts_for_merit(failure, chk))
    cost = verify.cost_vector(res, prompt=prompt, verification_s=(chk or {}).get("seconds", 0.0), orchestration_ms=0)
    conn.execute("""UPDATE runs SET ended_at=?, status=?, exit_code=?, accepted=?, verified=?, failure_type=?, worker_return=?,
                    usage=?, cost=?, execution_status=?, verification_status=?, acceptance_source=?,
                    metadata=json_set(metadata, '$.artifacts', json(?)) WHERE run_id=?""",
                 (db.now(), "error" if res.error else ((worker_return or {}).get("STATUS") or "unparsed").lower(),
                  res.exit_code, int(passed) if (passed or failure) else None, int(chk is not None), failure,
                  db.dumps(worker_return), db.dumps(res.usage), db.dumps(cost), execution, verification,
                  "deterministic" if (passed or failure) else None, db.dumps(archive_raw(conn, settings, res)), run_id))
    conn.commit()
    ctxtel.observe(conn, run_id, res.usage, run_id=run_id)
    workspace.release(project, workdir)  # never applied
    change = champions.update(conn, src["bucket"])
    return finish("done" if not res.error else "failed", run_id, passed=passed, failure_type=failure, champion=change)


def _decomposed(conn, settings, out: Outcome, *, text, project, intent, fpd, agents, write, read_only, approve,
                explicit_checks, ollaya, embedder, run, base_ref, depth, lanes=None, retry_history=None) -> Outcome:
    """Plan with a read-only planner, run the atomic tasks as child intents in parallel wherever dependencies and
    touched files allow (each from the integrated branch so far), merge finished branches in topological order, then
    verify the integrated result with the Sovereign's own checks (ADR-018 phase 2)."""
    mission_id, task_id = out.mission_id, out.task_id
    planners, _ex = router.eligible(agents, fpd["risk"], False, conn=conn, bucket="planning")
    if not planners:
        return _block(conn, out, "no agent can plan read-only at this risk")
    planners, floor = manager.orchestrators(conn, planners)
    if floor.startswith("no "):
        out.degraded.append(floor)
    plan_fp = {**fpd, "bucket": "planning"}
    plan_task = db.new_id("tsk")  # the planner is measured in its own bucket, as a child of the root task
    conn.execute("""INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, fingerprint, created_at)
                    VALUES (?,?,?,?,?,?,?)""", (plan_task, mission_id, task_id, "planning", f"plan: {text}",
                                              db.dumps(plan_fp), db.now()))
    do = lambda busy: router.route(conn, plan_task, plan_fp, planners, busy=busy, enforce_policy=False)
    decision = lanes.route(conn, planners, do) if lanes else do(set())   # the planner occupies the job's slot
    planner = next(a for a in planners if a["agent_id"] == decision["selected_agent_id"])
    # the mission's context is compiled ONCE: lessons now (the planner reads them), skills/notes only once a plan is valid
    mctx = context.compile_context(conn, text=text, project=project, embedder=embedder, ollaya=ollaya,
                                   intent_id=intent["intent_id"], with_skills=False)
    out.degraded += mctx["degraded"]
    base = mandates.build_mandate(intent=intent, mission_id=mission_id, task_id=plan_task, fingerprint=fpd, write=False,
                                  verify_cmds=[], lessons=mctx["lessons"], timeout_s=settings.run_timeout_s,
                                  extra_inputs=[{"type": "retry", "text": _retry_text(retry_history) + _done_text(retry_history)}]
                                  if retry_history else [])
    trusted, errors = manager.atoms(explicit_checks), None
    attempt = fallbacks = 0
    while attempt < 2:   # a plan breaking the deterministic rules goes back once with the reasons (ADR-020)
        m = {**manager.planner_mandate(base, trusted, errors), "mandate_id": db.new_id("mdt")}
        conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                     (m["mandate_id"], plan_task, db.dumps(m), mandates.digest(m), db.now()))
        run_id = db.new_id("run")
        try:
            workdir = workspace.prepare(project, run_id, write=False, isolation=decision["isolation"], root=settings.worktrees,
                                        base=base_ref)
        except workspace.WorkspaceError as e:
            return _block(conn, out, f"workspace: {e}")
        conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                        workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                     (run_id, mission_id, plan_task, m["mandate_id"], planner["agent_id"], planner.get("model"),
                      planner.get("provider"), "primary", mandates.PROMPT_VERSION, str(workdir), db.now(), "running",
                      db.dumps({"routing_id": decision["routing_id"], "role": "planner"})))
        conn.commit()
        res = execute(planner, autocompact.render(conn, m), workdir, write=False, timeout_s=settings.run_timeout_s, run=run)
        wr = mandates.parse_worker_return(res.final_text)
        plan = manager.parse_plan(wr, trusted) if not res.error else None
        errors = manager.validate(plan, 1 if retry_history else 2) if plan else []
        conn.execute("""UPDATE runs SET ended_at=?, status=?, worker_return=?, usage=?, cost=?, execution_status=?,
                        verification_status='not_run', metadata=json_set(metadata, '$.artifacts', json(?)) WHERE run_id=?""",
                     (db.now(), "error" if res.error else (wr or {}).get("STATUS", "unparsed").lower(), db.dumps(wr),
                      db.dumps(res.usage), db.dumps(verify.cost_vector(res, prompt="", verification_s=0, orchestration_ms=0)),
                      verify.execution_status(res, wr), db.dumps(archive_raw(conn, settings, res)), run_id))
        ctxtel.observe(conn, run_id, res.usage, run_id=run_id)
        manager.judge_plan(conn, run_id, plan, wr, errors)
        if Path(workdir) != Path(project["path"]):
            workspace.release(project, workdir)
        if res.error and fallbacks < 3 and len(planners) > 1:   # provider failure (capacity, auth): another planner, not a rule retry
            fallbacks += 1
            planners = [x for x in planners if x["agent_id"] != planner["agent_id"]]
            db.record_event(conn, "decompose.planner_failed", {"run_id": run_id, "agent_id": planner["agent_id"],
                                                                "error": str(res.error)[:200]},
                            mission_id=mission_id, intent_id=intent["intent_id"])
            decision = lanes.route(conn, planners, do) if lanes else do(set())
            planner = next(x for x in planners if x["agent_id"] == decision["selected_agent_id"])
            continue
        attempt += 1
        if plan is None or not errors:
            break
        db.record_event(conn, "decompose.plan_rejected", {"run_id": run_id, "violations": errors[:12]},
                        mission_id=mission_id, intent_id=intent["intent_id"])
    out.agent_id, out.run_id = planner["agent_id"], run_id
    if plan is None or errors:
        why = res.error or ("plan breaks the decomposition rules twice: " + "; ".join(errors[:6]) if errors
                            else "no usable TASKS in the plan")
        states.transition(conn, mission_id, "FAILED", "planner returned no usable plan", run_id=run_id)
        out.state, out.failure_type, out.message = "FAILED", "DECOMPOSITION", why
        return out
    states.transition(conn, mission_id, "PLANNED", f"{len(plan)} atomic tasks",
                      plan=[{k: t[k] for k in ("key", "description", "deps", "bucket", "size", "files")} for t in plan])
    states.transition(conn, mission_id, "BUDGETED", f"parallel DAG within agent lanes, max {manager.MAX_TASKS} tasks")
    states.transition(conn, mission_id, "READY", decision["rationale"])
    states.transition(conn, mission_id, "RUNNING", "executing the plan")
    context.earn(conn, mctx, text=text, embedder=embedder, ollaya=ollaya, intent_id=intent["intent_id"])
    prior = list((retry_history or [{}])[-1].get("handoffs") or [])   # a resume: what earlier agents integrated, and why
    brief = {"ctx": mctx, "text": context.shared_block(text, plan, mctx, prior)}
    db.record_event(conn, "context.shared", {"tasks": len(plan), "tokens": plane.est_tokens(brief["text"]),
                                             "skills": [s["name"] for s in mctx["skills"]], "lessons": len(mctx["lessons"])},
                    mission_id=mission_id, intent_id=intent["intent_id"])
    ancestors, notes = manager._ancestors(plan), {}   # plan is topological
    for t in plan:
        conn.execute("""INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, acceptance, scope, created_at)
                        VALUES (?,?,?,?,?,?,?,?)""", (db.new_id("tsk"), mission_id, task_id, t["bucket"], t["description"],
                                                    db.dumps([t["check"]] if t["check"] else []), t["size"], db.now()))
    conn.commit()
    if lanes:
        lanes.release()   # the parent holds no executor slot while its own subtasks queue for the lanes (ADR-017)
    shared = lanes.lanes if lanes else lanesmod.Lanes()
    try:
        integ = workspace.prepare(project, f"{mission_id}-dag", write=True, isolation="worktree", root=settings.worktrees,
                                  base=base_ref)
    except workspace.WorkspaceError as e:
        return _block(conn, out, f"workspace: {e}")
    integ_branch = f"intentocracy/{mission_id}-dag"

    stop = threading.Event()   # set on the first failure: subtasks still queued for a lane are cancelled

    def sub(t, base, verify_cmds=None):   # one thread per subtask, each with its own sqlite connection (daemon pool pattern)
        tconn = db.connect(settings.db_path)
        lane = shared.job(db.new_id("job"), lambda: stop.is_set() or bool(lanes and lanes.cancelled()))
        try:
            bases[t["key"]] = base
            return run_intent(tconn, settings, manager.scoped_text(t), project["path"], allow_write=write, read_only=read_only,
                              approve=approve, verify_cmds=verify_cmds or ([t["check"]] if t["check"] else []), ollaya=ollaya,
                              embedder=embedder, run=run, base_ref=base, parent_intent_id=intent["intent_id"],
                              parent_mission_id=mission_id, depth=depth + 1, lanes=lane,
                              planned=manager.fingerprint(t, t["description"], write, fpd["risk"]),
                              shared={**brief, **context.for_task(mctx, t, plan),
                                      "handoffs": context.handoffs_for(t, plan, notes, ancestors)})
        finally:
            lane.release()
            tconn.close()

    order = {t["key"]: i for i, t in enumerate(plan)}
    merged, started, running, results, retried, failed, integrated = set(), set(), {}, {}, set(), None, False
    bases: dict[str, str] = {}
    with ThreadPoolExecutor(max_workers=len(plan)) as pool:
        while True:
            if failed is None:
                head = _git(integ, "rev-parse", "HEAD").stdout.strip()
                for t in manager.ready(plan, merged, list(running.values()), started):
                    started.add(t["key"])
                    running[pool.submit(sub, t, head)] = t
            if not running:
                break
            fin, _ = wait(running, return_when=FIRST_COMPLETED)
            for f in sorted(fin, key=lambda f: order[running[f]["key"]]):   # topological: deps merged before start
                t = running.pop(f)
                try:
                    o = f.result()
                    r = {"key": t["key"], "task": t["description"], "state": o.state, "agent": o.agent_id, "run": o.run_id}
                    why = None if o.state == "ARCHIVED" else f"{o.state}: {o.message or o.failure_type}"
                except Exception as e:   # transport/lane failure: the subtask failed, the scheduler does not crash
                    o, r, why = None, {"key": t["key"], "task": t["description"], "state": "FAILED"}, repr(e)[:200]
                results[t["key"]] = r
                if why and o is not None and _noop(o):
                    # nothing left to do (a verification-only task, or a sibling already did it) and its check passes:
                    # not a failure of the DAG; the integrated result is still verified with the Sovereign's checks
                    why, r["state"] = None, "NO_CHANGE"
                    db.record_event(conn, "decompose.noop", {"key": t["key"], "run_id": o.run_id},
                                    mission_id=mission_id, intent_id=intent["intent_id"])
                if not why and o.branch and (extra := manager.scope_violation(_changed(integ, bases[t["key"]], o.branch), t["files"])):
                    # an agent that touched files its task does not own breaks the plan's no-collision guarantee
                    why, r["state"] = f"SCOPE: changed files outside its task: {extra[:8]}", "SCOPE"
                    verify.record_evaluation(conn, o.run_id, "deterministic", False, evidence={"undeclared": extra, "owned": t["files"]},
                                             failure_type="MODEL", counts_for_merit=True, evaluator_id="scope-check")
                    db.record_event(conn, "decompose.scope_violation", {"key": t["key"], "files": extra[:20]},
                                    mission_id=mission_id, intent_id=intent["intent_id"], run_id=o.run_id)
                    o.evidence = _failure_evidence(o.run_id, o.agent_id, o.branch, "MODEL", "completed", "DONE", None, None,
                                                   [f"changed files its task does not own: {extra[:8]}"])
                if why or failed:
                    failed = failed or (t, why, o)
                    stop.set()
                    continue
                if o.branch:
                    with workspace._WT:   # merges move refs while sibling threads add worktrees
                        ok = _merge(integ, o.branch, f"intentocracy {mission_id}: {t['key']}")
                    if not ok and t["key"] in retried:
                        failed, r["state"] = (t, "MERGE_CONFLICT: still conflicts after a rerun on the integrated branch", None), "MERGE_CONFLICT"
                        stop.set()
                        continue
                    if not ok:   # once: rerun the task on top of what is integrated now
                        retried.add(t["key"])
                        # validated plans own disjoint files, so a conflict is a planning defect: the planner pays for it
                        verify.record_evaluation(conn, run_id, "deterministic", False, evidence={"merge_conflict": t["key"]},
                                                 failure_type="DECOMPOSITION", counts_for_merit=True, evaluator_id="merge-conflict")
                        db.record_event(conn, "decompose.merge_conflict", {"key": t["key"], "branch": o.branch},
                                        mission_id=mission_id, intent_id=intent["intent_id"])
                        running[pool.submit(sub, t, _git(integ, "rev-parse", "HEAD").stdout.strip())] = t
                        continue
                    integrated = True
                merged.add(t["key"])
                notes[t["key"]] = context.handoff(conn, t["key"], o.run_id)
    results = [results[t["key"]] for t in plan if t["key"] in results]
    branch = integ_branch if integrated else None
    if failed:
        workspace.release(project, integ)
        t, why, o = failed
        states.transition(conn, mission_id, "FAILED", f"task {t['key']} ended {why.split(':')[0]}")
        out.state, out.message = "FAILED", f"task {t['key']} ({order[t['key']] + 1}/{len(plan)}) ended {why}"
        out.result, out.branch = db.dumps(results), branch
        if o is not None and o.evidence:   # attributable: the Steward re-plans the rest on top of what is integrated
            out.accepted = False
            out.evidence = {**o.evidence, "branch": branch, "resume": True,
                            "unmet": [f"subtask {t['key']} ({t['description'][:120]}) failed"] + o.evidence["unmet"],
                            "integrated": [x["description"][:160] for x in plan if x["key"] in merged],
                            "handoffs": prior + [notes[x["key"]] for x in plan if notes.get(x["key"])]}
        return out
    states.transition(conn, mission_id, "VERIFYING", "integrated result")
    # the Sovereign's own acceptance criteria, on the integrated branch
    final = verify.run_checks(explicit_checks, integ) if explicit_checks else None
    head = _git(integ, "rev-parse", "HEAD").stdout.strip()
    workspace.release(project, integ)
    if final is not None and not final["passed"]:
        verify.record_evaluation(conn, run_id, "deterministic", False, evidence={"integration": final},
                                 failure_type="DECOMPOSITION", counts_for_merit=True, evaluator_id="integration-checks")
        # every part passed its own check: one targeted repair on the integrated head, not a whole re-plan (ADR-020)
        failing = "\n".join(f"- `{x['cmd']}` exit {x['exit_code']}: {x['tail'][-400:]}" for x in final["results"] if x["exit_code"] != 0)
        db.record_event(conn, "decompose.repair", {"failing": [x["cmd"] for x in final["results"] if x["exit_code"] != 0]},
                        mission_id=mission_id, intent_id=intent["intent_id"])
        fix = sub({"key": "repair", "files": [], "description": (
            f"The parts of this task were each implemented and merged, but the integrated result fails its acceptance "
            f"checks. Make the smallest change that makes them pass, without rewriting the parts.\nTask: {text[:1500]}\n"
            f"Failing checks:\n{failing}"), "check": None, "bucket": None, "size": "S"}, head, verify_cmds=explicit_checks)
        results.append({"key": "repair", "task": "repair the integrated result", "state": fix.state, "agent": fix.agent_id,
                        "run": fix.run_id})
        if fix.state == "ARCHIVED" and fix.branch:
            branch, final = fix.branch, None
    if final is not None and not final["passed"]:
        states.transition(conn, mission_id, "FAILED", "integrated result fails the Sovereign's checks")
        out.state, out.failure_type = "FAILED", "DECOMPOSITION"
    else:
        for st in ("ACCEPTED", "LEARNING", "ARCHIVED"):
            states.transition(conn, mission_id, st, run_id=run_id)
        out.state, out.accepted = "ARCHIVED", True
    out.rationale = f"decomposed into {len(plan)} tasks by {decision['rationale']}"
    out.result, out.branch = db.dumps(results), branch
    return out


def _noop(o: Outcome) -> bool:
    e = o.evidence or {}
    return o.failure_type == "VERIFICATION" and e.get("changed") == 0 and not e.get("checks") and e.get("execution") == "completed"


def _changed(wd, base: str, branch: str) -> list[str]:
    return [p for p in _git(wd, "diff", "--name-only", f"{base}...{branch}").stdout.splitlines() if p]


def _git(wd, *args) -> subprocess.CompletedProcess:
    return workspace._git(*args, cwd=wd)   # the pointer-checked path: wd is a worktree an agent could write


def _merge(wd, branch: str, message: str) -> bool:
    r = _git(wd, "-c", "user.name=Intentocracy", "-c", "user.email=intentocracy@localhost", "merge", "--no-ff", "-q",
             "-m", message, branch)
    if r.returncode:
        _git(wd, "merge", "--abort")
    return r.returncode == 0
