"""Failure origin decides what a retry may do: repair the executor's own defect on its branch (bounded), never retry
what the host, the dependency graph or the contract broke, and never blame an executor for those."""
import pytest

from intentocracy import db, verify
from tests.helpers import agent, git_repo
from tests.test_acceptance_policy import TEXT, go, scripted


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


@pytest.fixture(autouse=True)
def claude(conn):
    return agent(conn, "claude:default@haiku")


def runs(conn):
    return [dict(r) for r in conn.execute("SELECT * FROM runs ORDER BY started_at")]


def merit_failures(conn):
    return conn.execute("SELECT count(*) FROM evaluations WHERE counts_for_merit=1 AND passed=0").fetchone()[0]


def test_defect_is_repaired_on_the_failed_branch(conn, settings, proj):
    calls = []
    both = ["test -f a.txt && test -f b.txt"]       # a.txt only survives if attempt 2 started from attempt 1's branch
    out = go(conn, settings, proj, scripted(("DONE", {"a.txt": "1"}), ("DONE", {"b.txt": "2"}), ledger=calls), verify_cmds=both)
    assert out.accepted is True and len(calls) == 2 and out.attempt == 2
    first, second = runs(conn)
    assert db.loads(first["metadata"])["failure_origin"] == "implementation_defect" and first["failure_type"] == "MODEL"
    assert db.loads(second["metadata"])["evidence_strength"] == "discriminating"   # the repair turned a red check green
    assert "REPAIR it" in calls[1] and "REPAIR it" not in calls[0]


def test_repair_budget_is_bounded(conn, settings, proj):
    distinct = ["sh -c 'cat state.txt; exit 1'"]     # each attempt fails differently: progress, but still bounded
    steps = [("DONE", {"state.txt": w}) for w in ("alpha", "beta", "gamma", "delta")]
    calls = []
    db.set_config(conn, "retry.max_repairs", 0, "test")
    out = go(conn, settings, proj, scripted(*steps, ledger=calls), verify_cmds=distinct)
    assert out.accepted is False and len(calls) == 1 and "repair budget spent" in out.message


def test_same_agent_repair_hits_the_identical_failure_breaker(conn, settings, proj):
    calls = []
    db.set_config(conn, "retry.max_attempts", 6, "test")
    out = go(conn, settings, proj, scripted(*[("DONE", {"state.txt": w}) for w in ("alpha", "beta", "gamma")], ledger=calls),
             verify_cmds=["sh -c 'cat state.txt; exit 1'"])
    assert out.accepted is False and len(calls) == 2 and "identical-failure breaker" in out.message


def test_host_environment_failure_is_not_retried_nor_blamed(conn, settings, proj):
    calls = []
    out = go(conn, settings, proj, scripted(("DONE", {"x.txt": "1"}), ledger=calls),
             verify_cmds=["sh -c 'echo swiftc: command not found; exit 1'"])
    assert (out.failure_type, len(calls)) == ("ENVIRONMENT", 1) and "host environment" in out.message
    assert merit_failures(conn) == 0 and conn.execute("SELECT healthy FROM agents").fetchone()[0] == 1
    assert not db.loads(runs(conn)[0]["metadata"]).get("circuit")


def test_dependency_failure_is_attributed_and_not_retried(conn, settings, proj):
    calls = []
    out = go(conn, settings, proj, scripted(("DONE", {"x.txt": "1"}), ledger=calls),
             verify_cmds=["sh -c 'echo ERROR: No matching distribution found for foo; exit 1'"])
    assert (out.failure_type, len(calls)) == ("DEPENDENCY", 1) and merit_failures(conn) == 0


def test_origin_table():
    bad = {"passed": False, "results": [{"cmd": "c", "exit_code": 1, "tail": "boom"}]}
    assert verify.origin("MODEL", bad, changed=["f"]) == "implementation_defect"
    assert verify.origin("MODEL", bad, changed=[]) == "no_implementation"
    assert verify.origin("MODEL", None) == "no_result"
    assert verify.origin("VERIFICATION", {"passed": True, "results": []}) == "unproven"
    assert verify.origin("VERIFICATION", {"passed": False, "results": [{"exit_code": 127, "tail": ""}]}) == "verifier_cannot_run"
    assert verify.origin(None, bad) is None
