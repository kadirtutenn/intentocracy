import socket
import threading
import time

import pytest

from intentocracy import cli, db, states
from intentocracy.config import load_settings
from intentocracy.daemon import Client, ControlPlane, Runner, serve
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


@pytest.fixture
def plane(tmp_path, monkeypatch, conn):
    monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")  # unreachable: deterministic fallback
    s = load_settings()
    agent(conn, "claude:default@haiku")
    httpd, pl = serve(s, ControlPlane(s, run=claude_runner()), block=False)
    yield s, pl, Client(s)
    pl.stopping.set()
    httpd.shutdown()


def test_api_loopback_only(settings):
    from dataclasses import replace
    with pytest.raises(ValueError):
        ControlPlane(replace(settings, host="0.0.0.0"))


def test_intent_through_api(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    out = c.post("/intents", {"text": "summarize app.py", "project": str(proj), "verify": ["test -f app.py"],
                              "wait": True}, timeout=60)
    assert out["state"] == "ARCHIVED" and out["agent_id"] == "claude:default@haiku"
    m = c.get(f"/missions/{out['mission_id']}")
    assert [e["to"] for e in m["events"] if e["kind"] == "mission.transition"][-1] == "ARCHIVED"
    assert "claude:default@haiku" in c.get(f"/runs/{out['run_id']}/why")["why"]
    assert c.get("/status")["missions"] == {"ARCHIVED": 1}


def test_restart_recovery(settings, conn, tmp_path):
    t = db.now()
    agent(conn, "a:1")
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i','x','x','low',?)", (t,))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m','i','RUNNING',?,?)", (t, t))
    conn.execute("INSERT INTO tasks(task_id, mission_id, description, created_at) VALUES ('t','m','x',?)", (t,))
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status)
                    VALUES ('r','m','t','a:1',?,'running')""", (t,))
    conn.commit()
    pl = ControlPlane(settings)
    assert pl.recovered == ["m"]
    assert conn.execute("SELECT state FROM missions WHERE mission_id='m'").fetchone()[0] == "FAILED"
    assert tuple(conn.execute("SELECT status, failure_type FROM runs WHERE run_id='r'").fetchone()) == ("interrupted", "ENVIRONMENT")
    assert conn.execute("SELECT failure_type FROM failures WHERE run_id='r'").fetchone()[0] == "ENVIRONMENT"
    ControlPlane(settings)  # idempotent: a second recovery adds no duplicate attribution
    assert conn.execute("SELECT count(*) FROM failures WHERE run_id='r'").fetchone()[0] == 1


def test_pause_resume(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    c.post("/pause")
    job = c.post("/intents", {"text": "summarize app.py", "project": str(proj)})["job_id"]
    time.sleep(0.6)
    assert c.get(f"/jobs/{job}")["state"] == "QUEUED"
    c.post("/resume")
    pl.done[job].wait(10)
    assert c.get(f"/jobs/{job}")["state"] in ("ARCHIVED", "VERIFYING")


def test_cli_requires_plane_for_mutations(settings, monkeypatch, tmp_path, capsys):
    monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))
    assert cli.main(["run", "summarize", "--project", str(tmp_path)]) == 2
    assert "control plane not running" in capsys.readouterr().err


def test_cli_uses_plane(plane, tmp_path, capsys):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    assert cli.main(["run", "summarize app.py", "--project", str(proj), "--verify", "true"]) == 0
    assert "ARCHIVED" in capsys.readouterr().out


def test_approvals_and_grant(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    out = c.post("/intents", {"text": "fix the bug in app.py", "project": str(proj), "allow_write": False, "wait": True})
    assert out["state"] == "BLOCKED"
    ap = c.get("/approvals")
    assert ap[0]["mission_id"] == out["mission_id"] and "--allow-write" in ap[0]["reason"]
    pl._run_override = claude_runner(writes={"fix.txt": "x"})
    job = c.post(f"/missions/{out['mission_id']}/grant", {"allow_write": True, "verify": ["test -f fix.txt"]})["job_id"]
    pl.done[job].wait(10)
    assert c.get(f"/jobs/{job}")["state"] == "ARCHIVED"
    assert c.get(f"/missions/{out['mission_id']}")["state"] == "CANCELLED"


def test_runner_kill_stops_child():
    r = Runner()
    result = {}
    t = threading.Thread(target=lambda: result.setdefault("p", r.bound("job_x")(["sleep", "30"], timeout=60)))
    t.start()
    time.sleep(0.3)
    assert r.kill("job_x") == 1
    t.join(5)
    assert not t.is_alive() and result["p"].returncode != 0


def _raw(s, method, path, headers, body=b""):
    import http.client
    c = http.client.HTTPConnection("127.0.0.1", s.port, timeout=5)
    c.request(method, path, body=body, headers=headers)
    r = c.getresponse()
    return r.status, r.read()


def test_api_rejects_browser_style_requests(plane):
    s, pl, c = plane
    token = pl.token
    # CSRF-style text/plain POST without the token
    assert _raw(s, "POST", "/permissions/grant", {"Content-Type": "text/plain"}, b'{"subject":"*","capability":"network"}')[0] == 403
    # JSON but no token
    assert _raw(s, "POST", "/intents", {"Content-Type": "application/json"}, b'{"text":"x"}')[0] == 403
    # DNS rebinding: right token is irrelevant when Host is not loopback; reads are protected too
    assert _raw(s, "GET", "/agents", {"Host": "evil.example:7341", "X-Intentocracy-Token": token})[0] == 403
    assert _raw(s, "GET", "/agents", {})[0] == 403
    assert _raw(s, "GET", "/health", {})[0] == 200
    assert _raw(s, "GET", "/agents", {"X-Intentocracy-Token": token})[0] == 200
    import os, stat
    from intentocracy.daemon import token_path
    assert stat.S_IMODE(os.stat(token_path(s)).st_mode) == 0o600


def test_job_exception_closes_mission(plane, tmp_path, monkeypatch):
    s, pl, c = plane
    from intentocracy import orchestrator as orch
    proj = git_repo(tmp_path / "proj")
    def boom(*a, **k):
        raise OSError("disk full")
    monkeypatch.setattr(orch.memory, "store_artifact", boom)
    out = c.post("/intents", {"text": "summarize app.py", "project": str(proj), "wait": True}, timeout=30)
    assert out["state"] == "ERROR" and out["mission_id"]
    assert c.get(f"/missions/{out['mission_id']}")["state"] == "FAILED"


def test_cancel_kills_only_the_owner(plane, tmp_path):
    s, pl, c = plane
    conn = pl.conn()
    t = db.now()
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i9','x','x','low',?)", (t,))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m9','i9','READY',?,?)", (t, t))
    conn.commit()
    pl.current, pl.job_missions["job_other"] = "job_other", "m_other"
    assert c.post("/missions/m9/cancel")["state"] == "CANCELLED"
    assert "job_other" not in pl.runner.cancelled


def test_cancelled_job_cannot_spawn():
    from intentocracy.daemon import JobCancelled
    r = Runner()
    r.kill("job_y")
    with pytest.raises(JobCancelled):
        r.bound("job_y")(["true"])


def test_supervision_endpoints(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    out = c.post("/intents", {"text": "summarize app.py", "project": str(proj), "verify": ["true"], "wait": True})
    m = c.get("/missions?origin=all")[0]
    assert m["agent_id"] == out["agent_id"] and m["verification"] == "passed" and m["execution"] == "completed"
    assert m["duration_s"] is not None and m["cost"]["telemetry"] == "usage/2" and m["why"].startswith(out["agent_id"])
    a = next(x for x in c.get("/agents") if x["agent_id"] == out["agent_id"])
    assert a["status"] == "healthy" and a["evidence"][0]["bucket"] == m["bucket"]
    mem = c.get("/memory/health")
    assert mem["fts"]["status"] == "healthy" and mem["mode"].startswith("fts_only")  # tests run without an embedder
    n = c.get("/night")
    assert set(n["budgets"]) >= {"jobs_last_hour", "background_tokens_24h"} and "recent_jobs" in n
    assert "router" in c.get("/policy")


def test_tree_endpoint(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    out = c.post("/intents", {"text": "summarize app.py", "project": str(proj), "verify": ["true"], "wait": True})
    tree = c.get("/tree?include_temp=1")
    assert "projects" in tree
    assert len(tree["projects"]) >= 1
    p = next(x for x in tree["projects"] if x["name"] == "proj" or x["project_id"])
    assert len(p["missions"]) >= 1
    m = p["missions"][0]
    assert m["mission_id"] == out["mission_id"]
    assert len(m["tasks"]) >= 1
    t = m["tasks"][0]
    assert len(t["runs"]) >= 1
    r = t["runs"][0]
    assert r["run_id"] == out["run_id"]
    assert r["agent_id"] == out["agent_id"]


def test_tokens_endpoint(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    c.post("/intents", {"text": "summarize app.py", "project": str(proj), "verify": ["true"], "wait": True})
    tokens = c.get("/tokens")
    assert "today" in tokens and "by_project" in tokens and "by_agent" in tokens
    today = tokens["today"]
    assert "known" in today and "estimated_unknown" in today and "unknown_runs" in today
    assert sum(r["known"] for r in tokens["by_project"]) == today["known"]
    assert sum(r["estimated_unknown"] for r in tokens["by_project"]) == today["estimated_unknown"]
    assert sum(r["known"] for r in tokens["by_agent"]) == today["known"]
    assert sum(r["estimated_unknown"] for r in tokens["by_agent"]) == today["estimated_unknown"]


def test_follow_up_with_attachment_reuses_pipeline(plane, tmp_path):
    s, pl, c = plane
    conn = db.connect(s.db_path)
    proj = git_repo(tmp_path / "proj")
    first = c.post("/intents", {"text": "summarize app.py", "project": str(proj), "origin": "notch", "wait": True}, timeout=60)
    note = tmp_path / "notes.txt"
    note.write_text("please focus on the greeting; token=ghp_abcdefghijklmnopqrstuvwxyz0123456789")
    mandates_before = conn.execute("SELECT count(*) FROM mandates WHERE task_id=?", (first["task_id"],)).fetchone()[0]
    second = c.post("/intents", {"text": "now explain the greeting", "follow_up_of": first["mission_id"],
                                 "artifacts": [{"path": str(note)}], "origin": "notch", "wait": True}, timeout=60)
    assert second["mission_id"] != first["mission_id"] and second["state"] == "ARCHIVED"
    row = conn.execute("SELECT follow_up_of FROM missions WHERE mission_id=?", (second["mission_id"],)).fetchone()
    assert row[0] == first["mission_id"]  # project resolved from the parent, not supplied
    art = conn.execute("SELECT a.path, ia.name FROM intent_artifacts ia JOIN artifacts a USING(artifact_id) WHERE ia.intent_id=?",
                       (second["intent_id"],)).fetchone()
    assert art[1] == "notes.txt" and "ghp_" not in open(art[0]).read()
    mdt = db.loads(conn.execute("SELECT body FROM mandates WHERE task_id=?", (second["task_id"],)).fetchone()[0])
    assert len(mdt["artifact_refs"]) == 1 and any(i["type"] == "followup" for i in mdt["inputs"])
    # the parent's mandates are untouched; the follow-up writes like every task that does not opt out
    assert conn.execute("SELECT count(*) FROM mandates WHERE task_id=?", (first["task_id"],)).fetchone()[0] == mandates_before
    assert "filesystem_write" in mdt["permissions"]
    conn.close()


def test_follow_up_rejects_unknown_parent_and_secret_files(plane, tmp_path):
    s, pl, c = plane
    with pytest.raises(Exception):
        c.post("/intents", {"text": "x", "follow_up_of": "mis_nope", "wait": True})
    key = tmp_path / ".ssh" / "id_rsa"
    key.parent.mkdir()
    key.write_text("secret")
    with pytest.raises(Exception):
        c.post("/intents", {"text": "x", "project": str(tmp_path), "artifacts": [{"path": str(key)}], "wait": True})


def test_event_feed_replay_dedup_and_notifications(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    first = c.get("/events")
    assert first["events"] == [] or first["next_cursor"] >= 0
    base = c.get("/events?limit=500")["next_cursor"]
    out = c.post("/intents", {"text": "summarize app.py", "project": str(proj), "wait": True}, timeout=60)
    a = c.get(f"/events?after={base}&limit=500")
    ids = [e["event_id"] for e in a["events"]]
    assert ids and len(ids) == len(set(ids)) and [e["cursor"] for e in a["events"]] == sorted(e["cursor"] for e in a["events"])
    assert c.get(f"/events?after={a['next_cursor']}")["events"] == []  # resume is exact: nothing repeated
    mid_cut = a["events"][len(ids) // 2]["cursor"]
    tail = c.get(f"/events?after={mid_cut}&limit=500")["events"]
    assert [e["event_id"] for e in tail] == ids[len(ids) // 2 + 1:]  # replay from any cursor is the same suffix
    n = c.get(f"/notifications?after={base}")["notifications"]
    done = [x for x in n if x["kind"] == "completed"]
    assert len(done) == 1 and done[0]["mission_id"] == out["mission_id"]
    assert {x["type"] for x in done[0]["actions"]} == {"open", "follow_up"} and done[0]["suggestions"]
    assert c.get(f"/notifications?after={a['next_cursor']}")["notifications"] == []


def test_sse_stream_resumes_from_last_event_id(plane, tmp_path):
    import http.client
    s, pl, c = plane
    pl.heartbeat_s = 0.3
    proj = git_repo(tmp_path / "proj")
    c.post("/intents", {"text": "summarize app.py", "project": str(proj), "wait": True}, timeout=60)
    cut = c.get("/events?limit=3")["next_cursor"]

    def read_stream(last_id, want):
        h = http.client.HTTPConnection(s.host, s.port, timeout=10)
        h.request("GET", "/events/stream", headers={"X-Intentocracy-Token": pl.token, "Last-Event-ID": str(last_id)})
        r, ids = h.getresponse(), []
        while len(ids) < want:
            line = r.readline().decode()
            if line.startswith("id: "):
                ids.append(int(line[4:]))
        h.close()
        return ids

    ids = read_stream(cut, 3)
    assert ids[0] > cut and ids == sorted(ids)  # nothing at or before the cursor is replayed


def _slow_plane(tmp_path, monkeypatch, conn, started, release):
    monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    s = load_settings()
    agent(conn, "claude:default@haiku")
    fast = claude_runner()
    holder = {}

    def run(cmd, **kw):
        pl = holder["pl"]
        started.set()
        pl.runner.bound(pl.current)(["sleep", "30"], timeout=40) if not release.is_set() else None
        return fast(cmd, **kw)
    pl = ControlPlane(s, run=run)
    holder["pl"] = pl
    httpd, pl = serve(s, pl, block=False)
    return s, pl, httpd, Client(s)


def test_revoke_stops_the_run_using_that_grant(tmp_path, monkeypatch, conn):
    from intentocracy import security
    started, release = threading.Event(), threading.Event()
    s, pl, httpd, c = _slow_plane(tmp_path, monkeypatch, conn, started, release)
    try:
        proj = git_repo(tmp_path / "proj")
        pid = security.grant(conn, "claude:default@haiku", "git_write", scope=str(proj.resolve()))
        job = c.post("/intents", {"text": "git push the summary of app.py", "project": str(proj), "read_only": True})["job_id"]
        assert started.wait(20)
        out = c.post(f"/permissions/{pid}/revoke", {})
        assert len(out["stopped_runs"]) == 1
        assert pl.done[job].wait(20)
        res = c.get(f"/jobs/{job}")
        assert res["state"] == "CANCELLED"
        m = c.get(f"/missions/{res.get('mission_id') or pl.job_missions[job]}")
        assert m["state"] == "CANCELLED"
        assert any(e["kind"] == "security.revoke_propagated" for e in m["events"])
        assert any(e.get("reason") == f"grant {pid} revoked by the Sovereign" for e in m["events"])
    finally:
        pl.stopping.set()
        httpd.shutdown()


def test_follow_up_to_running_mission_queues_and_leaves_its_mandate_alone(tmp_path, monkeypatch, conn):
    started, release = threading.Event(), threading.Event()
    s, pl, httpd, c = _slow_plane(tmp_path, monkeypatch, conn, started, release)
    try:
        proj = git_repo(tmp_path / "proj")
        job1 = c.post("/intents", {"text": "summarize app.py", "project": str(proj)})["job_id"]
        assert started.wait(20)
        mid = pl.job_missions[job1]
        before = conn.execute("SELECT mandate_id, digest FROM mandates WHERE task_id IN (SELECT task_id FROM tasks WHERE mission_id=?)",
                              (mid,)).fetchall()
        job2 = c.post("/intents", {"text": "also check the imports", "follow_up_of": mid, "origin": "dashboard"})["job_id"]
        assert c.get(f"/jobs/{job2}")["state"] == "QUEUED" and pl.current == job1  # single executor: it waits its turn
        after = conn.execute("SELECT mandate_id, digest FROM mandates WHERE task_id IN (SELECT task_id FROM tasks WHERE mission_id=?)",
                             (mid,)).fetchall()
        assert [tuple(r) for r in before] == [tuple(r) for r in after]
        release.set()
        pl.runner.kill(job1)  # let the sleeping first run end
        assert pl.done[job1].wait(20) and pl.done[job2].wait(30)
        m2 = pl.job_missions[job2]
        assert conn.execute("SELECT follow_up_of FROM missions WHERE mission_id=?", (m2,)).fetchone()[0] == mid
    finally:
        pl.stopping.set()
        httpd.shutdown()


def test_notch_intent_resolves_project_and_agent_itself(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "widgetshop")
    c.post("/intents", {"text": "summarize app.py", "project": str(proj), "wait": True}, timeout=60)  # history exists
    out = c.post("/intents", {"text": "what does widgetshop do?", "origin": "notch", "wait": True}, timeout=60)
    assert out["state"] in ("ARCHIVED", "VERIFYING") and out["agent_id"] == "claude:default@haiku"
    ev = [e for e in c.get(f"/missions/{out['mission_id']}")["events"] if e["kind"] == "intent.project_resolved"]
    assert ev and ev[0]["how"] == "named" and ev[0]["project"] == str(proj.resolve())
