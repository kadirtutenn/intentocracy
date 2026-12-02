import json
import socket
import pytest

from intentocracy import cli, db, states, taskgraph
from intentocracy.config import load_settings
from intentocracy.daemon import Client, ControlPlane, serve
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


def test_get_graph_returns_summary(plane):
    s, pl, c = plane
    res = c.get("/graph")
    assert isinstance(res, dict)
    assert "mission_id" in res
    assert "by_state" in res
    assert "next" in res
    assert "blocked" in res
    assert isinstance(res["by_state"], dict)
    assert isinstance(res["next"], list)
    assert isinstance(res["blocked"], dict)


def test_post_graph_add(plane):
    s, pl, c = plane
    res = c.post("/graph/add", {"key": "t1", "description": "task 1", "value": 8, "risk": "low", "scope": "S"})
    assert res["key"] == "t1"
    assert "task_id" in res and res["task_id"].startswith("tsk_")

    summary = c.get("/graph")
    assert "t1" in summary["next"]

    # Dependent task
    res2 = c.post("/graph/add", {"key": "t2", "description": "task 2", "deps": ["t1"], "value": 10})
    assert res2["key"] == "t2"
    # t2 should not be in ready/next yet because t1 is not DONE
    ready = [t["plan_key"] for t in c.get("/graph/next")]
    assert "t1" in ready
    assert "t2" not in ready


def test_post_graph_add_validation(plane):
    s, pl, c = plane
    # Missing key
    with pytest.raises(Exception):
        c.post("/graph/add", {"description": "no key provided"})

    # Unknown dependency
    with pytest.raises(Exception):
        c.post("/graph/add", {"key": "t_err", "description": "err", "deps": ["unknown_key"]})

    # Dependency cycle
    c.post("/graph/add", {"key": "c1", "description": "c1"})
    c.post("/graph/add", {"key": "c2", "description": "c2", "deps": ["c1"]})
    with pytest.raises(Exception):
        c.post("/graph/add", {"key": "c1", "description": "c1", "deps": ["c2"]})


def test_post_graph_mark(plane):
    s, pl, c = plane
    c.post("/graph/add", {"key": "t_mark", "description": "to mark"})
    res = c.post("/graph/mark", {"key": "t_mark", "state": "RUNNING"})
    assert res["state"] == "RUNNING"

    res = c.post("/graph/mark", {"key": "t_mark", "state": "DONE"})
    assert res["state"] == "DONE"

    summary = c.get("/graph")
    assert summary["by_state"].get("DONE", 0) >= 1
    assert "t_mark" not in summary["next"]

    # Mark with blocker
    c.post("/graph/add", {"key": "t_block", "description": "to block"})
    c.post("/graph/mark", {"key": "t_block", "state": "BLOCKED", "blocker": "needs human approval"})
    summary = c.get("/graph")
    assert summary["blocked"].get("t_block") == "needs human approval"


def test_post_graph_mark_validation(plane):
    s, pl, c = plane
    # Unknown key
    with pytest.raises(Exception):
        c.post("/graph/mark", {"key": "nonexistent_key", "state": "DONE"})

    # Invalid state
    with pytest.raises(Exception):
        c.post("/graph/mark", {"key": "t_mark", "state": "INVALID_STATE"})

    # Missing state
    with pytest.raises(Exception):
        c.post("/graph/mark", {"key": "t_mark"})


def test_graph_next(plane):
    s, pl, c = plane
    c.post("/graph/add", {"key": "a", "description": "first", "value": 5, "scope": "S"})
    c.post("/graph/add", {"key": "b", "description": "needs a", "deps": ["a"], "value": 9, "scope": "S"})
    c.post("/graph/add", {"key": "c", "description": "big task", "value": 8, "scope": "L"})

    next_get = c.get("/graph/next")
    assert isinstance(next_get, list)
    keys = [t["plan_key"] for t in next_get]
    assert keys == ["a", "c"]  # b blocked by a; 5/1 beats 8/4

    # POST /graph/next should return the same
    next_post = c.post("/graph/next", {"n": 2})
    assert [t["plan_key"] for t in next_post] == ["a", "c"]


def test_graph_step(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    pl._run_override = claude_runner(writes={"out.txt": "x"})   # implementation work must change the tree
    c.post("/graph/add", {"key": "step_t", "description": "summarize app.py", "verification": ["test -f out.txt"]})

    res = c.post("/graph/step", {"project": str(proj)})
    assert res is not None
    assert res["key"] == "step_t"
    assert res["outcome"]["accepted"] is True

    summary = c.get("/graph")
    assert summary["by_state"].get("DONE", 0) >= 1

    # Step again when no tasks are ready
    res_empty = c.post("/graph/step", {"project": str(proj)})
    assert res_empty["key"] is None


def test_cli_uses_daemon_when_up(plane, tmp_path, monkeypatch):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")

    # Spy on Client.post and Client.get to verify CLI uses daemon
    posts = []
    gets = []
    orig_post = Client.post
    orig_get = Client.get

    def spy_post(self, path, body=None, timeout=30):
        posts.append((path, body))
        return orig_post(self, path, body, timeout=timeout)

    def spy_get(self, path, timeout=10):
        gets.append(path)
        return orig_get(self, path, timeout=timeout)

    monkeypatch.setattr(Client, "post", spy_post)
    monkeypatch.setattr(Client, "get", spy_get)

    # 1. CLI graph add
    assert cli.main(["graph", "add", "cli_t1", "CLI added task", "--value", "8"]) == 0
    assert any(p[0] == "/graph/add" and p[1].get("key") == "cli_t1" for p in posts)

    # 2. CLI graph next
    assert cli.main(["graph", "next"]) == 0
    assert any("/graph/next" in g for g in gets)

    # 3. CLI graph mark
    assert cli.main(["graph", "mark", "cli_t1", "RUNNING"]) == 0
    assert any(p[0] == "/graph/mark" and p[1].get("key") == "cli_t1" and p[1].get("state") == "RUNNING" for p in posts)

    # 4. CLI graph mark DONE
    assert cli.main(["graph", "mark", "cli_t1", "DONE"]) == 0
    assert any(p[0] == "/graph/mark" and p[1].get("key") == "cli_t1" and p[1].get("state") == "DONE" for p in posts)

    # 5. CLI graph summary & default
    assert cli.main(["graph", "summary"]) == 0
    assert any(g == "/graph" for g in gets)
    assert cli.main(["graph"]) == 0

    # 6. CLI graph step
    pl._run_override = claude_runner(writes={"out.txt": "x"})
    assert cli.main(["graph", "add", "cli_step", "summarize app.py", "--verify", "test -f out.txt"]) == 0
    assert cli.main(["graph", "step", "--project", str(proj)]) == 0
    assert any(p[0] == "/graph/step" for p in posts)

    # Verify daemon reflects all changes
    summary = c.get("/graph")
    assert summary["by_state"].get("DONE", 0) >= 2


def test_cli_offline_and_no_plane(settings, monkeypatch, capsys):
    monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))

    # Mutating command without daemon and without --offline fails with code 2
    assert cli.main(["graph", "mark", "t_down", "DONE"]) == 2
    assert "control plane not running" in capsys.readouterr().err

    assert cli.main(["graph", "add", "t_down", "fail desc"]) == 2
    assert "control plane not running" in capsys.readouterr().err

    assert cli.main(["graph", "step"]) == 2
    assert "control plane not running" in capsys.readouterr().err

    # With --offline: executes directly against SQLite
    assert cli.main(["graph", "add", "off_1", "offline task", "--offline"]) == 0
    assert cli.main(["graph", "mark", "off_1", "DONE", "--offline"]) == 0
    assert cli.main(["graph", "next", "--offline"]) == 0
    assert cli.main(["graph", "summary", "--offline"]) == 0
    assert cli.main(["graph", "show", "--offline"]) == 0
