"""router/6: a known context window too small for the bucket's typical peak excludes the agent; agents AA does not
list get a speed from their measured wall time; adapters record the peak single-call context."""
from pathlib import Path

from intentocracy import adapters, db, registry, router
from tests.helpers import agent

FX = Path(__file__).parent / "fixtures"
FP = {"bucket": "code_small_edit", "risk": "low", "complexity": 1, "mutates": True}


def run_row(conn, agent_id, *, peak=None, wall=10.0, window=None, bucket="code_small_edit"):
    t, iid, mid, tid = db.now(), db.new_id("int"), db.new_id("mis"), db.new_id("tsk")
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)", (iid, "x", "x", "low", t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", (mid, iid, "NEW", t, t))
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?)",
                 (tid, mid, bucket, "x", db.dumps(FP), t))
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, mode, usage, cost)
                    VALUES (?,?,?,?,?,?,?,?,?,?)""", (db.new_id("run"), mid, tid, agent_id, t, t, "done", "primary",
                    db.dumps({"peak_context_tokens": peak, "context_window": window}), db.dumps({"wall_time_s": wall})))
    conn.commit()


def test_window_gate(conn):
    small, big, unknown = (agent(conn, a) for a in ("opencode:build@small", "opencode:build@big", "agy:default@default"))
    small["metadata"], big["metadata"], unknown["metadata"] = {"context_window": 100_000}, {"context_window": 1_000_000}, {}
    pool = [small, big, unknown]
    assert router.fits_window(conn, pool, "code_small_edit") == (pool, {})          # unmeasured bucket: no gate
    for _ in range(3):
        run_row(conn, big["agent_id"], peak=150_000)
    keep, ex = router.fits_window(conn, pool, "code_small_edit")
    assert [a["agent_id"] for a in keep] == [big["agent_id"], unknown["agent_id"]] and list(ex) == [small["agent_id"]]
    assert router.fits_window(conn, [small], "code_small_edit") == ([small], {})    # never empties the pool
    run_row(conn, small["agent_id"], window=200_000)                                 # runtime-reported window
    assert router.context_window(conn, {"agent_id": small["agent_id"]}) == 200_000
    keep, ex = router.eligible(pool, "low", False, conn=conn, bucket="code_small_edit")
    assert small["agent_id"] in ex and len(keep) == 2


def test_measured_speed_fallback(conn):
    fast, slow = agent(conn, "opencode:build@fast"), agent(conn, "opencode:build@slow")
    for _ in range(3):
        run_row(conn, fast["agent_id"], wall=20.0)
        run_row(conn, slow["agent_id"], wall=200.0)
    assert router.measured_speeds(conn, "code_small_edit") == {fast["agent_id"]: 1.0, slow["agent_id"]: 0.0}
    assert router.measured_speeds(conn, "planning") == {}
    _, tid = __import__("tests.helpers", fromlist=["task"]).task(conn, "code_small_edit")
    d = router.route(conn, tid, FP, [{**fast, "isolation": "worktree"}, {**slow, "isolation": "worktree"}])
    by = {c["agent_id"]: c for c in d["candidates"]}
    assert by[fast["agent_id"]]["speed_source"] == "measured" and by[slow["agent_id"]]["aa_speed"] == 0.0


def test_adapters_record_peak():
    _, u, _ = adapters.Claude().extract((FX / "claude.out").read_text(), None)
    assert u["peak_context_tokens"] == 2 + 8252 + 20662 and u["context_window"] == 1_000_000
    _, u, _ = adapters.OpenCode().extract((FX / "opencode.out").read_text(), None)
    assert u["peak_context_tokens"] and u["peak_context_tokens"] <= u["input_fresh_tokens"] + u["cache_read_tokens"] + u["cache_write_tokens"]


def test_opencode_windows_parse():
    out = 'opencode/a\n{\n  "id": "a",\n  "limit": {"context": 200000, "output": 1}\n}\nopencode/b\n{"limit": {}}\n'
    fake = lambda *a, **k: type("P", (), {"stdout": out})()  # noqa: E731
    assert registry.opencode_windows(fake) == {"opencode/a": 200000}
