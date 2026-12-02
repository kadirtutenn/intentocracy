from intentocracy import db, feed
from tests.helpers import agent, task


def test_graph_includes_agent_id_role_files_check_state(conn):
    agent(conn, "opencode:build@big-pickle", enforces=("read", "write"))
    mid, tid = task(conn)
    rid = db.new_id("run")
    t = db.now()
    conn.execute(
        """INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, verified, cost)
           VALUES (?,?,?,?,?,?,?,?,1,?)""",
        (rid, mid, tid, "opencode:build@big-pickle", t, t, "done", 1, db.dumps({})),
    )
    conn.execute("UPDATE agents SET metadata=? WHERE agent_id=?", (db.dumps({"role": "helper"}), "opencode:build@big-pickle"))
    conn.execute(
        """INSERT INTO events(event_id, intent_id, mission_id, run_id, agent_id, kind, payload, ts)
           VALUES (?,?,?,?,?,?,?,?)""",
        (
            db.new_id("evt"),
            conn.execute("SELECT intent_id FROM missions WHERE mission_id=?", (mid,)).fetchone()[0],
            mid,
            rid,
            "opencode:build@big-pickle",
            "run.brief",
            db.dumps({"files": ["src/intentocracy/feed.py"], "checks": ["uv run pytest -q tests/test_graph_agents.py"]}),
            t,
        ),
    )
    conn.commit()
    g = feed.graph(conn, mid)
    node = [n for n in g["nodes"] if n["id"] == mid][0]
    assert node["agent_id"] == "opencode:build@big-pickle"
    assert node["role"] == "helper"
    assert node["files"] == ["src/intentocracy/feed.py"]
    assert node["check"] == "uv run pytest -q tests/test_graph_agents.py"
    assert node["state"]
