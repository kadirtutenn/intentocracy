"""Offline policies on a full-information block, their chronological replay, and the CPA metric.

A block is {key: {agent: row}}; a row has agent, tier, accepted, started, ended, cost{unit: float | None}.
A policy sees a Ctx and returns the ORDERED list of agents to attempt: the next one runs only if the previous was
rejected, and every attempt's cost is added. Estimates in the Ctx come only from evidence rows that ENDED before the
key's first run (no look-ahead). Hindsight policies (oracle, fixed) additionally see the key's true cells and are
labelled as such: they are bounds, never evidence of improvement."""
import random
from dataclasses import dataclass, field

from intentocracy import imara

PRIOR = (1.0, 1.0)   # neutral Beta prior: p = (1 + accepted) / (2 + n)
POLICIES: dict[str, dict] = {}


@dataclass
class Ctx:
    key: str
    unit: str
    agents: list[str]                 # eligible = agents that really ran this key (nothing imputed)
    tier: dict[str, int]
    p: dict[str, float]               # Beta-mean acceptance from prior runs
    n: dict[str, int]                 # prior runs behind p (0 = cold start)
    c: dict[str, float | None]        # mean measured cost per attempt in `unit` from prior runs; None = unknown
    state: dict = field(default_factory=dict)   # the policy's own memory across keys (see `observe`)
    cells: dict | None = None         # hindsight only: {agent: (accepted, cost)}
    prior: list[dict] = field(default_factory=list)   # every evidence row that ENDED before the key's first run


def register(name: str, hindsight: bool = False, observe=None):
    """Extension point. `fn(ctx) -> [agent, ...]`; optional `observe(state, cost, accepted)` runs after each key with
    the policy's OWN realized outcome (bandit feedback, no look-ahead). Registered policies are picked up by run.py."""
    def deco(fn):
        POLICIES[name] = {"fn": fn, "hindsight": hindsight, "observe": observe}
        return fn
    return deco


# note(imara): PENDING ties (same tier, no cost evidence) break by agent id, not by an expectation over the tie; with
# more cold-start keys this should be averaged or seeded.
def _cheap_key(ctx):
    return lambda a: (ctx.tier[a], ctx.c[a] is None, ctx.c[a] or 0.0, a)   # unknown cost is never ranked as cheap


@register("cheapest")
def cheapest(ctx: Ctx) -> list[str]:
    return [min(ctx.agents, key=_cheap_key(ctx))]


@register("strongest")
def strongest(ctx: Ctx) -> list[str]:
    return [min(ctx.agents, key=lambda a: (-ctx.tier[a], -ctx.p[a], a))]


@register("p_over_c")
def p_over_c(ctx: Ctx) -> list[str]:
    known = [a for a in ctx.agents if ctx.c[a] is not None]
    if not known:
        return cheapest(ctx)
    return [max(known, key=lambda a: (ctx.p[a] / ctx.c[a] if ctx.c[a] > 0 else float("inf"), ctx.p[a], a))]


@register("cascade")
def cascade(ctx: Ctx) -> list[str]:
    """Cheapest first (tier, then measured cost), escalate on rejection through every eligible agent."""
    return sorted(ctx.agents, key=_cheap_key(ctx))


@register("lambda_rule")
def lambda_rule(ctx: Ctx) -> list[str]:
    """The router's IMARA shadow rule (intentocracy.imara.rule): argmin c_hat - lambda * p_hat, lambda = cost per
    accepted outcome over every evidence run that ENDED before this key (no look-ahead). Free tier is unranked in USD."""
    # note(imara): INCONCLUSIVE here lambda and c_hat use primary+replay+shadow evidence (the block is mostly replay
    # runs); the router uses primary runs only. Below MIN_N costed attempts or before any accept it falls back to cheapest.
    atts = [{"agent_id": r["agent"], "accepted": r["accepted"],
             ctx.unit: None if ctx.unit == "usd" and imara.free(r["agent"]) else r["cost"][ctx.unit]} for r in ctx.prior]
    pick = imara.rule({a: ctx.p[a] for a in ctx.agents}, atts, ctx.unit, None)["pick"]
    return [pick] if pick else cheapest(ctx)


@register("oracle", hindsight=True)
def oracle(ctx: Ctx) -> list[str]:
    """Per key: the cheapest accepted run, else the cheapest failure (the oracle still pays for one attempt)."""
    ok = [a for a in ctx.agents if ctx.cells[a][0]] or ctx.agents
    return [min(ok, key=lambda a: (ctx.cells[a][1] is None, ctx.cells[a][1] or 0.0, a))]


def fixed(agent: str):
    return lambda ctx: [agent]


def first_runs(blk: dict) -> dict[str, str]:
    return {k: min(r["started"] for r in v.values()) for k, v in blk.items()}


def estimates(evid: list[dict], agents: list[str], t0: str, unit: str) -> tuple[dict, dict, dict]:
    p, n, c = {}, {}, {}
    for a in agents:
        prior = [r for r in evid if r["agent"] == a and r["ended"] < t0]
        costs = [r["cost"][unit] for r in prior if r["cost"][unit] is not None]
        n[a] = len(prior)
        p[a] = (PRIOR[0] + sum(r["accepted"] for r in prior)) / (sum(PRIOR) + len(prior))
        c[a] = sum(costs) / len(costs) if costs else None
    return p, n, c


def replay(blk: dict, evid: list[dict], unit: str, name: str, fn=None, t0: dict | None = None) -> list[dict]:
    """Play one policy over the block in order of each key's first run. Returns one result per key."""
    spec = POLICIES.get(name, {"hindsight": True, "observe": None})   # an unregistered fn is a fixed agent: hindsight
    fn = fn or spec["fn"]
    t0 = t0 or first_runs(blk)
    state, out = {}, []
    for k in sorted(blk, key=lambda k: (t0[k], k)):
        cell = blk[k]
        agents = sorted(cell)
        p, n, c = estimates(evid, agents, t0[k], unit)
        ctx = Ctx(k, unit, agents, {a: cell[a]["tier"] for a in agents}, p, n, c, state,
                  {a: (cell[a]["accepted"], cell[a]["cost"][unit]) for a in agents} if spec["hindsight"] else None,
                  [r for r in evid if r["ended"] < t0[k]])
        cost, unknown, attempts, accepted = 0.0, 0, 0, False
        order = fn(ctx)
        for a in order:
            attempts += 1
            v = cell[a]["cost"][unit]
            unknown += v is None
            cost += v or 0.0                      # a failed attempt's cost is ADDED, never dropped
            if cell[a]["accepted"]:
                accepted = True
                break
        res = {"key": k, "cost": cost, "acc": float(accepted), "attempts": attempts, "unknown": unknown,
               "cold": n[order[0]] == 0 if not spec["hindsight"] else False}
        if spec["observe"]:
            spec["observe"](state, None if unknown else cost, res["acc"])
        out.append(res)
    return out


def random_expectation(blk: dict, unit: str, t0: dict | None = None) -> list[dict]:
    """Uniform choice among the eligible agents, as an exact expectation per key (no sampling noise)."""
    t0 = t0 or first_runs(blk)
    out = []
    for k in sorted(blk, key=lambda k: (t0[k], k)):
        cells = list(blk[k].values())
        costs = [r["cost"][unit] for r in cells]
        out.append({"key": k, "cost": sum(v or 0.0 for v in costs) / len(cells),
                    "acc": sum(r["accepted"] for r in cells) / len(cells), "attempts": 1,
                    "unknown": sum(v is None for v in costs) / len(cells), "cold": False})
    return out


def cpa(results: list[dict]) -> dict:
    """Cost per accepted outcome = SUM(cost of all attempts) / COUNT(accepted keys): a ratio of aggregates."""
    acc, unknown = sum(r["acc"] for r in results), sum(r["unknown"] for r in results)
    total = sum(r["cost"] for r in results)
    return {"offered": len(results), "accepted": round(acc, 3), "attempts": sum(r["attempts"] for r in results),
            "unknown_cost_attempts": round(unknown, 3), "cold_start_keys": sum(r["cold"] for r in results),
            "cost_sum_known": total, "cpa": total / acc if acc and not unknown else None}


def paired_bootstrap(a: list[dict], b: list[dict], reps: int = 2000, seed: int = 20261207) -> dict:
    """CI of CPA(a) - CPA(b), resampling KEYS (the statistical unit) with the same draw for both policies."""
    assert [r["key"] for r in a] == [r["key"] for r in b]
    if any(r["unknown"] for r in a + b):
        return {"diff": None, "ci95": None, "reason": "UNKNOWN cost in at least one attempt"}
    ratio = lambda rs, idx: (sum(rs[i]["cost"] for i in idx) / s) if (s := sum(rs[i]["acc"] for i in idx)) else None
    full = range(len(a))
    point = (ratio(a, full), ratio(b, full))
    if None in point:
        return {"diff": None, "ci95": None, "reason": "no accepted key"}
    rng, diffs, skipped = random.Random(seed), [], 0
    for _ in range(reps):
        idx = rng.choices(full, k=len(a))
        x, y = ratio(a, idx), ratio(b, idx)
        if x is None or y is None:
            skipped += 1
        else:
            diffs.append(x - y)
    diffs.sort()
    q = lambda f: diffs[min(len(diffs) - 1, int(f * len(diffs)))]
    return {"diff": point[0] - point[1], "ci95": [q(0.025), q(0.975)], "replicates": len(diffs), "skipped": skipped}
