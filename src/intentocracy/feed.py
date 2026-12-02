"""Durable event feed + actionable notifications, derived from the persisted `events` table (SQLite stays the authority).
The cursor is the events rowid: monotonic, gap-free for readers, stable across daemon restarts. Clients replay from any
cursor, de-duplicate by `event_id`/notification `id`, and never need the daemon to remember them."""
from . import db

NOTIFY_KINDS = ("mission.transition", "gate.raised", "retry.stopped")
TITLES = {"completed": "Done", "failed": "Failed", "blocked": "Needs your authority", "awaiting_verdict": "Needs your verdict",
          "quarantined": "Quarantined", "cancelled": "Cancelled", "bounded_failure": "Stopped after retries"}


def _event(r) -> dict:
    return {"cursor": r["rowid"], "event_id": r["event_id"], "ts": r["ts"], "kind": r["kind"], "intent_id": r["intent_id"],
            "mission_id": r["mission_id"], "run_id": r["run_id"], "agent_id": r["agent_id"], "payload": db.loads(r["payload"])}


def read(conn, after: int = 0, limit: int = 100, mission_id: str | None = None, kind: str | None = None) -> dict:
    """Events strictly after `after`, oldest first. `next_cursor` is where to resume (unchanged when nothing is new)."""
    q, args = "SELECT rowid, * FROM events WHERE rowid > ?", [int(after)]
    if mission_id:
        q, args = q + " AND mission_id=?", args + [mission_id]
    if kind:
        q, args = q + " AND kind LIKE ?", args + [kind.rstrip("*") + "%" if kind.endswith("*") else kind]
    rows = conn.execute(q + " ORDER BY rowid LIMIT ?", args + [min(int(limit), 500)]).fetchall()
    evs = []
    for r in rows:
        e = _event(r)
        if (n := notification(conn, e)):
            e["notification"] = n
        evs.append(e)
    return {"events": evs, "next_cursor": evs[-1]["cursor"] if evs else int(after)}


def latest_cursor(conn) -> int:
    return conn.execute("SELECT COALESCE(max(rowid), 0) FROM events").fetchone()[0]


def notifications(conn, after: int = 0, limit: int = 50) -> dict:
    out, cur = [], int(after)
    while len(out) < limit:
        rows = conn.execute(f"SELECT rowid, * FROM events WHERE rowid > ? AND kind IN ({','.join('?' * len(NOTIFY_KINDS))})"
                            " ORDER BY rowid LIMIT 200", [cur, *NOTIFY_KINDS]).fetchall()
        if not rows:
            break
        for r in rows:
            cur = r["rowid"]
            if (n := notification(conn, _event(r))):
                out.append(n)
                if len(out) >= limit:
                    break
    return {"notifications": out, "next_cursor": cur}


def notification(conn, e: dict) -> dict | None:
    """A human-facing, actionable view of an event, or None when it is not the Sovereign's concern. Authority actions
    (grant/verdict/cancel) are explicit endpoints; `follow_up` is an ordinary intent."""
    mid, p = e["mission_id"], e["payload"]
    if not mid:
        return None
    kind = None
    if e["kind"] == "mission.transition":
        to = p.get("to")
        if to == "ARCHIVED" and p.get("from") in ("ACCEPTED", "LEARNING"):
            kind = "completed"
        elif to == "FAILED" and not conn.execute("SELECT 1 FROM events WHERE mission_id=? AND kind='run.autonomous_reject'",
                                                 (mid,)).fetchone():
            kind = "failed"  # an autonomous rejection is the Steward's to retry; its end is announced by retry.stopped
        elif to in ("QUARANTINED", "CANCELLED"):
            kind = to.lower()
    elif e["kind"] == "gate.raised":
        kind = "awaiting_verdict" if p.get("gate") == "acceptance_authority" else "blocked"
    elif e["kind"] == "retry.stopped":
        kind = "bounded_failure"
    if kind is None:
        return None
    row = conn.execute("""SELECT i.raw_request, i.risk FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                          WHERE m.mission_id=?""", (mid,)).fetchone()
    run_id = e["run_id"] or p.get("run_id")
    if run_id is None and kind in ("completed", "failed", "awaiting_verdict", "bounded_failure"):
        r = conn.execute("SELECT run_id FROM runs WHERE mission_id=? ORDER BY started_at DESC LIMIT 1", (mid,)).fetchone()
        run_id = r[0] if r else None
    acts = actions(kind, mid, run_id)
    return {"id": f"{mid}:{kind}", "cursor": e["cursor"], "ts": e["ts"], "kind": kind, "mission_id": mid, "run_id": run_id,
            "level": "attention" if kind in ("blocked", "awaiting_verdict", "quarantined") else "info",
            "title": TITLES[kind], "body": (row[0] if row else "")[:200], "reason": p.get("reason"),
            "actions": acts, "suggestions": suggestions(kind, row[0] if row else "")}


def actions(kind: str, mission_id: str, run_id: str | None) -> list[dict]:
    """What the Sovereign can do from here. `authority: explicit` actions are never free text and never inferred."""
    a = [{"type": "open", "mission_id": mission_id},
         {"type": "follow_up", "path": "/intents", "method": "POST", "prefill": {"follow_up_of": mission_id}}]
    if kind == "blocked":
        a.append({"type": "grant", "authority": "explicit", "path": f"/missions/{mission_id}/grant", "method": "POST"})
        a.append({"type": "cancel", "authority": "explicit", "path": f"/missions/{mission_id}/cancel", "method": "POST"})
    if kind == "awaiting_verdict" and run_id:
        a.append({"type": "verdict", "authority": "explicit", "path": f"/runs/{run_id}/verdict", "method": "POST"})
    return a


def suggestions(kind: str, request: str) -> list[str]:
    """Prefill text for the composer — deterministic, never executed by itself."""
    return {"completed": ["Explain what changed and why", "Add or extend tests covering this change"],
            "failed": ["Explain why this failed", "Retry with a narrower scope"],
            "bounded_failure": ["Explain why this failed", "Retry with a narrower scope"],
            "quarantined": ["Explain why this keeps failing"],
            "awaiting_verdict": ["Explain the evidence for this result"],
            "blocked": [], "cancelled": ["Resume this with a narrower scope"]}.get(kind, [])


def thread(conn, mission_id: str) -> dict:
    """The whole conversation around a mission: root -> follow-ups and retry attempts, each with its runs, attachments
    and state history. Everything comes from persisted rows."""
    root = mission_id
    while (r := conn.execute("SELECT COALESCE(follow_up_of, parent_mission_id) FROM missions WHERE mission_id=?",
                             (root,)).fetchone()) and r[0]:
        root = r[0]
    ids, frontier = [], [root]
    while frontier:
        ids += frontier
        frontier = [x[0] for f in frontier for x in conn.execute(
            "SELECT mission_id FROM missions WHERE follow_up_of=? OR parent_mission_id=?", (f, f)) if x[0] not in ids]
    items = []
    for mid in ids:
        m = conn.execute("""SELECT m.mission_id, m.state, m.created_at, m.follow_up_of, m.parent_mission_id, i.intent_id,
                                   i.raw_request, i.origin, CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                            WHERE m.mission_id=?""", (mid,)).fetchone()
        items.append({**dict(m),
                      "kind": "follow_up" if m["follow_up_of"] else ("retry" if m["parent_mission_id"] else "intent"),
                      "attachments": [dict(a) for a in conn.execute(
                          """SELECT ia.artifact_id, ia.name, a.media_type, a.size FROM intent_artifacts ia
                             JOIN artifacts a USING(artifact_id) WHERE ia.intent_id=?""", (m["intent_id"],))],
                      "runs": [dict(r) for r in conn.execute(
                          """SELECT run_id, agent_id, status, accepted, acceptance_source, failure_type,
                                    json_extract(metadata, '$.acceptance_state') AS acceptance_state
                             FROM runs WHERE mission_id=? ORDER BY started_at""", (mid,))],
                      "transitions": [{"ts": e[0], **{k: db.loads(e[1]).get(k) for k in ("from", "to", "reason")}}
                                      for e in conn.execute("SELECT ts, payload FROM events WHERE mission_id=? "
                                                            "AND kind='mission.transition' ORDER BY rowid", (mid,))]})
    items.sort(key=lambda x: x["created_at"])
    return {"root": root, "missions": items}


def graph(conn, mission_id: str) -> dict:
    """Observable execution graph of a mission thread, derived only from persisted rows (no graph store): missions,
    runs, gates, cache shortcuts, retries, breakers, task DAG edges and what was learned. Edges say why two nodes relate."""
    t = thread(conn, mission_id)
    nodes, edges, seen = [], [], set()

    def node(nid, typ, label, **kw):
        if nid not in seen:
            seen.add(nid)
            nodes.append({"id": nid, "type": typ, "label": label, **kw})

    for m in t["missions"]:
        mid = m["mission_id"]
        runs = m.get("runs") or []
        last_run = runs[-1] if runs else None
        agent_id = last_run["agent_id"] if last_run else None
        role = None
        if last_run and last_run.get("agent_id"):
            ar = conn.execute("SELECT metadata FROM agents WHERE agent_id=?", (last_run["agent_id"],)).fetchone()
            if ar and ar["metadata"]:
                am = db.loads(ar["metadata"]) or {}
                r = am.get("role")
                if r in ("planner", "helper", "wiring", "behavior"):
                    role = r
            if role is None:
                rr = conn.execute("SELECT metadata FROM runs WHERE run_id=?", (last_run["run_id"],)).fetchone()
                if rr and rr["metadata"]:
                    rm = db.loads(rr["metadata"]) or {}
                    r = rm.get("role")
                    if r in ("planner", "helper", "wiring", "behavior"):
                        role = r
        files = []
        check = None
        if last_run and last_run.get("run_id"):
            bre = conn.execute("SELECT payload FROM events WHERE mission_id=? AND run_id=? AND kind='run.brief' ORDER BY rowid DESC LIMIT 1",
                               (mid, last_run["run_id"])).fetchone()
            if bre and bre["payload"]:
                bp = db.loads(bre["payload"]) or {}
                if isinstance(bp.get("files"), list):
                    files = bp.get("files") or []
                checks = bp.get("checks")
                if isinstance(checks, list) and checks:
                    check = checks[0]
        node(mid, "mission", m["raw_request"][:80], state=m["state"], origin=m["origin"], risk=m["risk"],
             agent_id=agent_id, role=role, files=files, check=check)
        if m["follow_up_of"]:
            edges.append({"from": m["follow_up_of"], "to": mid, "type": "follow_up"})
        elif m["parent_mission_id"]:
            edges.append({"from": m["parent_mission_id"], "to": mid, "type": "retry"})
        for a in m["attachments"]:
            node(a["artifact_id"], "artifact", a["name"], media_type=a["media_type"])
            edges.append({"from": a["artifact_id"], "to": mid, "type": "attached"})
        for r in runs:
            node(r["run_id"], "run", r["agent_id"], accepted=r["accepted"], acceptance_state=r["acceptance_state"],
                 failure_type=r["failure_type"])
            edges.append({"from": mid, "to": r["run_id"], "type": "executed_by"})
            for d in conn.execute("SELECT memory_id, entity_type FROM memory_documents WHERE source_run_id=?", (r["run_id"],)):
                node(d[0], "learning", d[1])
                edges.append({"from": r["run_id"], "to": d[0], "type": "learned"})
        for e in conn.execute("SELECT rowid, kind, payload, run_id FROM events WHERE (mission_id=? OR intent_id=?) ORDER BY rowid",
                              (mid, m["intent_id"])):
            p, k = db.loads(e["payload"]), e["kind"]
            nid = f"evt:{e['rowid']}"
            if k == "gate.raised":
                node(nid, "gate", p.get("gate"), reason=p.get("reason"))
                edges.append({"from": mid, "to": nid, "type": "gated_by"})
            elif k in ("workflow.hit", "intent.already_satisfied"):
                node(nid, "cache", "compiled workflow" if k == "workflow.hit" else "already satisfied",
                     detail=p.get("signature") or p.get("checks"))
                edges.append({"from": mid, "to": nid, "type": "shortcut"})
            elif k in ("retry.scheduled", "retry.stopped"):
                node(nid, "retry", k.split(".")[1], reason=p.get("reason") or p.get("failure_type"), attempt=p.get("attempt"))
                edges.append({"from": mid, "to": nid, "type": "retried"})
            elif k.startswith("breaker.") or (k == "mission.transition" and p.get("to") == "QUARANTINED"):
                node(nid, "breaker", k if k.startswith("breaker.") else "identical-failure breaker", reason=p.get("reason"))
                edges.append({"from": e["run_id"] or mid, "to": nid, "type": "tripped"})
            elif k == "security.revoke_propagated":
                node(nid, "revocation", p.get("permission_id"))
                edges.append({"from": e["run_id"] or mid, "to": nid, "type": "stopped_by"})
        tasks = {x["task_id"]: x for x in conn.execute("SELECT task_id, state, description FROM tasks WHERE mission_id=?", (mid,))}
        for tid, x in tasks.items():
            deps = [d[0] for d in conn.execute("SELECT depends_on FROM task_deps WHERE task_id=?", (tid,))]
            if deps or conn.execute("SELECT 1 FROM task_deps WHERE depends_on=?", (tid,)).fetchone():
                node(tid, "task", x["description"][:60], state=x["state"])
                for d in deps:  # conditional: a task is only runnable once every dependency is DONE
                    ds = conn.execute("SELECT state FROM tasks WHERE task_id=?", (d,)).fetchone()
                    edges.append({"from": d, "to": tid, "type": "depends_on", "satisfied": bool(ds and ds[0] == "DONE")})
    return {"root": t["root"], "nodes": nodes, "edges": [e for e in edges if e["from"] in seen and e["to"] in seen]}


STATE_KIND = {"ARCHIVED": "completed", "FAILED": "failed", "VERIFYING": "awaiting_verdict", "BLOCKED": "blocked",
              "QUARANTINED": "quarantined", "CANCELLED": "cancelled"}


def next_steps(conn, mission_id: str) -> dict:
    """Contextual composer help for a mission in its CURRENT state (Dashboard/Notch use it when a mission is opened)."""
    row = conn.execute("""SELECT m.state, i.raw_request, (SELECT run_id FROM runs WHERE mission_id=m.mission_id
                          ORDER BY started_at DESC LIMIT 1) FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                          WHERE m.mission_id=?""", (mission_id,)).fetchone()
    if row is None:
        raise KeyError(mission_id)
    kind = STATE_KIND.get(row[0])
    return {"mission_id": mission_id, "state": row[0], "suggestions": suggestions(kind, row[1]) if kind else [],
            "actions": actions(kind, mission_id, row[2]) if kind else actions("", mission_id, row[2])}
