import pytest

from intentocracy import db, improve, maintenance, router
from tests.helpers import agent, verified_run


def test_tuning_needs_evidence(conn):
    assert improve.tune(conn) == []
    assert conn.execute("SELECT count(*) FROM improvements").fetchone()[0] == 0


def _routed_run(conn, agent_id, exploration, accepted):
    rid = verified_run(conn, agent_id, "research", accepted)
    rte = db.new_id("rte")
    tid = conn.execute("SELECT task_id FROM runs WHERE run_id=?", (rid,)).fetchone()[0]
    conn.execute("""INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, rationale, created_at)
                    VALUES (?,?,?,?,?,?)""", (rte, tid, agent_id, int(exploration), "x", db.now()))
    conn.execute("UPDATE runs SET metadata=json_set(metadata, '$.routing_id', ?), mode='primary' WHERE run_id=?", (rte, rid))
    conn.commit()


def test_change_versioned_observed_and_rolled_back(conn):
    agent(conn, "a:1")
    for i in range(30):  # explorers succeed as often as champions: cold start ending -> explore less
        _routed_run(conn, "a:1", exploration=i % 2 == 0, accepted=True)
    applied = improve.tune(conn)
    assert len(applied) == 1 and router.policy(conn)["exploration_rate"] == pytest.approx(0.30)
    assert improve.tune(conn) == []  # never stack a second change while one is observing
    for _ in range(10):  # the window shows a regression
        _routed_run(conn, "a:1", exploration=False, accepted=False)
    assert improve.evaluate_observing(conn)[0]["decision"] == "rolled_back"
    assert router.policy(conn)["exploration_rate"] == pytest.approx(0.35)
    versions = conn.execute("SELECT count(*) FROM config_versions WHERE key='router.policy'").fetchone()[0]
    assert versions == 2  # applied + rollback, both versioned


def test_tuning_bounded():
    with pytest.raises(KeyError):
        improve.apply_tuning(None, "quality_floor", 0.1, "x", None, 99)


def test_protected_change_is_proposal_only(conn):
    with pytest.raises(improve.Protected):
        improve.apply_tuning(conn, "security.grant_secrets", 1, "x", None, 99)
    iid = improve.propose(conn, "constitution.article_I", "anything", "an agent suggested this")
    row = conn.execute("SELECT kind, status FROM improvements WHERE improvement_id=?", (iid,)).fetchone()
    assert tuple(row) == ("proposal", "proposed")


def test_maintenance_expires_permissions_once(conn):
    conn.execute("INSERT INTO permissions(permission_id, subject, capability, granted_by, expires_at, created_at) VALUES (?,?,?,?,?,?)",
                 ("perm_1", "a:1", "write", "sovereign", "2000-01-01T00:00:00Z", db.now()))
    conn.commit()
    assert maintenance.run(conn)["expired_permissions"] == 1
    assert maintenance.run(conn)["expired_permissions"] == 0  # already recorded, not re-announced
