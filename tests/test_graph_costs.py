from intentocracy import db, taskgraph
from tests.helpers import agent, verified_run


def test_graph_costs(tmp_path):
    conn = db.connect(tmp_path / "t.db")
    agent(conn, "claude:default")                                           # runs.agent_id is a foreign key
    mid = taskgraph.root(conn)
    taskgraph.add(conn, mid, "a", "costed task")
    taskgraph.add(conn, mid, "b", "never run")
    known = verified_run(conn, "claude:default", "code", True, cost={"total_tokens": 1200})
    unknown = verified_run(conn, "claude:default", "code", False)          # no total_tokens recorded
    taskgraph.mark(conn, mid, "a", "RUNNING")
    taskgraph.mark(conn, mid, "a", "NEW", runs=[unknown])
    taskgraph.mark(conn, mid, "a", "RUNNING")
    taskgraph.mark(conn, mid, "a", "DONE", runs=[known])
    c = taskgraph.costs(conn, mid)
    assert c["a"] == {"attempts": 2, "runs": [unknown, known], "known_tokens": 1200, "unknown_attempts": 1}
    assert c["b"] == {"attempts": 0, "runs": [], "known_tokens": 0, "unknown_attempts": 0}
