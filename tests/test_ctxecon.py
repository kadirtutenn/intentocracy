import json

from intentocracy import adapters, ctxecon, db
from tests.helpers import agent, task


def run(conn, agent_id, accepted, usage, ids=None, *, verified=None, execution="completed", failure=None, wall=10.0):
    mid, tid = ids or task(conn, "implement")
    rid, t = db.new_id("run"), db.now()
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, usage, cost,
                    execution_status, verification_status, failure_type) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                 (rid, mid, tid, agent_id, t, t, "done", accepted, db.dumps(usage), db.dumps({"wall_time_s": wall}), execution,
                  "passed" if (accepted if verified is None else verified) else "failed", failure))
    conn.commit()
    return mid, tid


def u(fresh=100, cr=0, cw=0, out=10, calls=1, **kw):
    return adapters.usage2(fresh=fresh, cache_read=cr, cache_write=cw, output=out, model_calls=calls, **kw)


def cell(conn, agent_id):
    return next(g for g in ctxecon.report(conn)["by_agent"] if g["agent"] == agent_id)


def test_per_verified_accepted_definitions(conn):
    agent(conn, "a")
    run(conn, "a", 1, u(fresh=100, cr=900, out=100, calls=4))
    run(conn, "a", 0, u(fresh=100, cr=0, out=100, calls=40))
    run(conn, "a", 1, u(fresh=50, cr=50, out=0, calls=2))
    g = cell(conn, "a")
    assert (g["attempts"], g["accepted"], g["verified_accepted"]) == (3, 2, 2)
    assert g["tokens"]["known_total"] == 1100 + 200 + 100
    assert g["tokens"]["cache_hit_rate"] == round(950 / 1200, 3)              # cache_read 950 over fresh+cache_read 1200
    t = g["per_verified_accepted"]
    assert t["tokens"]["value"] == 700.0 and t["calls"]["value"] == 23.0      # 1400/2, 46/2: the failed attempt is charged
    assert g["non_accepted"]["tokens"] == 200 and g["non_accepted"]["share_of_known"] == round(200 / 1400, 3)


def test_unknown_stays_unknown_and_never_enters_ratios(conn):
    agent(conn, "a")
    run(conn, "a", 1, u(fresh=100, cr=900, out=100, calls=4))
    run(conn, "a", 1, {})                                                        # no telemetry at all
    run(conn, "a", 1, adapters.usage2(fresh=None, cache_read=5))                 # nothing usable
    g = cell(conn, "a")
    assert g["usage_coverage"]["tokens"] == round(1 / 3, 3) and g["usage_coverage"]["classes"] == {"complete": 1, "none": 2}
    assert g["per_verified_accepted"]["tokens"] == {"value": 1100.0, "n_measured": 1, "verified_accepted_in_measured": 1}
    assert "low_usage_coverage" in g["flags"] and g["confidence"] == "low"


def test_missing_cache_write_is_a_lower_bound_not_unknown_not_zero(conn):
    """codex/agy never report cache_write: the run still counts (class core), flagged as a lower bound."""
    agent(conn, "codex:x")
    run(conn, "codex:x", 1, u(fresh=100, cr=900, cw=None, out=100, calls=None))
    g = cell(conn, "codex:x")
    assert g["usage_coverage"]["classes"] == {"core": 1} and g["tokens"]["known_total"] == 1100
    assert "cache_write_unreported_lower_bound" in g["flags"] and "calls_unavailable" in g["flags"]
    assert g["per_verified_accepted"]["calls"]["value"] is None                 # unknown calls are not 0 calls


def test_agy_historical_row_fresh_is_derived_from_total_minus_output(conn):
    agent(conn, "agy:x")
    old = adapters.usage2(fresh=None, cache_read=3_000, output=40, total=340, total_source="reported")   # pre-fix row shape
    run(conn, "agy:x", 1, old)
    g = cell(conn, "agy:x")
    assert g["tokens"]["fresh"] == 300 and g["tokens"]["known_total"] == 300 + 3_000 + 40


def test_cumulative_never_double_counted_in_aggregates(conn):
    """Group totals are the plain sum of per-run figures: components add up to the total, and the total to the runs."""
    agent(conn, "a")
    for i in range(3):
        run(conn, "a", 1, u(fresh=10 + i, cr=100 * (i + 1), cw=1, out=5))
    g = cell(conn, "a")
    t = g["tokens"]
    assert t["fresh"] + t["cache_read"] + t["cache_write"] + t["output"] == t["known_total"]
    assert t["known_total"] == sum(10 + i + 100 * (i + 1) + 1 + 5 for i in range(3))


def test_attribution_does_not_blame_the_agent_for_infrastructure(conn):
    agent(conn, "a")
    run(conn, "a", 0, u(fresh=10, cr=90, out=0), execution="timeout")
    run(conn, "a", 0, u(fresh=10, cr=90, out=0), execution="interrupted", failure="ENVIRONMENT")
    run(conn, "a", 0, u(fresh=10, cr=90, out=0), failure="MODEL")
    run(conn, "a", 0, u(fresh=10, cr=90, out=0))
    na = cell(conn, "a")["non_accepted"]
    assert na["by_layer"] == {"EXECUTOR": 200, "ENVIRONMENT": 100, "UNKNOWN": 100}
    assert na["avoidable_candidate_tokens"] == 200                                # ENVIRONMENT/UNKNOWN are never called avoidable


def test_same_checks_failing_for_several_agents_blames_the_task_not_the_agent(conn):
    for a in ("a", "b"):
        agent(conn, a)
    for a in ("a", "b"):
        mid, tid = task(conn, "implement")
        conn.execute("UPDATE runs SET metadata=metadata WHERE 0")
        run(conn, a, 0, u(fresh=10, cr=90, out=0), (mid, tid), execution="timeout")
        conn.execute("UPDATE runs SET metadata=? WHERE task_id=?", (db.dumps({"checks": ["swift build"]}), tid))
    conn.commit()
    for a in ("a", "b"):
        assert cell(conn, a)["non_accepted"]["by_layer"] == {"ENVIRONMENT": 100}


def test_baseline_flags_invalid_comparison_and_small_samples(conn):
    agent(conn, "claude:a")
    agent(conn, "agy:b")
    run(conn, "claude:a", 1, u(fresh=1, cr=1, cw=1, out=1, calls=2))
    run(conn, "agy:b", 1, u(fresh=1, cr=1, cw=None, out=1, calls=None))
    b = ctxecon.baseline(conn)
    assert len(b["cells"]) == 2 and all("insufficient_sample" in g["flags"] for g in b["cells"])
    assert b["invalid_comparisons"] and "mixed_cache_write_reporting" in b["invalid_comparisons"][0]["reasons"]


def test_loops_use_known_calls_only(conn):
    agent(conn, "a")
    run(conn, "a", 0, u(calls=40))
    run(conn, "a", 0, u(calls=None))
    assert [x["calls"] for x in ctxecon.report(conn)["loops"]["long_unaccepted_attempts"]] == [40]


def test_task_with_repeated_attempts_and_no_accept_is_stuck(conn):
    agent(conn, "a")
    ids = run(conn, "a", 0, u())
    run(conn, "a", 0, u(), ids)
    run(conn, "a", 0, u(), ids)
    assert ctxecon.report(conn)["loops"]["tasks_without_accept"] == [ids[1]]


def test_diagnose_opencode_measures_prefix_growth_and_repeats():
    def step(inp, read, out=10):
        return {"type": "step_finish", "part": {"tokens": {"total": inp + read + out, "input": inp, "output": out, "reasoning": 0,
                                                             "cache": {"read": read, "write": 0}}}}
    tool = lambda cmd, o: {"type": "tool_use", "part": {"tool": "bash", "state": {"input": {"command": cmd}, "output": o}}}
    raw = "\n".join(json.dumps(e) for e in [tool("ls", "Operation not permitted"), step(1000, 0), tool("ls", "x"), step(100, 1000),
                                             step(100, 2000)])
    d = ctxecon.diagnose_opencode(raw)
    assert (d["model_calls"], d["tool_calls"], d["first_request_tokens"], d["peak_context_tokens"]) == (3, 2, 1000, 2100)
    assert d["context_growth_x"] == 2.1 and d["repeated_bash_commands"] == 1 and d["environment_denials"] == 1
    assert d["fixed_prefix_share"] == round(3 * 1000 / d["total_tokens"], 3)
