from datetime import datetime, timedelta, timezone

from intentocracy import agentalerts, registry
from tests.helpers import agent


def _agent(conn, agent_id, status, model="m", reason="OAuth session expired"):
    agent(conn, agent_id)
    conn.execute("UPDATE agents SET status=?, healthy=?, model=?, status_reason=? WHERE agent_id=?",
                 (status, int(status == "healthy"), model, reason, agent_id))
    conn.commit()


def test_group_down_only_when_nothing_healthy(conn):
    _agent(conn, "claude:a", "unhealthy")
    _agent(conn, "claude:b", "unhealthy")
    _agent(conn, "opencode:free-1", "healthy", "opencode/x")
    _agent(conn, "opencode:go-1", "quota_unavailable", "opencode-go/y", "This API key has expired.")
    _agent(conn, "codex:old", "unsupported")
    down = agentalerts.down_groups(conn)
    assert set(down) == {"claude", "opencode:opencode-go"}
    assert down["claude"]["fix_command"] == "claude auth login" and down["claude"]["kind"] == "auth"
    assert down["opencode:opencode-go"]["kind"] == "quota"


def test_repeats_every_12h_until_answered(conn):
    _agent(conn, "claude:a", "unhealthy")
    t0 = datetime.now(timezone.utc)
    assert [a["group"] for a in agentalerts.due(conn, t0)] == ["claude"]
    assert agentalerts.due(conn, t0 + timedelta(hours=11)) == []
    assert len(agentalerts.due(conn, t0 + timedelta(hours=13))) == 1


def test_no_problem_is_silent_until_recovery(conn):
    _agent(conn, "claude:a", "unhealthy")
    agentalerts.ack(conn, "claude", "no_problem")
    assert agentalerts.due(conn, datetime.now(timezone.utc) + timedelta(days=3)) == []
    registry.set_status(conn, "claude:a", "healthy", "ok")
    assert agentalerts.due(conn) == []                       # recovered: the old answer is forgotten
    registry.set_status(conn, "claude:a", "unhealthy", "expired again")
    assert len(agentalerts.due(conn)) == 1


def test_fix_restarts_the_clock_and_rejects_unknown_action(conn):
    _agent(conn, "claude:a", "unhealthy")
    agentalerts.ack(conn, "claude", "fix")
    assert agentalerts.due(conn, datetime.now(timezone.utc) + timedelta(hours=1)) == []
    assert agentalerts.agents_to_recheck(conn, "claude") == ["claude:a"]
    try:
        agentalerts.ack(conn, "claude", "later")
        raise AssertionError("accepted a bad action")
    except ValueError:
        pass
