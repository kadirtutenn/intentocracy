"""What the Agents screen charts: per agent, how work ended and what a verified-accepted run cost in tokens, plus a daily
series. Provider/quota trouble is shown, never scored: it stays out of the accept rate's denominator."""
from . import verify

MIN_SCORED = 3   # fewer decided runs than this and the accept rate is noise, the UI dims the point


def _outcome(accepted, failure_type, error: str) -> str:
    if accepted == 1:
        return "accepted"
    # runs recorded before a provider message was recognised (e.g. a free-tier limit filed as TOOL) are read back by text
    if failure_type == "ENVIRONMENT" or (failure_type == "TOOL" and any(k in error for k in verify.PROVIDER_ERRORS)):
        return "provider"
    if failure_type == "MODEL":
        return "model"
    return "other" if failure_type else "pending"


def view(conn, days: int = 30) -> dict:
    rows = conn.execute(
        """SELECT r.agent_id, r.mode, substr(r.started_at, 1, 10) AS day, r.accepted, r.failure_type,
                  CAST(json_extract(r.cost, '$.total_tokens') AS INTEGER) AS tokens,
                  lower(coalesce((SELECT f.root_cause FROM failures f WHERE f.run_id=r.run_id LIMIT 1), '')) AS err
           FROM runs r WHERE r.ended_at IS NOT NULL AND r.started_at >= date('now', ?)""", (f"-{int(days)} days",)).fetchall()
    agents: dict[str, dict] = {}
    daily: dict[str, dict] = {}
    for r in rows:
        tokens = r["tokens"] or 0
        d = daily.setdefault(r["day"], {"day": r["day"], "primary_tokens": 0, "replay_tokens": 0, "accepted": 0, "accepted_tokens": 0})
        if r["mode"] == "replay":
            d["replay_tokens"] += tokens
            continue
        if r["mode"] != "primary":
            continue
        o = _outcome(r["accepted"], r["failure_type"], r["err"])
        a = agents.setdefault(r["agent_id"], {"agent_id": r["agent_id"], "runs": 0, "tokens": 0, "accepted_tokens": 0,
                                              **{k: 0 for k in ("accepted", "model", "provider", "other", "pending")}})
        a["runs"] += 1
        a["tokens"] += tokens
        a[o] += 1
        d["primary_tokens"] += tokens
        if o == "accepted":
            a["accepted_tokens"] += tokens
            d["accepted"] += 1
            d["accepted_tokens"] += tokens
    out = []
    for a in agents.values():
        scored = a["runs"] - a["provider"] - a["pending"]
        a["scored"] = scored
        a["accept_rate"] = round(a["accepted"] / scored, 3) if scored else None
        a["tokens_per_accepted"] = round(a["tokens"] / a["accepted"]) if a["accepted"] and a["tokens"] else None   # all spend, wasted included; 0 = unreported, not free
        a["low_sample"] = scored < MIN_SCORED
        out.append(a)
    pts = [a for a in out if a["accept_rate"] is not None and a["tokens_per_accepted"] is not None]
    for a in out:   # Pareto: nobody is both cheaper and at least as accurate
        a["pareto"] = a in pts and not any(b is not a and b["tokens_per_accepted"] <= a["tokens_per_accepted"]
                                           and b["accept_rate"] >= a["accept_rate"]
                                           and (b["tokens_per_accepted"], b["accept_rate"]) != (a["tokens_per_accepted"], a["accept_rate"])
                                           for b in pts)
    series = sorted(daily.values(), key=lambda x: x["day"])
    for d in series:
        d["tokens_per_accepted"] = round((d["primary_tokens"]) / d["accepted"]) if d["accepted"] else None
    out.sort(key=lambda a: (a["accept_rate"] is None, -(a["accept_rate"] or 0), a["tokens_per_accepted"] or 1e18))
    return {"days": days, "agents": out, "daily": series,
            "totals": {"primary_tokens": sum(d["primary_tokens"] for d in series), "replay_tokens": sum(d["replay_tokens"] for d in series)}}
