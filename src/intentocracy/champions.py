"""Champion / challenger per task bucket. Promotion needs sustained verified evidence; one failure never demotes."""
import math

from . import db, router

PROMOTE_MIN_SAMPLES = 5
PROMOTE_MIN_P = 0.6
DEMOTE_CONSECUTIVE_FAILURES = 3
Z = 1.28  # ~80% one-sided lower bound


def _stats(conn, bucket: str) -> dict[str, dict]:
    out = {}
    for row in router.leaderboard(conn, bucket):
        p0 = router.prior_for(row["agent_id"], bucket)
        al = p0[0] + row["wins"]
        be = p0[1] + row["verified_samples"] - row["wins"]
        p = al / (al + be)
        sd = math.sqrt(al * be / ((al + be) ** 2 * (al + be + 1)))
        out[row["agent_id"]] = {"n": row["verified_samples"], "p": round(p, 4), "lower": p - Z * sd,
                                "mean_wall_s": row["mean_wall_s"]}
    return out


def recent_failures(conn, agent_id: str, bucket: str) -> int:
    """Consecutive verified failures, newest first."""
    n = 0
    for r in conn.execute("""SELECT e.passed FROM evaluations e JOIN runs r ON r.run_id=e.run_id JOIN tasks t ON t.task_id=r.task_id
                             WHERE r.agent_id=? AND t.bucket=? AND e.counts_for_merit=1 ORDER BY e.created_at DESC""",
                          (agent_id, bucket)):
        if r[0]:
            break
        n += 1
    return n


def champion(conn, bucket: str) -> str | None:
    row = conn.execute("SELECT agent_id FROM champions WHERE bucket=?", (bucket,)).fetchone()
    return row[0] if row else None


def update(conn, bucket: str) -> dict:
    """Re-evaluate a bucket's champion after new verified evidence. Returns what changed."""
    stats = _stats(conn, bucket)
    current = champion(conn, bucket)
    change = {"bucket": bucket, "before": current, "after": current}
    if current and recent_failures(conn, current, bucket) >= DEMOTE_CONSECUTIVE_FAILURES:
        conn.execute("DELETE FROM champions WHERE bucket=?", (bucket,))
        db.record_event(conn, "champion.demoted", {"bucket": bucket, "agent_id": current,
                                                   "reason": f"{DEMOTE_CONSECUTIVE_FAILURES} consecutive verified failures"})
        current = change["after"] = None
    # an agent on a verified failure streak cannot be (re)promoted until it succeeds again
    eligible = {a: s for a, s in stats.items() if s["n"] >= PROMOTE_MIN_SAMPLES and s["p"] >= PROMOTE_MIN_P
                and recent_failures(conn, a, bucket) == 0}
    if not eligible:
        return change
    best = max(eligible, key=lambda a: (eligible[a]["lower"], -(eligible[a]["mean_wall_s"] or 1e9)))
    if current is None or (best != current and eligible[best]["lower"] > stats.get(current, {"p": 0})["p"]):
        conn.execute("""INSERT INTO champions(bucket, agent_id, since, evidence) VALUES (?,?,?,?)
                        ON CONFLICT(bucket) DO UPDATE SET agent_id=excluded.agent_id, since=excluded.since,
                        evidence=excluded.evidence""", (bucket, best, db.now(), db.dumps(eligible[best])))
        db.record_event(conn, "champion.promoted", {"bucket": bucket, "agent_id": best, "replaced": current,
                                                    "evidence": eligible[best]})
        change["after"] = best
    conn.commit()
    return change


def table(conn) -> list[dict]:
    """Per bucket: champion and challengers (everyone else with evidence), with their standing."""
    out = []
    for bucket in sorted({r["bucket"] for r in router.leaderboard(conn)}):
        champ = champion(conn, bucket)
        for agent_id, s in sorted(_stats(conn, bucket).items(), key=lambda kv: -kv[1]["p"]):
            out.append({"bucket": bucket, "agent_id": agent_id, "role": "champion" if agent_id == champ else "challenger",
                        "verified_samples": s["n"], "p_accept": s["p"], "lower_bound": round(s["lower"], 3)})
    return out


SHADOW_RATE = 0.25      # max share of recent medium-risk primary runs that also get a shadow challenger
SHADOW_WINDOW = 20


def pick_shadow(conn, candidates: list[dict], selected: str, fp: dict) -> str | None:
    """Medium risk: the champion works, one under-measured challenger may produce an unapplied artifact."""
    if fp["risk"] != "medium":
        return None
    rows = conn.execute("""SELECT shadow_agent_id FROM routing_decisions WHERE json_extract(fingerprint, '$.risk')='medium'
                           ORDER BY created_at DESC LIMIT ?""", (SHADOW_WINDOW,)).fetchall()
    if rows and sum(r[0] is not None for r in rows) / len(rows) >= SHADOW_RATE:
        return None
    pool = []
    for c in candidates:
        if c["agent_id"] == selected or (c.get("metadata") or {}).get("tier", 2) >= router.FRONTIER_TIER:
            continue
        n = router.merit(conn, c["agent_id"], fp["bucket"])[2]
        if n < router.MIN_SAMPLES:
            pool.append((n, router.coverage(conn, c["agent_id"]), c["agent_id"]))
    return min(pool)[2] if pool else None


def enqueue(conn, source_run_id: str, agent_id: str, mode: str, reason: str) -> str | None:
    rid = db.new_id("rpl")
    cur = conn.execute("""INSERT OR IGNORE INTO night_replay_queue(replay_id, source_run_id, agent_id, mode, reason, created_at,
                          updated_at) VALUES (?,?,?,?,?,?,?)""", (rid, source_run_id, agent_id, mode, reason, db.now(), db.now()))
    conn.commit()
    return rid if cur.rowcount else None


def enqueue_coverage_replays(conn, limit: int = 5) -> list[str]:
    """Replay verified tasks against healthy agents with coverage debt in that bucket."""
    sources = conn.execute(
        """SELECT r.run_id, t.bucket FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE r.mode='primary' AND r.accepted=1 AND r.verified=1
             AND json_array_length(json_extract(r.metadata, '$.checks')) > 0
           ORDER BY r.started_at DESC LIMIT 50""").fetchall()
    meta = {a["agent_id"]: db.loads(a["metadata"]) or {} for a in conn.execute(
        "SELECT agent_id, metadata FROM agents WHERE healthy=1")}
    agents = [a for a, m in meta.items() if m.get("tier", 2) < router.FRONTIER_TIER]
    out = []
    for src in sources:
        mutates = bool((db.loads(conn.execute("SELECT fingerprint FROM tasks WHERE task_id=(SELECT task_id FROM runs WHERE run_id=?)",
                                              (src["run_id"],)).fetchone()[0]) or {}).get("mutates"))
        for agent_id in sorted(agents, key=lambda a: router.merit(conn, a, src["bucket"])[2]):
            if mutates and meta[agent_id].get("role") == "plan":
                continue  # a plan agent cannot edit: replaying a write task on it measures the role, not the model
            if len(out) >= limit:
                return out
            if router.merit(conn, agent_id, src["bucket"])[2] >= router.MIN_SAMPLES:
                continue
            ran = conn.execute("SELECT 1 FROM runs WHERE task_id=(SELECT task_id FROM runs WHERE run_id=?) AND agent_id=?",
                               (src["run_id"], agent_id)).fetchone()
            if ran:
                continue
            if (rid := enqueue(conn, src["run_id"], agent_id, "replay", f"coverage debt in {src['bucket']}")):
                out.append(rid)
    return out
