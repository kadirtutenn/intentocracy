"""Autonomous execution governance: a failed verification is the Steward's to handle, never a Sovereign question.
Only a genuine Human Authority Gate may stop execution for a human decision."""
import re
from pathlib import Path

import pytest

from intentocracy import classify, db, orchestrator, router, verify
from tests.helpers import agent, git_repo, verified_run
from tests.test_spine import claude_runner

BAD, GOOD = "pass\n", "def greet():\n    return 'hi'\n"
CHECK = "grep -q greet app.py"
TEXT = "add a greeting function to app.py"


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


@pytest.fixture
def claude(conn):
    return agent(conn, "claude:default@haiku")


def seq_runner(*versions, calls=None):
    """Each call writes the next version of app.py (the last one repeats) and reports DONE: only the check decides."""
    it = iter(versions)
    def run(cmd, **kw):
        if calls is not None:
            calls.append(" ".join(map(str, cmd)))
        (Path(kw["cwd"]) / "app.py").write_text(next(it, versions[-1]))
        return claude_runner()(cmd, **kw)
    return run


def go(conn, settings, proj, run, text=TEXT, **kw):
    kw = {"allow_write": True, "verify_cmds": [CHECK], **kw}
    return orchestrator.run_intent(conn, settings, text, proj, ollaya=None, run=run, **kw)


def kinds(conn):
    return [r[0] for r in conn.execute("SELECT kind FROM events ORDER BY ts")]


def no_sovereign_prompt(conn):
    assert "gate.raised" not in kinds(conn)
    assert conn.execute("SELECT count(*) FROM missions WHERE state='BLOCKED'").fetchone()[0] == 0
    assert conn.execute("SELECT count(*) FROM runs WHERE accepted IS NULL AND mode='primary'").fetchone()[0] == 0


def test_verification_failure_rejects_and_retries_without_the_sovereign(conn, settings, proj, claude):
    calls = []
    out = go(conn, settings, proj, seq_runner(BAD, GOOD, calls=calls))
    assert out.state == "ARCHIVED" and out.accepted is True and out.attempt == 2 and len(calls) == 2
    first = conn.execute("SELECT * FROM runs WHERE run_id=?", (out.attempts[0]["run_id"],)).fetchone()
    assert (first["accepted"], first["acceptance_source"], first["failure_type"]) == (0, "deterministic", "MODEL")
    assert {"run.autonomous_reject", "retry.scheduled"} <= set(kinds(conn))
    # the next attempt gets facts from verification, and the mission itself is unchanged
    assert "PRIOR ATTEMPT WAS NOT ACCEPTED" in calls[1] and CHECK in calls[1] and "PRIOR ATTEMPT" not in calls[0]
    assert conn.execute("SELECT parent_mission_id FROM missions WHERE mission_id=?", (out.mission_id,)).fetchone()[0] \
        == out.attempts[0]["mission_id"]
    no_sovereign_prompt(conn)


def test_verified_success_is_accepted_and_never_retried(conn, settings, proj, claude):
    calls = []
    out = go(conn, settings, proj, seq_runner(GOOD, calls=calls))
    assert out.state == "ARCHIVED" and out.accepted is True and len(calls) == 1 and len(out.attempts) == 1
    assert "retry.scheduled" not in kinds(conn)
    no_sovereign_prompt(conn)


def test_identical_failure_ends_as_bounded_failure_not_a_gate(conn, settings, proj, claude):
    out = go(conn, settings, proj, seq_runner(BAD))
    assert out.state == "FAILED" and out.accepted is False and "no progress" in out.message
    assert len(out.attempts) == 2 and "retry.stopped" in kinds(conn)
    no_sovereign_prompt(conn)


def test_retry_limit_and_budget_are_bounded_failures(conn, settings, proj, claude):
    db.set_config(conn, "retry.max_attempts", 1, reason="test")
    out = go(conn, settings, proj, seq_runner(BAD, GOOD))
    assert out.state == "FAILED" and "retry limit" in out.message and len(out.attempts) == 1
    no_sovereign_prompt(conn)


def test_token_budget_stops_the_chain(conn, settings, proj, claude):
    db.set_config(conn, "budget.daily_tokens", 1, reason="test")
    out = go(conn, settings, proj, seq_runner(BAD, GOOD))
    assert out.state == "FAILED" and "budget exhausted" in out.message
    assert conn.execute("SELECT count(*) FROM runs").fetchone()[0] == 1
    no_sovereign_prompt(conn)


@pytest.mark.parametrize("text,kw,gate", [
    ("fix the bug in app.py", {"allow_write": False, "verify_cmds": []}, "write_authority"),
    ("wipe the cache directory in app.py", {"read_only": True, "allow_write": False, "verify_cmds": []}, "risk_approval"),
    ("deploy app.py to production", {"read_only": True, "allow_write": False, "verify_cmds": []}, "privileged_capability"),
])
def test_real_human_authority_gate_pauses_and_asks(conn, settings, proj, claude, text, kw, gate):
    calls = []
    out = go(conn, settings, proj, seq_runner(GOOD, calls=calls), text=text, **kw)
    assert out.state == "BLOCKED" and calls == []
    ev = [db.loads(r[0]) for r in conn.execute("SELECT payload FROM events WHERE kind='gate.raised'")]
    assert [e["gate"] for e in ev] == [gate]


def test_unverifiable_acceptance_is_a_named_gate(conn, settings, proj, claude):
    out = go(conn, settings, proj, claude_runner(), text="rework the onboarding copy wording", allow_write=False,
             read_only=True, verify_cmds=[])
    assert out.state == "VERIFYING" and out.accepted is None
    assert [db.loads(r[0])["gate"] for r in conn.execute("SELECT payload FROM events WHERE kind='gate.raised'")] \
        == ["acceptance_authority"]


def test_failure_is_attributed_before_routing_evidence_changes(conn, settings, proj, claude):
    out = go(conn, settings, proj, seq_runner(BAD, GOOD))
    first, second = out.attempts[0]["run_id"], out.run_id
    ev = conn.execute("SELECT failure_type, counts_for_merit, created_at FROM evaluations WHERE run_id=? AND passed=0",
                      (first,)).fetchone()
    assert ev["failure_type"] == "MODEL" and ev["counts_for_merit"] == 1  # a verified model failure earns merit evidence
    assert conn.execute("SELECT count(*) FROM failures WHERE run_id=? AND failure_type='MODEL'", (first,)).fetchone()[0] == 1
    later = conn.execute("""SELECT rd.created_at FROM routing_decisions rd JOIN runs r
                            ON rd.routing_id=json_extract(r.metadata, '$.routing_id') WHERE r.run_id=?""", (second,)).fetchone()[0]
    assert ev["created_at"] <= later  # the second routing decision already sees the attributed failure


def test_provider_failure_is_not_a_competence_penalty_and_reroutes(conn, settings, proj):
    import json, subprocess
    agent(conn, "claude:default@haiku")
    agent(conn, "claude:default@sonnet")
    seen = []
    def run(cmd, **kw):
        seen.append(cmd)
        if len(seen) == 1:
            return subprocess.CompletedProcess(cmd, 1, json.dumps({"is_error": True, "result": "overloaded (529)"}), "")
        return seq_runner(GOOD)(cmd, **kw)
    out = go(conn, settings, proj, run)
    assert out.state == "ARCHIVED" and out.attempts[0]["failure_type"] == "ENVIRONMENT"
    assert out.attempts[0]["agent_id"] != out.agent_id  # the parked agent is gone; routing moved on
    assert router.merit(conn, out.attempts[0]["agent_id"], out.fingerprint["bucket"])[2] == 0


def test_predicted_acceptance_cannot_accept_a_failed_verification(conn, settings, proj, claude):
    bucket = classify.classify(conn, TEXT, None).bucket
    for _ in range(12):
        verified_run(conn, "claude:default@haiku", bucket, True)  # a glowing track record: routing p_accept is high
    out = go(conn, settings, proj, seq_runner(BAD), max_attempts=1)
    assert float(re.search(r"p_accept ([0-9.]+)", out.rationale).group(1)) > 0.75
    assert out.accepted is False and out.state == "FAILED"
    # acceptance() has no routing input at all, and a failed check is never accepted
    assert verify.acceptance(execution="completed", verification="failed", failure="MODEL", worker_status="DONE",
                             auto_accept=True) == (False, "deterministic")


def test_previously_approved_authority_is_not_requested_again(conn, settings, proj, claude):
    out = go(conn, settings, proj, seq_runner(BAD, GOOD), text="add a greeting function to app.py for the prod environment", approve=True)
    assert out.state == "ARCHIVED" and out.attempt == 2
    assert out.fingerprint["risk"] == "high"  # the gate applied, was approved once, and was not asked again
    no_sovereign_prompt(conn)


def test_a_non_gate_stop_inside_a_retry_never_becomes_an_approval(conn, settings, proj, claude):
    """The retry cannot start (the only agent was parked): the real attempt's result stands, nothing is BLOCKED."""
    import json, subprocess
    def down(cmd, **kw):
        return subprocess.CompletedProcess(cmd, 1, json.dumps({"is_error": True, "result": "requires usage credits"}), "")
    out = go(conn, settings, proj, down)
    assert out.state == "FAILED" and out.failure_type == "ENVIRONMENT" and "retry not possible" in out.message
    no_sovereign_prompt(conn)


# --- VERIFICATION means the verifier broke, not that the artifact failed ---------------------------------------
def test_failed_acceptance_check_is_a_retriable_artifact_rejection(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    agent(conn, "claude:default@sonnet")
    calls = []
    out = go(conn, settings, proj, seq_runner(BAD, GOOD, calls=calls))
    first = out.attempts[0]
    assert out.accepted is True and len(calls) == 2  # execution succeeded, checks failed -> reject -> retry -> accepted
    assert first["failure_type"] == "MODEL"  # an artifact that failed its check is not a VERIFICATION failure
    assert conn.execute("SELECT accepted FROM runs WHERE run_id=?", (first["run_id"],)).fetchone()[0] == 0
    no_sovereign_prompt(conn)


def test_broken_verifier_is_attributed_to_verification_not_the_executor(conn, settings, proj, claude):
    out = go(conn, settings, proj, seq_runner(GOOD), verify_cmds=["definitely-not-a-command-xyz"])
    assert out.failure_type == "VERIFICATION" and out.state == "FAILED" and len(out.attempts) == 1  # not retried
    assert router.merit(conn, "claude:default@haiku", out.fingerprint["bucket"])[2] == 0
    no_sovereign_prompt(conn)


# --- acceptance_authority is the last resort -------------------------------------------------------------------
def review_runner(verdicts, exec_raw=None, calls=None):
    """Executor replies come from claude_runner(); a prompt carrying UNDER INDEPENDENT REVIEW gets the next verdict."""
    it = iter(verdicts)
    def run(cmd, **kw):
        text = " ".join(map(str, cmd))
        if calls is not None:
            calls.append("review" if "UNDER INDEPENDENT REVIEW" in text else "exec")
        if "UNDER INDEPENDENT REVIEW" in text:
            v = next(it, verdicts[-1])
            raw = '{"STATUS": "DONE", "RESULT": "%s", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.8}' % v
            return claude_runner(raw=raw)(cmd, **kw)
        return claude_runner(raw=exec_raw)(cmd, **kw)
    return run


MEDIUM = {"text": "rework the onboarding copy wording", "allow_write": False, "read_only": True, "verify_cmds": []}


def two_agents(conn):
    agent(conn, "claude:default@haiku")
    agent(conn, "claude:default@sonnet")


def test_medium_work_without_a_check_is_verified_independently_not_sent_to_the_sovereign(conn, settings, proj):
    two_agents(conn)
    calls = []
    out = go(conn, settings, proj, review_runner(["ACCEPT: copy matches the brief"], calls=calls), **MEDIUM)
    assert out.state == "ARCHIVED" and out.accepted is True and calls == ["exec", "review"]
    row = conn.execute("SELECT acceptance_source, agent_id FROM runs WHERE run_id=?", (out.run_id,)).fetchone()
    assert row["acceptance_source"] == "independent_verifier"
    rv = conn.execute("SELECT agent_id FROM runs WHERE mode='verification'").fetchone()
    assert rv["agent_id"] != row["agent_id"]  # a different agent reviewed it
    no_sovereign_prompt(conn)


def test_independent_rejection_is_autonomous_retry_without_merit_penalty(conn, settings, proj):
    two_agents(conn)
    calls = []
    out = go(conn, settings, proj, review_runner(["REJECT: tone is off", "ACCEPT: fixed"], calls=calls), **MEDIUM)
    assert out.state == "ARCHIVED" and calls == ["exec", "review", "exec", "review"]
    first = out.attempts[0]
    assert first["failure_type"] == "MODEL"
    assert conn.execute("SELECT count(*) FROM evaluations WHERE counts_for_merit=1 AND passed=0").fetchone()[0] == 0
    no_sovereign_prompt(conn)


def test_ungrounded_evidence_is_rejected_before_any_review(conn, settings, proj):
    two_agents(conn)
    calls = []
    raw = '{"STATUS": "DONE", "RESULT": "done", "EVIDENCE": ["missing_file.py:3"], "CONFIDENCE": 0.9}'
    out = go(conn, settings, proj, review_runner(["ACCEPT: ok"], exec_raw=raw, calls=calls), max_attempts=1, **MEDIUM)
    assert out.accepted is False and out.failure_type == "MODEL" and "review" not in calls
    assert "does not resolve" in " ".join(out.evidence["unmet"])


def test_high_risk_work_is_never_accepted_on_model_evidence(conn, settings, proj):
    two_agents(conn)
    calls = []
    out = go(conn, settings, proj, review_runner(["ACCEPT: ok"], calls=calls), text="summarize app.py for the prod environment",
             allow_write=False, read_only=True, verify_cmds=[])
    assert out.fingerprint["risk"] == "high" and out.state == "VERIFYING" and out.accepted is None
    assert calls == ["exec"]  # no model reviewer can accept high-risk work; the gate is named
    assert [db.loads(r[0])["gate"] for r in conn.execute("SELECT payload FROM events WHERE kind='gate.raised'")] \
        == ["acceptance_authority"]


def test_no_independent_reviewer_available_is_the_only_medium_path_to_the_sovereign(conn, settings, proj, claude):
    out = go(conn, settings, proj, review_runner(["ACCEPT: ok"]), **MEDIUM)
    assert out.state == "VERIFYING" and out.accepted is None
    assert "independent verification could not resolve it" in out.message


# --- verified by Intentocracy's own deterministic checks, but the worker could not attest it (PARTIAL) ---------
PARTIAL_RAW = '{"STATUS": "PARTIAL", "RESULT": "implemented", "EVIDENCE": [], "NEXT_ACTION": "run the checks outside my sandbox"}'


def partial_runner(verdicts, calls=None):
    it = iter(verdicts)
    def run(cmd, **kw):
        text = " ".join(map(str, cmd))
        if "UNDER INDEPENDENT REVIEW" in text:
            calls.append("review")
            v = next(it, verdicts[-1])
            return claude_runner(raw='{"STATUS": "DONE", "RESULT": "%s", "EVIDENCE": [], "CONFIDENCE": 0.8}' % v)(cmd, **kw)
        calls.append("exec")
        (Path(kw["cwd"]) / "app.py").write_text(GOOD)
        return claude_runner(raw=PARTIAL_RAW)(cmd, **kw)
    return run


@pytest.fixture
def inferred_only(monkeypatch):
    """The project defines its own checks but the Sovereign gave no acceptance contract: not fully machine-verifiable."""
    monkeypatch.setattr(verify, "infer_checks", lambda w: [CHECK])


def partial(conn, settings, proj, verdicts, calls):
    return go(conn, settings, proj, partial_runner(verdicts, calls), verify_cmds=[])


def test_checks_passed_but_worker_partial_goes_to_independent_review_not_a_blind_retry(conn, settings, proj, inferred_only):
    two_agents(conn)
    calls = []
    out = partial(conn, settings, proj, ["ACCEPT: the checks pass and the diff matches the mission"], calls)
    assert calls == ["exec", "review"] and out.state == "ARCHIVED" and out.accepted is True
    row = conn.execute("SELECT verification_status, acceptance_source FROM runs WHERE run_id=?", (out.run_id,)).fetchone()
    assert tuple(row) == ("passed", "independent_verifier")  # the evidence is deterministic; the review attests it
    no_sovereign_prompt(conn)


def test_checks_passed_but_worker_partial_and_reviewer_rejects_retries(conn, settings, proj, inferred_only):
    two_agents(conn)
    calls = []
    out = partial(conn, settings, proj, ["REJECT: does not match the mission", "ACCEPT: ok"], calls)
    assert calls == ["exec", "review", "exec", "review"] and out.state == "ARCHIVED" and out.attempt == 2
    no_sovereign_prompt(conn)


def test_checks_passed_but_worker_partial_with_no_reviewer_is_a_named_gate(conn, settings, proj, claude, inferred_only):
    out = partial(conn, settings, proj, ["ACCEPT: ok"], [])
    assert out.state == "VERIFYING" and out.accepted is None and "deterministic checks passed" in out.message
