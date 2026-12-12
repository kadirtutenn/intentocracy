"""Offline replay baseline. `uv run python evals/replay/run.py` prints JSON and writes results/baseline.json,
results/cascade_threshold.json and results/time_to_outcome.json. No model calls, no writes to any ledger."""
import json, sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dataset as ds      # noqa: E402
import policies as pol    # noqa: E402

OUT = Path(__file__).resolve().parent / "results"
UNIT_LABEL = {"tok": "router-weighted tokens (cache write counted as fresh input; economics._attempt_cost)",
              "usd": "list-price USD (subscription runs: list-price-EQUIVALENT; free tier: price 0, economic cost UNKNOWN)",
              "wall": "wall seconds"}
TIME_CUTS = (180, 360, 610)


def sig(x, n=4):
    return x if x is None or isinstance(x, (str, bool)) else float(f"{x:.{n}g}") + 0.0   # + 0.0 turns -0.0 into 0.0


def observable(blk: dict, unit: str) -> tuple[dict, dict]:
    """Keep only agents whose cost in `unit` is known on every one of their cells, then keys that still have >= 2 of
    them. Returns the restricted block and an explicit account of what was dropped (nothing is excluded silently)."""
    cells: dict[str, list] = {}
    for v in blk.values():
        for a, r in v.items():
            cells.setdefault(a, []).append(r["cost"][unit])
    dropped = {a: sum(c is None for c in cs) for a, cs in cells.items() if any(c is None for c in cs)}
    kept = {k: {a: r for a, r in v.items() if a not in dropped} for k, v in blk.items()}
    lost_keys = sorted(k for k, v in kept.items() if len(v) < 2)
    return ({k: v for k, v in kept.items() if len(v) >= 2},
            {"agents_dropped_unknown_cost": dropped, "attempts_with_unknown_cost_dropped": sum(dropped.values()),
             "cells_dropped_total": sum(len(cells[a]) for a in dropped), "keys_dropped_under_2_agents": lost_keys})


def compare(blk: dict, evid: list[dict], unit: str, t0: dict) -> dict:
    # note(imara): PENDING in list-price USD a free-tier agent costs 0, so "best fixed" is the free agent at CPA 0 with
    # fewer accepted keys and the comparison is degenerate; extend with a paid-only block or a quota-based economic cost.
    # note(imara): INCONCLUSIVE the complete block is acceptance-saturated (29..31 of 31 per agent) and was replayed in one
    # batch on 2026-10-15, so policies differ almost only in cost; a block with real failures and tiers 2-4 is needed.
    sub, acct = observable(blk, unit)
    if not sub:
        return {"unit": UNIT_LABEL[unit], **acct, "policies": {}, "note": "no key keeps two cost-observable agents"}
    agents = sorted({a for v in sub.values() for a in v})
    res = {"random": pol.random_expectation(sub, unit, t0)}
    for name in pol.POLICIES:
        res[name] = pol.replay(sub, evid, unit, name, t0=t0)
    static = {a: pol.replay(sub, evid, unit, a, fn=pol.fixed(a), t0=t0) for a in agents if all(a in v for v in sub.values())}
    best = min(static, key=lambda a: (pol.cpa(static[a])["cpa"] is None, pol.cpa(static[a])["cpa"] or 0, a), default=None)
    out = {}
    if best:
        res["best_fixed"] = static[best]
    gap = pol.paired_bootstrap(res["oracle"], res["best_fixed"]) if best else None
    meaningful = bool(gap and gap["ci95"] and gap["ci95"][1] < 0)   # oracle is reliably cheaper than the fixed agent
    for name, r in res.items():
        m = pol.cpa(r)
        row = {"hindsight": name == "best_fixed" or pol.POLICIES.get(name, {}).get("hindsight", False),
               "accepted": m["accepted"], "offered": m["offered"], "attempts": m["attempts"],
               "unknown_cost_attempts": m["unknown_cost_attempts"], "cold_start_keys": m["cold_start_keys"],
               "cost_sum": sig(m["cost_sum_known"]), "cpa": sig(m["cpa"])}
        if best and name != "best_fixed":
            b = pol.paired_bootstrap(r, res["best_fixed"])
            row["vs_best_fixed"] = {"diff": sig(b["diff"]), "ci95": b["ci95"] and [sig(x) for x in b["ci95"]],
                                    **({"reason": b["reason"]} if "reason" in b else {"skipped_replicates": b["skipped"]})}
            row["oracle_gap_closed"] = (sig(b["diff"] / gap["diff"], 3) if meaningful and name != "oracle" and b["diff"] is not None
                                        else None)
        out[name] = row
    return {"unit": UNIT_LABEL[unit], "keys": len(sub), "agents": agents, **acct,
            "best_fixed_agent": best, "best_fixed_is": "chosen in HINDSIGHT on these same keys (in-sample upper bar, not a deployable policy)",
            "oracle_gap": {"oracle_minus_best_fixed": gap and {"diff": sig(gap["diff"]), "ci95": gap["ci95"] and [sig(x) for x in gap["ci95"]]},
                           "denominator_meaningful": meaningful,
                           "rule": "gap closed is reported only when the 95% CI of (oracle - best_fixed) CPA lies below 0"},
            "fixed_agents_hindsight": {a: {"accepted": pol.cpa(r)["accepted"], "cpa": sig(pol.cpa(r)["cpa"])} for a, r in static.items()},
            "policies": out}


def mean(xs):
    xs = [x for x in xs if x is not None]
    return (sum(xs) / len(xs), len(xs)) if xs else (None, 0)


def cascade_threshold(primary: list[dict]) -> dict:
    tiers = sorted({r["tier"] for r in primary if r["tier"] is not None})
    per_tier = {}
    for t in tiers:
        rs = [r for r in primary if r["tier"] == t]
        ok, bad = [r for r in rs if r["accepted"]], [r for r in rs if not r["accepted"]]
        per_tier[t] = {"n": len(rs), "accepted": len(ok), "p": sig(len(ok) / len(rs)),
                       "cost": {u: {"c_success": sig(mean([r["cost"][u] for r in ok])[0]), "n_success_known": mean([r["cost"][u] for r in ok])[1],
                                    "c_fail": sig(mean([r["cost"][u] for r in bad])[0]), "n_fail_known": mean([r["cost"][u] for r in bad])[1]}
                                for u in ds.UNITS}}
    pairs = {}
    for lo, hi in zip(tiers, tiers[1:]):
        pairs[f"{lo}->{hi}"] = {}
        for u in ds.UNITS:
            cs, cf = per_tier[lo]["cost"][u]["c_success"], per_tier[lo]["cost"][u]["c_fail"]
            C, p = per_tier[hi]["cost"][u]["c_success"], per_tier[lo]["p"]
            row = {"p_cheap": p, "c_s": cs, "c_f": cf, "C_upper": C, "threshold": None, "cheap_first_pays": None,
                   "n_known": {"c_s": per_tier[lo]["cost"][u]["n_success_known"], "c_f": per_tier[lo]["cost"][u]["n_fail_known"],
                               "C_upper": per_tier[hi]["cost"][u]["n_success_known"]}}
            if None in (cs, cf, C):
                row["verdict"] = "UNKNOWN: a cost term has no measured run in this unit"
            elif C <= cs:
                row["verdict"] = ("FORMULA NOT VALID: C <= c_s (a successful upper-tier run is not dearer than a successful "
                                  "cheap one), so there is no escalation premium to trade against")
            else:
                row["threshold"] = sig(cf / (C - cs + cf))
                row["cheap_first_pays"] = p > row["threshold"]
                row["verdict"] = f"p {'>' if row['cheap_first_pays'] else '<='} c_f / (C - c_s + c_f)"
            pairs[f"{lo}->{hi}"][u] = row
    return {"WARNING": "SELECTION BIAS: tiers ran DIFFERENT, UNMATCHED tasks chosen by the logging router (harder work was "
                       "sent up). p and costs are not comparable across tiers; this is arithmetic on observational "
                       "means, not evidence that a cascade would pay. The formula also assumes the upper tier always succeeds.",
            "source": "PRIMARY runs with a verdict; ENVIRONMENT failures and planner runs excluded",
            "units": UNIT_LABEL, "rule": "cheap-first pays iff p > c_f / (C - c_s + c_f), valid only when C > c_s",
            "per_tier": per_tier, "adjacent_pairs": pairs}


def pct(xs: list[float], q: float):
    xs = sorted(xs)
    return sig(xs[min(len(xs) - 1, int(q * len(xs)))]) if xs else None   # nearest rank, no interpolation


def time_to_outcome(primary: list[dict]) -> dict:
    out = {}
    for t in sorted({r["tier"] for r in primary if r["tier"] is not None}) + ["all"]:
        out[t] = {}
        for label, want in (("accepted", True), ("rejected", False)):
            w = [r["cost"]["wall"] for r in primary if t in (r["tier"], "all") and r["accepted"] is want and r["cost"]["wall"] is not None]
            out[t][label] = {"n": len(w), "p10": pct(w, 0.10), "p50": pct(w, 0.50), "p90": pct(w, 0.90), "max": sig(max(w)) if w else None,
                             "share_killed_by_cut_s": {str(c): sig(sum(x > c for x in w) / len(w), 3) if w else None for c in TIME_CUTS}}
    return {"source": "PRIMARY runs with a verdict; ENVIRONMENT failures and planner runs excluded; wall_time_s",
            "read": "accepted.share_killed_by_cut_s = share of ACCEPTED runs a hard time cut would have killed (the cost of "
                    "the cut); rejected.share_killed_by_cut_s = share of rejected runs it would have stopped early (the gain)",
            "WARNING": "small n per tier; tiers ran different tasks; percentiles are nearest-rank on the raw sample",
            "per_tier": out}


def main() -> dict:
    rows = ds.load()
    evid = ds.evidence(rows)
    wide = ds.full_information_block(rows)
    complete = ds.complete_block(wide)
    t0 = pol.first_runs(wide)
    primary = [r for r in evid if r["mode"] == "primary"]
    claude = [r for r in rows if r["agent"].startswith("claude:") and r["cli_usd"] and r["cost"]["usd"]]
    dec = ds.primary_decisions()
    versions = sorted({d["policy_version"] for d in dec})
    base = {
        "ledger": {"runs_with_verdict": len(rows), "evidence_runs": len(evid), "primary_evidence_runs": len(primary),
                   "first_run": rows[0]["started"], "last_run": rows[-1]["ended"]},
        "method": {"statistical_unit": "benchmark key", "cpa": "SUM(cost of all attempts) / COUNT(accepted keys)",
                   "no_look_ahead": "estimates use only runs that ended before the key's first run",
                   "bootstrap": "paired over keys, 2000 replicates, percentile 95% CI, seed 20261207",
                   "decide_and_score": "each policy decides on estimates in the unit it is scored in",
                   "hindsight": ["oracle", "best_fixed"], "prior": "Beta(1,1)"},
        "blocks": {
            "complete": {"what": "every kept agent ran every kept key (fixed agent defined): the headline block",
                         "by_unit": {u: compare(complete, evid, u, t0) for u in ds.UNITS}},
            "wide": {"what": "every key >= 2 agents ran; eligibility differs per key; a fixed agent exists only if one "
                             "agent covers all keys, so most rows have no CI. Descriptive.",
                     "by_unit": {u: compare(wide, evid, u, t0) for u in ds.UNITS}}},
        "price_crosscheck": {"what": "claude runs: USD recomputed from prices.json vs the CLI's own estimate in the ledger",
                             "runs": len(claude), "differ_over_1pct": sum(abs(r["cost"]["usd"] - r["cli_usd"]) / r["cli_usd"] > 0.01 for r in claude)},
        "logged_primary_decisions": {
            "what": "DESCRIPTIVE ONLY: one agent per task chosen by the logging router; no counterfactual",
            "rows": len(dec), "decisions": len({d["routing_id"] for d in dec}),
            "by_policy_version": {v: {"n": sum(d["policy_version"] == v for d in dec),
                                      "accepted": sum(d["policy_version"] == v and d["accepted"] == 1 for d in dec),
                                      "environment": sum(d["policy_version"] == v and d["failure"] == "ENVIRONMENT" for d in dec),
                                      "exploration": sum(d["policy_version"] == v and d["exploration"] == 1 for d in dec)}
                                  for v in versions}},
    }
    OUT.mkdir(exist_ok=True)
    for name, obj in (("baseline", base), ("cascade_threshold", cascade_threshold(primary)), ("time_to_outcome", time_to_outcome(primary))):
        (OUT / f"{name}.json").write_text(json.dumps(obj, indent=1) + "\n")
    return base


if __name__ == "__main__":
    print(json.dumps(main(), indent=1))
