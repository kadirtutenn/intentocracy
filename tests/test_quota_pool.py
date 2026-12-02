import pytest

from intentocracy import mandate, registry, verify
from intentocracy.adapters import Agy
from tests.helpers import agent

LIMIT = "Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models."


def test_free_usage_limit_is_a_provider_failure_and_quota():
    assert any(k in LIMIT.lower() for k in verify.PROVIDER_ERRORS)
    assert registry.classify_failure(LIMIT) == "quota_unavailable"


def _opencode(conn, agent_id, model):
    agent(conn, agent_id)
    conn.execute("UPDATE agents SET model=? WHERE agent_id=?", (model, agent_id))
    conn.commit()


def test_quota_marks_the_whole_pool_not_one_variant(conn):
    _opencode(conn, "opencode:build@opencode/beam-free", "opencode/beam-free")
    _opencode(conn, "opencode:build@opencode/glm-free", "opencode/glm-free")
    _opencode(conn, "opencode:build@opencode-go/glm", "opencode-go/glm")   # a different allowance
    agent(conn, "codex:default@gpt")
    hit = registry.set_pool_status(conn, "opencode:build@opencode/beam-free", "quota_unavailable", LIMIT)
    assert hit == ["opencode:build@opencode/glm-free"]
    assert {a["agent_id"] for a in registry.healthy_agents(conn)} == {"opencode:build@opencode-go/glm", "codex:default@gpt"}


def test_non_quota_failure_stays_on_one_agent(conn):
    _opencode(conn, "opencode:build@opencode/a", "opencode/a")
    _opencode(conn, "opencode:build@opencode/b", "opencode/b")
    assert registry.set_pool_status(conn, "opencode:build@opencode/a", "temporarily_failed", "429") == []
    assert [a["agent_id"] for a in registry.healthy_agents(conn)] == ["opencode:build@opencode/b"]


def test_lowercase_keys_are_a_fallback_never_a_replacement():
    r = mandate.parse_worker_return('```json\n{"status": "done", "confidence": 0.8}\n```')
    assert r["STATUS"] == "DONE" and r["CONFIDENCE"] == 0.8
    r = mandate.parse_worker_return('{"status": "x"} {"STATUS": "PARTIAL"}')
    assert r["STATUS"] == "PARTIAL"
    assert mandate.parse_worker_return('{"foo": 1}') is None


def test_agy_empty_reply_with_denied_tool_is_an_error():
    out = '{"status":"SUCCESS","response":"","usage":{"total_tokens":1},"denied_actions":[{"action":"read_file"}]}'
    final, _, err = Agy().extract(out, None)
    assert err == "permission denied in headless mode: read_file"
    ok = '{"status":"SUCCESS","response":"hi","usage":{"total_tokens":1},"denied_actions":[{"action":"read_file"}]}'
    assert Agy().extract(ok, None)[2] is None
