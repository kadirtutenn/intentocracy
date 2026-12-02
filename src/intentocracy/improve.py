"""Bounded, reversible self-improvement. Only operationally measurable changes; no improvement theatre.

Each tuning: needs enough verified evidence, stays inside hard bounds, is versioned in config_versions,
observed over a window of new verified runs, and rolled back automatically on regression.
Protected changes (constitution, privileges, secrets, production authority) are proposals for the Sovereign."""
from . import db, router

MIN_EVIDENCE = 20          # verified runs in scope before anything is tuned
WINDOW = 10                # new verified runs observed after a change
REGRESSION_TOLERANCE = 0.1
PROTECTED = ("constitution", "security.", "permissions.", "secrets.", "production.", "privileges.")
BOUNDS = {"exploration_rate": (0.1, 0.5), "evidence_weights.similar": (0.4, 1.0)}


class Protected(Exception):
    pass


def _accept_rate(conn, since: str | None = None, where: str = "1=1", limit: int | None = None) -> tuple[float | None, int]:
    sql = f"""SELECT r.accepted FROM runs r JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
              WHERE r.verified=1 AND r.accepted IS NOT NULL AND r.mode='primary' AND {where}
              {'AND r.started_at >= ?' if since else ''} ORDER BY r.started_at DESC {f'LIMIT {limit}' if limit else ''}"""
    rows = conn.execute(sql, (since,) if since else ()).fetchall()
    return (sum(r[0] for r in rows) / len(rows) if rows else None), len(rows)


def propose(conn, key: str, new_value, rationale: str) -> str:
    iid = db.new_id("imp")
    conn.execute("""INSERT INTO improvements(improvement_id, kind, key, new_value, rationale, started_at, status)
                    VALUES (?,?,?,?,?,?,?)""", (iid, "proposal", key, db.dumps(new_value), rationale, db.now(), "proposed"))
    db.record_event(conn, "improve.proposal", {"improvement_id": iid, "key": key, "rationale": rationale})
    return iid


def apply_tuning(conn, path: str, new_value: float, rationale: str, baseline: float | None, evidence_n: int) -> str:
    """path like 'exploration_rate' or 'evidence_weights.similar' inside router.policy."""
    if path.startswith(PROTECTED) or ("router.policy." + path).startswith(PROTECTED):
        raise Protected(path)
    lo, hi = BOUNDS[path]
    new_value = round(min(hi, max(lo, new_value)), 3)
    current = db.get_config(conn, "router.policy") or {}
    old_effective = router.policy(conn)
    updated = dict(current)
    if "." in path:
        group, k = path.split(".")
        updated[group] = {**current.get(group, {}), k: new_value}
        old = old_effective[group][k]
    else:
        updated[path] = new_value
        old = old_effective[path]
    if old == new_value:
        return ""
    db.set_config(conn, "router.policy", updated, reason=f"auto-tune {path}: {rationale}")
    iid = db.new_id("imp")
    conn.execute("""INSERT INTO improvements(improvement_id, kind, key, old_value, new_value, rationale, baseline, evidence_n,
                    window, started_at, status) VALUES (?,?,?,?,?,?,?,?,?,?,?)""",
                 (iid, "tuning", f"router.policy.{path}", db.dumps(old), db.dumps(new_value), rationale, baseline,
                  evidence_n, WINDOW, db.now(), "observing"))
    db.record_event(conn, "improve.applied", {"improvement_id": iid, "key": path, "old": old, "new": new_value,
                                              "baseline": baseline})
    return iid


def rollback(conn, improvement_id: str, reason: str) -> None:
    imp = conn.execute("SELECT * FROM improvements WHERE improvement_id=?", (improvement_id,)).fetchone()
    path = imp["key"].removeprefix("router.policy.")
    current = db.get_config(conn, "router.policy") or {}
    old = db.loads(imp["old_value"])
    if "." in path:
        group, k = path.split(".")
        current[group] = {**current.get(group, {}), k: old}
    else:
        current[path] = old
    db.set_config(conn, "router.policy", current, reason=f"rollback {imp['improvement_id']}: {reason}")
    conn.execute("UPDATE improvements SET status='rolled_back', decided_at=? WHERE improvement_id=?",
                 (db.now(), improvement_id))
    db.record_event(conn, "improve.rolled_back", {"improvement_id": improvement_id, "reason": reason})


def evaluate_observing(conn) -> list[dict]:
    """Close observation windows: keep what held up, roll back measurable regressions."""
    out = []
    for imp in conn.execute("SELECT * FROM improvements WHERE status='observing'").fetchall():
        rate, n = _accept_rate(conn, since=imp["started_at"])
        if n < imp["window"]:
            continue
        conn.execute("UPDATE improvements SET observed=? WHERE improvement_id=?", (rate, imp["improvement_id"]))
        if imp["baseline"] is not None and rate is not None and rate < imp["baseline"] - REGRESSION_TOLERANCE:
            rollback(conn, imp["improvement_id"], f"acceptance {rate:.2f} < baseline {imp['baseline']:.2f}")
            out.append({"improvement_id": imp["improvement_id"], "decision": "rolled_back"})
        else:
            conn.execute("UPDATE improvements SET status='kept', decided_at=? WHERE improvement_id=?",
                         (db.now(), imp["improvement_id"]))
            db.record_event(conn, "improve.kept", {"improvement_id": imp["improvement_id"], "observed": rate})
            out.append({"improvement_id": imp["improvement_id"], "decision": "kept"})
    conn.commit()
    return out


def tune(conn) -> list[str]:
    """Evidence-gated proposals for the tunables. One change at a time per key."""
    if conn.execute("SELECT 1 FROM improvements WHERE status='observing'").fetchone():
        return []  # never stack changes: attribution would be impossible
    applied = []
    pol = router.policy(conn)
    explore, n_e = _accept_rate(conn, where="rd.exploration=1", limit=40)
    exploit, n_x = _accept_rate(conn, where="rd.exploration=0", limit=40)
    if n_e + n_x >= MIN_EVIDENCE and n_e >= 5 and n_x >= 5:
        overall, _ = _accept_rate(conn, limit=40)
        step = 0.0
        if explore >= exploit + 0.2:
            step, why = +0.05, "explored agents beat current choices: explore more"
        elif explore < exploit - 0.2:
            step, why = -0.05, "exploration fails far more often than exploitation: explore less"
        elif n_e >= 15:
            step, why = -0.05, "explorers perform like champions: cold start is ending, explore less"
        iid = apply_tuning(conn, "exploration_rate", pol["exploration_rate"] + step,
                           f"{why} (explore {explore:.2f} n={n_e}, exploit {exploit:.2f} n={n_x})",
                           overall, n_e + n_x) if step else ""
        applied += [iid] if iid else []
    sim, n_s = _accept_rate(conn, where="rd.rationale LIKE '%similar verified tasks%'", limit=40)
    if not applied and n_s >= 10:
        overall, n_all = _accept_rate(conn, limit=40)
        if n_all >= MIN_EVIDENCE:
            w = pol["evidence_weights"]["similar"]
            delta = 0.1 if sim >= 0.85 else (-0.1 if sim < 0.6 else 0)
            if delta and (iid := apply_tuning(conn, "evidence_weights.similar", w + delta,
                                              f"similar-evidence routes accepted {sim:.2f} (n={n_s})", overall, n_all)):
                applied.append(iid)
    conn.commit()
    return applied
