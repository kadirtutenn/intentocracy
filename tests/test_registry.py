import json
import subprocess

import pytest

from intentocracy import db, registry

OPENCODE_LIST = """build (primary)
  [
  {"permission": "*"}
  ]
compaction (primary)
explore (subagent)
plan (primary)
summary (primary)
title (primary)
"""


def fake_run(cmd, **kw):
    if cmd[:3] == ["opencode", "agent", "list"]:
        return subprocess.CompletedProcess(cmd, 0, OPENCODE_LIST, "")
    return subprocess.CompletedProcess(cmd, 0, f"{cmd[0]} 1.2.3\n", "")


def which_of(*present):
    return lambda name: f"/bin/{name}" if name in present else None


@pytest.fixture
def codex_cache(tmp_path):
    p = tmp_path / "models_cache.json"
    p.write_text(json.dumps({"models": [{"slug": "gpt-5.6-luna", "visibility": "list"},
                                        {"slug": "gpt-reserve", "visibility": "hide"}]}))
    return p


def ids(rows):
    return {r["agent_id"] for r in rows}


def test_opencode_agent_list_parse():
    assert registry.opencode_agents(fake_run) == ["build", "plan"]


def test_discover_variants(conn, codex_cache, monkeypatch):
    monkeypatch.setattr(registry.sandbox, "available", lambda: False)
    rows = registry.discover(conn, which_of("claude", "codex", "opencode"), fake_run, {}, codex_cache)
    assert ids(rows) == {"claude:default@haiku", "claude:default@sonnet", "claude:default@opus", "claude:default@fable",
                         "codex:default@gpt-5.6-luna", "opencode:build@opencode/big-pickle",
                         "opencode:plan@opencode/big-pickle"}
    by = {r["agent_id"]: r for r in rows}
    assert by["opencode:plan@opencode/big-pickle"]["enforces"] == ["read"]
    assert by["claude:default@haiku"]["metadata"]["tier"] == 1 and by["claude:default@haiku"]["model"] == "haiku"


def test_missing_cli_marked_unhealthy(conn, codex_cache):
    registry.discover(conn, which_of("claude", "agy"), fake_run, {}, codex_cache)
    registry.discover(conn, which_of("claude"), fake_run, {}, codex_cache)
    assert conn.execute("SELECT healthy FROM agents WHERE agent_id='agy:default@default'").fetchone()[0] == 0


def test_failed_probe_survives_rediscovery(conn, codex_cache):
    registry.discover(conn, which_of("agy"), fake_run, {}, codex_cache)
    registry.record_probe(conn, "agy:default@default", False, {"error": "model unsupported"})
    registry.discover(conn, which_of("agy"), fake_run, {}, codex_cache)
    assert registry.healthy_agents(conn) == []
    registry.record_probe(conn, "agy:default@default", True, {})
    assert len(registry.healthy_agents(conn)) == 1


def test_version_probe_failure_tolerated(conn, codex_cache):
    def broken(cmd, **kw):
        raise subprocess.TimeoutExpired(cmd, 1)
    rows = registry.discover(conn, which_of("agy"), broken, {}, codex_cache)
    assert rows[0]["version"] is None


@pytest.mark.live
def test_discover_real(conn):
    assert any(a.startswith("claude:") for a in ids(registry.discover(conn)))


def test_os_sandbox_upgrades_enforcement(conn, codex_cache, monkeypatch):
    monkeypatch.setattr(registry.sandbox, "available", lambda: True)
    rows = {r["agent_id"]: r for r in registry.discover(conn, which_of("opencode", "agy"), fake_run, {}, codex_cache)}
    assert rows["opencode:build@opencode/big-pickle"]["enforces"] == ["read", "write"]
    assert rows["agy:default@default"]["enforces"] == ["read", "write"]


@pytest.mark.parametrize("err,status", [
    ('{"status":400,"error":{"message":"The \'gpt-6.1-sol\' model is not supported when using Codex"}}', "unsupported"),
    ("Fable 5.1 requires usage credits. Switch to another model", "quota_unavailable"),
    ("An active OpenCode Go subscription is required", "quota_unavailable"),
    ("The 'gpt-6-astra' model requires a newer version of Codex. Please upgrade", "unsupported"),
    ("rate limit exceeded (429)", "temporarily_failed"),
    ("timed out after 900s", "temporarily_failed"),
    ("contract not honored: blah", "unhealthy"),
])
def test_failure_classification(err, status):
    assert registry.classify_failure(err) == status


def test_candidates_not_routable_until_probed(conn, codex_cache):
    registry.discover(conn, which_of("claude"), fake_run, {}, codex_cache)
    assert registry.healthy_agents(conn) == []
    assert "claude:default@haiku" in registry.needs_probe(conn)
    registry.record_probe(conn, "claude:default@haiku", True, {})
    assert [a["agent_id"] for a in registry.healthy_agents(conn)] == ["claude:default@haiku"]
    registry.record_probe(conn, "claude:default@fable", False, {"error": "requires usage credits"})
    st = conn.execute("SELECT status FROM agents WHERE agent_id='claude:default@fable'").fetchone()[0]
    assert st == "quota_unavailable" and "claude:default@fable" not in registry.needs_probe(conn)


def test_not_installed_keeps_identity_and_reinstall_reverifies(conn, codex_cache):
    registry.discover(conn, which_of("agy"), fake_run, {}, codex_cache)
    registry.record_probe(conn, "agy:default@default", True, {})
    registry.discover(conn, which_of(), fake_run, {}, codex_cache)
    row = conn.execute("SELECT status FROM agents WHERE agent_id='agy:default@default'").fetchone()
    assert row[0] == "not_installed" and registry.healthy_agents(conn) == []
    registry.discover(conn, which_of("agy"), fake_run, {}, codex_cache)
    assert registry.needs_probe(conn) == ["agy:default@default"]


def test_temporarily_failed_reprobed_after_cooldown(conn, codex_cache):
    registry.discover(conn, which_of("agy"), fake_run, {}, codex_cache)
    registry.set_status(conn, "agy:default@default", "temporarily_failed", "429")
    assert registry.needs_probe(conn) == []
    conn.execute("UPDATE agents SET status_at='2000-01-01T00:00:00.000000Z'")
    assert registry.needs_probe(conn) == ["agy:default@default"]


def test_variant_withdrawn_by_installed_runtime_is_unsupported(conn, tmp_path):
    cache = tmp_path / "c.json"
    cache.write_text(json.dumps({"models": [{"slug": "gpt-a", "visibility": "list"}, {"slug": "gpt-b", "visibility": "list"}]}))
    registry.discover(conn, which_of("codex"), fake_run, {}, cache)
    cache.write_text(json.dumps({"models": [{"slug": "gpt-a", "visibility": "list"}]}))
    registry.discover(conn, which_of("codex"), fake_run, {}, cache)
    assert conn.execute("SELECT status FROM agents WHERE agent_id='codex:default@gpt-b'").fetchone()[0] == "unsupported"


def test_legacy_statuses_reclassified_from_probe_evidence(conn, codex_cache):
    from intentocracy import backfill
    registry.discover(conn, which_of("claude"), fake_run, {}, codex_cache)
    conn.execute("""UPDATE agents SET status='unhealthy', status_reason='legacy: unhealthy',
                    metadata=json_set(metadata, '$.probe', json('{"ok": false, "error": "requires usage credits"}'))
                    WHERE agent_id='claude:default@fable'""")
    conn.commit()
    assert backfill.agent_statuses(conn) == {"claude:default@fable": "quota_unavailable"}


def test_prune_removes_only_unseen_unreferenced_agents(conn):
    old = "2020-01-01T00:00:00.000000Z"
    for aid, seen in (("x:stale", old), ("x:fresh", db.now()), ("x:stale_with_champion", old)):
        conn.execute("INSERT INTO agents(agent_id, adapter, display_name, provider, model, last_seen, created_at) "
                     "VALUES (?,?,?,?,?,?,?)", (aid, "x", aid, "p", "m", seen, seen))
    conn.execute("INSERT INTO champions(bucket, agent_id, since) VALUES ('b','x:stale_with_champion',?)", (old,))
    assert registry.prune(conn) == ["x:stale"]


def test_agy_registers_every_listed_model_as_its_own_agent():
    def run(cmd, **kw):
        return subprocess.CompletedProcess(cmd, 0, "gemini-3.8-flash-low\tFlash\nclaude-opus-4-6-thinking\tOpus\n", "")
    assert registry.variants("agy", run) == [("default", "default", 2), ("default", "gemini-3.8-flash-low", 1),
                                             ("default", "claude-opus-4-6-thinking", 3)]


def test_variant_offered_again_after_withdrawal_must_be_reprobed(conn, tmp_path):
    cache = tmp_path / "c.json"
    both = {"models": [{"slug": "gpt-a", "visibility": "list"}, {"slug": "gpt-b", "visibility": "list"}]}
    cache.write_text(json.dumps(both))
    registry.discover(conn, which_of("codex"), fake_run, {}, cache)
    cache.write_text(json.dumps({"models": [{"slug": "gpt-a", "visibility": "list"}]}))
    registry.discover(conn, which_of("codex"), fake_run, {}, cache)
    cache.write_text(json.dumps(both))
    registry.discover(conn, which_of("codex"), fake_run, {}, cache)
    assert conn.execute("SELECT status FROM agents WHERE agent_id='codex:default@gpt-b'").fetchone()[0] == "unhealthy"
    assert "codex:default@gpt-b" in registry.needs_probe(conn)


def test_opencode_v2_roles_come_from_debug_agents_and_an_empty_listing_never_withdraws_variants():
    agents = json.dumps([{"id": "build", "mode": "primary", "hidden": False}, {"id": "plan", "mode": "primary", "hidden": False},
                         {"id": "title", "mode": "primary", "hidden": True}, {"id": "explore", "mode": "subagent"}])
    v2 = lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, agents if cmd[1:3] == ["debug", "agents"] else "usage text", "")
    assert registry.opencode_agents(v2) == ["build", "plan"]
    nothing = lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, "usage text", "")
    assert registry.opencode_agents(nothing) == ["build", "plan"]    # 2.x printed usage for `agent list`: 92 variants were withdrawn


def test_stale_negative_verdicts_are_reprobed_a_few_at_a_time(conn):
    for i in range(10):
        conn.execute("""INSERT INTO agents(agent_id, adapter, display_name, healthy, status, status_reason, status_at, last_seen, created_at)
                        VALUES (?,?,?,0,'unsupported','probe: bad flag','2026-01-01T00:00:00.000000Z',?, '2026-01-01T00:00:00.000000Z')""",
                     (f"opencode:build@m{i}", "opencode", "x", db.now()))
    conn.execute("""INSERT INTO agents(agent_id, adapter, display_name, healthy, status, status_reason, status_at, last_seen, created_at)
                    VALUES ('opencode:build@gone','opencode','x',0,'unsupported','r','2026-01-01T00:00:00.000000Z',
                    '2026-01-01T00:00:00.000000Z','2026-01-01T00:00:00.000000Z')""")      # not discovered lately: left alone
    conn.commit()
    due = registry.needs_probe(conn)
    assert len(due) == registry.REPROBE_PER_PASS and "opencode:build@gone" not in due


def test_expired_provider_key_is_unavailable_not_an_unexplained_error():
    from intentocracy import adapters
    out = json.dumps({"type": "error", "error": {"type": "provider.auth", "message": "This API key has expired."}})
    assert adapters.ADAPTERS["opencode"].extract(out, None)[2] == "This API key has expired."
    assert registry.classify_failure("This API key has expired.") == "quota_unavailable"


def test_second_temporary_probe_failure_stops_the_15_minute_retry(conn, codex_cache):
    registry.discover(conn, which_of("agy"), fake_run, {}, codex_cache)
    registry.record_probe(conn, "agy:default@default", False, {"error": "Model is unavailable."})
    registry.record_probe(conn, "agy:default@default", False, {"error": "Model is unavailable."})
    st = conn.execute("SELECT status FROM agents WHERE agent_id='agy:default@default'").fetchone()[0]
    assert st == "unhealthy"
