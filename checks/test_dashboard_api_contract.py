"""Machine-verifiable acceptance criteria for GET /tree and GET /tokens (regression: run_ac86cd0225f2 duplicated the
token accounting and issued queries per row). Not part of the default suite: it is the Sovereign's acceptance check for
that work, run with `uv run pytest -q checks/test_dashboard_api_contract.py`."""
import socket

import pytest

from intentocracy import breakers, db
from intentocracy.config import load_settings
from intentocracy.daemon import Client, ControlPlane, serve
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


@pytest.fixture
def env(tmp_path, monkeypatch):
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    monkeypatch.setenv("INTENTOCRACY_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("INTENTOCRACY_PORT", str(port))
    monkeypatch.setenv("INTENTOCRACY_EMBEDDING_BACKEND", "none")
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    settings = load_settings()
    conn = db.connect(settings.db_path)
    for a in ("claude:default@haiku", "codex:default@x"):
        agent(conn, a)
    statements = []
    orig = ControlPlane.conn
    def traced(self):
        c = orig(self)
        c.set_trace_callback(lambda q: statements.append(q))
        return c
    monkeypatch.setattr(ControlPlane, "conn", traced)
    httpd, plane = serve(settings, ControlPlane(settings, run=claude_runner()), block=False)
    yield settings, conn, Client(settings), statements, tmp_path
    plane.stopping.set()
    httpd.shutdown()


def seed(conn, tmp_path, projects, missions_each):
    t = db.now()
    for p in range(projects):
        pid = f"prj_{p}_{len(conn.execute('SELECT 1 FROM projects').fetchall())}"
        conn.execute("INSERT INTO projects(project_id, name, path, created_at, updated_at) VALUES (?,?,?,?,?)",
                     (pid, f"proj{p}", str(tmp_path / pid), t, t))
        for i in range(missions_each):
            iid, mid, tid, rid = (db.new_id("int"), db.new_id("mis"), db.new_id("tsk"), db.new_id("run"))
            conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, created_at) VALUES (?,?,?,?,?,?)",
                         (iid, f"req {i}", "x", "low", pid, t))
            conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                         (mid, iid, pid, "ARCHIVED", t, t))
            conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", (tid, mid, "research", "x", t))
            known = i % 3 != 0  # a third of the runs have unknown usage: it must never count as free
            cost = {"total_tokens": 100 * (i + 1)} if known else {"total_tokens": None, "legacy_tokens": {"tokens": 999}}
            usage = {"total_tokens": 100 * (i + 1)} if known else {"telemetry": "unknown"}  # as stored: legacy lives in cost
            conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, cost, usage)
                            VALUES (?,?,?,?,?,?,?,?,?)""", (rid, mid, tid, ("claude:default@haiku", "codex:default@x")[i % 2], t, t,
                                                              "done", db.dumps(cost), db.dumps(usage)))
    conn.commit()


def selects(statements):
    return [q for q in statements if q.lstrip().upper().startswith("SELECT")]


def test_tree_is_complete_and_nested(env):
    settings, conn, client, _, tmp = env
    seed(conn, tmp, 2, 4)
    tree = client.get("/tree")
    assert len(tree["projects"]) == 2
    missions = [m for p in tree["projects"] for m in p["missions"]]
    assert len(missions) == 8
    run = missions[0]["tasks"][0]["runs"][0]
    assert {"run_id", "agent_id", "status"} <= set(run) and missions[0]["tasks"][0]["description"]


def test_tree_does_not_query_per_row(env):
    settings, conn, client, statements, tmp = env
    seed(conn, tmp, 1, 3)
    statements.clear(); client.get("/tree"); small = len(selects(statements))
    seed(conn, tmp, 4, 12)  # 17x more missions, 4x more projects
    statements.clear(); client.get("/tree"); large = len(selects(statements))
    assert large == small, f"query count grew with the data ({small} -> {large}): per-row queries (N+1)"
    assert large <= 6


def test_token_totals_use_the_canonical_accounting_and_are_consistent(env):
    settings, conn, client, _, tmp = env
    seed(conn, tmp, 2, 6)
    tokens = client.get("/tokens")
    canon = breakers.tokens_spent(conn, "1970-01-01T00:00:00Z")
    today = tokens["today"]
    assert (today["known"], today["estimated_unknown"], today["unknown_runs"]) == \
        (canon["known"], canon["estimated_unknown"], canon["unknown_runs"])
    assert today["estimated_unknown"] > 0  # unknown usage is estimated, never zero
    for key in ("by_project", "by_agent"):
        assert sum(r["known"] for r in tokens[key]) == today["known"], key
        assert sum(r["estimated_unknown"] for r in tokens[key]) == today["estimated_unknown"], key
