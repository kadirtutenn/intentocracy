import subprocess
import sys

import pytest

from intentocracy import adapters, registry
from tests.helpers import agent

AGY_LIMIT = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 138h6m35s."


def test_reset_window_is_read_from_the_provider_text():
    assert registry.quota_reset_at("no window here") is None
    assert registry.quota_reset_at(AGY_LIMIT) > registry.db.now()


def _agy(conn, agent_id, model):
    agent(conn, agent_id)
    conn.execute("UPDATE agents SET adapter='agy', model=? WHERE agent_id=?", (model, agent_id))
    conn.commit()


def test_agy_quota_is_one_account_pool_and_a_probe_cannot_reopen_it(conn):
    _agy(conn, "agy:default@default", "default")
    _agy(conn, "agy:default@opus", "claude-opus-4-6-thinking")
    assert registry.set_pool_status(conn, "agy:default@default", "quota_unavailable", AGY_LIMIT) == ["agy:default@opus"]
    assert registry.quota_blocked(conn, "agy:default@opus")
    registry.record_probe(conn, "agy:default@opus", True, {})
    assert registry.healthy_agents(conn) == []
    assert "agy:default@opus" not in registry.needs_probe(conn)


def _cmd(events):
    code = "import json,time\nfor e in %r:\n print(json.dumps(e), flush=True)\ntime.sleep(30)" % (events,)
    return [sys.executable, "-c", code]


def test_agent_exploring_without_editing_is_stopped_early():
    ev = [{"type": "tool_use", "part": {"tool": "read"}}] * 3
    with pytest.raises(adapters.Wandered):
        adapters._run_watched(_cmd(ev), cwd=".", timeout=20, limit=3)


def test_an_agent_that_edits_is_left_alone():
    ev = [{"type": "tool_use", "part": {"tool": "read"}}] * 2 + [{"type": "tool_use", "part": {"tool": "edit"}}]
    with pytest.raises(subprocess.TimeoutExpired):
        adapters._run_watched(_cmd(ev), cwd=".", timeout=3, limit=3)
