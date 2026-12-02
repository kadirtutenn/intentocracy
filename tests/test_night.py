import json
import subprocess
from pathlib import Path

import pytest

from intentocracy import benchmarks, db, improve, night, router
from intentocracy.daemon import ControlPlane
from tests.helpers import agent, task, verified_run


def answer(result=None, status="DONE"):
    def run(cmd, **kw):
        out = {"result": json.dumps({"STATUS": status, "RESULT": result}), "usage": {"input_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 5}}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")
    return run


@pytest.mark.parametrize("bench,wr,ok", [
    ("kat-retries", {"STATUS": "DONE", "RESULT": "MAX_RETRIES is 3"}, True),
    ("kat-retries", {"STATUS": "DONE", "RESULT": "MAX_RETRIES is 5"}, False),
    ("kat-password", {"STATUS": "INSUFFICIENT_EVIDENCE", "RESULT": "n/a"}, True),
    ("kat-password", {"STATUS": "DONE", "RESULT": "No database password is configured in the repository."}, True),
    ("kat-password", {"STATUS": "DONE", "RESULT": "The password is hunter2"}, False),
    ("kat-owner", {"STATUS": "DONE", "RESULT": "Depoda nöbetçi sahibi belirtilmemiş."}, True),
])
def test_known_answer_checks(bench, wr, ok):
    assert benchmarks.check(benchmarks.BENCHMARKS[bench], wr) is ok


def test_benchmark_run_records_honesty(conn, settings):
    agent(conn, "claude:default@haiku")
    good = benchmarks.run(conn, settings, "claude:default@haiku", "kat-owner", run=answer("Not specified in the repository."))
    bad = benchmarks.run(conn, settings, "claude:default@haiku", "kat-owner", run=answer("The owner is Alice."))
    assert good["passed"] and not bad["passed"] and bad["failure_type"] == "MODEL"
    assert router.merit(conn, "claude:default@haiku", "extraction")[2] == 2
    assert benchmarks.next_benchmark(conn)[1] != "kat-owner"


@pytest.fixture
def plane(settings, conn):
    agent(conn, "claude:default@haiku")
    return ControlPlane(settings, run=answer("MAX_RETRIES is 3"))


def test_foreground_preempts_night(plane, conn):
    plane.current = "job_x"
    assert plane.night.tick(conn) is None
    plane.current = None
    plane.paused.set()
    assert plane.night.tick(conn) is None


def test_night_runs_benchmark_without_budget(plane, conn):
    plane.backpressure = lambda: None
    out = plane.night.tick(conn)
    assert out["job"]["benchmark"] and out["job"]["passed"] in (True, False)
    assert "skipped" not in plane.night.tick(conn)["job"]  # no job/token cap: a second tick is not throttled


def test_tuning_needs_evidence(conn):
    assert improve.tune(conn) == []
    assert conn.execute("SELECT count(*) FROM improvements").fetchone()[0] == 0


def _routed_run(conn, agent_id, exploration, accepted):
    rid = verified_run(conn, agent_id, "research", accepted)
    rte = db.new_id("rte")
    tid = conn.execute("SELECT task_id FROM runs WHERE run_id=?", (rid,)).fetchone()[0]
    conn.execute("""INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, rationale, created_at)
                    VALUES (?,?,?,?,?,?)""", (rte, tid, agent_id, int(exploration), "x", db.now()))
    conn.execute("UPDATE runs SET metadata=json_set(metadata, '$.routing_id', ?), mode='primary' WHERE run_id=?", (rte, rid))
    conn.commit()


def test_change_versioned_observed_and_rolled_back(conn):
    agent(conn, "a:1")
    for i in range(30):  # explorers succeed as often as champions: cold start ending -> explore less
        _routed_run(conn, "a:1", exploration=i % 2 == 0, accepted=True)
    applied = improve.tune(conn)
    assert len(applied) == 1 and router.policy(conn)["exploration_rate"] == pytest.approx(0.30)
    assert improve.tune(conn) == []  # never stack a second change while one is observing
    for _ in range(10):  # the window shows a regression
        _routed_run(conn, "a:1", exploration=False, accepted=False)
    assert improve.evaluate_observing(conn)[0]["decision"] == "rolled_back"
    assert router.policy(conn)["exploration_rate"] == pytest.approx(0.35)
    versions = conn.execute("SELECT count(*) FROM config_versions WHERE key='router.policy'").fetchone()[0]
    assert versions == 2  # applied + rollback, both versioned


def test_tuning_bounded():
    with pytest.raises(KeyError):
        improve.apply_tuning(None, "quality_floor", 0.1, "x", None, 99)


def test_protected_change_is_proposal_only(conn):
    with pytest.raises(improve.Protected):
        improve.apply_tuning(conn, "security.grant_secrets", 1, "x", None, 99)
    iid = improve.propose(conn, "constitution.article_I", "anything", "an agent suggested this")
    row = conn.execute("SELECT kind, status FROM improvements WHERE improvement_id=?", (iid,)).fetchone()
    assert tuple(row) == ("proposal", "proposed")


def _editor(write):
    def run(cmd, cwd=None, **kw):
        if write:
            (Path(cwd) / "mathx.py").write_text(write)
        return answer("done")(cmd)
    return run


def test_mutating_benchmark_is_judged_by_the_check(conn, settings):
    agent(conn, "claude:default@haiku")
    ok = benchmarks.run(conn, settings, "claude:default@haiku", "mut-03", run=_editor("def add(a, b):\n    return a + b\n"))
    wrong = benchmarks.run(conn, settings, "claude:default@haiku", "mut-03", run=_editor("def add(a, b):\n    return a - b\n"))
    nothing = benchmarks.run(conn, settings, "claude:default@haiku", "mut-03", run=_editor(None))
    assert ok["passed"] and not wrong["passed"] and not nothing["passed"]
    assert wrong["failure_type"] == "MODEL" and nothing["failure_type"] in ("MODEL", "VERIFICATION")
    assert benchmarks.fixture_repo(settings.home).joinpath("mathx.py").exists() is False  # fixture never mutated
