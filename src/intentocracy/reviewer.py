"""Bounded verification escalation for work no deterministic check covers. The Sovereign is the last resort, not the
default: grounded evidence (deterministic) -> one independent read-only review by a different agent -> only then a gate.
A model's verdict is evidence for medium risk; it never accepts high/critical work and never counts for merit."""
import re
import subprocess
from pathlib import Path

from . import autocompact, db, mandate as mandates, outindex, router, verify, workspace
from .adapters import execute

REF = re.compile(r"^\s*`?([\w./@+-]+\.\w+)(?::(\d+)(?:-\d+)?)?")


def grounded(worker_return: dict | None, workdir) -> tuple[bool, list[str]]:
    """Deterministic: every cited path[:line] exists inside the workspace (and the line is inside the file)."""
    wr, root = worker_return or {}, Path(workdir).resolve()
    cited, bad = 0, []
    for ref in [str(x) for x in (wr.get("EVIDENCE") or []) + (wr.get("ARTIFACT_REFS") or [])]:
        m = REF.match(ref)
        if not m:
            continue
        cited += 1
        f = (root / m.group(1)).resolve()
        try:
            ok = f.is_relative_to(root) and f.is_file() and (
                not m.group(2) or int(m.group(2)) <= sum(1 for _ in f.open(errors="ignore")))
        except OSError:
            ok = False
        if not ok:
            bad.append(ref)
    return (cited > 0 and not bad), (bad or ([] if cited else ["no file:line references cited"]))


def review(conn, settings, **kw) -> dict | None:
    """One review; when the reviewer itself fails (infrastructure, no verdict), a different eligible one tries once more."""
    tried: set[str] = set()
    for attempt in (1, 2):
        rv = _review_once(conn, settings, tried=tried, **kw)
        if rv is not None or len(tried) < attempt:   # a verdict, or no reviewer was even run: nothing to retry
            return rv
    return None


def _review_once(conn, settings, *, tried, executor, agents, project, intent, text, fpd, mission_id, task_id, worker_return, workdir,
           changed, run=subprocess.run, lanes=None) -> dict | None:
    """One independent read-only review by a different eligible agent, routed like any other work. Returns
    {accepted, agent_id, run_id, reason}, or None when no independent reviewer could give a usable verdict."""
    cands, _ = router.eligible([a for a in agents if a["agent_id"] != executor["agent_id"]], fpd["risk"], False)
    # independence: another variant of the executor's own model is not a second opinion; used only if nothing else is
    model = lambda a: a["agent_id"].rsplit("@", 1)[-1]
    cands = [c for c in cands if model(c) != model(executor)] or cands
    if fpd["risk"] != "high" and fpd.get("complexity", 2) <= 1:   # a check on trivial work must not cost more than the work itself
        cands = [c for c in cands if (c.get("metadata") or {}).get("tier", 2) <= max((executor.get("metadata") or {}).get("tier", 2), 1)] or cands
    cands = [c for c in cands if c["agent_id"] not in tried] or ([] if tried else cands)
    if not cands:
        return None
    vfp, vtask = {**fpd, "bucket": "verification"}, db.new_id("tsk")
    conn.execute("""INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, fingerprint, created_at)
                    VALUES (?,?,?,?,?,?,?)""", (vtask, mission_id, task_id, "verification", f"review: {text}", db.dumps(vfp), db.now()))
    do = lambda busy: router.route(conn, vtask, vfp, cands, busy=busy, enforce_policy=False)
    decision = lanes.route(conn, cands, do) if lanes else do(set())   # the job's slot moves from executor to reviewer
    reviewer = next(a for a in cands if a["agent_id"] == decision["selected_agent_id"])
    tried.add(reviewer["agent_id"])
    diff = ""
    if changed:
        diff = outindex.excerpt(workspace._git("diff", "HEAD", cwd=workdir).stdout, text, 6000)   # was [:6000]: the tail files were silently unseen
    wr = worker_return or {}
    material = (f"MISSION: {text}\nWORKER RESULT: {str(wr.get('RESULT'))[:800]}\nWORKER EVIDENCE: {wr.get('EVIDENCE')}\n"
                f"CHANGED FILES: {changed[:30]}\n" + (f"DIFF:\n{diff}\n" if diff else "")
                + "Reply STATUS DONE with RESULT beginning 'ACCEPT:' if the mission is satisfied, or 'REJECT:' followed by "
                  "the concrete gap. Reply STATUS INSUFFICIENT_EVIDENCE if you cannot tell.")
    vint = {**intent, "desired_outcome": f"Independently review whether this mission was accomplished: {text}",
            "success_criteria": ["RESULT starts with ACCEPT or REJECT and gives the reason"]}
    m = mandates.build_mandate(intent=vint, mission_id=mission_id, task_id=vtask, fingerprint=fpd, write=False,
                               verify_cmds=[], lessons=[], timeout_s=settings.run_timeout_s,
                               extra_inputs=[{"type": "review", "text": material}])
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 (m["mandate_id"], vtask, db.dumps(m), mandates.digest(m), db.now()))
    rid = db.new_id("run")
    try:
        wd = workspace.prepare(project, rid, write=False, isolation=decision["isolation"], root=settings.worktrees, branch=False)
    except workspace.WorkspaceError:
        return None
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                    workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                 (rid, mission_id, vtask, m["mandate_id"], reviewer["agent_id"], reviewer.get("model"),
                  reviewer.get("provider"), "verification", mandates.PROMPT_VERSION, str(wd), db.now(), "running",
                  db.dumps({"routing_id": decision["routing_id"], "role": "independent_reviewer"})))
    conn.commit()
    prompt = autocompact.render(conn, m)
    res = execute(reviewer, prompt, wd, write=False, timeout_s=settings.run_timeout_s, run=run)
    out = mandates.parse_worker_return(res.final_text)
    verdict = str((out or {}).get("RESULT") or "").strip().upper()
    ok = not res.error and (out or {}).get("STATUS") == "DONE" and verdict.startswith(("ACCEPT", "REJECT"))
    conn.execute("""UPDATE runs SET ended_at=?, status=?, worker_return=?, usage=?, cost=?, execution_status=?,
                    verification_status='not_run', failure_type=? WHERE run_id=?""",
                 (db.now(), "error" if res.error else (((out or {}).get("STATUS")) or "unparsed").lower(), db.dumps(out),
                  db.dumps(res.usage), db.dumps(verify.cost_vector(res, prompt=prompt, verification_s=0, orchestration_ms=0)),
                  verify.execution_status(res, out), None if ok else verify.attribute(res, out, None, write=False), rid))
    conn.commit()
    workspace.release(project, wd)
    if not ok:  # reviewer infrastructure failure or no verdict: never held against the executor
        return None
    return {"accepted": verdict.startswith("ACCEPT"), "agent_id": reviewer["agent_id"], "run_id": rid,
            "reason": str(out.get("RESULT"))[:400]}
