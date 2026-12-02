from intentocracy import breakers, db
from tests.helpers import agent, task


def _run(conn, agent_id, digest, failure_type):
    mid, tid = task(conn)
    t = db.now()
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, failure_type, metadata)
                    VALUES (?,?,?,?,?,?,?,?,?)""",
                 (db.new_id("run"), mid, tid, agent_id, t, t, "failed", failure_type, db.dumps({"mandate_digest": digest})))
    conn.commit()


def test_non_agent_failures_do_not_count(conn):
    agent(conn, "a:1")
    for ft in ("ENVIRONMENT", "VERIFICATION", "DEPENDENCY"):
        _run(conn, "a:1", "md1", ft)
    assert breakers.identical_failures(conn, "md1", "a:1") == 0
    assert breakers.blocked_reason(conn, "md1", "a:1") is None


def test_agent_failures_count(conn):
    agent(conn, "a:1")
    for ft in ("ENVIRONMENT", "VERIFICATION", "DEPENDENCY", "MODEL", "TOOL"):
        _run(conn, "a:1", "md1", ft)
    assert breakers.identical_failures(conn, "md1", "a:1") == 2
    assert breakers.blocked_reason(conn, "md1", "a:1") is not None


def test_scoped_to_digest_and_agent(conn):
    agent(conn, "a:1")
    agent(conn, "b:1")
    _run(conn, "a:1", "md1", "MODEL")
    _run(conn, "a:1", "md2", "TOOL")
    _run(conn, "b:1", "md1", "MODEL")
    assert breakers.identical_failures(conn, "md1", "a:1") == 1
