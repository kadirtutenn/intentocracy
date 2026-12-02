import pytest

from intentocracy import classify, db, orchestrator, router
from tests.helpers import agent, git_repo, task, verified_run
from tests.test_spine import claude_runner

FP = {"bucket": "research", "risk": "medium", "needs_repository": True}


def test_merit_conditioned_on_bucket(conn):
    agent(conn, "a:1")
    for _ in range(4):
        verified_run(conn, "a:1", "testing", True)
    w = router.policy(conn)["evidence_weights"]
    same = router.contextual_merit(conn, "a:1", {"bucket": "testing", "risk": "low"}, {}, w)
    other = router.contextual_merit(conn, "a:1", {"bucket": "research", "risk": "low"}, {}, w)
    assert same["p"] > other["p"] > 0.5 and same["exact"] == 4 and other["exact"] == 0


def test_policy_versioned_override(conn):
    assert router.policy(conn)["evidence_weights"]["other"] == 0.02
    db.set_config(conn, "router.policy", {"evidence_weights": {"other": 0.0}}, reason="test")
    p = router.policy(conn)
    assert p["evidence_weights"] == {"exact": 1.0, "bucket": 0.6, "other": 0.0, "similar": 0.8}
    assert conn.execute("SELECT count(*) FROM events WHERE kind='config.change'").fetchone()[0] == 1


def test_exploration_bounded_by_rate(conn):
    a, b = agent(conn, "a:1"), agent(conn, "b:1")
    keep, _ = router.eligible([a, b], "low", write=False)
    first = None
    for _ in range(40):
        _, tid = task(conn)
        d = router.route(conn, tid, {**FP, "risk": "low"}, keep)
        first = d["exploration"] if first is None else first
    assert first is True  # cold start explores
    share = router.exploration_share(conn, 20)
    assert share <= router.DEFAULT_POLICY["exploration_rate"] + 0.05  # then exploration converges to its budget


@pytest.fixture
def two_agents(conn):
    db.set_config(conn, "router.thompson", False, "deterministic first pick for the learning proofs")
    return agent(conn, "claude:default@haiku"), agent(conn, "claude:default@sonnet")


def test_history_changes_choice(conn, settings, tmp_path, two_agents):
    """PROOF 3: a verified outcome on task A changes routing of a similar later task B."""
    proj = git_repo(tmp_path / "proj")
    a = orchestrator.run_intent(conn, settings, "explain the greeting printed by app.py", proj, run=claude_runner(),
                                verify_cmds=["test -f app.py"])
    assert a.accepted and a.agent_id == "claude:default@haiku"
    b = orchestrator.run_intent(conn, settings, "explain what greeting app.py prints", proj, run=claude_runner(),
                                verify_cmds=["true"])
    d = conn.execute("SELECT selected_agent_id, exploration, rationale FROM routing_decisions WHERE task_id=?",
                     (b.task_id,)).fetchone()
    assert d["selected_agent_id"] == "claude:default@haiku" and d["exploration"] == 0
    assert a.run_id in d["rationale"]


def test_failure_steers_away(conn, settings, tmp_path, two_agents):
    proj = git_repo(tmp_path / "proj")
    a = orchestrator.run_intent(conn, settings, "add a greeting function to app.py", proj, allow_write=True,
                                run=claude_runner(writes={"app.py": "pass\n"}), verify_cmds=["grep -q greet app.py"],
                                    max_attempts=1)
    assert a.failure_type == "MODEL" and a.agent_id == "claude:default@haiku"
    b = orchestrator.run_intent(conn, settings, "add a greeting function into app.py", proj, allow_write=True,
                                run=claude_runner(writes={"app.py": "def greet(): pass\n"}), verify_cmds=["true"])
    assert b.agent_id == "claude:default@sonnet"


def _decision(conn, contract, decision, outcome):
    conn.execute("""INSERT INTO ollaya_decisions(decision_id, contract, contract_version, input_digest, decision,
                    verified_outcome, created_at) VALUES (?,?,?,?,?,?,?)""",
                 (db.new_id("oll"), contract, "v", "d", db.dumps(decision), db.dumps(outcome), db.now()))


def test_calibration_updates_trust(conn):
    assert classify.trusted(conn, "task-router", "mutates")
    for i in range(12):  # predicted "mutates" but nothing ever changed: 2/12 right
        _decision(conn, "task-router", {"mutates": [True, 0.8]}, {"write": True, "changed": 1 if i < 2 else 0})
    _decision(conn, "task-router", {"mutates": [True, 0.8]}, {"write": False})  # not observable: ignored
    conn.commit()
    c = [x for x in classify.calibration(conn) if x["question"] == "mutates"][0]
    assert c["n"] == 12 and c["accuracy"] == pytest.approx(2 / 12, abs=1e-3) and c["bands"]["high"]["n"] == 12
    assert not classify.trusted(conn, "task-router", "mutates")


def test_completion_gate_is_supporting_only(conn, settings, tmp_path, two_agents):
    from intentocracy.ollaya import OllayaClient

    def t(url, body, timeout):
        qs = body["questions"]
        if "complete" in qs:
            return {"answers": {"complete": {"type": "noul", "noul": 0.95}}}
        return {"answers": {}}
    proj = git_repo(tmp_path / "proj")
    out = orchestrator.run_intent(conn, settings, "explain app.py", proj, run=claude_runner(),
                                  verify_cmds=["grep -q nonexistent app.py"], ollaya=OllayaClient("http://x", "l", transport=t))
    assert out.accepted is False  # a confident model judge never overrides a failing deterministic check
    ev = conn.execute("SELECT counts_for_merit, score FROM evaluations WHERE evaluator_type='ollaya_completion_gate'").fetchone()
    assert ev["counts_for_merit"] == 0 and ev["score"] > 0.9
    o = db.loads(conn.execute("SELECT verified_outcome FROM ollaya_decisions WHERE contract='completion-gate'").fetchone()[0])
    assert o["accepted"] is False and o["verified"] is True
