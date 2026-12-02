"""Human titles for intents: a short title + one-sentence summary for the UI.

Never Ollaya (it is never a generator). The cheapest healthy agent that the runtime itself guarantees read-only
(haiku/flash/luna class preferred) is asked once per intent, in an empty temp dir (no worktree, no project access),
under hard caps. Any miss falls back to a deterministic heuristic. Intake never waits for this."""
import json
import re
import tempfile
from pathlib import Path

from . import adapters, breakers, db, registry, security

TIMEOUT_S = 45
MAX_PER_HOUR = 20
DAILY_TOKENS = 150_000
UNKNOWN_TOKENS = 3_000        # pessimistic charge when a runtime reports no usage
BATCH = 3
PREFER = ("haiku", "flash", "luna")
PROMPT = ("Name this software task for a task list. Do not use tools and do not do the task. Reply with ONE JSON object "
          'only: {{"title": "<= 8 words, imperative, in the SAME language as the request", '
          '"summary": "<= 1 sentence, same language"}}.\n\nREQUEST:\n{text}')


def heuristic(text: str) -> tuple[str, str | None]:
    """Title = text before the first ':' / newline / sentence end (<= 70 chars); summary = the next sentence."""
    t = (text or "").strip()
    m = re.search(r":|\n|[.!?](?:\s|$)", t)
    head, rest = (t[:m.start()], t[m.end():]) if m else (t, "")
    head = " ".join(head.split()) or " ".join(t.split())
    if len(head) > 70:
        head = head[:70].rsplit(" ", 1)[0] or head[:70]
    rest = " ".join(rest.split())
    m2 = re.search(r"[.!?](?:\s|$)", rest)
    summ = (rest[:m2.end()] if m2 else rest).strip()[:200]
    return head, summ or None


def pick_agent(conn) -> dict | None:
    ok = [a for a in registry.healthy_agents(conn) if a["adapter"] in adapters.ADAPTERS and "read" in (a["enforces"] or [])]
    if not ok:
        return None
    pref = lambda a: next((i for i, k in enumerate(PREFER) if k in a["agent_id"].lower()), len(PREFER))  # noqa: E731
    return min(ok, key=lambda a: (pref(a), (a["metadata"] or {}).get("tier", 4), a["agent_id"]))


def parse(text: str | None) -> tuple[str, str | None] | None:
    dec, i = json.JSONDecoder(), 0
    while text and (i := text.find("{", i)) != -1:
        try:
            obj, end = dec.raw_decode(text, i)
        except ValueError:
            i += 1
            continue
        if isinstance(obj, dict) and isinstance(obj.get("title"), str) and obj["title"].strip():
            s = obj.get("summary")
            return obj["title"].strip()[:120], (s.strip()[:300] if isinstance(s, str) and s.strip() else None)
        i = end
    return None


def budget_left(conn) -> str | None:
    """None when the titler may call an agent now, else why not."""
    if conn.execute("SELECT count(*) FROM events WHERE kind='titles.agent' AND ts >= ?",
                    (breakers._ago(60),)).fetchone()[0] >= MAX_PER_HOUR:
        return f"hourly cap ({MAX_PER_HOUR} calls)"
    spent = conn.execute("SELECT COALESCE(SUM(json_extract(payload,'$.tokens')),0) FROM events WHERE kind='titles.agent' AND ts >= ?",
                         (breakers._ago(24 * 60),)).fetchone()[0]
    return f"daily token budget ({DAILY_TOKENS})" if spent >= DAILY_TOKENS else None


def _ask(conn, settings, agent, text, execute) -> tuple[str, str | None] | None:
    with tempfile.TemporaryDirectory(prefix="intentocracy-title-") as wd:
        res = execute(agent, PROMPT.format(text=security.redact(text)[:1500]), Path(wd), write=False, timeout_s=TIMEOUT_S)
    tokens = (res.usage or {}).get("total_tokens")
    db.record_event(conn, "titles.agent", {"agent_id": agent["agent_id"], "ok": res.error is None,
                                           "tokens": UNKNOWN_TOKENS if tokens is None else tokens,
                                           "error": res.error}, agent_id=agent["agent_id"])
    return None if res.error else parse(res.final_text)


def run_batch(conn, settings, *, limit: int = BATCH, heuristic_only: bool = False, execute=adapters.execute) -> dict:
    """Title up to `limit` untitled intents, newest first. Returns counts and why agent calls were skipped."""
    out = {"agent": 0, "heuristic": 0, "skipped": None}
    agent = None if heuristic_only else pick_agent(conn)
    if not heuristic_only and agent is None:
        out["skipped"] = "no healthy read-only agent"
    for iid, text in conn.execute("SELECT intent_id, raw_request FROM intents WHERE title IS NULL "
                                  "ORDER BY created_at DESC LIMIT ?", (limit,)).fetchall():
        got, source = None, "heuristic"
        if agent is not None:
            if (why := budget_left(conn)):
                out["skipped"], agent = why, None
            else:
                try:
                    got = _ask(conn, settings, agent, text, execute)
                except Exception:  # noqa: BLE001 - titles must never raise into the daemon
                    got = None
                source = f"agent:{agent['agent_id']}"
        if got is None:
            got, source = heuristic(text), "heuristic"
        conn.execute("UPDATE intents SET title=?, summary=?, title_source=? WHERE intent_id=? AND title IS NULL",
                     (got[0], got[1], source, iid))
        conn.commit()
        out["heuristic" if source == "heuristic" else "agent"] += 1
    return out


def backfill(conn, settings, *, limit: int = 20, heuristic_only: bool = False) -> dict:
    return run_batch(conn, settings, limit=limit, heuristic_only=heuristic_only)


def loop(plane) -> None:
    """Daemon thread: a small batch every 2 minutes, never while paused (one tiny capped call; not gated on foreground work so titles appear while a task runs)."""
    delay = 60
    while not plane.stopping.wait(delay):
        delay = 120
        if plane.paused.is_set():
            continue
        conn = plane.conn()
        try:
            run_batch(conn, plane.settings)
        except Exception:  # noqa: BLE001 - the titler must never take the plane down
            pass
        finally:
            conn.close()
