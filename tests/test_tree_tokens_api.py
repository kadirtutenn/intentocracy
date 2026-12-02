"""Tests for GET /tree and GET /tokens endpoints per docs/dashboard-spec.md."""
import socket
from datetime import datetime, timezone

import pytest

from intentocracy import breakers, db
from intentocracy.config import load_settings
from intentocracy.daemon import Client, ControlPlane, serve
from tests.helpers import agent
from tests.test_spine import claude_runner


@pytest.fixture
def env(tmp_path, monkeypatch):
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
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


def seed_data(conn, tmp_path, projects=2, missions_each=3):
    t = db.now()
    for p in range(projects):
        pid = f"prj_{p}_{len(conn.execute('SELECT 1 FROM projects').fetchall())}"
        pname = f"proj{p}"
        conn.execute(
            "INSERT INTO projects(project_id, name, path, stage, dominant_language, created_at, updated_at) "
            "VALUES (?,?,?,?,?,?,?)",
            (pid, pname, str(tmp_path / pid), "active", "python", t, t),
        )
        for i in range(missions_each):
            iid, mid, tid, rid = (db.new_id("int"), db.new_id("mis"), db.new_id("tsk"), db.new_id("run"))
            conn.execute(
                "INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, created_at) "
                "VALUES (?,?,?,?,?,?)",
                (iid, f"mission request {p}-{i}", "desired outcome", "low", pid, t),
            )
            conn.execute(
                "INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) "
                "VALUES (?,?,?,?,?,?)",
                (mid, iid, pid, "ARCHIVED" if i % 2 == 0 else "RUNNING", t, t),
            )
            conn.execute(
                "INSERT INTO tasks(task_id, mission_id, bucket, description, state, created_at) "
                "VALUES (?,?,?,?,?,?)",
                (tid, mid, "research", f"task desc {p}-{i}", "done", t),
            )
            known = (p * missions_each + i) % 3 != 0
            if known:
                cost = {"total_tokens": 150 * (i + 1), "wall_time_s": 2.5 * (i + 1)}
                usage = {"total_tokens": 150 * (i + 1)}
            else:
                cost = {"total_tokens": None, "legacy_tokens": {"tokens": 800}, "wall_time_s": 1.0}
                usage = {"telemetry": "unknown"}

            aid = ("claude:default@haiku", "codex:default@x")[i % 2]
            conn.execute(
                "INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, cost, usage) "
                "VALUES (?,?,?,?,?,?,?,?,?)",
                (rid, mid, tid, aid, t, t, "done", db.dumps(cost), db.dumps(usage)),
            )
    conn.commit()


def selects(statements):
    return [q for q in statements if q.lstrip().upper().startswith("SELECT")]


def test_tree_hierarchy_nodes_and_fields(env):
    """GET /tree returns complete hierarchy: project > mission > task > run

    with state/status, agent, duration, and normalized tokens on each node.
    """
    settings, conn, client, _, tmp = env
    seed_data(conn, tmp, projects=2, missions_each=3)

    res = client.get("/tree?include_temp=1")
    assert "projects" in res
    projects = res["projects"]
    assert len(projects) == 2

    for p in projects:
        assert p["project_id"] and p["name"]
        assert "state" in p and "status" in p
        assert "duration_s" in p and "duration" in p
        assert "tokens" in p and "normalized_tokens" in p
        assert len(p["missions"]) == 3

        # Check rollup to project
        assert p["tokens"] == sum(m["tokens"] for m in p["missions"])
        assert p["duration_s"] == sum(m["duration_s"] for m in p["missions"])

        for m in p["missions"]:
            assert m["mission_id"] and m["project_id"] == p["project_id"]
            assert "state" in m and "status" in m
            assert "raw_request" in m and m["raw_request"]
            assert "duration_s" in m and "duration" in m
            assert "tokens" in m and "normalized_tokens" in m
            assert len(m["tasks"]) >= 1

            # Check rollup to mission
            assert m["tokens"] == sum(t["tokens"] for t in m["tasks"])
            assert m["duration_s"] == sum(t["duration_s"] for t in m["tasks"])

            for t in m["tasks"]:
                assert t["task_id"] and t["mission_id"] == m["mission_id"]
                assert "state" in t and "status" in t
                assert "description" in t and t["description"]
                assert "duration_s" in t and "duration" in t
                assert "tokens" in t and "normalized_tokens" in t
                assert len(t["runs"]) >= 1

                for r in t["runs"]:
                    assert r["run_id"] and r["task_id"] == t["task_id"]
                    assert r["agent_id"] and "agent" in r
                    assert r["status"] and "state" in r
                    assert "duration_s" in r and "duration" in r
                    assert "tokens" in r and "normalized_tokens" in r


def test_tree_efficiency_no_n_plus_one_queries(env):
    """GET /tree must not perform N+1 queries; query count is constant (<= 6 SELECTs)."""
    settings, conn, client, statements, tmp = env
    seed_data(conn, tmp, projects=1, missions_each=2)
    statements.clear()
    client.get("/tree?include_temp=1")
    small_count = len(selects(statements))

    # Seed substantially more data (projects and missions)
    seed_data(conn, tmp, projects=4, missions_each=8)
    statements.clear()
    client.get("/tree?include_temp=1")
    large_count = len(selects(statements))

    assert large_count == small_count, f"Queries grew ({small_count} -> {large_count})"
    assert large_count <= 6, f"Too many queries: {large_count}"


def test_tree_filter_by_project(env):
    """GET /tree?project=... filters to only the specified project."""
    settings, conn, client, _, tmp = env
    seed_data(conn, tmp, projects=2, missions_each=2)

    res = client.get("/tree?project=proj0")
    assert len(res["projects"]) == 1
    assert res["projects"][0]["name"] == "proj0"


def test_tree_empty_database(env):
    """GET /tree on empty database returns an empty projects array."""
    settings, conn, client, _, tmp = env
    res = client.get("/tree?include_temp=1")
    assert res == {"projects": []}


def test_tokens_accounting_canonical_and_consistent(env):
    """GET /tokens returns canonical spend: today, by_project, and by_agent.

    Unknown usage is estimated, never zero. Sums match today total.
    """
    settings, conn, client, _, tmp = env
    seed_data(conn, tmp, projects=2, missions_each=6)

    tokens = client.get("/tokens")
    assert "today" in tokens
    assert "by_project" in tokens
    assert "by_agent" in tokens

    today = tokens["today"]
    canon = breakers.tokens_spent(conn, "1970-01-01T00:00:00Z")

    assert (today["known"], today["estimated_unknown"], today["unknown_runs"]) == (
        canon["known"],
        canon["estimated_unknown"],
        canon["unknown_runs"],
    )
    # Lessons / spec: unknown usage is estimated, never zero
    assert today["estimated_unknown"] > 0
    assert today["total"] == today["known"] + today["estimated_unknown"]

    # Sums by project and by agent match canonical today totals
    for key in ("by_project", "by_agent"):
        assert sum(r["known"] for r in tokens[key]) == today["known"], key
        assert sum(r["estimated_unknown"] for r in tokens[key]) == today["estimated_unknown"], key
        assert sum(r["total"] for r in tokens[key]) == today["total"], key


def test_tokens_filter_since(env):
    """GET /tokens?since=... filters by the given timestamp."""
    settings, conn, client, _, tmp = env
    seed_data(conn, tmp, projects=1, missions_each=2)

    now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT00:00:00.000000Z")
    tokens = client.get(f"/tokens?since={now_iso}")
    assert tokens["today"]["known"] > 0 or tokens["today"]["estimated_unknown"] > 0

    # Far future since should return 0 spend
    future = "2099-01-01T00:00:00.000000Z"
    tokens_future = client.get(f"/tokens?since={future}")
    assert tokens_future["today"]["known"] == 0
    assert tokens_future["today"]["estimated_unknown"] == 0
    assert tokens_future["today"]["total"] == 0


def test_tokens_empty_database(env):
    """GET /tokens on empty database returns zeroed today totals."""
    settings, conn, client, _, tmp = env
    tokens = client.get("/tokens")
    assert tokens["today"]["known"] == 0
    assert tokens["today"]["estimated_unknown"] == 0
    assert tokens["today"]["unknown_runs"] == 0
    assert tokens["today"]["total"] == 0
