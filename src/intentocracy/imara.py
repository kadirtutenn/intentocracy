"""IMARA lambda rule, SHADOW ONLY: what  argmin_a c_hat(a) - lambda * p_hat(a)  would pick among the qualified candidates,
recorded beside the real decision and never applied (enforcement is a Human Authority Gate, ADR-013).

    c_hat(a) = mean cost of ONE finished primary attempt by a (accepted or not; ENVIRONMENT and budget cuts excluded)
    lambda   = SUM(cost of finished primary attempts) / COUNT(accepted)   over the ledger, per unit
    p_hat(a) = the router's p_accept (Beta mean)

lambda is the organisation's running cost per accepted outcome (Dinkelbach: at the optimum min E[C - lambda*Y] = 0),
so the rule buys acceptance probability at exactly that rate. Assumptions: attempts are independent; the horizon is ONE
attempt (no escalation chain); USD is LIST price, a list-price-EQUIVALENT for subscription runs, never money billed.
Two units, never blended or converted: router-weighted tokens and list-price USD. Unknown cost (fewer than MIN_N costed
attempts, null price, free tier) is unranked and counted, never imputed."""
import json
from pathlib import Path

from . import db, economics

PRICES = json.loads(Path(__file__).with_name("prices.json").read_text())   # one table: package and evals/replay
UNITS = ("tok", "usd")


def price_of(agent_id: str) -> dict | None:
    """Rate card for `runtime:role@model` (keyed `runtime@model`), None when the model has no entry."""
    adapter, _, rest = agent_id.partition(":")
    ref = PRICES["agents"].get(f"{adapter}@{rest.partition('@')[2]}")
    return PRICES["models"][ref["model"]] if ref else None


def usd(cost: dict, agent_id: str) -> float | None:
    """List-price USD of one attempt from its token components (free tier: 0.0). None when a needed rate or component
    is unknown. A cache-write count the runtime does not report (codex, agy) contributes nothing: a lower bound."""
    # note(imara): BLOCKED 162 of 297 block cells (158 of them agy; 195 of 278 agy runs overall) have no fresh-input
    # count, so their token and USD cost is unknown; unblocked only by re-running agy with telemetry that reports it.
    # note(imara): INCONCLUSIVE claude@haiku is priced as Haiku 5.5: on 5 of 42 ledger runs the CLI's own estimate is
    # ~20x that card (another model behind the alias); the ledger does not record the resolved model id.
    p = price_of(agent_id)
    f, o = cost.get("input_fresh_tokens"), cost.get("output_tokens")
    if p is None or f is None or o is None:
        return None
    total = 0.0
    for n, rate in ((f, p["input"]), (o, p["output"]), (cost.get("cache_read_tokens"), p["cache_read"]),
                    (cost.get("cache_write_tokens"), p["cache_write"])):
        if n:
            if rate is None:
                return None
            total += n * rate / 1e6
    return total


def free(agent_id: str) -> bool:
    """A list price of 0 is not an economic cost (quota, retention, may end): such a model must not win by costing 0."""
    # note(imara): PENDING quota-based economic cost for free and subscription models would let them be ranked in USD.
    return "economic_cost" in (price_of(agent_id) or {})


def attempts(conn, weights: dict) -> list[dict]:
    """Every finished primary executor attempt, both units; the same exclusions as `economics` (one SQL, `_rows`)."""
    # ponytail: scans the whole ledger per decision; aggregate in SQL or cache per ledger version if it grows slow.
    out = []
    for r in economics._rows(conn, None):
        if r["failure_type"] in economics.EXCLUDED_FAILURES:
            continue
        a, cost = r["agent_id"], db.loads(r["cost"]) or {}
        out.append({"agent_id": a, "accepted": bool(r["accepted"]),
                    "tok": economics._attempt_cost(cost, a.split(":")[0], weights),
                    "usd": None if free(a) else usd(cost, a)})
    return out


def c_hat(atts: list[dict], agent_id: str, unit: str) -> float | None:
    # note(imara): PENDING per-bucket c_hat (economics' context ladder) and expected cost-to-acceptance over the
    # escalation chain instead of one attempt; both need more costed attempts per agent x bucket than the ledger has.
    xs = [a[unit] for a in atts if a["agent_id"] == agent_id and a[unit] is not None]
    return sum(xs) / len(xs) if len(xs) >= economics.MIN_N else None


def lam(atts: list[dict], unit: str) -> float | None:
    """Ratio of aggregates over attempts whose cost is known in `unit` (an unknown one leaves numerator and denominator)."""
    known = [a for a in atts if a[unit] is not None]
    acc = sum(a["accepted"] for a in known)
    return sum(a[unit] for a in known) / acc if acc else None


def rule(p_hat: dict[str, float], atts: list[dict], unit: str, actual: str | None) -> dict:
    """argmin c_hat - lambda * p_hat over the agents in p_hat; ties by higher p_hat, then agent id."""
    # note(imara): PENDING no exploration bonus on p_hat uncertainty: a cold agent's prior mean is taken at face value.
    lm, c = lam(atts, unit), {a: c_hat(atts, a, unit) for a in p_hat}
    score = {a: c[a] - lm * p for a, p in p_hat.items() if c[a] is not None} if lm is not None else {}
    pick = min(score, key=lambda a: (score[a], -p_hat[a], a)) if score else None
    reason = ("no accepted outcome with known cost in this unit: lambda undefined" if lm is None
              else None if score else "no candidate has a known c_hat in this unit")
    r6 = lambda v: None if v is None else round(v, 6)
    return {"pick": pick, "agrees": None if pick is None else pick == actual, "lambda": r6(lm),
            "c_hat": {a: r6(v) for a, v in c.items()}, "p_hat": dict(p_hat), "score": {a: r6(v) for a, v in score.items()},
            "unranked": sum(v is None for v in c.values()), "reason": reason}


def shadow_pick(conn, cands: list[dict], fingerprint: dict, actual_agent_id: str, weights: dict) -> dict:
    """Per unit, what the lambda rule would pick over the same qualified candidates; reads them, never mutates them.
    `fingerprint` is unused until c_hat is per bucket (see the note on c_hat)."""
    atts, p_hat = attempts(conn, weights), {c["agent_id"]: c["p_accept"] for c in cands}
    return {u: rule(p_hat, atts, u, actual_agent_id) for u in UNITS}


def shadow_report(conn) -> dict:
    """Recorded picks vs what was routed and realized, per unit. Only the routed agent ran: a disagreement shows where
    the decision would change, not that it would have been better (counterfactual outcomes are never imputed)."""
    rows = list(economics.recorded(conn, "imara_shadow"))
    units = {}
    for u in UNITS:
        comp = [(r, sh[u]) for r, sh in rows if sh[u]["agrees"] is not None]
        dis = [r for r, s in comp if not s["agrees"]]
        units[u] = {"comparable": len(comp), "agree": len(comp) - len(dis), "disagree": len(dis),
                    "no_pick": len(rows) - len(comp), "routed_accepted_on_disagreement": sum(r["accepted"] == 1 for r in dis)}
    return {"decisions": len(rows), "units": units,
            "enforce_ready": False,   # a Human Authority Gate (ADR-013), never derived from a threshold
            "min_comparable": economics.SHADOW_MIN_COMPARABLE}
