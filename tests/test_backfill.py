from pathlib import Path

from intentocracy import backfill, db, memory, router
from tests.helpers import agent, task

FIX = Path(__file__).parent / "fixtures"


def legacy_run(conn, settings, status, accepted, worker_status, *, artifact=None, adapter_agent="claude:default@haiku"):
    if not conn.execute("SELECT 1 FROM agents WHERE agent_id=?", (adapter_agent,)).fetchone():
        agent(conn, adapter_agent)
    mid, tid = task(conn, "research")
    rid = db.new_id("run")
    meta = {"artifacts": [memory.store_artifact(conn, settings.home, artifact)]} if artifact else {}
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, verified,
                    worker_return, cost, metadata) VALUES (?,?,?,?,?,?,?,?,1,?,?,?)""",
                 (rid, mid, tid, adapter_agent, db.now(), db.now(), status, accepted,
                  db.dumps({"STATUS": worker_status} if worker_status else None),
                  db.dumps({"tokens": 999, "input_tokens": 990, "output_tokens": 9, "wall_time_s": 3.0}), db.dumps(meta)))
    conn.execute("""INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, counts_for_merit, created_at)
                    VALUES (?,?,?,?,?,?)""", (db.new_id("evl"), rid, "deterministic", 1, 1, db.now()))
    conn.commit()
    return rid


def row(conn, rid):
    return conn.execute("SELECT * FROM runs WHERE run_id=?", (rid,)).fetchone()


def test_unparsed_acceptance_withdrawn(conn, settings):
    rid = legacy_run(conn, settings, "unparsed", 1, None)
    out = backfill.run_semantics(conn)
    r = row(conn, rid)
    assert out["acceptance_withdrawn"] == [rid]
    assert (r["execution_status"], r["verification_status"], r["accepted"], r["acceptance_source"]) == ("unparsed", "passed", None, None)
    assert db.loads(r["metadata"])["acceptance_correction"]["previous_accepted"] == 1
    assert router.merit(conn, "claude:default@haiku", "research")[2] == 0  # no longer teaches the router
    assert backfill.run_semantics(conn)["classified"] == 0  # idempotent


def test_partial_acceptance_withdrawn_done_kept(conn, settings):
    partial = legacy_run(conn, settings, "partial", 1, "PARTIAL")
    done = legacy_run(conn, settings, "done", 1, "DONE")
    backfill.run_semantics(conn)
    assert row(conn, partial)["accepted"] is None
    assert (row(conn, done)["accepted"], row(conn, done)["acceptance_source"]) == (1, "deterministic")


def test_telemetry_recomputed_from_raw_output(conn, settings):
    raw = (FIX / "claude_reasoning.out").read_text()
    with_raw = legacy_run(conn, settings, "done", 1, "DONE", artifact=raw)
    without = legacy_run(conn, settings, "done", 1, "DONE")
    assert backfill.telemetry(conn) == {"recomputed": 1, "marked_unknown": 1, "unwrapped": 0}
    c1, c2 = db.loads(row(conn, with_raw)["cost"]), db.loads(row(conn, without)["cost"])
    assert (c1["telemetry"], c1["input_fresh_tokens"], c1["cache_read_tokens"], c1["output_tokens"]) == ("usage/2", 2, 8368, 189)
    assert c2["telemetry"] == "unknown" and c2["total_tokens"] is None and c2["legacy_tokens"]["tokens"] == 999
    assert c1["wall_time_s"] == 3.0
    # the router only learns from correctly interpreted telemetry
    assert router.cost_vector(conn, "claude:default@haiku", "research")["output_tokens"] == 189


def test_unknown_usage_is_not_free_for_budgets(conn, settings):
    from intentocracy import breakers
    legacy_run(conn, settings, "done", 1, "DONE")            # legacy magnitude 999, now unknown
    backfill.telemetry(conn)
    spent = breakers.tokens_spent(conn, "2000-01-01")
    assert spent["known"] == 0 and spent["unknown_runs"] == 1 and spent["total"] == 999


def test_unknown_telemetry_is_not_rewrapped_and_old_nesting_is_flattened(conn, settings):
    rid = legacy_run(conn, settings, "done", 1, "DONE")
    conn.execute("UPDATE runs SET usage=? WHERE run_id=?", (db.dumps({"legacy": {"legacy": {"legacy": {"output_tokens": 7}}}}), rid))
    conn.commit()
    backfill.telemetry(conn)
    once = row(conn, rid)["usage"]
    assert db.loads(once) == {"legacy": {"output_tokens": 7}}          # innermost value kept, nesting gone
    for _ in range(3):
        backfill.telemetry(conn)
    assert row(conn, rid)["usage"] == once                              # a restart no longer deepens it
