from intentocracy import agentusage, db
from tests.helpers import agent, task


def _run(conn, agent_id, accepted, failure_type=None, tokens=100, mode="primary", err=None):
    mid, tid = task(conn)
    rid, t = db.new_id("run"), db.now()
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, mode, started_at, ended_at, status, accepted, failure_type, cost)
                    VALUES (?,?,?,?,?,?,?,?,?,?,?)""", (rid, mid, tid, agent_id, mode, t, t, "done", accepted, failure_type,
                                                       db.dumps({"total_tokens": tokens})))
    if err:
        conn.execute("INSERT INTO failures(failure_id, run_id, failure_type, root_cause, created_at) VALUES (?,?,?,?,?)",
                     (db.new_id("fai"), rid, failure_type, db.dumps({"error": err}), t))
    conn.commit()


def test_provider_trouble_is_shown_but_never_scored(conn):
    agent(conn, "a:cheap")
    agent(conn, "a:dear")
    for _ in range(3):
        _run(conn, "a:cheap", 1, tokens=100)
    _run(conn, "a:cheap", None, "ENVIRONMENT", tokens=10)
    _run(conn, "a:cheap", None, "TOOL", tokens=10, err="Free usage limit reached. subscribe")   # old run filed as TOOL
    _run(conn, "a:cheap", 0, "MODEL", tokens=50)
    _run(conn, "a:dear", 1, tokens=1000)
    _run(conn, "a:dear", 0, "MODEL", tokens=1000)
    _run(conn, "a:dear", 1, tokens=1000, mode="replay")
    v = agentusage.view(conn)
    a = {x["agent_id"]: x for x in v["agents"]}
    assert (a["a:cheap"]["accepted"], a["a:cheap"]["provider"], a["a:cheap"]["model"]) == (3, 2, 1)
    assert a["a:cheap"]["scored"] == 4 and a["a:cheap"]["accept_rate"] == 0.75
    assert a["a:cheap"]["tokens_per_accepted"] == 123          # 370 tokens spent / 3 accepted, waste included
    assert a["a:cheap"]["pareto"] and not a["a:dear"]["pareto"] and a["a:dear"]["low_sample"]
    assert v["totals"] == {"primary_tokens": 2370, "replay_tokens": 1000}
    assert v["daily"][0]["accepted"] == 4 and v["agents"][0]["agent_id"] == "a:cheap"


def test_unreported_tokens_are_unknown_not_free(conn):
    agent(conn, "a:silent")
    _run(conn, "a:silent", 1, tokens=0)
    a = agentusage.view(conn)["agents"][0]
    assert a["tokens_per_accepted"] is None and not a["pareto"]
