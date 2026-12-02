"""What the routers and gates cost and what they buy: executor tokens, decision calls and cost per ACCEPTED outcome.

Accounting vocabulary (one meaning each; `reconcile` proves the aggregates add up to the runs):
- run: one row of `runs`. mode primary = the executor attempt that counts; shadow/replay/verification = measurement
  overhead, never part of an outcome, always reported separately.
- attempt: one primary run. A retry is a new attempt (new child intent/mission/task row) under the same root.
- outcome: one root intent with every attempt below it. Accepted = its LAST attempt is accepted. Cost = all attempts.
- decomposed outcome: the root's first run is a planner; its children are sequential sub-tasks (each with its own retry
  chain), not retries, so its acceptance is the root mission's own verdict, not the last child attempt.
- graph task: a `tasks` row with a plan_key; it is work to be done, not a unit of cost. Each graph attempt is an outcome.
Unknown telemetry stays unknown: `known_tokens` is a lower bound, `unknown_attempts` counts what is missing, `tokens`
is exact only when nothing is missing, `work_tokens` (fresh input + output, no cache reads) is the cache-free view, and tokens-per-accepted is computed over exactly-measured outcomes only."""
from . import breakers, db

ACCEPTED_STATES = ("ACCEPTED", "LEARNING", "ARCHIVED")
ROOTS = """WITH RECURSIVE chain(intent_id, root) AS (
             SELECT intent_id, intent_id FROM intents WHERE parent_intent_id IS NULL
             UNION ALL SELECT i.intent_id, c.root FROM intents i JOIN chain c ON i.parent_intent_id=c.intent_id)"""


def outcomes(conn, since: str | None = None) -> list[dict]:
    runs = conn.execute(f"""{ROOTS}
        SELECT c.root, r.run_id, r.agent_id, r.accepted, r.started_at, r.cost, r.metadata, t.bucket
        FROM runs r JOIN missions m ON m.mission_id=r.mission_id JOIN chain c ON c.intent_id=m.intent_id
        JOIN tasks t ON t.task_id=r.task_id
        WHERE r.mode='primary' AND r.ended_at IS NOT NULL AND (? IS NULL OR r.started_at>=?)
        ORDER BY c.root, r.started_at""", (since, since)).fetchall()
    calls = {r[0]: r[1] for r in conn.execute(f"""{ROOTS}
        SELECT c.root, count(*) FROM ollaya_decisions d JOIN chain c ON c.intent_id=d.intent_id
        WHERE d.cached=0 GROUP BY c.root""")}
    ver = {r[0]: (r[1], r[2]) for r in conn.execute(f"""{ROOTS}
        SELECT c.root, sum(json_extract(r.cost,'$.total_tokens')), sum(json_extract(r.cost,'$.total_tokens') IS NULL)
        FROM runs r JOIN missions m ON m.mission_id=r.mission_id JOIN chain c ON c.intent_id=m.intent_id
        WHERE r.mode='verification' AND r.ended_at IS NOT NULL AND (? IS NULL OR r.started_at>=?) GROUP BY c.root""",
                                                           (since, since))}
    by: dict[str, list] = {}
    for r in runs:
        by.setdefault(r["root"], []).append(r)
    out = []
    for root, rs in by.items():
        costs = [db.loads(r["cost"]) or {} for r in rs]
        toks = [c.get("total_tokens") for c in costs]
        work = [None if c.get("input_fresh_tokens") is None or c.get("output_tokens") is None
                else c["input_fresh_tokens"] + c["output_tokens"] for c in costs]
        first = db.loads(rs[0]["metadata"]) or {}
        decomposed = first.get("role") == "planner"
        state = conn.execute("SELECT state FROM missions WHERE intent_id=?", (root,)).fetchone()[0]
        eff = [((db.loads(r["metadata"]) or {}).get("effort") or {}).get("applied") for r in rs]
        known = lambda k: sum(c[k] for c in costs if c.get(k) is not None)   # noqa: E731  unknown is skipped, never 0
        out.append({"root": root, "bucket": rs[0]["bucket"], "attempts": len(rs), "run_ids": [r["run_id"] for r in rs],
                    "decomposed": decomposed,
                    "accepted": state in ACCEPTED_STATES if decomposed else rs[-1]["accepted"] == 1,
                    "resolved": state in ACCEPTED_STATES + ("FAILED", "CANCELLED") if decomposed else rs[-1]["accepted"] is not None,
                    "tokens": None if any(t is None for t in toks) else sum(toks),
                    "work_tokens": None if any(w is None for w in work) else sum(work),
                    "known_tokens": sum(t for t in toks if t is not None),
                    # components stay distinct: cache reads are not fresh input, reasoning is a subset of output
                    "fresh_tokens": known("input_fresh_tokens"), "cache_read_tokens": known("cache_read_tokens"),
                    "output_tokens": known("output_tokens"), "reasoning_tokens": known("reasoning_tokens"),
                    "component_unknown_attempts": sum(any(c.get(k) is None for k in ("input_fresh_tokens", "cache_read_tokens", "output_tokens")) for c in costs),
                    "money_known_usd": known("monetary_known_usd"), "money_estimated_usd": known("monetary_estimated_usd"),
                    "money_unknown_attempts": sum(c.get("monetary_known_usd") is None and c.get("monetary_estimated_usd") is None for c in costs),
                    "verification_tokens": ver.get(root, (None, 0))[0] or 0, "verification_unknown_runs": ver.get(root, (0, 0))[1] or 0,
                    "human_attention": sum(c.get("human_attention") or 0 for c in costs),
                    "unknown_attempts": sum(t is None for t in toks),
                    "wall_s": round(sum(c.get("wall_time_s") or 0 for c in costs), 2),
                    "decision_calls": calls.get(root, 0), "agents": [r["agent_id"] for r in rs], "effort_path": eff,
                    "arm": (first.get("effort") or {}).get("arm", "none")})
    return out


def summary(conn, by: str = "arm", since: str | None = None) -> list[dict]:
    """Group resolved outcomes by arm | bucket | agent (first attempt's agent) and report cost per accepted outcome."""
    groups: dict[str, list] = {}
    for o in outcomes(conn, since):
        if o["resolved"]:
            key = {"arm": o["arm"], "bucket": o["bucket"], "agent": o["agents"][0]}[by]
            groups.setdefault(key, []).append(o)
    rows = []
    for key, os_ in sorted(groups.items()):
        acc = [o for o in os_ if o["accepted"]]
        measurable = [o for o in os_ if o["tokens"] is not None]
        m_acc = sum(1 for o in measurable if o["accepted"])
        worked = [o for o in os_ if o["work_tokens"] is not None]   # fresh input + output: what cache reads (~90%) hide
        w_acc = sum(1 for o in worked if o["accepted"])
        rows.append({by: key, "outcomes": len(os_), "accepted": len(acc), "accept_rate": round(len(acc) / len(os_), 3),
                     "attempts_per_outcome": round(sum(o["attempts"] for o in os_) / len(os_), 2),
                     "tokens_per_accepted": round(sum(o["tokens"] for o in measurable) / m_acc) if m_acc else None,
                     "work_tokens_per_accepted": round(sum(o["work_tokens"] for o in worked) / w_acc) if w_acc else None,
                     "cache_read_per_accepted": round(sum(o["cache_read_tokens"] for o in os_) / len(acc)) if acc else None,
                     "fresh_plus_output_per_accepted": round(sum(o["fresh_tokens"] + o["output_tokens"] for o in os_) / len(acc)) if acc else None,
                     "verification_tokens_per_accepted": round(sum(o["verification_tokens"] for o in os_) / len(acc)) if acc else None,
                     "money_unknown_attempts": sum(o["money_unknown_attempts"] for o in os_),
                     "token_coverage": round(len(measurable) / len(os_), 2),
                     "wall_s_per_accepted": round(sum(o["wall_s"] for o in os_) / len(acc), 1) if acc else None,
                     "decision_calls_per_outcome": round(sum(o["decision_calls"] for o in os_) / len(os_), 2)})
    return rows


def attempts_by_agent(conn, since: str | None = None) -> list[dict]:
    """Per-agent view at ATTEMPT level (what each executor itself did), unlike `summary(by="agent")` which groups
    outcomes by the first attempt's agent and so charges a retry chain to whoever started it."""
    rows: dict[str, dict] = {}
    for r in conn.execute("""SELECT agent_id, accepted, cost FROM runs WHERE mode='primary' AND ended_at IS NOT NULL
                             AND (? IS NULL OR started_at>=?)""", (since, since)):
        a = rows.setdefault(r["agent_id"], {"agent": r["agent_id"], "attempts": 0, "accepted": 0, "rejected": 0,
                                           "pending": 0, "known_tokens": 0, "unknown_attempts": 0})
        a["attempts"] += 1
        a["accepted" if r["accepted"] == 1 else "rejected" if r["accepted"] == 0 else "pending"] += 1
        t = (db.loads(r["cost"]) or {}).get("total_tokens")
        if t is None:
            a["unknown_attempts"] += 1
        else:
            a["known_tokens"] += t
    return sorted(rows.values(), key=lambda a: a["agent"])


def reconcile(conn, since: str | None = None) -> dict:
    """Deterministic invariants tying every aggregate to the runs underneath it. `ok` is False when any fails; routing
    must not be tuned from numbers that do not reconcile."""
    since = since or "0"
    os_, per_agent = outcomes(conn, since), attempts_by_agent(conn, since)
    spent = {m: breakers.tokens_spent(conn, since, f"mode='{m}'") for m in ("primary", "shadow", "replay", "verification")}
    overall = breakers.tokens_spent(conn, since)
    prim_runs = conn.execute("SELECT count(*) FROM runs WHERE mode='primary' AND ended_at IS NOT NULL AND started_at>=?",
                             (since,)).fetchone()[0]
    all_runs = conn.execute("SELECT count(*) FROM runs WHERE ended_at IS NOT NULL AND started_at>=?", (since,)).fetchone()[0]
    grouped = sum(r["outcomes"] for r in summary(conn, "bucket", since))
    # an accepted attempt ends its chain: nothing may run after one
    after_accept = sum(1 for o in os_ if not o["decomposed"] and any(conn.execute("SELECT accepted FROM runs WHERE run_id=?", (rid,)).fetchone()[0] == 1
                                              for rid in o["run_ids"][:-1]))
    comp = conn.execute("""SELECT sum(json_extract(cost,'$.input_fresh_tokens')), sum(json_extract(cost,'$.cache_read_tokens')),
                           sum(json_extract(cost,'$.output_tokens')), sum(json_extract(cost,'$.monetary_known_usd')),
                           sum(json_extract(cost,'$.monetary_known_usd') IS NULL AND json_extract(cost,'$.monetary_estimated_usd') IS NULL)
                           FROM runs WHERE mode='primary' AND ended_at IS NOT NULL AND started_at>=?""", (since,)).fetchone()
    checks = {
        "components_equal_primary_runs": [sum(o["fresh_tokens"] for o in os_), sum(o["cache_read_tokens"] for o in os_),
                                          sum(o["output_tokens"] for o in os_)] == [comp[0] or 0, comp[1] or 0, comp[2] or 0],
        "money_known_equals_runs_and_unknown_is_counted": round(sum(o["money_known_usd"] for o in os_), 9) == round(comp[3] or 0, 9)
        and sum(o["money_unknown_attempts"] for o in os_) == (comp[4] or 0),
        "every_primary_attempt_belongs_to_an_outcome": sum(o["attempts"] for o in os_) == prim_runs,
        "agent_attempts_equal_outcome_attempts": sum(a["attempts"] for a in per_agent) == prim_runs,
        "outcome_known_tokens_equal_primary_known": sum(o["known_tokens"] for o in os_) == spent["primary"]["known"],
        "agent_known_tokens_equal_primary_known": sum(a["known_tokens"] for a in per_agent) == spent["primary"]["known"],
        "unknown_attempts_equal_unknown_runs": sum(o["unknown_attempts"] for o in os_) == spent["primary"]["unknown_runs"]
        == sum(a["unknown_attempts"] for a in per_agent),
        "modes_partition_total": sum(s["known"] for s in spent.values()) == overall["known"]
        and sum(s["unknown_runs"] for s in spent.values()) == overall["unknown_runs"],
        "modes_partition_runs": sum(conn.execute("SELECT count(*) FROM runs WHERE mode=? AND ended_at IS NOT NULL AND started_at>=?",
                                                 (m, since)).fetchone()[0] for m in spent) == all_runs,
        "exact_tokens_imply_no_unknown": all((o["tokens"] is None) == bool(o["unknown_attempts"]) for o in os_),
        "bucket_groups_cover_resolved_outcomes": grouped == sum(1 for o in os_ if o["resolved"]),
        "accepted_attempt_ends_the_chain": after_accept == 0,
    }
    return {"ok": all(checks.values()), "checks": checks, "outcomes": len(os_), "attempts": prim_runs,
            "accepted_outcomes": sum(o["accepted"] for o in os_), "primary": spent["primary"],
            "overhead": {m: spent[m] for m in ("shadow", "replay", "verification")}, "overall": overall}


def verification_economy(conn, since: str | None = None) -> dict:
    """Read-only view over runs/evaluations: how work was accepted (answer_evidence vs independent_verifier), what that
    cost, and how often a later human verdict overturned it. Low cost alone is not success: false_acceptance is reported
    next to it, over audited runs only (a run without a human verdict is unaudited, not correct)."""
    runs = conn.execute("""SELECT run_id, mission_id, cost FROM runs WHERE mode='primary' AND ended_at IS NOT NULL
                           AND (? IS NULL OR started_at>=?)""", (since, since)).fetchall()
    evs: dict[str, dict] = {}
    for e in conn.execute("SELECT run_id, evaluator_type, passed, evidence FROM evaluations"):
        d = evs.setdefault(e["run_id"], {})
        if e["evaluator_type"] == "grounding" and db.loads(e["evidence"]).get("gate") == "answer_evidence":
            d["answer_evidence"] = bool(e["passed"])
        elif e["evaluator_type"] in ("independent_verifier", "human"):
            d[e["evaluator_type"]] = bool(e["passed"])
    review_cost = {r[0]: r[1:] for r in conn.execute(
        "SELECT mission_id, cost FROM runs WHERE mode='verification' AND ended_at IS NOT NULL")}
    paths = {p: {"accepted": 0, "audited": 0, "false_accepted": 0, "tokens": 0, "usd_known": 0.0} for p in
             ("answer_evidence", "independent_verifier")}
    escalated = 0
    for r in runs:
        d = evs.get(r["run_id"], {})
        escalated += "independent_verifier" in d
        path = "answer_evidence" if d.get("answer_evidence") else "independent_verifier" if d.get("independent_verifier") else None
        if not path:
            continue
        p, c = paths[path], db.loads(r["cost"])
        p["accepted"] += 1
        p["tokens"] += (c.get("total_tokens") or 0)
        p["usd_known"] += (c.get("monetary_known_usd") or 0.0)
        for (vc,) in [x for x in [review_cost.get(r["mission_id"])] if x]:
            vc = db.loads(vc)
            p["tokens"] += vc.get("total_tokens") or 0
            p["usd_known"] += vc.get("monetary_known_usd") or 0.0
        if "human" in d:
            p["audited"] += 1
            p["false_accepted"] += not d["human"]
    for p in paths.values():
        a = p["accepted"]
        p["cost_tokens_per_accepted"] = round(p["tokens"] / a) if a else None
        p["cost_usd_known_per_accepted"] = round(p["usd_known"] / a, 4) if a else None
        p["false_acceptance_rate"] = round(p["false_accepted"] / p["audited"], 3) if p["audited"] else None
    total = len(runs)
    return {"primary_runs": total, "auto_accept_rate": round(paths["answer_evidence"]["accepted"] / total, 3) if total else None,
            "reviewer_escalation_rate": round(escalated / total, 3) if total else None, "paths": paths}
