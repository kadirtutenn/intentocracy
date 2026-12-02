from intentocracy import db, metrics
from tests.helpers import agent


def mk(conn, root, parent, accepted, tokens, arm="control", calls=0):
    t = db.now()
    iid, mid, tid, rid = db.new_id("int"), db.new_id("mis"), db.new_id("tsk"), db.new_id("run")
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, parent_intent_id, created_at) VALUES (?,?,?,?,?,?)",
                 (iid, "x", "x", "low", parent, t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", (mid, iid, "NEW", t, t))
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", (tid, mid, "debugging", "x", t))
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, mode, cost, metadata)
                    VALUES (?,?,?,?,?,?,?,?,?,?,?)""",
                 (rid, mid, tid, "claude:default@haiku", t, t, "done", accepted, "primary",
                  db.dumps({"total_tokens": tokens, "wall_time_s": 2.0}), db.dumps({"effort": {"arm": arm, "applied": "low"}})))
    for _ in range(calls):
        conn.execute("INSERT INTO ollaya_decisions(decision_id, contract, contract_version, input_digest, intent_id, cached, created_at)"
                     " VALUES (?,?,?,?,?,0,?)", (db.new_id("oll"), "c", "1", "d", iid, t))
    conn.commit()
    return iid


def test_cost_per_accepted_counts_retries_as_cost(conn):
    agent(conn, "claude:default@haiku")
    a1 = mk(conn, None, None, 0, 1000, "treatment", calls=2)
    mk(conn, None, a1, 1, 500, "treatment", calls=1)      # retry under the same root, accepted
    mk(conn, None, None, 1, 400, "control")
    mk(conn, None, None, 0, 900, "control")               # never accepted: its tokens still count
    s = {r["arm"]: r for r in metrics.summary(conn)}
    assert s["treatment"]["outcomes"] == 1 and s["treatment"]["accepted"] == 1
    assert s["treatment"]["tokens_per_accepted"] == 1500 and s["treatment"]["attempts_per_outcome"] == 2.0
    assert s["treatment"]["decision_calls_per_outcome"] == 3.0
    assert s["control"]["outcomes"] == 2 and s["control"]["accept_rate"] == 0.5 and s["control"]["tokens_per_accepted"] == 1300


def test_unknown_tokens_stay_unknown(conn):
    agent(conn, "claude:default@haiku")
    mk(conn, None, None, 1, None, "control")
    mk(conn, None, None, 1, 100, "control")
    r = metrics.summary(conn)[0]
    assert r["token_coverage"] == 0.5 and r["tokens_per_accepted"] == 100


def _overhead(conn, mode, tokens):
    iid = mk(conn, None, None, None, tokens)
    conn.execute("UPDATE runs SET mode=? WHERE mission_id IN (SELECT mission_id FROM missions WHERE intent_id=?)", (mode, iid))
    conn.commit()


def test_aggregates_reconcile_with_runs(conn):
    agent(conn, "claude:default@haiku")
    a1 = mk(conn, None, None, 0, 1000)
    mk(conn, None, a1, 1, 500)                 # retry, accepted
    mk(conn, None, None, 1, None)              # unknown usage stays unknown
    mk(conn, None, None, 0, 300)
    _overhead(conn, "shadow", 700)             # measurement overhead is never part of an outcome
    _overhead(conn, "replay", None)
    r = metrics.reconcile(conn)
    assert r["ok"], r["checks"]
    assert (r["outcomes"], r["attempts"], r["accepted_outcomes"]) == (3, 4, 2)
    assert r["primary"]["known"] == 1800 and r["primary"]["unknown_runs"] == 1
    assert r["overhead"]["shadow"]["known"] == 700 and r["overhead"]["replay"]["unknown_runs"] == 1
    assert r["overall"]["known"] == 2500
    o = {x["root"]: x for x in metrics.outcomes(conn)}[a1]
    assert (o["known_tokens"], o["unknown_attempts"], o["tokens"]) == (1500, 0, 1500)
    ag = metrics.attempts_by_agent(conn)[0]
    assert (ag["attempts"], ag["accepted"], ag["rejected"], ag["unknown_attempts"]) == (4, 2, 2, 1)


def test_reconcile_detects_work_after_acceptance(conn):
    agent(conn, "claude:default@haiku")
    a1 = mk(conn, None, None, 1, 100)
    mk(conn, None, a1, 0, 100)                 # a retry after an accepted attempt is an accounting bug
    r = metrics.reconcile(conn)
    assert not r["ok"] and not r["checks"]["accepted_attempt_ends_the_chain"]


def test_components_stay_distinct_and_unknown_money_is_never_zero(conn):
    agent(conn, "claude:default@haiku")
    iid = mk(conn, None, None, 1, 1100)
    conn.execute("UPDATE runs SET cost=? WHERE mission_id IN (SELECT mission_id FROM missions WHERE intent_id=?)",
                 (db.dumps({"total_tokens": 1100, "input_fresh_tokens": 100, "cache_read_tokens": 900, "output_tokens": 100,
                            "monetary_estimated_usd": 0.02}), iid))
    iid2 = mk(conn, None, None, 1, 500)                     # runtime reports neither components nor money
    conn.commit()
    o = {x["root"]: x for x in metrics.outcomes(conn)}
    a, b = o[iid], o[iid2]
    assert (a["fresh_tokens"], a["cache_read_tokens"], a["output_tokens"]) == (100, 900, 100)
    assert a["money_estimated_usd"] == 0.02 and a["money_known_usd"] == 0 and a["money_unknown_attempts"] == 0
    assert b["money_unknown_attempts"] == 1 and b["component_unknown_attempts"] == 1
    r = metrics.reconcile(conn)
    assert r["ok"], r["checks"]
    row = metrics.summary(conn, "bucket")[0]
    assert row["cache_read_per_accepted"] == 450 and row["money_unknown_attempts"] == 1
