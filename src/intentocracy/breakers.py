"""Circuit breakers and backpressure: bounded failure instead of runaway retries, storms or cost growth."""
import os
from datetime import datetime, timedelta, timezone

from . import db

MAX_IDENTICAL_FAILURES = 2


def identical_failures(conn, mandate_digest: str, agent_id: str) -> int:
    return conn.execute(
        """SELECT count(*) FROM runs WHERE agent_id=? AND json_extract(metadata, '$.mandate_digest')=?
           AND failure_type IN ('MODEL','TOOL','CONTEXT','PROMPT','SKILL')""", (agent_id, mandate_digest)).fetchone()[0]


def blocked_reason(conn, mandate_digest: str, agent_id: str) -> str | None:
    n = identical_failures(conn, mandate_digest, agent_id)
    if n >= MAX_IDENTICAL_FAILURES:
        return f"{agent_id} already failed this identical mandate {n} times"
    return None


# --- autonomous retry: bounded by attempts, no-progress, provider trouble, wall time and the token budget ---
MAX_ATTEMPTS = 3
MAX_RETRY_WALL_S = 3600
RETRIABLE = {"MODEL", "CONTEXT", "PROMPT", "SKILL", "TOOL", "ENVIRONMENT", "ROUTING"}  # another attempt can change these


# origins no further executor attempt can change: the verifier/host/contract is the problem, or nothing was done
NO_RETRY_ORIGINS = {"verifier_cannot_run": "the verifier cannot run on this host", "verifier_environment": "the host environment cannot run the check",
                    "dependency": "a dependency cannot be resolved", "unproven": "the tree is unchanged or the checks cannot discriminate (already satisfied?)",
                    "unattainable_contract": "the acceptance contract is unattainable under this mandate"}
MAX_RETRY_TOKENS = 3_000_000  # a looping agent that times out can burn millions in one run; rerouting would spend it again
MAX_REPAIRS = 2   # consecutive attempts that may repair the executor's own implementation defect on its branch


def chain_tokens(conn, history: list[dict]) -> int:
    ids = [h["run_id"] for h in history if h.get("run_id")]
    return tokens_spent(conn, "", "run_id IN (%s)" % ",".join("'%s'" % i.replace("'", "") for i in ids))["total"] if ids else 0


def retry_stop_reason(conn, history: list[dict], elapsed_s: float) -> str | None:
    """None means one more autonomous attempt is allowed. `history`: evidence of every finished attempt, oldest first."""
    last = history[-1]
    if last.get("origin") in NO_RETRY_ORIGINS:
        return f"{last['origin']}: {NO_RETRY_ORIGINS[last['origin']]}; another executor attempt cannot fix it"
    if last.get("origin") == "implementation_defect":
        repairs = len([h for h in history if h.get("origin") == "implementation_defect"]) - 1
        if repairs >= db.get_config(conn, "retry.max_repairs", MAX_REPAIRS):
            return f"repair budget spent ({repairs} repair attempts)"
    if last["failure_type"] not in RETRIABLE:
        return f"{last['failure_type'] or 'unattributed failure'} is not fixable by retrying"
    if len(history) >= db.get_config(conn, "retry.max_attempts", MAX_ATTEMPTS):
        return f"retry limit reached ({len(history)} attempts)"
    if any(h["signature"] == last["signature"] for h in history[:-1]):
        return "no progress: the same failure repeated"
    if len(history) >= 2 and all(h["failure_type"] in ("ENVIRONMENT", "TOOL") for h in history[-2:]):
        return "provider/tool failed twice in a row"
    if elapsed_s >= db.get_config(conn, "retry.max_wall_s", MAX_RETRY_WALL_S):
        return f"retry wall time exhausted ({int(elapsed_s)}s)"
    spent = chain_tokens(conn, history)
    if spent >= db.get_config(conn, "retry.max_tokens", MAX_RETRY_TOKENS):
        return f"retry token cap reached ({spent} tokens already spent on failed attempts)"
    return budget_exhausted(conn)


# --- provider failure storms: open a circuit per runtime and let it cool down ---
STORM_FAILURES = 3
STORM_WINDOW_MIN = 30
COOLDOWN_MIN = 15
COST_SPIKE_FACTOR = 5
MAX_LOAD_PER_CPU = 1.5


def _ago(minutes: float) -> str:
    return (datetime.now(timezone.utc) - timedelta(minutes=minutes)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def provider_storm(conn, adapter: str) -> bool:
    rows = conn.execute("""SELECT r.failure_type, r.started_at, json_extract(r.metadata, '$.failure_origin') FROM runs r JOIN agents a ON a.agent_id=r.agent_id
                           WHERE a.adapter=? AND r.ended_at IS NOT NULL ORDER BY r.started_at DESC LIMIT ?""",
                        (adapter, STORM_FAILURES)).fetchall()
    return (len(rows) == STORM_FAILURES and all(r[0] == "ENVIRONMENT" and r[2] in (None, "provider") for r in rows)
            and rows[-1][1] >= _ago(STORM_WINDOW_MIN))


def open_circuit(conn, adapter: str) -> str:
    until = (datetime.now(timezone.utc) + timedelta(minutes=COOLDOWN_MIN)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
    conn.execute("UPDATE agents SET metadata=json_set(metadata, '$.circuit_open_until', ?) WHERE adapter=?", (until, adapter))
    conn.execute("""UPDATE agents SET status='temporarily_failed', healthy=0, status_at=?,
                    status_reason='provider failure storm: circuit open' WHERE adapter=? AND status='healthy'""",
                 (db.now(), adapter))
    db.record_event(conn, "breaker.provider_storm", {"adapter": adapter, "open_until": until})
    return until


def circuit_open(agent: dict) -> bool:
    until = (agent.get("metadata") or {}).get("circuit_open_until")
    return bool(until and until > db.now())


def cost_spike(conn, run_id: str) -> str | None:
    r = conn.execute("""SELECT r.agent_id, t.bucket, json_extract(r.cost, '$.total_tokens') AS tokens FROM runs r
                        JOIN tasks t ON t.task_id=r.task_id WHERE r.run_id=?""", (run_id,)).fetchone()
    if not r or r["tokens"] is None:
        return None
    prior = sorted(x[0] for x in conn.execute(
        """SELECT json_extract(r.cost, '$.total_tokens') FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE r.agent_id=? AND t.bucket=? AND r.run_id != ? AND json_extract(r.cost, '$.total_tokens') IS NOT NULL""",
        (r["agent_id"], r["bucket"], run_id)))
    if len(prior) < 3:
        return None
    median = prior[len(prior) // 2]
    if r["tokens"] > COST_SPIKE_FACTOR * median:
        why = f"{r['tokens']} tokens > {COST_SPIKE_FACTOR}x median {median} for {r['agent_id']} on {r['bucket']}"
        db.record_event(conn, "breaker.cost_spike", {"reason": why}, run_id=run_id, agent_id=r["agent_id"])
        return why
    return None


UNKNOWN_USAGE_ESTIMATE = 100_000


def tokens_spent(conn, since: str, where: str = "1=1") -> dict:
    """Token spend for budgets. Unknown usage is never free: a run whose usage is unknown counts with its legacy
    magnitude when one was recorded, otherwise with a pessimistic estimate."""
    known = estimated = unknown_runs = 0
    for (cost,) in conn.execute(f"SELECT cost FROM runs WHERE started_at >= ? AND ended_at IS NOT NULL AND {where}", (since,)):
        c = db.loads(cost) or {}
        if c.get("total_tokens") is not None:
            known += c["total_tokens"]
        else:
            unknown_runs += 1
            estimated += ((c.get("legacy_tokens") or {}).get("tokens") or UNKNOWN_USAGE_ESTIMATE)
    return {"known": known, "estimated_unknown": estimated, "unknown_runs": unknown_runs, "total": known + estimated}


def budget_exhausted(conn, mission_id: str | None = None) -> str | None:
    """Optional daily token budget (config `budget.daily_tokens`); unknown usage is not counted as zero spend.
    `mission_id`: the mission asking, so its own pre-run reservation is not counted against itself."""
    limit = db.get_config(conn, "budget.daily_tokens")
    if not limit:
        return None
    since = _ago(24 * 60)
    used = tokens_spent(conn, since)["total"] + in_flight(conn, since, mission_id)
    return f"daily token budget exhausted ({used} >= {limit}, running runs estimated)" if used >= limit else None


PRE_RUN = ("CLASSIFIED", "PLANNED", "BUDGETED", "READY")   # past the budget gate, no runs row yet


def in_flight(conn, since: str, exclude_mission: str | None = None) -> int:
    """Runs still executing are spend already committed: concurrent missions (and a DAG's parallel subtasks) must not
    each see the budget as free. A mission past classification without a running run is a reservation too (the
    window between its budget check and its runs row). Each counts as the median of recent known spend, else the
    pessimistic estimate."""
    n = conn.execute("SELECT count(*) FROM runs WHERE started_at >= ? AND ended_at IS NULL", (since,)).fetchone()[0]
    n += conn.execute(f"""SELECT count(*) FROM missions m WHERE m.state IN ({",".join("?" * len(PRE_RUN))})
                           AND m.updated_at >= ? AND m.mission_id != coalesce(?, '')
                           AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.mission_id=m.mission_id AND r.ended_at IS NULL)""",
                      (*PRE_RUN, since, exclude_mission)).fetchone()[0]
    if not n:
        return 0
    known = sorted(r[0] for r in conn.execute("""SELECT json_extract(cost,'$.total_tokens') FROM runs WHERE started_at >= ?
                                                 AND json_extract(cost,'$.total_tokens') IS NOT NULL""", (since,)))
    return n * (known[len(known) // 2] if known else UNKNOWN_USAGE_ESTIMATE)


def backpressure() -> str | None:
    load1 = os.getloadavg()[0]
    cpus = os.cpu_count() or 1
    if load1 / cpus > MAX_LOAD_PER_CPU:
        return f"load {load1:.1f} on {cpus} CPUs exceeds {MAX_LOAD_PER_CPU}/CPU"
    return None
