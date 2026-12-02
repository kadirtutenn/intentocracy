"""Context cap and autocompact (ADR-024): no executor session or prompt grows past `context.max_tokens` (default 120k).

Two enforcement points. (1) Before a run: `render` keeps the mandate prompt under the cap by shrinking its largest inputs
(attachments, skills, memory, retry text), never the mission/constraints/return contract. (2) After a run: when ctxtel
measures a session's per-turn context (fresh + cache_read + cache_write, unknown stays unknown) over the cap, the session
is compacted into a bounded handoff (what was done, changed files, what is unmet) recorded in a `context.autocompact` event
with before/after tokens; the next attempt on the same mission starts a FRESH run seeded with that handoff instead of
re-reading the huge prefix. Executors are one-shot CLIs, so "continue in a fresh session" = the next run. Revocable:
config `context.autocompact` false stops compaction (the cap is then only measured)."""
from . import db, plane

DEFAULT_CAP = 120_000
HANDOFF_MAX = 6000          # chars: ~1.5k tokens
KEEP = ("MISSION:", "SUCCESS:", "CONSTRAINTS:", "PERMISSIONS:", "End your reply", "STATUS is", "You are a worker", "Act only")


def cap(conn) -> int:
    return int(db.get_config(conn, "context.max_tokens", DEFAULT_CAP))


def enabled(conn) -> bool:
    return bool(db.get_config(conn, "context.autocompact", True))


def _tokens(text: str) -> int:
    return plane.est_tokens(text)


def fit(prompt: str, cap_tokens: int) -> tuple[str, int]:
    """Prompt under the cap. Lines that frame the mandate are kept whole; the longest other lines are halved until it fits."""
    lines = prompt.split("\n")
    while _tokens("\n".join(lines)) > cap_tokens:
        i = max((j for j, l in enumerate(lines) if not l.startswith(KEEP)), key=lambda j: len(lines[j]), default=None)
        if i is None or len(lines[i]) < 200:
            out = "\n".join(lines)   # only framing is left: hard cut the middle of the whole prompt
            keep = cap_tokens * 3
            return out[: keep // 2] + "\n[... compacted ...]\n" + out[-keep // 2:], _tokens(prompt)
        lines[i] = lines[i][: len(lines[i]) // 2] + " [... compacted ...]"
    return "\n".join(lines), _tokens(prompt)


def render(conn, m: dict) -> str:
    """mandates.render_prompt bounded by the cap; records context.autocompact (kind prompt) when it had to shrink."""
    from . import mandate
    prompt = mandate.render_prompt(m)
    limit = cap(conn)
    before = _tokens(prompt)
    if before <= limit or not enabled(conn):
        return prompt
    out, _ = fit(prompt, limit)
    db.record_event(conn, "context.autocompact", {"kind": "prompt", "mandate_id": m.get("mandate_id"), "cap": limit,
                                                  "before_tokens": before, "after_tokens": _tokens(out)},
                    mission_id=m.get("mission_id"), task_id=m.get("task_id"))
    return out


def per_turn(sample: dict) -> int | None:
    """One turn's context: total known input over turns. None when ctxtel could not measure it."""
    c = sample.get("context_tokens")
    return None if c is None else c // max(sample.get("turns") or 1, 1)


def handoff(conn, run_id: str) -> str:
    """Bounded compact state of a run: its own result, changed files and branch. Never the transcript."""
    r = conn.execute("SELECT worker_return, failure_type, metadata FROM runs WHERE run_id=?", (run_id,)).fetchone()
    if not r:
        return ""
    wr, meta = db.loads(r["worker_return"]) or {}, db.loads(r["metadata"]) or {}
    lines = [f"previous session ({run_id}) hit the context cap and was compacted; continue from this state, do not redo it:"]
    if wr.get("RESULT"):
        lines.append(f"- result so far: {str(wr['RESULT'])[:1500]}")
    for k in ("EVIDENCE", "TESTS", "RISKS"):
        if wr.get(k):
            lines.append(f"- {k.lower()}: " + "; ".join(map(str, wr[k]))[:600])
    if meta.get("branch"):
        lines.append(f"- its changes are on branch {meta['branch']} ({meta.get('changed', '?')} files)")
    if r["failure_type"]:
        lines.append(f"- stopped with {r['failure_type']}")
    return "\n".join(lines)[:HANDOFF_MAX]


def on_sample(conn, sample: dict, run_id: str | None) -> dict | None:
    """Called by ctxtel after each observation: compact when the measured context is over the cap."""
    ctx = per_turn(sample)
    limit = cap(conn)
    if ctx is None or ctx <= limit or not run_id:
        return None
    text = handoff(conn, run_id) if enabled(conn) else ""
    row = conn.execute("SELECT mission_id, task_id, agent_id FROM runs WHERE run_id=?", (run_id,)).fetchone()
    payload = {"kind": "session", "session_key": sample["session_key"], "run_id": run_id, "cap": limit,
               "before_tokens": ctx, "after_tokens": _tokens(text) if text else None, "enabled": enabled(conn),
               "handoff": text}
    db.record_event(conn, "context.autocompact", payload, run_id=run_id, mission_id=row["mission_id"] if row else None,
                    task_id=row["task_id"] if row else None, agent_id=row["agent_id"] if row else None)
    return payload


def inputs(conn, mission_id: str | None) -> list[dict]:
    """Mandate inputs seeding a fresh run on `mission_id` (the parent of a retry) with its latest compacted handoff."""
    if not mission_id or not enabled(conn):
        return []
    row = conn.execute("""SELECT payload FROM events WHERE kind='context.autocompact' AND mission_id=?
                          AND json_extract(payload,'$.kind')='session' ORDER BY ts DESC LIMIT 1""", (mission_id,)).fetchone()
    text = (db.loads(row[0]) or {}).get("handoff") if row else None
    return [{"type": "retry", "text": text}] if text else []


def status(conn, n: int = 10) -> dict:
    rows = conn.execute("""SELECT ts, run_id, mission_id, payload FROM events WHERE kind='context.autocompact'
                           ORDER BY ts DESC LIMIT ?""", (n,)).fetchall()
    last = []
    for r in rows:
        p = db.loads(r["payload"]) or {}
        last.append({"ts": r["ts"], "run_id": r["run_id"], "mission_id": r["mission_id"], "kind": p.get("kind"),
                     "before_tokens": p.get("before_tokens"), "after_tokens": p.get("after_tokens")})
    return {"max_tokens": cap(conn), "autocompact": enabled(conn), "recent": last,
            "compactions": conn.execute("SELECT count(*) FROM events WHERE kind='context.autocompact'").fetchone()[0]}
