import pytest

from intentocracy import db, orchestrator, plane, sysrouter, taskgraph
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner

KEY = "sys:threshold:agent_router"


def events(conn, kind):
    return conn.execute("SELECT count(*) FROM events WHERE kind=?", (kind,)).fetchone()[0]


def test_threshold_breach_opens_one_task_and_own_fix_resolves_it(conn):
    plane.promote(conn, "agent_router", "t", force=True)          # enforce with no evidence: readiness fails
    s = sysrouter.scan(conn)
    assert s["opened"] == [KEY] and s["open"][0]["own_fix"]
    assert sysrouter.scan(conn)["opened"] == [] and events(conn, "system.problem") == 1   # logged once, not every scan
    assert taskgraph.root(conn) != taskgraph.root(conn, text=sysrouter.ROOT_TEXT)   # never picked by `graph step`
    out = sysrouter.fix(conn, KEY)
    assert out["by"] == "system" and out["resolved"] and plane.mode(conn, "agent_router") == "shadow"
    assert sysrouter.open_problems(conn) == []
    plane.promote(conn, "agent_router", "t", force=True)          # recurs: the same task reopens
    assert sysrouter.scan(conn)["opened"] == [KEY]


def test_errors_go_to_an_agent_and_clear_after_the_fix(conn):
    db.record_event(conn, "daemon.discovery_error", {"error": "boom"})
    key = "sys:errors:daemon.discovery_error"
    assert sysrouter.scan(conn)["opened"] == [key]
    with pytest.raises(ValueError):
        sysrouter.fix(conn, key)                                  # no built-in remedy
    seen = []
    out = sysrouter.fix(conn, key, agent="x:1", runner=lambda b: seen.append(b) or {"accepted": True, "agent_id": "x:1"})
    assert seen[0]["agent"] == "x:1" and "boom" in seen[0]["text"]
    assert out["resolved"]                                        # errors before the fix no longer count
    db.record_event(conn, "daemon.discovery_error", {"error": "again"})
    assert sysrouter.scan(conn)["opened"] == [key]


def test_failed_agent_fix_blocks_the_task(conn):
    db.record_event(conn, "daemon.discovery_error", {"error": "boom"})
    sysrouter.scan(conn)
    out = sysrouter.fix(conn, "sys:errors:daemon.discovery_error", use_agent=True,
                        runner=lambda b: {"accepted": False, "state": "FAILED", "message": "no"})
    assert not out["resolved"] and sysrouter.open_problems(conn)[0]["state"] == "BLOCKED"


def test_named_agent_is_the_only_candidate(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku"), agent(conn, "claude:default@sonnet")
    proj = git_repo(tmp_path / "proj")
    out = orchestrator.run_intent(conn, settings, "summarize app.py", proj, run=claude_runner(), agent="claude:default@sonnet")
    assert out.agent_id == "claude:default@sonnet"
    out = orchestrator.run_intent(conn, settings, "summarize app.py", proj, run=claude_runner(), agent="nope:1")
    assert out.state == "BLOCKED" and "nope:1 is not eligible" in out.message
