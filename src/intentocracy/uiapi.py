"""Read models for the Mac app (additive, docs/API_UI.md): origin-filtered missions with a workflow summary, running work,
deduplicated projects, a model leaderboard with both our own merit and the external prior, per-model scoring history and a
human-readable log feed. Pure reads of the ledger; nothing here changes state."""
import json
import os
from datetime import datetime, timezone

from . import db, ingress, priors, registry, router, security

SYSTEM_ORIGINS = ("replay", "benchmark", "eval", "night", "graph", "swarm", "system")
TEMP_LIKE = ("/private/%", "/tmp/%", "/var/folders/%")
ACTIVE_STATES = ("NEW", "CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "LEARNING")
ACTIVE_FRESH_H = 12     # an unfinished mission untouched this long is stale, not running
_TMP = " OR ".join(f"COALESCE(p.path, '') LIKE '{t}'" for t in TEMP_LIKE)   # no project: NULL would make NOT (...) hide the mission
# a SYSTEM mission: replay/benchmark/eval/night/graph work, a legacy mission with no project or a parent intent and no
# declared origin, a task-graph node, or anything in a temp project (tests, scratch). Everything else is the Sovereign's.
SYSTEM_SQL = (f"(i.origin IN ({','.join(repr(o) for o in SYSTEM_ORIGINS)}) "
              f"OR (i.origin IS NULL AND (m.project_id IS NULL OR i.parent_intent_id IS NOT NULL)) OR {_TMP} "
              "OR EXISTS (SELECT 1 FROM tasks gt WHERE gt.mission_id=m.mission_id AND gt.plan_key IS NOT NULL))")


def origin_sql(origin: str | None) -> str:
    return {"system": SYSTEM_SQL, "all": "1"}.get(origin or "user", f"NOT {SYSTEM_SQL}")


def active_sql() -> str:
    cutoff = datetime.fromtimestamp(datetime.now(timezone.utc).timestamp() - ACTIVE_FRESH_H * 3600, timezone.utc)
    return (f"(m.state IN ({','.join(repr(s) for s in ACTIVE_STATES)}) "
            f"AND m.updated_at >= '{cutoff.strftime('%Y-%m-%dT%H:%M:%S.%fZ')}')")


def _secs(since: str | None) -> float | None:
    try:
        return round(datetime.now(timezone.utc).timestamp() - datetime.fromisoformat(since.replace("Z", "+00:00")).timestamp(), 1)
    except (AttributeError, ValueError):
        return None


def workflows(conn, mission_ids: list[str]) -> dict[str, dict]:
    """Per mission: stage, subtask counts and the first 12 subtasks (state/agent/elapsed). Two queries for any page size."""
    if not mission_ids:
        return {}
    qs = ",".join("?" * len(mission_ids))
    out = {m: {"subtasks": {"total": 0, "done": 0, "running": 0, "failed": 0, "queued": 0}, "steps": []} for m in mission_ids}
    last = {}
    for r in conn.execute(f"""SELECT task_id, agent_id, started_at, ended_at, accepted FROM runs WHERE mission_id IN ({qs})
                              ORDER BY started_at""", mission_ids):
        last[r["task_id"]] = r
    for t in conn.execute(f"""SELECT task_id, mission_id, bucket, description, state FROM tasks
                              WHERE mission_id IN ({qs}) AND parent_task_id IS NOT NULL ORDER BY created_at""", mission_ids):
        r = last.get(t["task_id"])
        st = ("running" if r and r["ended_at"] is None else "done" if t["state"] == "DONE" or (r and r["accepted"] == 1)
              else "failed" if r and r["accepted"] == 0 else "queued")
        w = out[t["mission_id"]]
        w["subtasks"]["total"] += 1
        w["subtasks"][st] += 1
        if len(w["steps"]) < 12:
            w["steps"].append({"task_id": t["task_id"], "bucket": t["bucket"], "description": (t["description"] or "")[:140],
                               "state": st, "agent_id": r["agent_id"] if r else None,
                               "elapsed_s": _secs(r["started_at"]) if st == "running" else None})
    kids = {r[0]: r[1] for r in conn.execute(f"""SELECT parent_mission_id, count(*) FROM missions
                                                 WHERE parent_mission_id IN ({qs}) GROUP BY 1""", mission_ids)}
    for m, w in out.items():
        w["children"] = kids.get(m, 0)
    return out


def active(conn, live_mission_ids=()) -> dict:
    """Running work: user missions in an unfinished state (fresh), plus every mission the daemon holds a live job for."""
    live = [m for m in live_mission_ids if m]
    rows = conn.execute(f"""SELECT m.mission_id, m.state, m.created_at, m.updated_at, i.title, i.raw_request, p.name AS project
                            FROM missions m JOIN intents i ON i.intent_id=m.intent_id LEFT JOIN projects p ON p.project_id=m.project_id
                            WHERE ((({active_sql()}) AND NOT {SYSTEM_SQL}) OR m.mission_id IN ({','.join('?' * len(live)) or "''"}))
                            ORDER BY m.created_at DESC LIMIT 50""", live).fetchall()
    wf = workflows(conn, [r["mission_id"] for r in rows])
    items = []
    for r in rows:
        run = conn.execute("""SELECT run_id, agent_id, started_at, mode FROM runs WHERE mission_id=? AND ended_at IS NULL
                              ORDER BY started_at DESC LIMIT 1""", (r["mission_id"],)).fetchone()
        items.append({"mission_id": r["mission_id"], "title": r["title"] or (r["raw_request"] or "")[:100], "project": r["project"],
                      "state": r["state"], "stage": r["state"].lower(), "agent_id": run["agent_id"] if run else None,
                      "run_id": run["run_id"] if run else None, "started_at": r["created_at"],
                      "elapsed_s": _secs(r["created_at"]), "run_elapsed_s": _secs(run["started_at"]) if run else None,
                      "live": r["mission_id"] in live, "workflow": wf[r["mission_id"]]})
    return {"active": items, "count": len(items)}


# ---- projects -------------------------------------------------------------------------------------------------------

def _canon(path: str) -> str:
    return os.path.realpath(path).rstrip("/").lower()


def is_temp(path: str) -> bool:
    return os.path.realpath(path or "").startswith(("/private/tmp/", "/private/var/", "/tmp/", "/var/folders/"))


def projects(conn, include_system: bool = False, limit: int = 100) -> dict:
    """One entry per real project: duplicate ids (same canonical path, or the same name when the twin is a temp/vanished
    path) merge into the most recently active one; scratch projects (temp dirs) are hidden unless include_system."""
    last = {r[0]: r[1] for r in conn.execute("""SELECT project_id, max(ts) FROM (
          SELECT m.project_id, m.updated_at ts FROM missions m UNION ALL
          SELECT m.project_id, r.started_at FROM runs r JOIN missions m ON m.mission_id=r.mission_id) GROUP BY project_id""")}
    cnt = {r[0]: (r[1], r[2]) for r in conn.execute(
        f"SELECT project_id, count(*), sum(state IN ({','.join(repr(s) for s in ACTIVE_STATES)})) FROM missions GROUP BY 1")}
    merged: dict[str, list[dict]] = {}
    for p in conn.execute("SELECT * FROM projects"):
        p = dict(p)
        p["temp"] = is_temp(p["path"])
        p["act"] = last.get(p["project_id"]) or ""
        p["last"] = p["act"] or p["updated_at"]
        # path variants collapse by canonical path; real projects of the same name collapse too (one repo, two ids)
        merged.setdefault(_canon(p["path"]) if p["temp"] else "name:" + p["name"].lower(), []).append(p)
    out = []
    for g in merged.values():
        g.sort(key=lambda x: (x["act"], x["last"]), reverse=True)   # the id that did the work represents the project
        real = [x for x in g if not x["temp"]]
        if not real and not include_system:
            continue
        rep = (real or g)[0]
        out.append({"project_id": rep["project_id"], "name": rep["name"], "path": rep["path"], "stage": rep["stage"],
                    "language": rep["dominant_language"], "last_activity": max(x["last"] for x in g), "temp": rep["temp"],
                    "missions": sum(cnt.get(x["project_id"], (0, 0))[0] for x in g),
                    "active": sum(cnt.get(x["project_id"], (0, 0))[1] or 0 for x in g),
                    "aliases": [{"project_id": x["project_id"], "path": x["path"]} for x in g if x is not rep]})
    out.sort(key=lambda x: x["last_activity"] or "", reverse=True)
    out = out[:limit]
    return {"projects": out, "recent": [p["project_id"] for p in out[:5]]}


def project_row(conn, ident: str) -> dict | None:
    """A project by id, name or path (an alias id resolves to its merged project)."""
    r = conn.execute("SELECT * FROM projects WHERE project_id=? OR name=? OR path=? ORDER BY updated_at DESC LIMIT 1",
                     (ident, ident, ident)).fetchone()
    return dict(r) if r else None


def delete_project(conn, ident: str) -> dict | None:
    """Delete a project and every DB row hanging off it (DB only; the repo folder is never touched). One transaction."""
    proj = project_row(conn, ident)
    if proj is None:
        return None
    pid = proj["project_id"]
    ids = {"project_id": [pid]}
    ids["intent_id"] = [r[0] for r in conn.execute("SELECT intent_id FROM intents WHERE project_id=?", (pid,))]
    ids["mission_id"] = [r[0] for r in conn.execute("SELECT mission_id FROM missions WHERE project_id=?", (pid,))]
    q = lambda col, tbl, key: [r[0] for r in conn.execute(  # noqa: E731
        f"SELECT {col} FROM {tbl} WHERE {key} IN ({','.join('?' * len(ids[key]))})", ids[key])] if ids[key] else []
    ids["task_id"] = q("task_id", "tasks", "mission_id")
    ids["run_id"] = q("run_id", "runs", "mission_id") + (
        [r[0] for r in conn.execute(f"SELECT run_id FROM runs WHERE task_id IN ({','.join('?' * len(ids['task_id']))})",
                                    ids["task_id"])] if ids["task_id"] else [])
    ids["memory_id"] = [r[0] for r in conn.execute("SELECT memory_id FROM memory_documents WHERE project_id=?", (pid,))]
    tables = [r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE '%fts%' "
                                         "AND name NOT LIKE 'sqlite_%'")]
    cols = {t: {c[1] for c in conn.execute(f"PRAGMA table_info({t})")} for t in tables}
    conn.execute("BEGIN IMMEDIATE")
    try:
        # children first: finest-grained key to coarsest; a table is cleared by every key column it carries
        for key in ("run_id", "task_id", "memory_id", "mission_id", "intent_id", "project_id"):
            vals = ids[key]
            if not vals:
                continue
            for t in tables:
                if t in ("projects", "intents", "missions", "tasks", "runs", "memory_documents"):
                    continue
                if key in cols[t]:
                    conn.execute(f"DELETE FROM {t} WHERE {key} IN ({','.join('?' * len(vals))})", vals)
        for t, key in (("runs", "run_id"), ("tasks", "task_id"), ("memory_documents", "memory_id"),
                       ("missions", "mission_id"), ("intents", "intent_id"), ("projects", "project_id")):
            if ids[key]:
                conn.execute(f"DELETE FROM {t} WHERE {key} IN ({','.join('?' * len(ids[key]))})", ids[key])
        conn.execute("COMMIT")
    except Exception:
        conn.execute("ROLLBACK")
        raise
    return {"deleted": pid, "missions": len(ids["mission_id"])}


# ---- leaderboard ----------------------------------------------------------------------------------------------------

def routed_to(conn, bucket: str, board: list[dict]) -> list[dict]:
    """Where the router sends `bucket` now: an operator pin if still healthy, else the champion, else the best verified p_accept."""
    from . import champions, routerpolicy
    healthy = {a["agent_id"] for a in registry.healthy_agents(conn)}
    pin, locked = routerpolicy.pin_for(routerpolicy.get(conn), bucket)
    stale = next((s for s in routerpolicy.pin_status(conn) if s["agent_id"] == pin and s["state"] == "stale"), None) if pin else None
    if pin and not stale:
        return [{"agent_id": pin, "why": "pinned" if pin in healthy else "pinned (not healthy: router falls back)"}]
    champ = champions.champion(conn, bucket)
    lead = [b["agent_id"] for b in board if b["bucket"] == bucket and b["agent_id"] in healthy][:3]
    return ([{"agent_id": champ, "why": "champion"}] if champ else []) + [{"agent_id": a, "why": "leader"} for a in lead if a != champ]


def _own(conn) -> dict:
    """(bucket, agent) -> tokens per accepted run, from the cost vectors of finished runs."""
    out = {}
    for r in conn.execute("""SELECT t.bucket, r.agent_id, SUM(COALESCE(json_extract(r.cost,'$.total_tokens'),0)) tk,
                                    COUNT(DISTINCT CASE WHEN r.accepted=1 THEN r.run_id END) acc
                             FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.ended_at IS NOT NULL GROUP BY 1,2"""):
        out[(r["bucket"], r["agent_id"])] = int(r["tk"] / r["acc"]) if r["acc"] else None
    return out


def leaderboard(conn, bucket=None, limit=200, offset=0) -> list[dict]:
    """router.leaderboard rows, plus the external prior and tokens per accepted run; capped (default 200, max 500)."""
    rows, per, hm = router.leaderboard(conn, bucket), _own(conn), registry.health_map(conn)
    limit, offset = max(1, min(int(limit), 500)), max(0, int(offset))
    out = []
    for r in rows[offset: offset + limit]:
        ext = priors.score(r["agent_id"], r["bucket"])
        out.append({**r, "external_score": None if ext is None else round(ext, 3), "external_metric": priors.bucket_metric(r["bucket"]),
                    "external_source": priors.SOURCE, "tokens_per_accepted": per.get((r["bucket"], r["agent_id"])),
                    **{k: v for k, v in hm.get(r["agent_id"], {}).items() if k != "status_reason_raw"}})
    return out


def leaderboard_buckets(conn, bucket=None, limit=10) -> dict:
    """Grouped for the Agents screen: per bucket the top `limit` models (own merit + external score) and routed_to."""
    board, limit = router.leaderboard(conn, bucket), max(1, min(int(limit), 50))
    full = {b["bucket"] for b in board}
    rows = leaderboard(conn, bucket, limit=500)
    return {"buckets": [{"bucket": b, "metric": priors.bucket_metric(b), "models_total": sum(x["bucket"] == b for x in board),
                         "routed_to": routed_to(conn, b, board),
                         "models": [x for x in rows if x["bucket"] == b][:limit]} for b in sorted(full)]}


def resolve_agent(conn, agent: str, model: str | None) -> list[str]:
    ids = [r[0] for r in conn.execute("""SELECT agent_id FROM agents WHERE agent_id=? OR (adapter=? AND (? IS NULL OR model=?))""",
                                      (agent, agent, model, model))]
    return ids


def model_history(conn, agent: str, model: str | None = None, limit=50, offset=0) -> dict:
    ids = resolve_agent(conn, agent, model)
    if not ids:
        return {"agent_id": None, "history": [], "total": 0}
    limit, offset = max(1, min(int(limit), 200)), max(0, int(offset))
    qs = ",".join("?" * len(ids))
    total = conn.execute(f"SELECT count(*) FROM runs WHERE agent_id IN ({qs})", ids).fetchone()[0]
    rows = conn.execute(f"""SELECT r.run_id, r.mission_id, r.agent_id, r.started_at, r.status, r.accepted, r.failure_type, r.mode,
                                   t.bucket, t.description, json_extract(r.cost,'$.total_tokens') tokens,
                                   (SELECT passed FROM evaluations e WHERE e.run_id=r.run_id AND e.counts_for_merit=1
                                    ORDER BY created_at DESC LIMIT 1) merit_passed
                            FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE r.agent_id IN ({qs})
                            ORDER BY r.started_at DESC LIMIT ? OFFSET ?""", [*ids, limit, offset]).fetchall()
    return {"agent_id": ids[0] if len(ids) == 1 else ids, "total": total, "history": [
        {"run_id": r["run_id"], "mission_id": r["mission_id"], "agent_id": r["agent_id"], "task": (r["description"] or "")[:160],
         "bucket": r["bucket"], "outcome": r["failure_type"] or r["status"], "accepted": None if r["accepted"] is None else bool(r["accepted"]),
         "counts_for_merit": r["merit_passed"] is not None, "tokens": r["tokens"], "mode": r["mode"], "at": r["started_at"]}
        for r in rows]}


# ---- logs -----------------------------------------------------------------------------------------------------------

QUIET = ("skills.discovery", "registry.", "plane.", "session.start", "daemon.start", "config.change", "backfill.", "priors.",
         "titles.", "pattern.", "context_sample")
STAGE = {"CLASSIFIED": "classified", "PLANNED": "planned (context compiled)", "BUDGETED": "budget approved", "READY": "ready",
         "RUNNING": "executing", "VERIFYING": "verifying", "ACCEPTED": "accepted", "LEARNING": "learning from the outcome",
         "ARCHIVED": "archived", "FAILED": "rejected / failed", "BLOCKED": "blocked: needs your authority",
         "CANCELLED": "cancelled", "QUARANTINED": "quarantined"}


def humanize(kind: str, p: dict) -> str:
    if kind == "intent.created":
        return f"intent received: {str(p.get('text', ''))[:140]}"
    if kind == "mission.transition":
        s = STAGE.get(p.get("to"), str(p.get("to", "")).lower())
        return s + (f" ({str(p['reason'])[:100]})" if p.get("reason") else "")
    if kind == "routing":
        return f"routed to {p.get('agent_id')}: {str(p.get('why', ''))[:120]}"
    if kind == "context.autocompact":
        return f"context compacted: {p.get('before_tokens')} -> {p.get('after_tokens')} tokens (cap {p.get('cap')})"
    brief = ", ".join(f"{k}={str(v)[:50]}" for k, v in list(p.items())[:3] if not isinstance(v, (dict, list)))
    return f"{kind}: {brief}"[:200]


def tail(conn, n: int = 50, after: int = 0, everything: bool = False) -> dict:
    """The last `n` human-readable lines (oldest first), redacted. `cursor` = events rowid to resume from."""
    n = max(1, min(int(n), 500))
    skip = "" if everything else " AND NOT (" + " OR ".join(f"kind LIKE '{q}%'" for q in QUIET) + ")"
    rows = conn.execute(f"SELECT rowid, * FROM events WHERE rowid > ? {skip} ORDER BY rowid DESC LIMIT ?", (int(after), n)).fetchall()
    lines = [{"cursor": r["rowid"], "ts": r["ts"], "kind": r["kind"], "mission_id": r["mission_id"], "agent_id": r["agent_id"],
              "message": security.redact(humanize(r["kind"], db.loads(r["payload"]) or {}))} for r in reversed(rows)]
    if lines and not after:   # routing decisions have no event of their own: interleave the latest ones
        for r in conn.execute("""SELECT t.mission_id, rd.selected_agent_id, rd.rationale, rd.created_at FROM routing_decisions rd
                                 JOIN tasks t ON t.task_id=rd.task_id WHERE rd.created_at >= ? ORDER BY rd.created_at DESC LIMIT 20""",
                              (lines[0]["ts"],)):
            lines.append({"cursor": None, "ts": r["created_at"], "kind": "routing", "mission_id": r["mission_id"],
                          "agent_id": r["selected_agent_id"], "message": security.redact(
                              humanize("routing", {"agent_id": r["selected_agent_id"], "why": r["rationale"]}))})
        lines.sort(key=lambda x: x["ts"])
    cur = max([l["cursor"] for l in lines if l["cursor"]] or [int(after)])
    return {"lines": lines[-n:], "cursor": cur}


def sse_line(line: dict) -> bytes:
    return f"id: {line['cursor']}\nevent: log\ndata: {json.dumps(line, ensure_ascii=False)}\n\n".encode()
