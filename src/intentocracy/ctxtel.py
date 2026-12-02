"""Executor context telemetry: how big a session's context is, how much of each turn's input came from cache, and when
re-reading a huge cached prefix has stopped being a good deal.

Only what the adapter exposes is recorded (usage/2: a field a runtime does not report stays NULL, never 0, never guessed;
context size is only known when fresh, cache-read and cache-write input are all known). The recommendation is an event
(`context.rollover_recommended`), not an action: compacting and rolling a session over is the Sovereign's/Manager's call,
and nothing here terminates anything."""
from . import autocompact, db

# a session re-reading a >=50k-token cached prefix on each of >=4 turns, with >=400k cache-read tokens overall, where
# cache reads are >=85% of everything it took in: cheap per token, but the prefix is paid again every turn.
DEFAULTS = {"min_turns": 4, "large_prefix_tokens": 50_000, "min_cache_read_tokens": 400_000, "min_cache_share": 0.85}


def thresholds(conn) -> dict:
    return {**DEFAULTS, **(db.get_config(conn, "context.rollover") or {})}


def observe(conn, session_key: str, usage: dict | None, *, run_id: str | None = None) -> dict:
    """Record one observation of a session (a run's usage/2 dict) and, when warranted, recommend a rollover. Returns the sample."""
    u = usage or {}
    fresh, cr, cw, out = (u.get("input_fresh_tokens"), u.get("cache_read_tokens"), u.get("cache_write_tokens"),
                          u.get("output_tokens"))
    turns = u.get("turns") if isinstance(u.get("turns"), int) else None
    context = fresh + cr + cw if None not in (fresh, cr, cw) else None
    prev = conn.execute("SELECT seq, context_tokens FROM context_samples WHERE session_key=? ORDER BY seq DESC LIMIT 1",
                        (session_key,)).fetchone()
    growth = context - prev["context_tokens"] if context is not None and prev and prev["context_tokens"] is not None else None
    agent = conn.execute("SELECT agent_id FROM runs WHERE run_id=?", (run_id,)).fetchone() if run_id else None
    sample = {"session_key": session_key, "run_id": run_id, "seq": (prev["seq"] + 1) if prev else 0, "turns": turns,
              "context_tokens": context, "cached_input_tokens": cr, "uncached_input_tokens": fresh,
              "cache_write_tokens": cw, "output_tokens": out, "growth_tokens": growth}
    conn.execute("""INSERT INTO context_samples(sample_id, session_key, run_id, agent_id, seq, turns, context_tokens,
                      cached_input_tokens, uncached_input_tokens, cache_write_tokens, output_tokens, growth_tokens, created_at)
                    VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                 (db.new_id("ctx"), session_key, run_id, agent[0] if agent else None, sample["seq"], turns, context, cr,
                  fresh, cw, out, growth, db.now()))
    conn.commit()
    sample["recommendation"] = recommend(conn, session_key)
    sample["autocompact"] = autocompact.on_sample(conn, sample, run_id)
    return sample


def recommend(conn, session_key: str) -> dict | None:
    """Emit context.rollover_recommended (once per session) when repeated large-prefix reads look economically
    suspicious. Needs KNOWN turns, cache reads and uncached input; anything unknown means no recommendation."""
    th = thresholds(conn)
    rows = conn.execute("SELECT * FROM context_samples WHERE session_key=? ORDER BY seq", (session_key,)).fetchall()
    if not rows or any(r["turns"] is None or r["cached_input_tokens"] is None or r["uncached_input_tokens"] is None
                       for r in rows):
        return None
    turns = sum(r["turns"] for r in rows)
    cache_read = sum(r["cached_input_tokens"] for r in rows)
    other = sum(r["uncached_input_tokens"] + (r["cache_write_tokens"] or 0) for r in rows)
    share = cache_read / (cache_read + other) if cache_read + other else 0.0
    per_turn = cache_read / turns if turns else 0
    if not (turns >= th["min_turns"] and per_turn >= th["large_prefix_tokens"]
            and cache_read >= th["min_cache_read_tokens"] and share >= th["min_cache_share"]):
        return None
    if conn.execute("SELECT 1 FROM events WHERE kind='context.rollover_recommended' AND json_extract(payload,'$.session_key')=?",
                    (session_key,)).fetchone():
        return None
    payload = {"session_key": session_key, "run_id": rows[-1]["run_id"], "agent_id": rows[-1]["agent_id"], "turns": turns,
               "cache_read_tokens": cache_read, "uncached_input_tokens": other, "cache_share": round(share, 3),
               "avg_cache_read_per_turn": round(per_turn), "thresholds": th,
               "advice": "compact the session state and continue in a fresh session instead of re-reading this prefix each turn"}
    db.record_event(conn, "context.rollover_recommended", payload, run_id=rows[-1]["run_id"])
    return payload
