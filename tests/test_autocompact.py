from intentocracy import adapters, autocompact, ctxtel, db, mandate
from tests.helpers import agent, task


def usage(**k):
    return adapters.usage2(fresh=k.get("fresh"), cache_read=k.get("cr"), cache_write=k.get("cw"), output=1, turns=k.get("turns"))


def _run(conn, mid, tid, rid="run_a"):
    agent(conn, "a:m")
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status, worker_return, metadata)
                    VALUES (?,?,?,?,?,?,?,?)""", (rid, mid, tid, "a:m", db.now(), "done",
                 db.dumps({"STATUS": "PARTIAL", "RESULT": "half done: parser written", "EVIDENCE": ["x"]}),
                 db.dumps({"branch": "intentocracy/run_a", "changed": 2})))
    conn.commit()
    return rid


def test_session_over_cap_is_compacted_into_a_bounded_handoff_and_seeds_the_next_run(conn):
    mid, tid = task(conn)
    rid = _run(conn, mid, tid)
    s = ctxtel.observe(conn, rid, usage(fresh=1000, cr=500_000, cw=1000, turns=3), run_id=rid)   # 167k per turn > 120k
    ev = s["autocompact"]
    assert ev["before_tokens"] == 167_333 and ev["after_tokens"] < 1000 and ev["cap"] == 120_000
    assert "half done" in ev["handoff"] and len(ev["handoff"]) <= autocompact.HANDOFF_MAX
    assert autocompact.inputs(conn, mid)[0]["type"] == "retry" and "half done" in autocompact.inputs(conn, mid)[0]["text"]
    assert autocompact.status(conn)["recent"][0]["before_tokens"] == 167_333


def test_under_cap_unknown_and_revoked_do_not_compact(conn):
    mid, tid = task(conn)
    rid = _run(conn, mid, tid)
    assert ctxtel.observe(conn, "s1", usage(fresh=1000, cr=20_000, cw=0, turns=2), run_id=rid)["autocompact"] is None
    assert ctxtel.observe(conn, "s2", usage(cr=900_000), run_id=rid)["autocompact"] is None        # context unknown stays unknown
    db.set_config(conn, "context.autocompact", False, "revoke")
    ev = ctxtel.observe(conn, "s3", usage(fresh=1, cr=900_000, cw=1, turns=1), run_id=rid)["autocompact"]
    assert ev["handoff"] == "" and autocompact.inputs(conn, mid) == []                             # measured, not acted on


def test_prompt_never_exceeds_the_cap_and_framing_survives(conn):
    mid, tid = task(conn)
    db.set_config(conn, "context.max_tokens", 2000, "test")
    m = {"mandate_id": "m1", "mission_id": mid, "task_id": tid, "mission": "do X", "success": ["ok"], "constraints": ["c"],
         "permissions": ["filesystem_read"], "inputs": [{"type": "skill", "name": "big", "text": "word " * 20_000}],
         "verification": {"commands": []}, "return_contract": {"fields": ["STATUS"]}}
    p = autocompact.render(conn, m)
    assert autocompact.plane.est_tokens(p) <= 2000 and "MISSION: do X" in p and "End your reply" in p
    assert conn.execute("SELECT count(*) FROM events WHERE kind='context.autocompact'").fetchone()[0] == 1
