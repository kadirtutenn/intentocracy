import json
import subprocess
import time

import pytest

from intentocracy import breakers, classify, db, orchestrator, security
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


def go(conn, settings, text, proj, run=None, **kw):
    return orchestrator.run_intent(conn, settings, text, proj, run=run or claude_runner(), **kw)


def test_token_usage_is_not_a_secret():
    assert security.required_capabilities("reduce token usage in the router") == []
    assert classify.rule_risk("reduce token usage in the router") is None
    assert security.required_capabilities("rotate the API key and the refresh token") == ["secrets"]


def test_expired_permission_blocks(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    text = "summarize app.py and download the latest docs"
    out = go(conn, settings, text, proj)
    assert out.state == "BLOCKED" and "network" in out.message
    security.grant(conn, "*", "network", scope=str(proj.resolve()), ttl_hours=-1)  # already expired
    assert go(conn, settings, text, proj).state == "BLOCKED"
    pid = security.grant(conn, "claude:default@haiku", "network", scope=str(proj.resolve()), ttl_hours=1)
    ok = go(conn, settings, text, proj)
    assert ok.state == "ARCHIVED"
    assert security.audit(conn, ok.run_id)["grants_used"] == [pid]
    security.revoke(conn, pid)
    assert go(conn, settings, text, proj).state == "BLOCKED"


def test_grant_scope_is_enforced(conn, settings, proj, tmp_path):
    agent(conn, "claude:default@haiku")
    security.grant(conn, "*", "network", scope=str(tmp_path / "elsewhere"))
    assert go(conn, settings, "summarize app.py and download the docs", proj).state == "BLOCKED"


def test_grant_scope_has_path_boundary(conn):
    security.grant(conn, "*", "network", scope="/Users/me/app/")
    assert security.active(conn, "a", "network", "/Users/me/app")
    assert security.active(conn, "a", "network", "/Users/me/app/sub")
    assert not security.active(conn, "a", "network", "/Users/me/app-prod")
    assert not security.active(conn, "a", "network", "/Users/me/APP")


def test_unfiltered_lane_read_only(conn, settings, proj):
    agent(conn, "claude:default@unfiltered", enforces=("read",), unfiltered=1)
    with pytest.raises(PermissionError):
        security.grant(conn, "claude:default@unfiltered", "secrets")
    assert go(conn, settings, "add a greeting to app.py", proj, allow_write=True).state == "BLOCKED"
    calls = []
    out = go(conn, settings, "summarize app.py", proj, run=claude_runner(calls=calls))
    assert out.agent_id == "claude:default@unfiltered" and out.state == "ARCHIVED"


def test_transient_provider_failure_parks_agent_and_routing_moves_on(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    agent(conn, "codex:default@x")
    def down(cmd, **kw):
        return subprocess.CompletedProcess(cmd, 1, json.dumps({"is_error": True, "result": "overloaded (529)"}), "")
    first = go(conn, settings, "summarize app.py", proj, run=down, max_attempts=1)
    parked = first.agent_id
    assert first.failure_type == "ENVIRONMENT"
    assert conn.execute("SELECT status FROM agents WHERE agent_id=?", (parked,)).fetchone()[0] == "temporarily_failed"
    nxt = go(conn, settings, "summarize part 9 of app.py", proj)
    assert nxt.agent_id != parked


def test_provider_storm_opens_circuit(conn):
    a = agent(conn, "claude:default@haiku")
    for _ in range(3):
        rid = verified_run_env(conn, "claude:default@haiku")
    assert breakers.provider_storm(conn, "claude")
    breakers.open_circuit(conn, "claude")
    row = conn.execute("SELECT status, metadata FROM agents WHERE agent_id='claude:default@haiku'").fetchone()
    assert row[0] == "temporarily_failed" and breakers.circuit_open({"metadata": db.loads(row[1])})


def verified_run_env(conn, agent_id):
    from tests.helpers import task
    mid, tid = task(conn)
    rid = db.new_id("run")
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, failure_type)
                    VALUES (?,?,?,?,?,?,'error','ENVIRONMENT')""", (rid, mid, tid, agent_id, db.now(), db.now()))
    conn.commit()
    return rid


def test_cost_spike_flagged(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    for i in range(3):
        go(conn, settings, f"explain part {i} of app.py", proj, verify_cmds=["true"])
    def heavy(cmd, **kw):
        out = {"result": json.dumps({"STATUS": "DONE", "RESULT": "x"}), "usage": {"input_tokens": 10_000_000, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")
    go(conn, settings, "explain part 7 of app.py", proj, run=heavy, verify_cmds=["true"])
    assert conn.execute("SELECT count(*) FROM events WHERE kind='breaker.cost_spike'").fetchone()[0] == 1


def test_daily_budget_blocks(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    go(conn, settings, "explain app.py", proj)
    db.set_config(conn, "budget.daily_tokens", 50, reason="test")
    out = go(conn, settings, "explain app.py again", proj)
    assert out.state == "BLOCKED" and "budget" in out.message


def test_redaction_everywhere(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    leak = "sk-ant-" + "a" * 40
    out = go(conn, settings, "explain app.py", proj, verify_cmds=["true"],
             run=claude_runner(raw=json.dumps({"STATUS": "DONE", "RESULT": f"found key {leak}"})))
    assert leak not in out.result
    dump = "".join(str(tuple(r)) for t in ("runs", "memory_documents", "evaluations")
                   for r in conn.execute(f"SELECT * FROM {t}"))
    assert leak not in dump and "[REDACTED]" in dump
    art = conn.execute("SELECT path FROM artifacts").fetchone()[0]
    assert leak not in open(art).read()


def test_reverse_engineering_needs_basis(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    # comprehension work runs inside its Mandate: no gate, read-only, limited to the project's own artifacts
    plain = go(conn, settings, "reverse engineer the config format of app.py", proj)
    assert plain.state != "BLOCKED" and plain.fingerprint["bucket"] == "authorized_reverse_engineering"
    # an authorization that was started must be complete; a prohibited action is a policy gate
    part = go(conn, settings, "reverse engineer the config format of app.py", proj, re_target="app.py")
    assert part.state == "BLOCKED" and "--re-basis" in part.message
    bad = go(conn, settings, "reverse engineer app.py and bypass its license check", proj)
    assert bad.state == "BLOCKED" and "prohibits" in bad.message
    ok = go(conn, settings, "reverse engineer the config format of app.py", proj, re_target="app.py",
            re_basis="user-owned software", re_purpose="interoperability")
    body = db.loads(conn.execute("SELECT body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?",
                                 (ok.mission_id,)).fetchone()[0])
    assert body["reverse_engineering"]["purpose"] == "interoperability"
    assert body["permissions"] == ["filesystem_read"] and "drm_bypass" in body["reverse_engineering"]["prohibited_actions"]
    assert "unknowns" in body["return_contract"]["fields"] and ok.fingerprint["bucket"] == "authorized_reverse_engineering"


def test_backpressure_defers_new_work(settings, conn, proj, monkeypatch):
    import socket
    from intentocracy.daemon import ControlPlane, serve
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    from dataclasses import replace
    st = replace(settings, port=port, ollaya_url="http://127.0.0.1:9")
    agent(conn, "claude:default@haiku")
    pl = ControlPlane(st, run=claude_runner())
    loaded = {"v": True}
    pl.backpressure = lambda: "load too high" if loaded["v"] else None
    pl.backpressure_poll_s = 0.1
    httpd, _ = serve(st, pl, block=False)
    try:
        job = pl.submit({"text": "summarize app.py", "project": str(proj)})
        time.sleep(0.6)
        assert pl.results[job]["state"] == "DEFERRED"
        loaded["v"] = False
        pl.done[job].wait(10)
        assert pl.results[job]["state"] == "ARCHIVED"
    finally:
        pl.stopping.set()
        httpd.shutdown()


def test_running_runs_count_against_the_budget(conn, settings, proj):
    from intentocracy import breakers
    agent(conn, "claude:default@haiku")
    go(conn, settings, "explain app.py", proj)
    known = conn.execute("SELECT json_extract(cost,'$.total_tokens') FROM runs").fetchone()[0]
    db.set_config(conn, "budget.daily_tokens", known * 2, reason="test")
    assert breakers.budget_exhausted(conn) is None
    conn.execute("UPDATE runs SET ended_at=NULL")   # still executing in a parallel mission: committed spend
    conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) SELECT 'run_x', mission_id, "
                 "task_id, agent_id, started_at, 'running' FROM runs")
    assert "budget" in breakers.budget_exhausted(conn)
