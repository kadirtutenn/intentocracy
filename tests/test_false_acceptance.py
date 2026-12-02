"""A passing command is not acceptance unless it can tell the requested change from the unchanged baseline."""
import pytest

from intentocracy import db, orchestrator, verify
from tests.helpers import agent, git_repo
from tests.test_acceptance_policy import GREET, TEXT, go, kinds, scripted


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


@pytest.fixture(autouse=True)
def claude(conn):
    return agent(conn, "claude:default@haiku")


def last_run(conn):
    return dict(conn.execute("SELECT * FROM runs ORDER BY started_at DESC LIMIT 1").fetchone())


def merit_rows(conn):
    return conn.execute("SELECT count(*) FROM evaluations WHERE counts_for_merit=1").fetchone()[0]


def test_unchanged_tree_with_baseline_green_check_is_not_accepted(conn, settings, proj):
    calls = []
    out = go(conn, settings, proj, scripted(("DONE", {}), ledger=calls), verify_cmds=["test -f app.py"], max_attempts=3)
    assert out.accepted is False and out.failure_type == "VERIFICATION" and out.executor_report == "DONE"
    assert len(calls) == 1, "VERIFICATION is not fixable by retrying the same executor"
    assert merit_rows(conn) == 0, "an unproven result must not move anyone's merit"
    assert db.loads(last_run(conn)["metadata"])["evidence_strength"] == "non_discriminating"
    assert "intent.already_satisfied_suspected" in kinds(conn)


def test_unchanged_tree_without_checks_is_not_self_report_accepted(conn, settings, proj):
    out = go(conn, settings, proj, scripted(("DONE", {}), ledger=[]), verify_cmds=[])
    assert out.accepted is not True


def test_discriminating_check_accepts_and_counts(conn, settings, proj):
    out = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}), ledger=[]), verify_cmds=["grep -q greet app.py"])
    assert out.accepted is True and out.acceptance_state == "accepted"
    assert db.loads(last_run(conn)["metadata"])["evidence_strength"] == "discriminating"
    assert "verification.baseline" in kinds(conn) and merit_rows(conn) == 1


def test_change_that_baseline_checks_cannot_distinguish_is_accepted_without_merit(conn, settings, proj):
    out = go(conn, settings, proj, scripted(("DONE", {"new.py": "x = 1\n"}), ledger=[]), verify_cmds=["test -f app.py"])
    assert out.accepted is True
    assert db.loads(last_run(conn)["metadata"])["evidence_strength"] == "non_discriminating"
    assert merit_rows(conn) == 0


def test_repeat_never_short_circuits_without_a_prior_accepted_run(conn, settings, proj):
    calls = []
    go(conn, settings, proj, scripted(("DONE", {}), ledger=calls), verify_cmds=["test -f app.py"])
    out = go(conn, settings, proj, scripted(("DONE", {}), ledger=calls), verify_cmds=["test -f app.py"])
    assert len(calls) == 2 and out.acceptance_state != "already_satisfied"


def test_check_that_cannot_fail_is_not_an_authoritative_contract(conn, settings, proj):
    out = go(conn, settings, proj, scripted(("PARTIAL", {"app.py": GREET}), ledger=[]), verify_cmds=["true"], max_attempts=1)
    assert out.accepted is not True, "PARTIAL + a vacuous check must not be accepted on the check alone"
    assert "contract.weak_check" in kinds(conn)


def test_pipe_cannot_hide_a_failing_verifier(tmp_path):
    r = verify.run_checks(["false | tail -1", "sh -c 'exit 3' | cat"], tmp_path)
    assert r["passed"] is False and [x["exit_code"] for x in r["results"]] == [1, 3]


def test_weak_check_patterns():
    assert verify.weak_checks(["swift build || true", "true", "pytest; exit 0", "pytest -q", "grep -q x f | tail -1"]) == [
        "swift build || true", "true", "pytest; exit 0"]
