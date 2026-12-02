"""Context economics: what each executor's tokens, calls and seconds bought, per ACCEPTED outcome.

Pure read of `runs` (usage/2 + cost + evaluations) and, for model-call counts the live row lacks, the archived raw output.
Nothing is imputed: a missing figure stays unknown and a ratio is only taken over the runs where BOTH its numerator and
denominator were measured (`n_measured` says how many). Definitions (one meaning each; tests pin them):
- tokens (run)      fresh + cache_read + cache_write + output. cache_write unreported by the runtime (codex, agy) makes it a
                    lower bound (class `core`); no usable component and no total = class `none`, counted, never summed.
- cache_hit_rate    cache_read / (fresh + cache_read + cache_write) over runs that report both fresh and cache_read. A high
                    rate says the prefix was cheap per token, NOT that the run was efficient: reads scale with calls x context.
- verified accept   accepted AND (verification passed, or a human/known-answer verdict). Self-report/runtime accepts are
                    accepted but not verified; per-accepted ratios use the verified ones.
- per accepted      sum(metric over measured runs) / verified accepts among those same runs; None when there are none.
- non-accepted      tokens spent by attempts that did not end accepted, split by the layer a rule can attribute them to. It is
                    consumption, not waste: only EXECUTOR/CONTEXT/TOOL/ROUTING rows are candidates for avoidable.
"""
import hashlib
import json
import re
from collections import Counter, defaultdict
from pathlib import Path

from . import backfill, db

LOOP_CALLS = 30      # one attempt making >= this many model calls without being accepted
LOOP_ATTEMPTS = 3    # a task needing >= this many attempts without ever being accepted
MIN_ATTEMPTS, MIN_ACCEPTED, MIN_COVERAGE = 5, 3, 0.6
AVOIDABLE = ("EXECUTOR", "CONTEXT", "TOOL", "ROUTING")
ENV_DENIAL = re.compile(r"operation not permitted|permission denied|not permitted|sandbox", re.I)


def _int(x):
    return isinstance(x, int) and not isinstance(x, bool)


def _div(a, b):
    return round(a / b, 3) if b else None


def _usage(u: dict, agent_id: str) -> dict:
    """Read-time normalization of a stored usage/2 dict into the fields below; historical rows are corrected by the measured
    provider semantics instead of being rewritten."""
    if u.get("telemetry") != "usage/2":
        u = {}
    f, cr, cw, o, tot = (u.get(k) for k in ("input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens",
                                             "total_tokens"))
    derived = False
    if agent_id.startswith("agy:") and f is None and _int(tot) and _int(o) and _int(cr):
        f, derived = tot - o, True   # agy input excludes cache reads (cache_read > input in 186/191 runs): total - output = fresh
    cls = ("complete" if all(_int(x) for x in (f, cr, cw, o)) else
           "core" if all(_int(x) for x in (f, cr, o)) else
           "total_only" if _int(tot) else "none")
    tokens = (f + cr + (cw or 0) + o) if cls in ("complete", "core") else (tot if cls == "total_only" else None)
    return {"class": cls, "tokens": tokens, "fresh": f, "cache_read": cr, "cache_write": cw, "output": o,
            "derived_fresh": derived, "partial": bool(u.get("usage_partial")),
            "calls": u.get("model_calls") if _int(u.get("model_calls")) else
            u.get("turns") if agent_id.startswith("claude:") and _int(u.get("turns")) else None,
            "tools": u.get("tool_calls") if _int(u.get("tool_calls")) else None,
            "peak_ctx": u.get("peak_context_tokens"), "first_ctx": u.get("first_request_tokens")}


def _archived_steps(conn, meta: dict) -> int | None:
    """opencode only: one step_finish per model request in the archived raw output (None when nothing is archived)."""
    raw = backfill._raw_stdout(conn, meta)
    return None if raw is None else raw.count('"type":"step_finish"')


def attribute(row: dict, shared: bool) -> tuple[str, str]:
    """(layer, basis) for a run that was not accepted. Only rules with a recorded fact fire; competence is never inferred
    from an infrastructure failure, and ROUTING needs counterfactual evidence this history does not hold."""
    if row["execution"] == "interrupted":
        return "ENVIRONMENT", "run interrupted (daemon restart / kill)"
    if row["execution"] == "timeout":
        return (("ENVIRONMENT", "the same checks were never accepted by any of several agents")
                if shared else ("EXECUTOR", "wall cap reached while still working"))
    ft, origin = row["failure_type"], row["origin"]
    if ft == "ENVIRONMENT":
        return "ENVIRONMENT", f"failure_type ENVIRONMENT (origin {origin or 'unknown'})"
    if ft == "TOOL":
        return "TOOL", "failure_type TOOL"
    if ft == "VERIFICATION":
        return "VERIFICATION", f"verification {origin or 'unproven'}"
    if ft in ("CONTEXT", "PROMPT", "SKILL"):
        return "CONTEXT", f"failure_type {ft}"
    if ft == "MODEL":
        return "EXECUTOR", f"model failure ({origin or 'unspecified'})"
    return "UNKNOWN", "no failure attribution recorded"


def _runs(conn, since):
    ev = defaultdict(dict)
    for e in conn.execute("SELECT run_id, evaluator_type, evidence FROM evaluations"):
        ev[e["run_id"]][e["evaluator_type"]] = db.loads(e["evidence"]) or {}
    rows = []
    for r in conn.execute("""SELECT r.run_id, r.task_id, r.agent_id, r.status, r.accepted, r.failure_type, r.execution_status,
                    r.verification_status, r.acceptance_source, r.usage, r.cost, r.metadata, r.started_at, r.ended_at,
                    t.bucket, COALESCE(json_extract(rd.fingerprint,'$.risk'), t.risk) AS risk, p.stage FROM runs r JOIN tasks t ON t.task_id=r.task_id
                    LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata,'$.routing_id')
                    JOIN missions m ON m.mission_id=r.mission_id LEFT JOIN projects p ON p.project_id=m.project_id
                    WHERE r.mode='primary' AND r.ended_at IS NOT NULL AND (? IS NULL OR r.started_at>=?)
                    ORDER BY r.started_at""", (since, since)):
        meta, cost = db.loads(r["metadata"]) or {}, db.loads(r["cost"]) or {}
        u = _usage(db.loads(r["usage"]) or {}, r["agent_id"])
        if u["calls"] is None and r["agent_id"].startswith("opencode:"):
            u["calls"], u["calls_source"] = _archived_steps(conn, meta), "derived_from_archive"
        wall = cost.get("wall_time_s")
        checks = meta.get("checks")
        origin = (ev[r["run_id"]].get("deterministic") or {}).get("origin")
        rows.append({**u, "run_id": r["run_id"], "task_id": r["task_id"], "agent": r["agent_id"], "status": r["status"],
                     "accepted": r["accepted"] == 1, "failure_type": r["failure_type"], "origin": origin,
                     "execution": r["execution_status"] or r["status"],
                     "verified": r["accepted"] == 1 and (r["verification_status"] == "passed"
                                                         or r["acceptance_source"] in ("human", "known_answer")),
                     "wall": wall if isinstance(wall, (int, float)) else None,
                     "checks": hashlib.sha1(json.dumps(checks).encode()).hexdigest()[:10] if checks else None,
                     "bucket": r["bucket"] or "?", "risk": r["risk"] or "?", "stage": r["stage"] or "?"})
    return rows


def _shared_failures(rows) -> set:
    """Check sets that >= 2 distinct agents ran and that no attempt ever got accepted: the tasks, not the agents, are the suspect."""
    by = defaultdict(list)
    for r in rows:
        if r["checks"]:
            by[r["checks"]].append(r)
    return {k for k, v in by.items() if len({r["agent"] for r in v}) >= 2 and not any(r["accepted"] for r in v)}


def _per_accepted(rs, key):
    m = [r for r in rs if r[key] is not None]
    acc = sum(r["verified"] for r in m)
    return {"value": _div(sum(r[key] for r in m), acc), "n_measured": len(m), "verified_accepted_in_measured": acc}


def _group(rs, shared) -> dict:
    n, acc = len(rs), sum(r["accepted"] for r in rs)
    cls = Counter(r["class"] for r in rs)
    known = [r for r in rs if r["tokens"] is not None]
    cache = [r for r in rs if r["fresh"] is not None and r["cache_read"] is not None]
    inp = sum(r["fresh"] + r["cache_read"] + (r["cache_write"] or 0) for r in cache)
    by_layer, basis = defaultdict(int), {}
    na_unknown = 0
    for r in rs:
        if r["accepted"]:
            continue
        layer, why = attribute(r, r["checks"] in shared)
        basis[layer] = why
        if r["tokens"] is None:
            na_unknown += 1
        else:
            by_layer[layer] += r["tokens"]
    na_tokens = sum(by_layer.values())
    calls_cov = _div(sum(r["calls"] is not None for r in rs), n)
    token_cov = _div(len(known), n)
    flags = []
    if n < MIN_ATTEMPTS or acc < MIN_ACCEPTED:
        flags.append("insufficient_sample")
    if (token_cov or 0) < MIN_COVERAGE:
        flags.append("low_usage_coverage")
    if cls["core"] or cls["complete"] < len(known):
        flags.append("cache_write_unreported_lower_bound")
    if not calls_cov:
        flags.append("calls_unavailable")
    if any(r["partial"] for r in rs):
        flags.append("partial_usage_on_killed_runs")
    if by_layer.get("EXECUTOR") and by_layer["EXECUTOR"] > na_tokens / 2:
        flags.append("non_accepted_dominated_by_wall_cap")
    verified = sum(r["verified"] for r in rs)
    return {"attempts": n, "accepted": acc, "verified_accepted": verified,
            "usage_coverage": {"tokens": token_cov, "calls": calls_cov, "wall": _div(sum(r["wall"] is not None for r in rs), n),
                               "classes": dict(cls)},
            "tokens": {"known_total": sum(r["tokens"] for r in known),
                       "fresh": sum(r["fresh"] for r in cache), "cache_read": sum(r["cache_read"] for r in cache),
                       "cache_write": sum(r["cache_write"] or 0 for r in cache),
                       "output": sum(r["output"] for r in rs if r["output"] is not None),
                       "cache_hit_rate": _div(sum(r["cache_read"] for r in cache), inp), "cache_runs": len(cache)},
            "per_verified_accepted": {"tokens": _per_accepted(rs, "tokens"), "calls": _per_accepted(rs, "calls"),
                                      "wall_s": _per_accepted(rs, "wall")},
            "calls": {"total": sum(r["calls"] for r in rs if r["calls"] is not None),
                      "peak_context": max((r["peak_ctx"] for r in rs if _int(r["peak_ctx"])), default=None)},
            "non_accepted": {"tokens": na_tokens, "share_of_known": _div(na_tokens, sum(r["tokens"] for r in known)),
                             "unknown_usage_attempts": na_unknown, "by_layer": dict(by_layer), "basis": basis,
                             "avoidable_candidate_tokens": sum(by_layer.get(k, 0) for k in AVOIDABLE)},
            "confidence": ("high" if not flags and acc >= 10 else "medium" if "insufficient_sample" not in flags
                           and "low_usage_coverage" not in flags else "low"),
            "flags": flags}


def baseline(conn, since=None) -> dict:
    """task signature (bucket) x agent x risk x project stage. Comparisons between agents inside one cell are flagged
    invalid when they rest on unequal measurements."""
    rows = _runs(conn, since)
    shared = _shared_failures(rows)
    cells = defaultdict(list)
    for r in rows:
        cells[(r["bucket"], r["agent"], r["risk"], r["stage"])].append(r)
    out = [{"signature": k[0], "agent": k[1], "risk": k[2], "stage": k[3], **_group(v, shared)} for k, v in sorted(cells.items())]
    comp = defaultdict(list)
    for g in out:
        comp[(g["signature"], g["risk"], g["stage"])].append(g)
    invalid = []
    for k, gs in comp.items():
        if len(gs) < 2:
            continue
        why = sorted({f for g in gs for f in g["flags"] if f in ("insufficient_sample", "low_usage_coverage", "calls_unavailable")})
        if len({g["usage_coverage"]["classes"].get("complete", 0) > 0 for g in gs}) > 1:
            why.append("mixed_cache_write_reporting")
        if why:
            invalid.append({"cell": list(k), "agents": [g["agent"] for g in gs], "reasons": why})
    return {"cells": out, "invalid_comparisons": invalid,
            "shared_failure_check_sets": len(shared)}


def report(conn, since: str | None = None) -> dict:
    rows = _runs(conn, since)
    shared = _shared_failures(rows)
    by = defaultdict(list)
    tasks = defaultdict(list)
    for r in rows:
        by[r["agent"]].append(r)
        tasks[r["task_id"]].append(r["accepted"])
    agents = [{"agent": a, **_group(rs, shared), "wall_s": round(sum(r["wall"] or 0 for r in rs), 1)}
              for a, rs in sorted(by.items())]
    loops = [{"run_id": r["run_id"], "agent": r["agent"], "calls": r["calls"], "tokens": r["tokens"]}
             for r in rows if r["calls"] is not None and r["calls"] >= LOOP_CALLS and not r["accepted"]]
    stuck = [t for t, v in tasks.items() if len(v) >= LOOP_ATTEMPTS and not any(v)]
    return {"by_agent": agents, "loops": {"long_unaccepted_attempts": loops[-20:], "tasks_without_accept": stuck[-20:]},
            "thresholds": {"loop_calls": LOOP_CALLS, "loop_attempts": LOOP_ATTEMPTS}}


def diagnose_opencode(raw: str) -> dict:
    """Where one opencode run's tokens went, from its archived raw output (compact: counts and hashes, no transcript)."""
    steps, tools, cmds, outs, denials, shell_timeouts = [], Counter(), Counter(), 0, 0, 0
    big = []
    for line in raw.splitlines():
        if not line.startswith("{"):
            continue
        try:
            e = json.loads(line)
        except ValueError:
            continue
        part = e.get("part") or {}
        if e.get("type") == "step_finish":
            t = part.get("tokens") or {}
            c = t.get("cache") or {}
            steps.append({"ctx": (t.get("input") or 0) + (c.get("read") or 0) + (c.get("write") or 0), "total": t.get("total") or 0,
                          "fresh": t.get("input") or 0})
        elif e.get("type") == "tool_use":
            st = part.get("state") or {}
            tools[part.get("tool")] += 1
            o = st.get("output") if isinstance(st.get("output"), str) else ""
            outs += len(o)
            big.append(len(o))
            denials += bool(ENV_DENIAL.search(o))
            shell_timeouts += "exceeding timeout" in o
            if part.get("tool") == "bash":
                cmds[hashlib.sha1(str((st.get("input") or {}).get("command", "")).encode()).hexdigest()[:8]] += 1
    if not steps:
        return {}
    first, peak, total = steps[0]["ctx"], max(s["ctx"] for s in steps), sum(s["total"] for s in steps)
    return {"model_calls": len(steps), "tool_calls": sum(tools.values()), "tools": dict(tools.most_common(6)),
            "first_request_tokens": first, "peak_context_tokens": peak, "context_growth_x": _div(peak, first),
            "fixed_prefix_share": _div(first * len(steps), total),   # calls x the first request's context: the floor each request re-reads
            "tool_output_chars": outs, "largest_tool_outputs": sorted(big, reverse=True)[:3],
            "repeated_bash_commands": sum(v - 1 for v in cmds.values() if v > 1),
            "environment_denials": denials, "shell_timeouts": shell_timeouts,
            "total_tokens": total, "last_step_unfinished": raw.rstrip().splitlines()[-1].find('"step_start"') >= 0}


def diagnose(conn, since: str | None = None, agents: tuple = ("mimo", "space-bunny", "longcat", "big-pickle"),
             limit: int = 30) -> list[dict]:
    """Per non-accepted opencode run of the named models, with its layer and the measured causes (archive only; no model runs)."""
    rows = _runs(conn, since)
    shared = _shared_failures(rows)
    out = []
    for r in rows:
        if r["accepted"] or not r["agent"].startswith("opencode:") or not any(a in r["agent"] for a in agents):
            continue
        meta = db.loads(conn.execute("SELECT metadata FROM runs WHERE run_id=?", (r["run_id"],)).fetchone()[0]) or {}
        raw = backfill._raw_stdout(conn, meta)
        d = diagnose_opencode(raw) if raw else {}
        layer, why = attribute(r, r["checks"] in shared)
        out.append({"run_id": r["run_id"], "agent": r["agent"], "layer": layer, "basis": why, "tokens": r["tokens"], **d})
    return sorted(out, key=lambda x: -(x["tokens"] or 0))[:limit]
