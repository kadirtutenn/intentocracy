"""One benchmark run through the real pipeline: mandate, detached worktree, usage parsing, hidden check as the verdict.
Moved here from intentocracy.benchmarks when the Night Ministry was removed; run.py fills BENCHMARKS and patches
`execute` and `fixture_repo`. Never applied to the fixture, and nothing in the daemon calls it."""
import subprocess

from intentocracy import autocompact, db, mandate as mandates, registry, states, verify, workspace
from intentocracy.adapters import execute
from intentocracy.orchestrator import archive_raw

BENCHMARKS: dict[str, dict] = {}   # id -> bucket, question, check (hidden verdict), shown (what the worker may run)


def fixture_repo(home):
    raise NotImplementedError("set by run.py per task")


def run(conn, settings, agent_id: str, bench_id: str, run=subprocess.run) -> dict:
    bench = BENCHMARKS[bench_id]
    agent = next((a for a in registry.healthy_agents(conn) if a["agent_id"] == agent_id), None)
    if agent is None:
        return {"benchmark": bench_id, "status": "skipped", "reason": "agent unhealthy"}
    repo = fixture_repo(settings.home)
    t = db.now()
    iid, mid, tid, rid = db.new_id("int"), db.new_id("mis"), db.new_id("tsk"), db.new_id("run")
    text = f"[benchmark {bench_id}] {bench['question']}"
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)",
                 (iid, text, bench["question"], "low", t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)",
                 (mid, iid, "NEW", t, t))
    fp = {"bucket": bench["bucket"], "risk": "low", "needs_repository": True, "mutates": True}
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?)",
                 (tid, mid, bench["bucket"], bench["question"], db.dumps(fp), t))
    for s in ("CLASSIFIED", "PLANNED", "BUDGETED", "READY"):
        states.transition(conn, mid, s, "discrim benchmark")
    intent = {"intent_id": iid, "desired_outcome": bench["question"], "success_criteria": [bench["question"]],
              "constraints": []}
    m = mandates.build_mandate(intent=intent, mission_id=mid, task_id=tid, fingerprint=fp, write=True,
                               verify_cmds=[bench["shown"]],   # the verdict check stays hidden
                               lessons=[], timeout_s=settings.run_timeout_s)
    conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)",
                 (m["mandate_id"], tid, db.dumps(m), mandates.digest(m), db.now()))
    project = {"path": str(repo), "git_sha": "fixture", "is_git": True}
    workdir = workspace.prepare(project, rid, write=True, isolation="worktree", root=settings.worktrees, branch=False)
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, mandate_id, agent_id, model, provider, mode, prompt_version,
                    workdir, started_at, status, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                 (rid, mid, tid, m["mandate_id"], agent_id, agent.get("model"), agent.get("provider"), "replay",
                  mandates.PROMPT_VERSION, str(workdir), db.now(), "running", db.dumps({"benchmark": bench_id})))
    states.transition(conn, mid, "RUNNING", agent_id, run_id=rid)
    res = execute(agent, autocompact.render(conn, m), workdir, write=True, timeout_s=settings.run_timeout_s, run=run)
    states.transition(conn, mid, "VERIFYING", run_id=rid)
    wr = mandates.parse_worker_return(res.final_text)
    changed = workspace.changes(workdir)
    checks = verify.run_checks([bench["check"]], workdir, timeout_s=60) if not res.error else None
    failure = verify.attribute(res, wr, checks, write=True, changed=changed, authoritative=True,
                               require_change=True)
    passed = failure is None and checks["passed"]
    if not passed and failure is None:
        failure = "MODEL"
    verify.record_evaluation(conn, rid, "deterministic", passed, evidence={"benchmark": bench_id, "result": (wr or {}).get("RESULT"), "checks": checks,
                                                                          "changed_files": list(changed)[:20]},
                             failure_type=None if passed else failure, counts_for_merit=passed or failure in verify.MERIT_FAILURES,
                             evaluator_id="benchmark-check")
    cost = verify.cost_vector(res, prompt="", verification_s=0.0, orchestration_ms=0)
    conn.execute("""UPDATE runs SET ended_at=?, status=?, accepted=?, verified=1, failure_type=?, worker_return=?, usage=?,
                    cost=?, execution_status=?, verification_status=?, acceptance_source=?,
                    metadata=json_set(metadata, '$.artifacts', json(?)) WHERE run_id=?""",
                 (db.now(), "error" if res.error else (wr or {}).get("STATUS", "unparsed").lower(), int(passed),
                  None if passed else failure, db.dumps(wr), db.dumps(res.usage), db.dumps(cost),
                  verify.execution_status(res, wr), verify.verification_status(checks),
                  "deterministic", db.dumps(archive_raw(conn, settings, res)), rid))
    conn.commit()
    workspace.release(project, workdir)
    if passed:
        for s in ("ACCEPTED", "LEARNING", "ARCHIVED"):
            states.transition(conn, mid, s, run_id=rid)
    else:
        states.transition(conn, mid, "FAILED", failure or "wrong answer", run_id=rid)
    return {"benchmark": bench_id, "agent_id": agent_id, "run_id": rid, "passed": passed, "failure_type": failure}
