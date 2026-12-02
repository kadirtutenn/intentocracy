import pytest

from intentocracy import db, taskgraph


@pytest.fixture
def g(tmp_path):
    conn = db.connect(tmp_path / "t.db")
    db.migrate(conn)
    return conn, taskgraph.root(conn)


def test_root_is_idempotent(g):
    conn, mid = g
    assert taskgraph.root(conn) == mid


def test_ready_respects_deps_value_and_retries(g):
    conn, mid = g
    taskgraph.add(conn, mid, "a", "first", value=5, scope="S")
    taskgraph.add(conn, mid, "b", "needs a", deps=["a"], value=9, scope="S")
    taskgraph.add(conn, mid, "c", "big but valuable", value=8, scope="L")
    assert [t["plan_key"] for t in taskgraph.ready(conn, mid)] == ["a", "c"]      # b blocked by a; 5/1 beats 8/4
    taskgraph.mark(conn, mid, "a", "DONE")
    assert taskgraph.ready(conn, mid)[0]["plan_key"] == "b"
    taskgraph.mark(conn, mid, "b", "RUNNING"); taskgraph.mark(conn, mid, "b", "NEW")
    taskgraph.mark(conn, mid, "b", "RUNNING"); taskgraph.mark(conn, mid, "b", "NEW")
    assert "b" not in [t["plan_key"] for t in taskgraph.ready(conn, mid)]          # retry budget spent
    taskgraph.mark(conn, mid, "c", "BLOCKED", blocker="needs secret")
    assert taskgraph.summary(conn, mid)["blocked"] == {"c": "needs secret"}


def test_unknown_dependency_rejected(g):
    conn, mid = g
    with pytest.raises(ValueError):
        taskgraph.add(conn, mid, "x", "y", deps=["nope"])


def test_dag_many_predecessors_and_cycles(g):
    conn, mid = g
    taskgraph.add(conn, mid, "a", "a"); taskgraph.add(conn, mid, "b", "b")
    taskgraph.add(conn, mid, "c", "c", deps=["a", "b"])
    taskgraph.mark(conn, mid, "a", "DONE")
    assert "c" not in [t["plan_key"] for t in taskgraph.ready(conn, mid)]          # needs both
    taskgraph.mark(conn, mid, "b", "DONE")
    assert "c" in [t["plan_key"] for t in taskgraph.ready(conn, mid)]
    with pytest.raises(ValueError, match="cycle"):
        taskgraph.add(conn, mid, "a", "a", deps=["c"])


def test_step_done_then_blocked_continues_independent(g):
    conn, mid = g
    taskgraph.add(conn, mid, "bad", "fails", value=9, verification=["x"])
    taskgraph.add(conn, mid, "ok", "works", value=1)
    calls = []

    def runner(body):
        calls.append(body["text"])
        return {"accepted": "works" in body["text"], "agent_id": "a", "run_id": "r", "failure_type": "MODEL"}
    assert taskgraph.step(conn, mid, "/p", runner)["key"] == "bad"       # attempt 1 -> back to NEW
    assert taskgraph.step(conn, mid, "/p", runner)["key"] == "bad"       # attempt 2 -> BLOCKED
    assert taskgraph.step(conn, mid, "/p", runner)["key"] == "ok"        # independent work continues
    assert taskgraph.step(conn, mid, "/p", runner) is None
    s = taskgraph.summary(conn, mid)
    assert s["by_state"] == {"BLOCKED": 1, "DONE": 1} and "bad" in s["blocked"]


def test_unfixable_origin_blocks_without_a_second_attempt(conn):
    from intentocracy import taskgraph
    mid = taskgraph.root(conn)
    taskgraph.add(conn, mid, "t", "do it")
    calls = []

    def runner(body):
        calls.append(1)
        return {"accepted": False, "failure_type": "VERIFICATION", "evidence": {"origin": "unproven"}, "run_id": "run_x"}
    taskgraph.step(conn, mid, "/p", runner)
    assert taskgraph.summary(conn, mid)["by_state"] == {"BLOCKED": 1} and taskgraph.step(conn, mid, "/p", runner) is None
    assert len(calls) == 1
