"""System router: the control plane audits itself in the background and opens a task per problem.

Checks are cheap SQL over state the plane already keeps: a subsystem enforcing below its readiness thresholds, an agent
group with no healthy agent, error events, missions stuck mid-run. scan() logs a problem once when it appears
(`system.problem`), opens it as a task in the system graph (its own taskgraph root, so `graph step` never picks it up),
reopens it if it recurs, and closes it when it clears (`system.resolved`). Nothing is fixed without the Sovereign:
fix() applies the check's own remedy, or hands the problem to a chosen agent (or the router's pick) as an ordinary intent."""
from datetime import datetime, timedelta, timezone

from . import agentalerts, db, orchestrator, plane, taskgraph

ROOT_TEXT = "Keep Intentocracy healthy"
OPEN = ("NEW", "RUNNING", "BLOCKED")
ERROR_WINDOW_H = 24
SCAN_EVERY_S = 60


def _ago(seconds: float) -> str:
    return (datetime.now(timezone.utc) - timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def _p(check: str, subject: str, title: str, detail: str) -> dict:
    return {"key": f"sys:{check}:{subject}", "check": check, "subject": subject, "title": title, "detail": detail}


def thresholds(conn) -> list[dict]:
    """Subsystems the Sovereign promoted to enforce whose measured readiness does not hold (the defaults are not audited:
    code_security binds on deterministic findings by design)."""
    subs = [k.removeprefix("plane.mode.") for (k,) in conn.execute(
        "SELECT DISTINCT key FROM config_versions WHERE key LIKE 'plane.mode.%' AND status='active'")]
    out = []
    for s in subs:
        if plane.mode(conn, s) == "enforce" and not (r := plane.readiness(conn, s))["ready"]:
            out.append(_p("threshold", s, f"{s} enforces below its readiness thresholds", "; ".join(r["reasons"])))
    return out


def agents(conn) -> list[dict]:
    return [_p("agents", g, f"agent group {g} is down ({d['kind']})",
               f"{d['reason']}; agents {', '.join(d['agents'])}" + (f"; fix: `{d['fix_command']}`" if d["fix_command"] else ""))
            for g, d in agentalerts.down_groups(conn).items()]


def errors(conn) -> list[dict]:
    rows = conn.execute("""SELECT kind, count(*), max(ts), (SELECT payload FROM events x WHERE x.kind=e.kind ORDER BY ts DESC LIMIT 1)
                           FROM events e WHERE kind LIKE '%error%' AND ts >= ?
                             AND ts > COALESCE((SELECT max(ts) FROM events f WHERE f.kind='system.fix'   -- fixed: count anew
                                               AND json_extract(f.payload, '$.ok') AND json_extract(f.payload, '$.key')='sys:errors:' || e.kind), '')
                           GROUP BY kind""", (_ago(ERROR_WINDOW_H * 3600),))
    return [_p("errors", k, f"{k} x{n} in {ERROR_WINDOW_H}h", f"last {last}: {payload[:300]}") for k, n, last, payload in rows]


def stuck(conn, stuck_s: float) -> list[dict]:
    rows = conn.execute("""SELECT mission_id, state, updated_at FROM missions WHERE state IN ('RUNNING','VERIFYING')
                           AND updated_at < ?""", (_ago(stuck_s),))
    return [_p("stuck", m, f"mission {m} stuck in {st}", f"no transition since {t}; `intentocracy cancel {m}` stops it")
            for m, st, t in rows]


def problems(conn, stuck_s: float = 2700) -> list[dict]:
    return [*thresholds(conn), *agents(conn), *errors(conn), *stuck(conn, stuck_s)]


def scan(conn, stuck_s: float = 2700) -> dict:
    mid = taskgraph.root(conn, text=ROOT_TEXT)
    known = {t["plan_key"]: t for t in taskgraph.tasks(conn, mid)}
    found = {p["key"]: p for p in problems(conn, stuck_s)}
    opened, resolved = [], []
    for k, p in found.items():
        taskgraph.add(conn, mid, k, f"{p['title']}. Evidence: {p['detail']}", risk="medium")   # refreshes the evidence
        if k not in known or known[k]["state"] in ("DONE", "FAILED"):
            if k in known:
                taskgraph.mark(conn, mid, k, "NEW")
            db.record_event(conn, "system.problem", p, mission_id=mid)
            opened.append(k)
    for k, t in known.items():
        if k not in found and t["state"] in ("NEW", "BLOCKED"):     # RUNNING: an agent is on it; let it finish
            taskgraph.mark(conn, mid, k, "DONE", executed_by="cleared")
            db.record_event(conn, "system.resolved", {"key": k}, mission_id=mid)
            resolved.append(k)
    conn.commit()
    return {"opened": opened, "resolved": resolved, "open": open_problems(conn)}


def open_problems(conn) -> list[dict]:
    mid = taskgraph.root(conn, text=ROOT_TEXT)
    return [{"key": t["plan_key"], "state": t["state"], "description": t["description"], "blocker": t["blocker"],
             "executed_by": t["executed_by"], "own_fix": t["plan_key"].split(":")[1] in REMEDIES}
            for t in taskgraph.tasks(conn, mid) if t["state"] in OPEN]


# --- remedies: the system's own method, per check -------------------------------------------------------------------
def _shadow(conn, subject: str) -> str:
    plane.set_mode(conn, subject, "shadow", "system router: enforcing below readiness thresholds")
    return f"{subject} back to shadow (reversible; `config_versions` keeps the enforce entry)"


def _reprobe(conn, subject: str) -> str:
    ids = agentalerts.agents_to_recheck(conn, subject)
    if ids:
        orchestrator.probe(conn, ids)
    return f"re-probed {', '.join(ids) or 'nothing'}"


REMEDIES = {"threshold": _shadow, "agents": _reprobe}


def fix(conn, key: str, *, agent: str | None = None, use_agent: bool = False, project: str = ".", runner=None) -> dict:
    """Own remedy by default; with `agent` (or use_agent, letting the router pick) the problem goes to a worker as an
    intent through `runner(body) -> Outcome dict`. The task closes only when a rescan no longer sees the problem."""
    mid = taskgraph.root(conn, text=ROOT_TEXT)
    t = next((t for t in taskgraph.tasks(conn, mid) if t["plan_key"] == key), None)
    if t is None:
        raise KeyError(key)
    check, subject = key.split(":", 2)[1:]
    if agent or use_agent:
        taskgraph.mark(conn, mid, key, "RUNNING", executed_by=agent or "router")
        body = {"text": "Diagnose and fix this Intentocracy system problem, then explain what you changed: " + t["description"],
                "project": project, "allow_write": True, "read_only": False, "approve": False, "verify": [], "agent": agent}
        try:
            out = runner(body) or {}
        except Exception as e:  # noqa: BLE001 - a transport failure is an outcome, not a crash
            out = {"accepted": False, "message": repr(e)[:200]}
        ok = bool(out.get("accepted") or out.get("acceptance_state") in ("accepted", "already_satisfied"))
        taskgraph.mark(conn, mid, key, "NEW" if ok else "BLOCKED", executed_by=f"{out.get('agent_id')}/{out.get('run_id')}",
                       blocker=None if ok else f"{out.get('failure_type') or out.get('state')}: {(out.get('message') or '')[:160]}")
        result = {"by": "agent", "ok": ok, "agent_id": out.get("agent_id"), "run_id": out.get("run_id"), "state": out.get("state")}
    elif check in REMEDIES:
        result = {"by": "system", "ok": True, "did": REMEDIES[check](conn, subject)}
    else:
        raise ValueError(f"{check} has no built-in remedy; pass an agent")
    db.record_event(conn, "system.fix", {"key": key, **result}, mission_id=mid)
    s = scan(conn)
    return {**result, "key": key, "resolved": key in s["resolved"] or key not in {p["key"] for p in s["open"]}}


def loop(plane_) -> None:
    """Daemon thread: scan every SCAN_EVERY_S; paused means paused."""
    while not plane_.stopping.wait(SCAN_EVERY_S):
        if plane_.paused.is_set():
            continue
        conn = plane_.conn()
        try:
            scan(conn, stuck_s=3 * plane_.settings.run_timeout_s)
        except Exception as e:  # noqa: BLE001 - the auditor must never take the plane down
            db.record_event(conn, "system.scan_error", {"error": f"{type(e).__name__}: {e}"})
        finally:
            conn.close()
