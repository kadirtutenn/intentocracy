"""Progressive swarm for genuinely frontier problems: scale promising branches, not agent counts.

seed diverse hypotheses (small budgets) -> score (Ollaya frontier-gate + evidence density) -> prune duplicates and
dead ends -> expand the best branch -> deterministic synthesis packet -> independent verification (checks or the Sovereign).
Enabled only after empirical single-agent routing is reliable."""
import subprocess
from pathlib import Path

from . import autocompact, db, mandate as mandates, memory, router, verify
from .adapters import execute
from .ollaya import OllayaUnavailable, consult

SEEDS = 3
MAX_AGENTS = 5             # seeds + expansions
MAX_DEPTH = 2              # seed round + one expansion round
SEED_TIMEOUT_S = 300
DEFAULT_TOKEN_BUDGET = 400_000
UNKNOWN_USAGE_ESTIMATE = 100_000
READY_MIN_RUNS = 10
READY_MIN_ACCEPT = 0.7
KEEP = {"promising", "novel", "needs_more_compute"}
BRANCH_FIELDS = ["HYPOTHESIS"]


def readiness(conn) -> str | None:
    """None when single-agent empirical routing is reliable enough to justify Agent Tax; else the reason."""
    rows = conn.execute("""SELECT r.accepted FROM runs r JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
                           WHERE r.mode='primary' AND r.verified=1 AND r.accepted IS NOT NULL AND rd.exploration=0""").fetchall()
    if len(rows) < READY_MIN_RUNS:
        return f"only {len(rows)} verified exploitation runs (< {READY_MIN_RUNS})"
    rate = sum(r[0] for r in rows) / len(rows)
    if rate < READY_MIN_ACCEPT:
        return f"exploitation acceptance {rate:.2f} < {READY_MIN_ACCEPT}"
    measured = conn.execute("""SELECT count(*) FROM (SELECT r.agent_id FROM evaluations e JOIN runs r ON r.run_id=e.run_id
                               WHERE e.counts_for_merit=1 GROUP BY r.agent_id HAVING count(*) >= ?)""",
                            (router.MIN_SAMPLES,)).fetchone()[0]
    if measured < 2:
        return f"only {measured} agents with >= {router.MIN_SAMPLES} verified samples"
    return None


def frontier(conn, client, text: str, fp: dict, requested: bool, intent_id=None) -> tuple[bool, str]:
    """Swarm only for frontier work: the Sovereign asked, or hard + spawn-controller confidently says yes."""
    if requested:
        return True, "requested by the Sovereign"
    if fp.get("complexity", 0) < 3 or client is None:
        return False, "not a frontier task"
    try:
        d = consult(conn, client, "spawn-controller", text, intent_id=intent_id)
    except OllayaUnavailable:
        return False, "spawn-controller unavailable"
    yes, conf = d["spawn"]
    return (yes and conf >= 0.6), f"spawn-controller {'yes' if yes else 'no'} ({conf:.2f})"


def _diverse(agents: list[dict], k: int) -> list[dict]:
    """Different runtimes first (diversity of hypotheses), cheapest tier within each, never frontier tier."""
    pool = sorted([a for a in agents if "read" in a["enforces"] and (a["metadata"] or {}).get("tier", 2) < router.FRONTIER_TIER],
                  key=lambda a: ((a["metadata"] or {}).get("tier", 2), a["agent_id"]))
    picked, seen = [], set()
    for a in pool:
        if a["adapter"] not in seen:
            picked.append(a)
            seen.add(a["adapter"])
    picked += [a for a in pool if a not in picked]
    return picked[:k]


def _branch(conn, settings, *, mission_id, parent_task, intent, fp, agent, text, project, run, depth, idx, budget):
    tid, rid = db.new_id("tsk"), db.new_id("run")
    desc = text if depth == 0 else f"Develop and test this hypothesis further: {text}"
    conn.execute("""INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, fingerprint, created_at)
                    VALUES (?,?,?,?,?,?,?)""", (tid, mission_id, parent_task, fp["bucket"], desc, db.dumps(fp), db.now()))
    m = mandates.build_mandate(intent={**intent, "desired_outcome": desc}, mission_id=mission_id, task_id=tid, fingerprint=fp,
                               write=False, verify_cmds=[], lessons=[], timeout_s=budget)
    m["constraints"].append("Propose ONE concrete hypothesis or approach, with checkable evidence; say so if it is a dead end")
    m["return_contract"]["fields"] = mandates.RETURN_FIELDS + BRANCH_FIELDS
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 (m["mandate_id"], tid, db.dumps(m), mandates.digest(m), db.now()))
    rte = db.new_id("rte")
    conn.execute("""INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, fingerprint, candidates,
                    rationale, policy_version, created_at) VALUES (?,?,?,?,?,?,?,?,?)""",
                 (rte, tid, agent["agent_id"], 0, db.dumps(fp), "[]",
                  f"{agent['agent_id']}: swarm {'seed' if depth == 0 else 'expansion'} {idx} (runtime diversity, depth {depth})",
                  "swarm/1", db.now()))
    workdir = Path(project["path"])
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                    workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                 (rid, mission_id, tid, m["mandate_id"], agent["agent_id"], agent.get("model"), agent.get("provider"),
                  "primary", mandates.PROMPT_VERSION, str(workdir), db.now(), "running",
                  db.dumps({"routing_id": rte, "swarm": {"depth": depth, "index": idx}})))
    conn.commit()
    res = execute(agent, autocompact.render(conn, m), workdir, write=False, timeout_s=budget, run=run)
    wr = mandates.parse_worker_return(res.final_text)
    failure = verify.attribute(res, wr, None)
    cost = verify.cost_vector(res, prompt="", verification_s=0.0, orchestration_ms=0)
    from .orchestrator import archive_raw
    conn.execute("""UPDATE runs SET ended_at=?, status=?, failure_type=?, worker_return=?, usage=?, cost=?,
                    execution_status=?, verification_status='not_run', metadata=json_set(metadata, '$.artifacts', json(?))
                    WHERE run_id=?""",
                 (db.now(), "error" if res.error else (wr or {}).get("STATUS", "unparsed").lower(), failure, db.dumps(wr),
                  db.dumps(res.usage), db.dumps(cost), verify.execution_status(res, wr),
                  db.dumps(archive_raw(conn, settings, res)), rid))
    conn.commit()
    return {"task_id": tid, "run_id": rid, "agent_id": agent["agent_id"], "return": wr, "failure": failure,
            # unknown usage is budgeted pessimistically, never as free
            "tokens": cost.get("total_tokens") if cost.get("total_tokens") is not None else UNKNOWN_USAGE_ESTIMATE,
            "output_chars": len(res.final_text or "")}


def _score(conn, client, text: str, b: dict, others: list[dict], intent_id) -> None:
    wr = b["return"] or {}
    evidence = [e for e in (wr.get("EVIDENCE") or []) if str(e).strip()]
    b["evidence_density"] = round(len(evidence) / max(1, b["output_chars"] / 1000), 3)
    if b["failure"] or not wr:
        b["verdict"] = "dead_end"
        return
    if wr.get("STATUS") in verify.HONEST_UNCERTAINTY:
        b["verdict"] = "needs_more_compute"
        return
    hyp = str(wr.get("HYPOTHESIS") or wr.get("RESULT") or "")
    prior = " | ".join(str((o["return"] or {}).get("HYPOTHESIS") or (o["return"] or {}).get("RESULT"))[:200]
                       for o in others if o is not b and o["return"])
    state = f"Problem: {text}\nBranch hypothesis: {hyp[:600]}\nEvidence items: {len(evidence)}\nOther branches: {prior[:800]}"
    try:
        verdict, _conf = consult(conn, client, "frontier-gate", state, intent_id=intent_id)["branch"] if client else (None, 0)
    except OllayaUnavailable:
        verdict = None
    if verdict is None:  # deterministic fallback: evidence decides
        verdict = "promising" if evidence else "needs_more_compute"
    if verdict == "duplicate" and not any(o.get("verdict") in KEEP for o in others if o is not b):
        verdict = "promising"  # the first of a set of duplicates is still the idea
    b["verdict"] = verdict


def run(conn, settings, *, text: str, project: dict, intent: dict, fp: dict, mission_id: str, root_task: str,
        candidates: list[dict], ollaya=None, run=subprocess.run, intent_id=None, lanes=None) -> dict:
    """`candidates` are the spine's eligible agents (grants, unfiltered lane, open circuits already applied)."""
    budget_tokens = db.get_config(conn, "swarm.max_tokens", DEFAULT_TOKEN_BUDGET)
    agents = _diverse(candidates, SEEDS)
    if len(agents) < 2:
        return {"state": "skipped", "reason": "fewer than two diverse read-enforcing agents"}
    spent, branches = 0, []
    for i, a in enumerate(agents):
        if spent >= budget_tokens or len(branches) >= MAX_AGENTS:
            break
        if lanes:   # branches run one at a time: the job's single slot moves to each branch's agent
            lanes.route(conn, [a], lambda busy, a=a: {"selected_agent_id": a["agent_id"]})
        b = _branch(conn, settings, mission_id=mission_id, parent_task=root_task, intent=intent, fp=fp, agent=a, text=text,
                    project=project, run=run, depth=0, idx=i, budget=SEED_TIMEOUT_S)
        spent += b["tokens"]
        branches.append(b)
    for b in branches:
        _score(conn, ollaya, text, b, branches, intent_id)
    kept = sorted([b for b in branches if b["verdict"] in KEEP], key=lambda b: (b["verdict"] != "promising",
                                                                                 -b["evidence_density"]))
    expansions = []
    if kept and spent < budget_tokens and len(branches) < MAX_AGENTS and MAX_DEPTH > 1:
        best = kept[0]
        agent = next(a for a in agents if a["agent_id"] == best["agent_id"])
        if lanes:
            lanes.route(conn, [agent], lambda busy: {"selected_agent_id": agent["agent_id"]})
        hyp = str((best["return"] or {}).get("HYPOTHESIS") or (best["return"] or {}).get("RESULT"))
        e = _branch(conn, settings, mission_id=mission_id, parent_task=best["task_id"], intent=intent, fp=fp, agent=agent,
                    text=f"{text}\nHypothesis: {hyp[:800]}", project=project, run=run, depth=1, idx=0,
                    budget=settings.run_timeout_s)
        spent += e["tokens"]
        _score(conn, ollaya, text, e, branches, intent_id)
        expansions.append(e)
    allb = branches + expansions
    packet = {
        "useful_findings": [str((b["return"] or {}).get("RESULT"))[:500] for b in allb if b.get("verdict") in KEEP],
        "rejected_paths": [{"agent": b["agent_id"], "verdict": b["verdict"],
                            "hypothesis": str((b["return"] or {}).get("HYPOTHESIS") or (b["return"] or {}).get("RESULT"))[:200]}
                           for b in allb if b.get("verdict") not in KEEP],
        "open_questions": [q for b in allb for q in ((b["return"] or {}).get("RISKS") or [])][:8],
        "recommended_branches": [b["run_id"] for b in kept[:2]],
        "artifact_refs": [r for b in allb for r in ((b["return"] or {}).get("ARTIFACT_REFS") or [])][:10],
        "tokens_spent": spent, "agents_used": len(allb), "budget_tokens": budget_tokens,
    }
    packet["artifact"] = memory.store_artifact(conn, settings.home, db.dumps(packet), media_type="application/json",
                                               summary=f"swarm synthesis for {mission_id}")
    db.record_event(conn, "swarm.synthesis", {"agents": len(allb), "kept": len(kept), "tokens": spent}, mission_id=mission_id)
    return {"state": "synthesized", "packet": packet, "branches": allb}
