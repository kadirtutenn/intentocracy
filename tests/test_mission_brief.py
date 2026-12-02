import socket
import threading

import pytest

from intentocracy import db
from intentocracy.config import load_settings
from intentocracy.daemon import Client, ControlPlane, serve
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


def _free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


@pytest.fixture
def plane(tmp_path, monkeypatch, conn):
    monkeypatch.setenv("INTENTOCRACY_PORT", str(_free_port()))
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    s = load_settings()
    agent(conn, "claude:default@haiku")
    httpd, pl = serve(s, ControlPlane(s, run=claude_runner()), block=False)
    yield s, pl, Client(s)
    pl.stopping.set()
    httpd.shutdown()


def test_mission_brief(plane, tmp_path):
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    out = c.post("/intents", {"text": "summarize app.py", "project": str(proj),
                              "verify": ["test -f app.py"], "wait": True}, timeout=60)
    assert out["state"] == "ARCHIVED"
    m = c.get(f"/missions/{out['mission_id']}")
    assert "briefs" in m
    assert isinstance(m["briefs"], list) and m["briefs"]
    b = m["briefs"][0]
    assert "skills" in b
    assert "prompt_tokens" in b
    assert isinstance(b["prompt_tokens"], int)