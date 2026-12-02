"""One-time, idempotent corrections of historical evidence (recorded as events, previous values preserved)."""
from pathlib import Path

from . import db
from .adapters import ADAPTERS, TELEMETRY

TOKEN_FIELDS = ["input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens", "reasoning_tokens",
                "total_tokens", "total_source"]


def _raw_stdout(conn, meta: dict) -> str | None:
    for a in meta.get("artifacts") or []:
        row = conn.execute("SELECT path FROM artifacts WHERE artifact_id=?", (a,)).fetchone()
        if row and Path(row[0]).exists():
            return Path(row[0]).read_text(errors="replace").split("\n--stderr--\n")[0]
    return None


def _unwrap(u):
    """{"legacy": {"legacy": {... X}}} -> X: earlier passes re-wrapped the same row on every start (the row never left
    the selection), so the original value is the innermost non-wrapper."""
    while isinstance(u, dict) and set(u) == {"legacy"}:
        u = u["legacy"]
    return u or {}


def telemetry(conn) -> dict:
    """Re-derive token usage from archived raw output with the measured parsers; otherwise mark it unknown so the
    economic router never learns from the old, incorrectly combined counters."""
    fixed = unknown = 0
    # 'unknown' is a terminal verdict: re-selecting it re-wrapped `usage` in {"legacy": ...} on every daemon start
    rows = conn.execute("""SELECT r.run_id, r.usage, r.cost, r.metadata, a.adapter FROM runs r JOIN agents a ON a.agent_id=r.agent_id
                           WHERE COALESCE(json_extract(r.cost, '$.telemetry'), '') NOT IN (?, 'unknown')
                           AND r.ended_at IS NOT NULL""", (TELEMETRY,)).fetchall()
    for r in rows:
        cost, meta = db.loads(r["cost"]) or {}, db.loads(r["metadata"]) or {}
        raw = _raw_stdout(conn, meta)
        usage = ADAPTERS[r["adapter"]].extract(raw, Path("/nonexistent"))[1] if raw and r["adapter"] in ADAPTERS else {}
        old = _unwrap(db.loads(r["usage"]))
        legacy = {k: cost.pop(k) for k in ("tokens", "input_tokens", "output_tokens") if k in cost}
        if usage.get("telemetry") == TELEMETRY:
            cost.update({k: usage.get(k) for k in TOKEN_FIELDS}, telemetry=TELEMETRY)
            fixed += 1
        else:
            cost.update({k: None for k in TOKEN_FIELDS}, telemetry="unknown")
            unknown += 1
        cost["legacy_tokens"] = legacy or None
        conn.execute("UPDATE runs SET cost=?, usage=? WHERE run_id=?",
                     (db.dumps(cost), db.dumps(usage or ({"legacy": old} if old else {})), r["run_id"]))
    flat = 0
    for r in conn.execute("SELECT run_id, usage FROM runs WHERE usage LIKE '{\"legacy\": {\"legacy\"%'").fetchall():
        inner = _unwrap(db.loads(r["usage"]))
        conn.execute("UPDATE runs SET usage=? WHERE run_id=?", (db.dumps({"legacy": inner} if inner else {}), r["run_id"]))
        flat += 1
    conn.commit()
    out = {"recomputed": fixed, "marked_unknown": unknown, "unwrapped": flat}
    if rows or flat:
        db.record_event(conn, "backfill.telemetry", out)
    return out


def run_semantics(conn) -> dict:
    """Split legacy runs into execution / verification / acceptance, and withdraw automatic acceptances that rested on
    an unparsed or self-declared incomplete execution."""
    rows = conn.execute("SELECT * FROM runs WHERE execution_status IS NULL AND ended_at IS NOT NULL").fetchall()
    corrected = []
    for r in rows:
        meta, wr = db.loads(r["metadata"]) or {}, db.loads(r["worker_return"]) or {}
        status = r["status"]
        execution = {"error": "error", "interrupted": "interrupted", "unparsed": "unparsed"}.get(status, "completed")
        evals = {e["evaluator_type"]: e for e in conn.execute("SELECT * FROM evaluations WHERE run_id=? ORDER BY created_at",
                                                               (r["run_id"],))}
        det = evals.get("deterministic")
        verification = "not_run" if det is None else ("passed" if det["passed"] else "failed")
        if "human" in evals:
            source = "human"
        elif meta.get("benchmark"):
            source = "known_answer"
        elif det is not None and det["evaluator_id"] == "plan-structure":
            source = "plan_structure"
        elif det is not None:
            source = "deterministic"
        elif "self_report" in evals:
            source = "self_report"
        else:
            source = "runtime" if r["accepted"] is not None else None
        accepted = r["accepted"]
        if (accepted == 1 and source == "deterministic"
                and (execution != "completed" or wr.get("STATUS") != "DONE")):
            accepted = None  # pending the Sovereign: verification passed, execution did not complete cleanly
            conn.execute("UPDATE evaluations SET counts_for_merit=0 WHERE run_id=? AND evaluator_type='deterministic'",
                         (r["run_id"],))
            meta["acceptance_correction"] = {"previous_accepted": 1, "reason": f"execution {execution}, worker "
                                             f"{wr.get('STATUS')}: verification alone does not complete a run"}
            corrected.append(r["run_id"])
        conn.execute("""UPDATE runs SET execution_status=?, verification_status=?, acceptance_source=?, accepted=?,
                        metadata=? WHERE run_id=?""",
                     (execution, verification, source if accepted is not None else None, accepted, db.dumps(meta),
                      r["run_id"]))
    conn.commit()
    out = {"classified": len(rows), "acceptance_withdrawn": corrected}
    if rows:
        db.record_event(conn, "backfill.run_semantics", out)
    return out


def agent_statuses(conn) -> dict:
    """Agents migrated with a generic legacy status are reclassified from their recorded probe evidence."""
    from . import registry
    fixed = {}
    for r in conn.execute("""SELECT agent_id, status, metadata FROM agents WHERE status_reason LIKE 'legacy:%'
                             OR (status='unhealthy' AND json_extract(metadata, '$.probe.ok') = 0)""").fetchall():
        probe = (db.loads(r["metadata"]) or {}).get("probe") or {}
        if probe.get("ok") is True:
            new, why = "healthy", "execution probe succeeded"
        elif probe.get("error"):
            new, why = registry.classify_failure(probe["error"]), probe["error"]
        else:
            new, why = "unhealthy", registry.UNVERIFIED
        if new != r["status"] or r["status"] == "unhealthy":
            registry.set_status(conn, r["agent_id"], new, why)
            if new != r["status"]:
                fixed[r["agent_id"]] = new
    if fixed:
        db.record_event(conn, "backfill.agent_statuses", fixed)
    return fixed


def all_(conn) -> dict:
    return {"telemetry": telemetry(conn), "run_semantics": run_semantics(conn), "agent_statuses": agent_statuses(conn)}
