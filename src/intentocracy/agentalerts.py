"""Connectivity alerts per agent group (an adapter, or an adapter + provider prefix such as `opencode-go`). A group is
down when none of its agents is healthy and at least one failed for an account/connection reason. The operator answers
"fix this" (open the login) or "no problem" (silence it until the group recovers); an unanswered alert repeats every
REPEAT_H hours. Retired variants (`unsupported`, `not_installed`) never alarm."""
from datetime import datetime, timedelta, timezone

from . import db, registry

REPEAT_H = 12
FIX = {"claude": "claude auth login", "codex": "codex login", "opencode": "opencode auth login", "agy": "agy"}
_KIND = {"quota_unavailable": "quota", "unhealthy": "auth", "temporarily_failed": "outage"}
FMT = "%Y-%m-%dT%H:%M:%S.%fZ"


def group_of(agent: dict) -> str:
    model = agent.get("model") or ""
    return f"{agent['adapter']}:{model.split('/')[0]}" if "/" in model else agent["adapter"]


def down_groups(conn) -> dict[str, dict]:
    groups: dict[str, list[dict]] = {}
    for a in registry.all_agents(conn):
        groups.setdefault(group_of(a), []).append(a)
    out = {}
    for g, agents in groups.items():
        bad = [a for a in agents if a["status"] in _KIND]
        if bad and not any(a["status"] == "healthy" for a in agents):
            worst = min(bad, key=lambda a: list(_KIND).index(a["status"]))
            adapter = worst["adapter"]
            out[g] = {"group": g, "adapter": adapter, "kind": _KIND[worst["status"]], "agents": [a["agent_id"] for a in bad],
                      "reason": registry.health(worst)["status_reason"], "fix_command": FIX.get(adapter)}
    return out


def due(conn, now: datetime | None = None) -> list[dict]:
    """Alerts to show now; stamps them as notified. Recovered groups forget a previous "no problem"."""
    now = now or datetime.now(timezone.utc)
    down = down_groups(conn)
    for (g,) in conn.execute("SELECT group_id FROM agent_alerts").fetchall():
        if g not in down:
            conn.execute("DELETE FROM agent_alerts WHERE group_id=?", (g,))
    out = []
    for g, alert in down.items():
        row = conn.execute("SELECT dismissed, last_notified_at FROM agent_alerts WHERE group_id=?", (g,)).fetchone()
        if row and (row[0] or (row[1] and row[1] > (now - timedelta(hours=REPEAT_H)).strftime(FMT))):
            continue
        conn.execute("INSERT INTO agent_alerts(group_id, last_notified_at) VALUES (?,?) "
                     "ON CONFLICT(group_id) DO UPDATE SET last_notified_at=excluded.last_notified_at", (g, now.strftime(FMT)))
        out.append(alert)
    conn.commit()
    return out


def ack(conn, group: str, action: str) -> dict:
    """`no_problem` silences the group until it recovers; `fix` restarts the REPEAT_H clock (the operator is on it)."""
    if action not in ("no_problem", "fix"):
        raise ValueError("action must be no_problem or fix")
    conn.execute("INSERT INTO agent_alerts(group_id, dismissed, last_notified_at) VALUES (?,?,?) ON CONFLICT(group_id) DO UPDATE "
                 "SET dismissed=excluded.dismissed, last_notified_at=excluded.last_notified_at",
                 (group, int(action == "no_problem"), db.now()))
    conn.commit()
    return {"group": group, "action": action}


def agents_to_recheck(conn, group: str, limit: int = registry.REPROBE_PER_PASS) -> list[str]:
    """After a login: a few of the group's failed agents to re-probe (one healthy agent ends the alert)."""
    return (down_groups(conn).get(group) or {"agents": []})["agents"][:limit]
