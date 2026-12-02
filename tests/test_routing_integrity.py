"""Routing integrity invariants, stated once (Priority 4 of the hardening pass)."""
import json
import subprocess

import pytest

from intentocracy import champions, orchestrator, registry, router
from tests.helpers import agent, git_repo, task, verified_run
from tests.test_spine import claude_runner


@pytest.mark.parametrize("status", ["unhealthy", "unsupported", "quota_unavailable", "temporarily_failed", "not_installed"])
def test_non_healthy_agents_never_routed(conn, settings, tmp_path, status):
    agent(conn, "claude:default@haiku")
    agent(conn, "claude:default@sonnet")
    registry.set_status(conn, "claude:default@sonnet", status, "test")
    for i in range(4):
        out = orchestrator.run_intent(conn, settings, f"summarize part {i} of app.py", git_repo(tmp_path / f"p{i}"),
                                      run=claude_runner())
        assert out.agent_id == "claude:default@haiku"
        cands = json.loads(conn.execute("SELECT candidates FROM routing_decisions WHERE task_id=?",
                                        (out.task_id,)).fetchone()[0])
        assert "claude:default@sonnet" not in {c.get("agent_id") for c in cands}


def test_high_risk_never_explores(conn):
    a, b = agent(conn, "a:1"), agent(conn, "b:1")
    for _ in range(3):
        verified_run(conn, "a:1", "research", True)
    keep, _ = router.eligible([a, b], "high", write=False)
    for _ in range(10):
        _, tid = task(conn)
        assert router.route(conn, tid, {"bucket": "research", "risk": "high"}, keep)["exploration"] is False


def test_one_sample_cannot_make_a_champion(conn):
    agent(conn, "a:1")
    verified_run(conn, "a:1", "testing", True)
    assert champions.update(conn, "testing")["after"] is None
    assert router.merit(conn, "a:1", "testing")[2] < champions.PROMOTE_MIN_SAMPLES


@pytest.mark.parametrize("error", ["rate limit exceeded (429)", "requires usage credits", "timed out after 900s"])
def test_environment_failures_do_not_change_competence(conn, settings, tmp_path, error):
    agent(conn, "claude:default@haiku")
    def broken(cmd, **kw):
        return subprocess.CompletedProcess(cmd, 1, json.dumps({"is_error": True, "result": error}), "")
    out = orchestrator.run_intent(conn, settings, "summarize app.py", git_repo(tmp_path / "p"), run=broken,
                                  verify_cmds=["true"])
    assert out.failure_type == "ENVIRONMENT"
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0


def test_unknown_monetary_cost_stays_unknown(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    out = orchestrator.run_intent(conn, settings, "summarize app.py", git_repo(tmp_path / "p"), run=claude_runner())
    cost = json.loads(conn.execute("SELECT cost FROM runs WHERE run_id=?", (out.run_id,)).fetchone()[0])
    assert cost["monetary_known_usd"] is None  # a list-price estimate is not a known charge
    s = router.economic_scores([{"agent_id": "x", "p_accept": 0.5, "cost": {"monetary_known_usd": None}},
                                {"agent_id": "y", "p_accept": 0.5, "cost": {"monetary_known_usd": 0.0}}],
                               {"monetary_known_usd": 1.0})
    assert s == {"x": None, "y": None}  # not comparable: never treated as zero


def test_other_bucket_wins_cannot_rescue_a_failing_streak(conn):
    """Measured on the live ledger (55 verified outcomes, chronological backtest): the more cross-bucket evidence was
    pooled into a bucket's estimate, the worse the Brier score (wo=0: .249, .1: .257, .4: .273). The live symptom was an
    agent with 1 win / 2 losses in the bucket and a pile of devops wins still clearing the quality floor and winning again."""
    from intentocracy import router
    from tests.helpers import agent, verified_run
    agent(conn, "agy:default@default")
    for _ in range(12):
        verified_run(conn, "agy:default@default", "devops", True)
    for passed in (True, False, False):
        verified_run(conn, "agy:default@default", "code_repo_change", passed)
    fp = {"bucket": "code_repo_change", "risk": "medium"}
    p = router.contextual_merit(conn, "agy:default@default", fp, {}, router.policy(conn)["evidence_weights"])["p"]
    assert p < router.QUALITY_FLOOR, p


def test_plan_role_is_never_eligible_for_writes():
    from intentocracy import router
    plan = {"agent_id": "opencode:plan@m", "enforces": ["read", "write"], "metadata": {"role": "plan"}}
    build = {"agent_id": "opencode:build@m", "enforces": ["read", "write"], "metadata": {"role": "build"}}
    keep, ex = router.eligible([plan, build], "low", write=True)
    assert [a["agent_id"] for a in keep] == ["opencode:build@m"] and "plan" in ex["opencode:plan@m"]
    assert [a["agent_id"] for a in router.eligible([plan], "low", write=False)[0]] == ["opencode:plan@m"]
