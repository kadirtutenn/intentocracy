"""ControlPlane.tokens() splits canonical spend by run mode."""
from intentocracy import db
from intentocracy.config import load_settings
from intentocracy.daemon import ControlPlane
from tests.helpers import agent, task
from tests.test_spine import claude_runner


def test_tokens_by_mode(tmp_path, monkeypatch):
    monkeypatch.setenv("INTENTOCRACY_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("INTENTOCRACY_EMBEDDING_BACKEND", "none")
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    settings = load_settings()
    conn = db.connect(settings.db_path)
    agent(conn, "claude:default@haiku")
    plane = ControlPlane(settings, run=claude_runner())

    t = db.now()
    for mode, tokens in (("primary", 300), ("shadow", 70)):
        mid, tid = task(conn)
        conn.execute(
            "INSERT INTO runs(run_id, mission_id, task_id, agent_id, mode, started_at, ended_at, status, cost) "
            "VALUES (?,?,?,?,?,?,?,?,?)",
            (db.new_id("run"), mid, tid, "claude:default@haiku", mode, t, t, "done", db.dumps({"total_tokens": tokens})),
        )
    conn.commit()

    by_mode = plane.tokens(conn, since="1970-01-01T00:00:00Z")["by_mode"]
    assert set(by_mode) == {"primary", "shadow", "replay", "verification"}
    assert by_mode["primary"] == {"known": 300, "estimated_unknown": 0, "unknown_runs": 0, "total": 300}
    assert by_mode["shadow"] == {"known": 70, "estimated_unknown": 0, "unknown_runs": 0, "total": 70}
    assert by_mode["replay"]["total"] == 0
    assert by_mode["verification"]["total"] == 0
