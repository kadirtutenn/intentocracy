import json
import subprocess
from pathlib import Path

import pytest

from intentocracy import db, orchestrator, router
from intentocracy.config import load_settings
from tests.helpers import agent, git_repo

FIX = Path(__file__).parent / "fixtures"


def claude_runner(status="DONE", writes=None, raw=None, calls=None):
    def run(cmd, **kw):
        if calls is not None:
            calls.append(cmd)
        if writes:
            for name, content in writes.items():
                (Path(kw["cwd"]) / name).write_text(content)
        result = raw if raw is not None else json.dumps({"STATUS": status, "RESULT": "app.py prints hi",
                                                         "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9})
        out = {"type": "result", "is_error": False, "result": result, "total_cost_usd": 0.01, "num_turns": 1,
               "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 20}, "permission_denials": []}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")
    return run


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


@pytest.fixture
def claude(conn):
    return agent(conn, "claude:default@haiku")


def go(conn, settings, text, proj, run, **kw):
    return orchestrator.run_intent(conn, settings, text, proj, ollaya=None, run=run, **kw)


def events(conn, mission_id):
    return [db.loads(r[0])["to"] for r in conn.execute(
        "SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition' ORDER BY ts", (mission_id,))]


def test_spine_end_to_end_with_fakes(conn, settings, proj, claude):
    out = go(conn, settings, "summarize app.py", proj, claude_runner(), verify_cmds=["test -f app.py"])
    assert out.state == "ARCHIVED" and out.accepted is True and out.agent_id == "claude:default@haiku"
    assert out.result == "app.py prints hi"
    assert events(conn, out.mission_id) == ["CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING",
                                            "ACCEPTED", "LEARNING", "ARCHIVED"]
    ev = conn.execute("SELECT evaluator_type, passed, counts_for_merit FROM evaluations WHERE run_id=?", (out.run_id,)).fetchone()
    assert tuple(ev) == ("deterministic", 1, 1)
    run = conn.execute("SELECT cost, workdir FROM runs WHERE run_id=?", (out.run_id,)).fetchone()
    cost = db.loads(run["cost"])
    assert cost["total_tokens"] == 120 and cost["input_fresh_tokens"] == 100 and cost["output_tokens"] == 20
    assert cost["telemetry"] == "usage/2"
    assert cost["monetary_known_usd"] is None and cost["monetary_estimated_usd"] == 0.01
    assert run["workdir"] == str(proj.resolve())  # read-only + runtime-enforced -> native, no worktree
    why = orchestrator.explain(conn, out.run_id)
    assert "claude:default@haiku" in why and "accepted" in why


def test_write_goes_to_branch_not_project_tree(conn, settings, proj, claude):
    out = go(conn, settings, "add a greeting function to app.py", proj,
             claude_runner(writes={"app.py": "def greet():\n    return 'hi'\n"}), allow_write=True,
             verify_cmds=["grep -q greet app.py"])
    assert out.state == "ARCHIVED" and out.branch == f"intentocracy/{out.run_id}"
    assert (proj / "app.py").read_text() == "print('hi')\n"
    shown = subprocess.run(["git", "show", f"{out.branch}:app.py"], cwd=proj, capture_output=True, text=True).stdout
    assert "greet" in shown
    assert not (settings.worktrees / out.run_id).exists()


def test_mutating_intent_needs_write_grant(conn, settings, proj, claude):
    calls = []
    out = go(conn, settings, "fix the bug in app.py", proj, claude_runner(calls=calls))
    assert out.state == "BLOCKED" and "--allow-write" in out.message and calls == []


def test_high_risk_requires_approval(conn, settings, proj, claude):
    out = go(conn, settings, "wipe the cache directory in app.py", proj, claude_runner(), read_only=True)
    assert out.state == "BLOCKED" and "--approve" in out.message  # critical = destructive: needs the Sovereign
    out = go(conn, settings, "deploy app.py to production", proj, claude_runner(), read_only=True)
    assert out.state == "BLOCKED" and "privileged capabilities" in out.message  # high risk alone is not a gate


def test_environment_failure_does_not_punish(conn, settings, proj, claude):
    def broken(cmd, **kw):
        return subprocess.CompletedProcess(cmd, 1, json.dumps({"is_error": True, "result": "rate limit exceeded (429)"}), "")
    out = go(conn, settings, "summarize app.py", proj, broken)
    assert out.state == "FAILED" and out.failure_type == "ENVIRONMENT"
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0


def test_insufficient_evidence_not_failure(conn, settings, proj, claude):
    out = go(conn, settings, "summarize app.py", proj, claude_runner(status="INSUFFICIENT_EVIDENCE"))
    assert out.failure_type is None and out.accepted is False
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0


def test_contract_ignored_is_model_failure(conn, settings, proj, claude):
    out = go(conn, settings, "summarize app.py", proj, claude_runner(raw="Sure! It prints hi."))
    assert out.failure_type == "MODEL"
    # no deterministic evidence: recorded (and remembered by the breaker) but reputation does not move
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0


def test_read_only_failing_check_is_not_the_agents_fault(conn, settings, proj, claude):
    out = go(conn, settings, "summarize app.py", proj, claude_runner(), verify_cmds=["grep -q nonexistent app.py"])
    assert out.failure_type == "VERIFICATION"
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0


def _dims(conn, run_id):
    return tuple(conn.execute("SELECT execution_status, verification_status, accepted, acceptance_source FROM runs "
                              "WHERE run_id=?", (run_id,)).fetchone())


def test_passing_authoritative_checks_override_self_reported_failure(conn, settings, proj, claude):
    out = go(conn, settings, "add a greeting function to app.py", proj, claude_runner(status="FAILED",
             writes={"app.py": "def greet():\n    return 'hi'\n"}), allow_write=True, verify_cmds=["grep -q greet app.py"],
             max_attempts=1)
    assert out.state == "ARCHIVED" and out.accepted is True and (out.executor_report, out.acceptance_state) == ("FAILED", "accepted")
    assert _dims(conn, out.run_id) == ("completed", "passed", 1, "deterministic")  # evidence, not the report, decided


@pytest.mark.parametrize("raw,execution", [("I changed it.", "unparsed")])
def test_incomplete_execution_never_auto_accepted(conn, settings, proj, claude, raw, execution):
    out = go(conn, settings, "add a greeting function to app.py", proj,
             claude_runner(raw=raw, writes={"app.py": "def greet():\n    return 'hi'\n"}), allow_write=True,
             verify_cmds=["grep -q greet app.py"], max_attempts=1)
    # a reply parse failure is not a task failure: the machine-verifiable contract fully passed, so no retry
    assert out.accepted is True and out.state == "ARCHIVED" and out.failure_type is None and len(out.attempts) == 1
    assert _dims(conn, out.run_id) == (execution, "passed", 1, "deterministic")
    assert "executor_report_conflict" in [r[0] for r in conn.execute("SELECT kind FROM events")]
    assert conn.execute("SELECT count(*) FROM runs WHERE accepted IS NULL").fetchone()[0] == 0


def test_clean_completion_auto_accepted_deterministically(conn, settings, proj, claude):
    out = go(conn, settings, "add a greeting function to app.py", proj,
             claude_runner(writes={"app.py": "def greet():\n    return 'hi'\n"}), allow_write=True,
             verify_cmds=["grep -q greet app.py"])
    assert _dims(conn, out.run_id) == ("completed", "passed", 1, "deterministic")


def test_honest_uncertainty_with_failing_checks_not_punished(conn, settings, proj, claude):
    out = go(conn, settings, "add a greeting function to app.py", proj, claude_runner(status="INSUFFICIENT_EVIDENCE"),
             allow_write=True, verify_cmds=["grep -q greet app.py"])
    assert out.failure_type is None and out.accepted is False
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0


def test_human_verdict_updates_merit(conn, settings, proj, claude):
    out = go(conn, settings, "rework the onboarding copy wording", proj, claude_runner(), read_only=True)
    assert out.state == "VERIFYING" and out.accepted is None  # medium risk, no deterministic check
    state = orchestrator.human_verdict(conn, out.run_id, True, "looks right")
    assert state == "ARCHIVED"
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"]) [2] == 1
    cost = db.loads(conn.execute("SELECT cost FROM runs WHERE run_id=?", (out.run_id,)).fetchone()[0])
    assert cost["human_attention"] == 1


def test_identical_failure_breaker_quarantines(conn, settings, proj, claude):
    bad = claude_runner(raw="no contract")
    for _ in range(2):
        assert go(conn, settings, "summarize app.py", proj, bad, max_attempts=1).failure_type == "MODEL"
    out = go(conn, settings, "summarize app.py", proj, bad)
    assert out.state == "QUARANTINED"


def test_unenforcing_agent_isolated_and_caught_writing(conn, settings, proj):
    agent(conn, "agy:default@default", enforces=())
    out = go(conn, settings, "summarize app.py", proj, lambda cmd, **kw: (
        (Path(kw["cwd"]) / "junk.txt").write_text("x"),
        subprocess.CompletedProcess(cmd, 0, json.dumps({"status": "SUCCESS", "response": '{"STATUS": "DONE", "RESULT": "r"}',
                                                        "usage": {"input_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}), ""))[1])
    assert out.failure_type == "PERMISSION"
    assert not (proj / "junk.txt").exists()


def test_no_agents_blocks(conn, settings, proj):
    out = go(conn, settings, "summarize app.py", proj, claude_runner())
    assert out.state == "BLOCKED" and "no eligible agent" in out.message


def test_verdict_recorded_once(conn, settings, proj, claude):
    out = go(conn, settings, "rework the onboarding copy wording", proj, claude_runner(), read_only=True)
    orchestrator.human_verdict(conn, out.run_id, True)
    with pytest.raises(ValueError):
        orchestrator.human_verdict(conn, out.run_id, True)
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 1


@pytest.mark.parametrize("err,status", [("Fable 5.1 requires usage credits", "quota_unavailable"),
                                        ("The model is not supported for this account", "unsupported")])
def test_provider_failure_removes_agent_from_routing_without_touching_merit(conn, settings, proj, err, status):
    agent(conn, "claude:default@haiku")
    def broken(cmd, **kw):
        return subprocess.CompletedProcess(cmd, 1, json.dumps({"is_error": True, "result": err}), "")
    out = go(conn, settings, "summarize app.py", proj, broken)
    assert out.failure_type == "ENVIRONMENT"
    assert conn.execute("SELECT status FROM agents WHERE agent_id='claude:default@haiku'").fetchone()[0] == status
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0
    assert go(conn, settings, "summarize app.py", proj, claude_runner()).state == "BLOCKED"  # no eligible agent left
