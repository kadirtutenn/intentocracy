from intentocracy import adapters, ctxtel, db
from tests.helpers import agent, task


def usage(fresh=None, cr=None, cw=None, out=None, turns=None):
    return adapters.usage2(fresh=fresh, cache_read=cr, cache_write=cw, output=out, turns=turns)


def events(conn):
    return conn.execute("SELECT payload FROM events WHERE kind='context.rollover_recommended'").fetchall()


def test_known_usage_is_recorded_and_unknown_stays_null(conn):
    s = ctxtel.observe(conn, "s1", usage(fresh=1200, cr=30000, cw=800, out=500, turns=3))
    assert (s["context_tokens"], s["cached_input_tokens"], s["uncached_input_tokens"], s["output_tokens"]) == (32000, 30000, 1200, 500)
    assert s["growth_tokens"] is None                                          # first sample: nothing to grow from
    g = ctxtel.observe(conn, "s1", usage(fresh=900, cr=33000, cw=700, out=400, turns=2))
    assert g["growth_tokens"] == 34600 - 32000 and g["seq"] == 1
    u = ctxtel.observe(conn, "s2", usage(fresh=None, cr=5000, cw=None, out=None))   # a runtime that exposes less
    assert u["context_tokens"] is None and u["uncached_input_tokens"] is None and u["output_tokens"] is None
    assert u["cached_input_tokens"] == 5000 and u["turns"] is None
    row = conn.execute("SELECT * FROM context_samples WHERE session_key='s2'").fetchone()
    assert row["context_tokens"] is None and row["uncached_input_tokens"] is None and row["cache_write_tokens"] is None
    assert ctxtel.observe(conn, "s3", {})["context_tokens"] is None and ctxtel.observe(conn, "s4", None)["output_tokens"] is None
    nxt = ctxtel.observe(conn, "s2", usage(fresh=100, cr=6000, cw=50))
    assert nxt["growth_tokens"] is None                                        # previous context unknown: growth stays unknown


def test_large_repeated_prefix_reads_recommend_rollover_once_without_terminating(conn):
    s = ctxtel.observe(conn, "big", usage(fresh=3000, cr=900_000, cw=20_000, out=4000, turns=12))
    rec = s["recommendation"]
    assert rec and rec["turns"] == 12 and rec["avg_cache_read_per_turn"] == 75_000 and rec["cache_share"] > 0.97
    assert len(events(conn)) == 1
    ctxtel.observe(conn, "big", usage(fresh=1000, cr=500_000, cw=0, out=100, turns=6))
    assert len(events(conn)) == 1                                              # once per session
    assert conn.execute("SELECT count(*) FROM events WHERE kind LIKE '%terminate%' OR kind LIKE '%kill%'").fetchone()[0] == 0


def test_no_recommendation_for_small_cheap_or_unknown_sessions(conn):
    assert ctxtel.observe(conn, "small", usage(fresh=500, cr=20_000, cw=0, out=100, turns=3))["recommendation"] is None
    assert ctxtel.observe(conn, "few-turns", usage(fresh=1, cr=450_000, cw=0, out=1, turns=2))["recommendation"] is None   # one big read, not repeated
    assert ctxtel.observe(conn, "fresh-heavy", usage(fresh=900_000, cr=450_000, cw=0, out=1, turns=9))["recommendation"] is None
    assert ctxtel.observe(conn, "no-turns", usage(fresh=10, cr=2_000_000, cw=0, out=1))["recommendation"] is None   # unknown turns: not guessed
    assert ctxtel.observe(conn, "no-fresh", usage(fresh=None, cr=2_000_000, cw=0, out=1, turns=20))["recommendation"] is None
    assert events(conn) == []


def test_thresholds_are_tunable_config(conn):
    db.set_config(conn, "context.rollover", {"min_turns": 2, "large_prefix_tokens": 1000, "min_cache_read_tokens": 5000}, "test")
    assert ctxtel.observe(conn, "tuned", usage(fresh=100, cr=8000, cw=0, out=1, turns=4))["recommendation"]


def test_orchestrator_records_run_usage(conn):
    from intentocracy import orchestrator
    assert orchestrator.ctxtel is ctxtel                                       # the runs-update sites call observe()
    agent(conn, "claude:x")
    mid, tid = task(conn)
    t = db.now()
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('run_t', ?, ?, 'claude:x', ?, 'running')""",
                 (mid, tid, t))
    s = ctxtel.observe(conn, "run_t", usage(fresh=10, cr=20, cw=30, out=5, turns=1), run_id="run_t")
    assert conn.execute("SELECT agent_id FROM context_samples WHERE session_key='run_t'").fetchone()[0] == "claude:x" and s["context_tokens"] == 60
