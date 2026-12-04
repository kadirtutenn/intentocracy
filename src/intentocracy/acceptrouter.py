"""Acceptance Authority Router: for a result the evidence did not settle, decide WHO accepts it (auto, an independent
reviewer, or the Sovereign) — never WHETHER it is correct.

Acceptance is the reward every other router learns from, so this router must not grade its own homework:
  * Its score is verified merit only (router.merit: counts_for_merit evaluations). An auto-accept records no merit vote,
    so auto-accepting more can never raise the score that justified it.
  * A random share of would-be auto-accepts (>= gates.AUDIT_FLOOR, drawn independently of the score) goes to the
    Sovereign anyway. Only those audited verdicts calibrate the auto-accept threshold.
  * Calibration is Learn-then-Test fixed-sequence testing with a Clopper-Pearson bound: with probability >= 1-DELTA the
    false-accept rate among auto-accepted results is <= EPSILON (finite-sample, distribution-free given the audit is
    a uniform random sample). No audit evidence -> no threshold -> nothing is auto-accepted.
Inside those bounds the choice is economic: expected cost in token-equivalents (tokens, wall time scaled by limit
pressure, human attention) plus the expected loss of a wrong acceptance. gates.py owns the bounds; this file never does.
Shadow by default (plane.mode): it records what it would do; enforcement is a deliberate switch."""
import math
import random

from . import db, gates, plane, router

SUBSYSTEM = "acceptance_router"
EVENT = "acceptance_router.decision"
DEFAULTS = {"epsilon": 0.02, "delta": 0.10, "audit_rate": 0.10,
            # token-equivalent prices; ponytail: constants until audit data can fit them per bucket
            "loss": {"low": 20_000, "medium": 200_000},   # cost of a wrong acceptance slipping through
            "human_cost": 60_000, "human_latency_s": 3_600, "token_per_second": 20,
            "reviewer_miss": 0.20,                         # P(reviewer accepts a wrong result); reviewer.py is evidence, not truth
            "reviewer_default_tokens": 20_000, "reviewer_default_s": 120}
MIN_AUDITED = 30   # below this the bound cannot reach a useful epsilon anyway; skip the work


def policy(conn) -> dict:
    p = {**DEFAULTS, **(db.get_config(conn, "acceptance_router.policy") or {})}
    p["audit_rate"] = max(gates.AUDIT_FLOOR, min(1.0, float(p["audit_rate"])))   # the floor is a rule, not a knob
    return p


def cp_upper(k: int, n: int, delta: float) -> float:
    """Clopper-Pearson one-sided upper bound: the largest p with P(Bin(n, p) <= k) >= delta."""
    if k >= n:
        return 1.0
    cdf = lambda p: sum(math.comb(n, i) * p ** i * (1 - p) ** (n - i) for i in range(k + 1))
    lo, hi = k / n, 1.0
    for _ in range(50):
        mid = (lo + hi) / 2
        lo, hi = (mid, hi) if cdf(mid) >= delta else (lo, mid)
    return hi


def calibrate(samples: list[tuple[float, bool]], epsilon: float, delta: float) -> float | None:
    """samples: (score, wrong) from audited would-be auto-accepts only. Fixed-sequence test from the strictest threshold
    down; the first threshold whose bound exceeds epsilon stops the scan (this is what keeps the error control valid
    while searching over thresholds). Returns the loosest certified threshold, or None."""
    tau = None
    for t in sorted({s for s, _ in samples}, reverse=True):
        sel = [w for s, w in samples if s >= t]
        if cp_upper(sum(sel), len(sel), delta) > epsilon:
            break
        tau = t
    return tau


def audited(conn) -> list[tuple[float, bool]]:
    """(score, wrong) for every audited decision the Sovereign has since judged. Selection is the random draw only."""
    rows = conn.execute(f"""SELECT json_extract(e.payload,'$.score'), v.passed FROM events e
                            JOIN evaluations v ON v.run_id=e.run_id AND v.evaluator_type='human'
                            WHERE e.kind='{EVENT}' AND json_extract(e.payload,'$.audit')=1""").fetchall()
    return [(float(s), not p) for s, p in rows if s is not None]


def threshold(conn, pol: dict | None = None) -> float | None:
    pol = pol or policy(conn)
    s = audited(conn)
    return calibrate(s, pol["epsilon"], pol["delta"]) if len(s) >= MIN_AUDITED else None


def reviewer_cost(conn) -> tuple[float, float, float]:
    """(tokens, seconds, P(no usable verdict)) of past independent reviews; defaults until there are any."""
    rows = conn.execute("""SELECT json_extract(cost,'$.total_tokens'), json_extract(cost,'$.wall_time_s'), status
                           FROM runs WHERE mode='verification' AND ended_at IS NOT NULL""").fetchall()
    toks = [t for t, _, _ in rows if t is not None]
    secs = [s for _, s, _ in rows if s is not None]
    pol = DEFAULTS
    return (sum(toks) / len(toks) if toks else pol["reviewer_default_tokens"],
            sum(secs) / len(secs) if secs else pol["reviewer_default_s"],
            sum(st != "done" for _, _, st in rows) / len(rows) if rows else 0.3)


def costs(p: float, risk: str, pol: dict, rev: tuple[float, float, float], limit_pressure: float = 0.0) -> dict:
    """Expected token-equivalent cost of each authority. limit_pressure in [0,1): share of the spend window already used;
    tokens get dearer as the limit nears, human attention does not."""
    loss, tps = pol["loss"][risk], pol["token_per_second"]
    tok = 1 / max(1e-3, 1 - limit_pressure)
    human = pol["human_cost"] + tps * pol["human_latency_s"]
    r_tok, r_s, r_none = rev
    return {"auto": (1 - p) * loss,
            "reviewer": tok * r_tok + tps * r_s + r_none * human + (1 - r_none) * (1 - p) * pol["reviewer_miss"] * loss,
            "human": human}


def decide(conn, *, agent_id: str, fp: dict, rng=random, limit_pressure: float = 0.0, run_id=None, intent_id=None) -> dict:
    """{action, audit, score, tau, costs, mode}; recorded as an event so audits can later be joined to human verdicts."""
    pol, risk, mode = policy(conn), fp.get("risk"), plane.mode(conn, SUBSYSTEM)
    a, b, _ = router.merit(conn, agent_id, fp.get("bucket"))
    score = a / (a + b)
    if risk not in gates.ROUTABLE_ACCEPTANCE_RISKS:
        out = {"action": "human", "audit": False, "score": round(score, 4), "tau": None, "costs": {}, "rule": "risk"}
    else:
        tau = threshold(conn, pol)
        c = costs(score, risk, pol, reviewer_cost(conn), limit_pressure)
        allowed = [k for k in c if k != "auto" or (tau is not None and score >= tau)]
        action = min(allowed, key=c.get)
        out = {"action": action, "audit": False, "score": round(score, 4), "tau": tau,
               "costs": {k: round(v) for k, v in c.items()}, "rule": None}
        if action == "auto" or (tau is None and c["auto"] <= min(c["reviewer"], c["human"])):
            # draw for every would-be auto-accept, including the ones the missing threshold blocks: that is how the
            # first audit sample is ever collected
            out["audit"] = rng.random() < pol["audit_rate"]
            if out["audit"]:
                out["action"] = "human"
    out["mode"] = mode
    db.record_event(conn, EVENT, {**out, "risk": risk, "bucket": fp.get("bucket"), "audit": int(out["audit"])},
                    run_id=run_id, intent_id=intent_id, agent_id=agent_id)
    return out


def report(conn, epsilons=(0.01, 0.02, 0.05, 0.10)) -> dict:
    """The paper's curve: for each tolerated false-accept rate, the share of undetermined results that would skip the
    Sovereign. Plus the audit sample's own unbiased false-accept estimate (uniform draw: no reweighting needed)."""
    pol, s = policy(conn), audited(conn)
    scores = [r[0] for r in conn.execute(f"SELECT json_extract(payload,'$.score') FROM events WHERE kind='{EVENT}'")
              if r[0] is not None]
    curve = []
    for eps in epsilons:
        tau = calibrate(s, eps, pol["delta"]) if len(s) >= MIN_AUDITED else None
        auto = sum(x >= tau for x in scores) / len(scores) if (scores and tau is not None) else 0.0
        curve.append({"epsilon": eps, "tau": tau, "human_review_avoided": round(auto * (1 - pol["audit_rate"]), 4)})
    k, n = sum(w for _, w in s), len(s)
    return {"audited": n, "audited_wrong": k, "false_accept_estimate": round(k / n, 4) if n else None,
            "false_accept_upper": round(cp_upper(k, n, pol["delta"]), 4) if n else None,
            "decisions": len(scores), "audit_rate": pol["audit_rate"], "curve": curve}
