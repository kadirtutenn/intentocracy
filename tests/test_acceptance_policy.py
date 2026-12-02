"""Executor self-report is evidence, not acceptance authority. Regression for the live /tree run: checks passed, the
worker said PARTIAL, and the Steward kept retrying (~4.4M tokens)."""
import json
from pathlib import Path

import pytest

from intentocracy import db, orchestrator
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner

GREET = "def greet():\n    return 'hi'\n"
CONTRACT = ["grep -q greet app.py", "test -f suite_ok.txt"]  # task-specific check + the "full suite"
TEXT = "add a greeting function to app.py"


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


@pytest.fixture(autouse=True)
def claude(conn):
    return agent(conn, "claude:default@haiku")


def scripted(*steps, ledger):
    """steps: (status, files-to-write). Records every executor call + prompt; the last step repeats."""
    it = iter(steps)

    def run(cmd, **kw):
        status, files = next(it, steps[-1])
        ledger.append(" ".join(map(str, cmd)))
        return claude_runner(status=status, writes=files)(cmd, **kw)
    return run


def go(conn, settings, proj, run, **kw):
    return orchestrator.run_intent(conn, settings, TEXT, proj, ollaya=None, run=run,
                                   **{"allow_write": True, "verify_cmds": CONTRACT, **kw})


def kinds(conn):
    return [r[0] for r in conn.execute("SELECT kind FROM events ORDER BY ts")]


def tokens(conn):
    return conn.execute("SELECT coalesce(sum(json_extract(cost, '$.total_tokens')), 0) FROM runs").fetchone()[0]


def conflicts(conn):
    return [db.loads(r[0]) for r in conn.execute("SELECT payload FROM events WHERE kind='executor_report_conflict'")]


def test_check_failure_overrides_done(conn, settings, proj):
    calls = []
    out = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}), ledger=calls), max_attempts=1)
    assert out.state == "FAILED" and out.accepted is False and out.failure_type == "MODEL"
    assert (out.executor_report, out.acceptance_state) == ("DONE", "rejected")
    assert [c["executor_report"] for c in conflicts(conn)] == ["DONE"]  # the report lied; kept for calibration


def test_check_success_overrides_partial_with_zero_retry(conn, settings, proj):
    calls = []
    files = {"app.py": GREET, "suite_ok.txt": "ok"}
    out = go(conn, settings, proj, scripted(("PARTIAL", files), ledger=calls))
    assert out.state == "ARCHIVED" and out.accepted is True and len(calls) == 1
    assert (out.executor_report, out.acceptance_state) == ("PARTIAL", "accepted")
    assert not {"retry.scheduled", "gate.raised"} & set(kinds(conn))
    assert [c["executor_report"] for c in conflicts(conn)] == ["PARTIAL"]
    row = conn.execute("SELECT acceptance_source, metadata FROM runs WHERE run_id=?", (out.run_id,)).fetchone()
    assert row["acceptance_source"] == "deterministic"
    meta = db.loads(row["metadata"])
    assert (meta["executor_report"], meta["acceptance_state"]) == ("PARTIAL", "accepted")  # report preserved
    assert conn.execute("SELECT count(*) FROM runs WHERE mode='verification'").fetchone()[0] == 0  # no reviewer either


def test_tree_sequence_second_successful_attempt_terminates_the_mission(conn, settings, proj):
    """Attempt 1: task check passes, full suite fails (DONE). Attempt 2: everything passes, worker says PARTIAL."""
    calls = []
    out = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}),
                                            ("PARTIAL", {"app.py": GREET, "suite_ok.txt": "ok"}), ledger=calls))
    assert out.state == "ARCHIVED" and out.accepted is True and out.attempt == 2
    assert [a["state"] for a in out.attempts] == ["FAILED", "ARCHIVED"]
    assert len(calls) == 2 and tokens(conn) == 2 * 120  # the call/token ledger: nothing after the second attempt
    assert kinds(conn).count("retry.scheduled") == 1 and "retry.stopped" not in kinds(conn)
    assert conn.execute("SELECT count(*) FROM runs").fetchone()[0] == 2


def test_repeated_already_satisfied_intent_needs_zero_executor_calls(conn, settings, proj):
    calls = []
    first = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET, "suite_ok.txt": "ok"}), ledger=calls))
    assert first.accepted is True and len(calls) == 1
    # land the accepted work, then ask for the same thing again
    import subprocess
    subprocess.run(["git", "merge", "-q", first.branch], cwd=proj, check=True, capture_output=True)
    before = tokens(conn)
    out = go(conn, settings, proj, scripted(("DONE", {}), ledger=calls))
    assert out.state == "ARCHIVED" and out.accepted is True and out.acceptance_state == "already_satisfied"
    assert len(calls) == 1 and tokens(conn) == before and out.run_id is None
    assert "intent.already_satisfied" in kinds(conn)


def test_repeated_intent_that_is_not_satisfied_still_runs(conn, settings, proj):
    calls = []
    go(conn, settings, proj, scripted(("DONE", {}), ledger=calls), max_attempts=1)  # fails, nothing landed
    n = len(calls)
    go(conn, settings, proj, scripted(("DONE", {"app.py": GREET, "suite_ok.txt": "ok"}), ledger=calls))
    assert len(calls) == n + 1


def test_identical_failure_without_new_evidence_cannot_loop(conn, settings, proj):
    calls = []
    # the check output carries a fresh timing every time: that is noise, not new evidence
    flaky = ["sh -c 'echo failed in 1.$RANDOM s with $RANDOM errors; exit 1'"]
    out = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}), ledger=calls), verify_cmds=flaky)
    assert out.state == "FAILED" and len(calls) == 2  # one corrective retry, then the repeat is refused
    assert "same failure repeated" in out.message and "retry.stopped" in kinds(conn)


def test_retry_context_is_compact_and_never_carries_the_previous_transcript(conn, settings, proj):
    calls = []
    marker = "RAW-TRANSCRIPT-MARKER"
    noisy = json.dumps({"STATUS": "PARTIAL", "RESULT": "x" * 400 + marker * 50, "EVIDENCE": [],
                        "NEXT_ACTION": "y" * 400 + marker})
    it = iter([noisy])

    def run(cmd, **kw):
        calls.append(" ".join(map(str, cmd)))
        return claude_runner(raw=next(it, None))(cmd, **kw)
    go(conn, settings, proj, run, max_attempts=2)
    assert len(calls) == 2 and "PRIOR ATTEMPT WAS NOT ACCEPTED" in calls[1] and marker not in calls[1]
    retry = calls[1].split("PRIOR ATTEMPT WAS NOT ACCEPTED", 1)[1]
    assert len(retry) < orchestrator.RETRY_TEXT_MAX + 1500  # bounded: facts + required correction, not a replay


def test_unparsed_reply_with_fully_passing_contract_is_accepted_without_retry(conn, settings, proj):
    calls = []
    out = go(conn, settings, proj, lambda cmd, **kw: (calls.append(1), claude_runner(
        raw="all done!", writes={"app.py": GREET, "suite_ok.txt": "ok"})(cmd, **kw))[1])
    assert out.accepted is True and len(calls) == 1 and out.executor_report is None
    assert [c["executor_report"] for c in conflicts(conn)] == ["UNPARSED"]


def test_unparsed_reply_with_failing_contract_is_still_a_task_failure(conn, settings, proj):
    out = go(conn, settings, proj, lambda cmd, **kw: claude_runner(raw="done", writes={"app.py": GREET})(cmd, **kw),
             max_attempts=1)
    assert out.accepted is False and out.failure_type == "MODEL"


def test_acceptance_contract_digest_is_persisted_and_stable(conn, settings, proj):
    a = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET, "suite_ok.txt": "ok"}), ledger=[]))
    b = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET, "suite_ok.txt": "ok"}), ledger=[]),
           verify_cmds=list(reversed(CONTRACT)))
    d = [db.loads(conn.execute("SELECT metadata FROM runs WHERE run_id=?", (o.run_id,)).fetchone()[0])
         ["acceptance_contract_digest"] for o in (a, b)]
    assert d[0] == d[1] == a.acceptance_contract_digest and len(d[0]) == 16
