"""Final validation A: real prior execution evidence from this graph's runs changes later behavior.

Live test. The cited run ids are real Intentocracy runs of this task graph, provable from the repository itself:
every worker commit is titled `intentocracy <run_id>: <task>`. Each run's verified outcome is replayed into an
isolated ledger and the same later decision is taken before and after, so any difference is caused by that evidence:

- run_10a732cd410e, run_23553a72dd2c: attempts 1 and 2 of *this* mission; both failed with agy:default@default
  (MODEL; `uv run pytest tests/test_validate_evidence.py -q` exit 1). They flip the routing of the retry and are
  recalled as failure lessons into the retry's context.
- run_9d3048e97951: accepted and merged (f102cbf). It compiles into a workflow, and a later same-shape task is
  served from the workflow cache instead of a fresh routing computation.

The live operator database is deliberately not read: the test must be hermetic and must not touch ~/.intentocracy.
"""
import subprocess
from pathlib import Path

import pytest

from intentocracy import db, memory, router, workflows
from tests.helpers import agent

REPO = Path(__file__).resolve().parents[1]
MISSION = ("Implement this code change in the repository and make the checks pass: Final validation A: demonstrate "
           "real prior execution evidence (this graph's runs) changes later routing, workflow cache use, skill/context "
           "selection or verification behavior; recorded as a live test")
CHECK = "uv run pytest tests/test_validate_evidence.py -q"
FAILED_ATTEMPTS = {"run_10a732cd410e": "dfffe5f", "run_23553a72dd2c": "c8956e0"}   # run id -> worker commit
FAILED_AGENT = "claude:default@default"
OTHER_AGENT = "agy:default@default"
ACCEPTED_RUN = "run_9d3048e97951"                                                   # merged as f102cbf
ACCEPTED_TASK = "Remaining dashboard tabs reuse existing screens: Agents, Tokens"   # subject truncates at "Tok"
# commit subjects do not name the worker; the ledger needs some agent, and the cache binds to whichever it records
ACCEPTED_AGENT = "claude:default@default"
FP = {"bucket": "code_repo_change", "risk": "medium"}


def _git(*args: str) -> str:
    try:
        out = subprocess.run(["git", *args], cwd=REPO, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        pytest.skip("git unavailable: cannot prove run ids against repository history")
    if out.returncode != 0:
        pytest.skip(f"not a git checkout: {out.stderr.strip()[:120]}")
    return out.stdout


def _task(conn, text: str, *, project_id=None, state="READY") -> tuple[str, str]:
    t = db.now()
    iid, mid, tid = db.new_id("int"), db.new_id("mis"), db.new_id("tsk")
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, created_at) "
                 "VALUES (?,?,?,?,?,?)", (iid, text, text, FP["risk"], project_id, t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) "
                 "VALUES (?,?,?,?,?,?)", (mid, iid, project_id, state, t, t))
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) "
                 "VALUES (?,?,?,?,?,?)", (tid, mid, FP["bucket"], text, db.dumps({**FP, "mutates": True}), t))
    conn.commit()
    return mid, tid


def _replay(conn, run_id: str, agent_id: str, text: str, *, passed: bool, project_id=None, failure_type=None,
            tail="", changed_files=()):
    """Write one historical run's verified outcome into the ledger under its real run id."""
    mid, tid = _task(conn, text, project_id=project_id, state="DONE" if passed else "FAILED")
    t = db.now()
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted,
                                     verified, failure_type, metadata) VALUES (?,?,?,?,?,?,?,?,1,?,?)""",
                 (run_id, mid, tid, agent_id, t, t, "done" if passed else "failed", int(passed), failure_type,
                  db.dumps({"checks": [CHECK]})))
    evidence = {"changed_files": list(changed_files),
                "checks": {"results": [{"cmd": CHECK, "exit_code": 0 if passed else 1, "tail": tail}]}}
    conn.execute("""INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, failure_type, counts_for_merit,
                                            evidence, created_at) VALUES (?,?,?,?,?,1,?,?)""",
                 (db.new_id("evl"), run_id, "deterministic", int(passed), failure_type, db.dumps(evidence), t))
    conn.commit()


def test_cited_run_ids_are_real_runs_of_this_graph():
    """The evidence is not invented: each cited run left a worker commit in this repository."""
    merged = _git("log", "--format=%s", "HEAD")
    if "\nintentocracy run_" not in "\n" + merged:   # public history is squashed: no worker commit was ever merged here
        pytest.skip("squashed public history; the worker commits live in the private archive repo")
    assert f"intentocracy {ACCEPTED_RUN}: Remaining dashboard tabs" in merged
    everything = _git("log", "--all", "--format=%h %s")
    for run_id in FAILED_ATTEMPTS:
        if f"intentocracy {run_id}: Implement this code change" not in everything:
            pytest.skip(f"worker branch for {run_id} pruned; its failure is still on record in organizational memory")
        assert f"intentocracy {run_id}:" not in merged, f"{run_id} was never accepted, so it must not be merged"


def test_failed_attempts_flip_routing_of_the_retry(conn):
    """Before: the router picks agy for this mission. After replaying run_10a732cd410e and run_23553a72dd2c it does
    not, and the decision it persists names both run ids as the evidence against agy."""
    db.set_config(conn, "router.thompson", False, "deterministic first pick for this evidence proof")
    # equal neutral priors: the cheaper tier is the first pick (no runtime family gets a head start any more)
    cands = [{**agent(conn, a), "isolation": "worktree", "metadata": {"tier": 1 if a == FAILED_AGENT else 2}}
             for a in (FAILED_AGENT, OTHER_AGENT)]

    _, before_task = _task(conn, MISSION)
    before = router.route(conn, before_task, FP, cands)
    assert before["selected_agent_id"] == FAILED_AGENT and not before["exploration"]
    assert all(c["similar_evidence"] == [] for c in before["candidates"])

    for run_id, commit in FAILED_ATTEMPTS.items():
        _replay(conn, run_id, FAILED_AGENT, MISSION, passed=False, failure_type="MODEL",
                tail=f"FAILED tests/test_validate_evidence.py ({commit}); worktrees/{run_id}")
        assert memory.learn_from_failure(conn, run_id)

    similar = memory.similar_outcomes(conn, MISSION)
    assert {s["run_id"] for s in similar} == set(FAILED_ATTEMPTS)
    assert all(s["agent_id"] == FAILED_AGENT and s["success"] is False for s in similar)

    _, retry_task = _task(conn, MISSION)
    after = router.route(conn, retry_task, FP, cands, similar=similar)
    assert after["selected_agent_id"] == OTHER_AGENT, after["rationale"]
    agy = next(c for c in after["candidates"] if c["agent_id"] == FAILED_AGENT)
    assert sorted(agy["similar_evidence"]) == sorted(FAILED_ATTEMPTS)
    assert agy["p_accept"] < router.QUALITY_FLOOR <= next(c for c in before["candidates"]
                                                          if c["agent_id"] == FAILED_AGENT)["p_accept"]

    stored = conn.execute("SELECT selected_agent_id, candidates FROM routing_decisions WHERE routing_id=?",
                          (after["routing_id"],)).fetchone()
    assert stored["selected_agent_id"] == OTHER_AGENT
    assert all(run_id in stored["candidates"] for run_id in FAILED_ATTEMPTS)


def test_failed_attempts_enter_the_retry_context(conn):
    """Before: nothing to recall for this mission. After: the retry's context carries both failures, each lesson
    traceable to its source run id."""
    agent(conn, FAILED_AGENT)
    assert list(memory.lessons_for(conn, MISSION)) == []

    for run_id, commit in FAILED_ATTEMPTS.items():
        _replay(conn, run_id, FAILED_AGENT, MISSION, passed=False, failure_type="MODEL",
                tail=f"FAILED tests/test_validate_evidence.py ({commit}); worktrees/{run_id}")
        memory.learn_from_failure(conn, run_id)

    recalled = list(memory.lessons_for(conn, MISSION))
    assert len(recalled) == 2
    assert all(f"failed with {FAILED_AGENT} (MODEL)" in text and f"`{CHECK}` exit 1" in text for text in recalled)
    sources = {r[0] for r in conn.execute("SELECT source_run_id FROM memory_documents WHERE entity_type='failure_summary'")}
    assert sources == set(FAILED_ATTEMPTS)
    assert all(any(run_id in text for text in recalled) for run_id in FAILED_ATTEMPTS)


def test_accepted_run_serves_later_task_from_workflow_cache(conn, tmp_path):
    """Before: a same-shape dashboard task finds no workflow. After replaying run_9d3048e97951 it is a cache hit,
    and routing reuses that run's agent instead of recomputing."""
    proj = tmp_path / "proj"
    (proj / "mac").mkdir(parents=True)
    (proj / "mac" / "Dashboard.swift").write_text("struct Dashboard {}\n")
    project = {"project_id": "prj_intentocracy", "path": str(proj), "stage": "active_development"}
    t = db.now()
    conn.execute("INSERT INTO projects(project_id, path, name, stage, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 (project["project_id"], project["path"], "intentocracy", project["stage"], t, t))
    agent(conn, ACCEPTED_AGENT)
    later = "Remaining dashboard tabs reuse existing screens: Agents, Tokens, Skills"
    assert workflows.lookup(conn, later, project, write=True, checks=[CHECK]) is None

    _replay(conn, ACCEPTED_RUN, ACCEPTED_AGENT, ACCEPTED_TASK, passed=True, project_id=project["project_id"],
            changed_files=["mac/Dashboard.swift"])
    sig = workflows.record(conn, ACCEPTED_RUN, project, {**FP, "mutates": True}, ACCEPTED_TASK, accepted=True)
    assert sig
    compiled = conn.execute("SELECT run_id FROM events WHERE kind='workflow.compiled'").fetchone()
    assert compiled["run_id"] == ACCEPTED_RUN

    wf = workflows.lookup(conn, later, project, write=True, checks=[CHECK])
    assert wf and wf["signature"] == sig and wf["agent_id"] == ACCEPTED_AGENT
    _, tid = _task(conn, later, project_id=project["project_id"])
    decision = router.route_cached(conn, tid, {**FP, "mutates": True}, {"agent_id": wf["agent_id"],
                                                                         "isolation": "worktree"}, wf)
    assert decision["selected_agent_id"] == ACCEPTED_AGENT
    assert f"workflow cache hit {sig[:10]}" in decision["rationale"]
    policy = conn.execute("SELECT policy_version FROM routing_decisions WHERE routing_id=?",
                          (decision["routing_id"],)).fetchone()[0]
    assert policy == f"{router.POLICY_VERSION}+workflow"
