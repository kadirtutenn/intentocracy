"""Economic routing: eligibility first, then contextual merit, then normalized cost.

Merit is contextual: evidence from the same bucket and risk counts fully, the same bucket partially,
other buckets only as a weak prior, and verified outcomes of semantically similar past tasks count
strongly. Heterogeneous cost dimensions are never summed raw: each is min-max normalized within the
candidate set, only dimensions known for every candidate are compared, and they are combined with
explicit versioned weights. Unknown stays unknown.
"""
import random
import statistics

from . import db, economics, imara, lanes, priors, routerpolicy
from .adapters import TELEMETRY
from .mandate import validate

POLICY_VERSION = "router/10"   # /10: a budget cut is censored (no merit vote), budget from measured time-to-outcome, selection propensity recorded; /9: the draw is ranked per unit of measured cost (p/c index); /8: cascade for all non-high-risk work + attempt budget that follows the odds; /7: busy fallback stays among the leaders (else wait), one merit vote per run; /6: measured speed where AA has none, context-window fit gate; /5: Thompson x AA speed
PRIOR = (3.0, 3.0)          # neutral Beta prior, same strength as an AA prior (6): unknown models get no variance edge
SPEED_WEIGHT = 0.15         # AA output speed scales the sampled merit by 1-w .. 1 (unknown speed: the middle)


def prior_for(agent_id: str, bucket: str | None = None) -> tuple[float, float]:
    """External benchmark prior (Artificial Analysis, strength 6, p 0.3..0.8) when one is known for this agent and
    bucket, else a neutral prior: no runtime family gets a head start. Verified evidence accumulates on top."""
    if bucket and (s := priors.score(agent_id, bucket)) is not None:
        return priors.beta_for(s)
    return PRIOR
MIN_SAMPLES = 3             # below this an agent is under-measured for a bucket
QUALITY_FLOOR = 0.5
FRONTIER_TIER = 4
EXPLORE_GAP = 0.20          # sampling/exploration only among candidates within this p_accept of the best: never the bottom
DEFAULT_POLICY = {
    # separate, explicitly weighted dimensions: cache reads are far cheaper than fresh input; output costs most
    "cost_weights": {"wall_time_s": 1.0, "input_fresh_tokens": 0.4, "cache_read_tokens": 0.05, "output_tokens": 0.8,
                     "monetary_known_usd": 1.0},
    "evidence_weights": {"exact": 1.0, "bucket": 0.6, "other": 0.02, "similar": 0.8},
    "evidence_half_life_days": 90,   # verified evidence fades: a model behind a moving alias is not judged forever on old runs
    "locality_discount": 0.9,
    "exploration_rate": 0.35,   # max share of recent low-risk decisions spent on exploration
    "exploration_window": 20,
    "tier_cost_step": 3.0,      # cost prior of one tier step (no price is known per tier): a calibration knob, not a measurement
}
COST_WEIGHTS = DEFAULT_POLICY["cost_weights"]


def policy(conn) -> dict:
    """Routing weights are tunable (M14) but always versioned in config_versions."""
    p = db.get_config(conn, "router.policy") or {}
    return {k: {**v, **p.get(k, {})} if isinstance(v, dict) else p.get(k, v) for k, v in DEFAULT_POLICY.items()}


def eligible(agents: list[dict], risk: str, write: bool, *, conn=None, bucket: str | None = None) -> tuple[list[dict], dict]:
    """Each kept candidate gets an `isolation`: native (runtime enforces the mode) or worktree. With `conn` and
    `bucket`, agents whose known context window cannot hold this bucket's typical peak are excluded too."""
    mode = "write" if write else "read"
    keep, excluded = [], {}
    if conn is not None and bucket:
        agents, excluded = fits_window(conn, agents, bucket)
    for a in agents:
        if a.get("unfiltered") and (write or risk != "low"):
            excluded[a["agent_id"]] = "unfiltered lane: read-only low-risk only"
        elif write and (a.get("metadata") or {}).get("role") == "plan":
            excluded[a["agent_id"]] = "plan role cannot edit (runtime denies writes)"
        elif mode in a["enforces"]:
            keep.append({**a, "isolation": "native" if mode == "read" else "worktree"})
        elif risk == "low":
            keep.append({**a, "isolation": "worktree"})
        else:
            excluded[a["agent_id"]] = f"cannot enforce {mode} at {risk} risk"
    return keep, excluded


def context_window(conn, agent: dict) -> int | None:
    """Discovered window (agent metadata), else the largest one the runtime itself reported on a run. None = unknown."""
    if (w := (agent.get("metadata") or {}).get("context_window")):
        return int(w)
    r = conn.execute("SELECT max(json_extract(usage, '$.context_window')) FROM runs WHERE agent_id=?",
                     (agent["agent_id"],)).fetchone()
    return int(r[0]) if r and r[0] else None


def needed_context(conn, bucket: str) -> int | None:
    """Median largest single-call context of finished runs in this bucket, any agent; None below MIN_SAMPLES runs.
    ponytail: per-bucket median, not a per-task estimate; add one (repo size, files touched) if buckets prove too coarse."""
    vals = [r[0] for r in conn.execute(
        """SELECT json_extract(r.usage, '$.peak_context_tokens') FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE t.bucket=? AND r.ended_at IS NOT NULL AND json_extract(r.usage, '$.peak_context_tokens') > 0""", (bucket,))]
    return int(statistics.median(vals)) if len(vals) >= MIN_SAMPLES else None


def fits_window(conn, agents: list[dict], bucket: str) -> tuple[list[dict], dict]:
    """Exclude agents whose KNOWN window is below the bucket's typical peak. Unknown window or unmeasured bucket
    excludes nobody, and the gate never empties the pool: if no agent fits, it is not applied."""
    need = needed_context(conn, bucket)
    if need is None:
        return agents, {}
    keep, excluded = [], {}
    for a in agents:
        w = context_window(conn, a)
        if w is not None and w < need:
            excluded[a["agent_id"]] = f"context window {w} < typical {bucket} peak {need} tokens"
        else:
            keep.append(a)
    return (keep, excluded) if keep else (agents, {})


def measured_speeds(conn, bucket: str) -> dict[str, float]:
    """Speed for agents AA does not list: median wall time of finished runs in this bucket, min-max normalised 0..1
    (fastest 1) across agents with >= MIN_SAMPLES such runs. Empty below two measured agents.
    ponytail: a separate 0..1 scale from AA's; one shared scale needs AA-listed agents measured here too."""
    by: dict[str, list[float]] = {}
    for a, w in conn.execute("""SELECT r.agent_id, json_extract(r.cost, '$.wall_time_s') FROM runs r
                                JOIN tasks t ON t.task_id=r.task_id WHERE t.bucket=? AND r.ended_at IS NOT NULL
                                  AND json_extract(r.cost, '$.wall_time_s') IS NOT NULL""", (bucket,)):
        by.setdefault(a, []).append(w)
    med = {a: statistics.median(v) for a, v in by.items() if len(v) >= MIN_SAMPLES}
    if len(med) < 2:
        return {}
    lo, hi = min(med.values()), max(med.values())
    return {a: 1 - (m - lo) / (hi - lo) if hi > lo else 0.5 for a, m in med.items()}


def merit(conn, agent_id: str, bucket: str) -> tuple[float, float, int]:
    """Plain per-bucket Beta merit (used by leaderboards and tests)."""
    rows = conn.execute(
        """SELECT e.passed FROM evaluations e JOIN runs r ON r.run_id=e.run_id JOIN tasks t ON t.task_id=r.task_id
           WHERE r.agent_id=? AND t.bucket=? AND e.counts_for_merit=1""", (agent_id, bucket)).fetchall()
    wins = sum(1 for r in rows if r[0])
    p0 = prior_for(agent_id, bucket)
    return p0[0] + wins, p0[1] + len(rows) - wins, len(rows)


def contextual_merit(conn, agent_id: str, fp: dict, similar: dict[str, bool], weights: dict, half_life: float | None = None) -> dict:
    """Partially pooled Beta evidence. `similar` maps run_id -> success for similar verified past tasks. With
    `half_life` (days) each piece of evidence is weighted 0.5 ** (age / half_life)."""
    rows = conn.execute(
        """SELECT r.run_id, t.bucket, json_extract(t.fingerprint, '$.risk') AS risk, e.passed,
                  julianday('now') - julianday(e.created_at) AS age
           FROM evaluations e JOIN runs r ON r.run_id=e.run_id JOIN tasks t ON t.task_id=r.task_id
           WHERE r.agent_id=? AND e.counts_for_merit=1""", (agent_id,)).fetchall()
    a, b = prior_for(agent_id, fp["bucket"])
    exact, sim_refs = 0, []
    for r in rows:
        if r["bucket"] == fp["bucket"]:
            w = weights["exact"] if r["risk"] == fp["risk"] else weights["bucket"]
            exact += 1
        else:
            w = weights["other"]
        if r["run_id"] in similar:
            w = max(w, weights["similar"])
            sim_refs.append(r["run_id"])
        if half_life and r["age"]:
            w *= 0.5 ** (max(r["age"], 0.0) / half_life)
        if r["passed"]:
            a += w
        else:
            b += w
    return {"p": a / (a + b), "a": a, "b": b, "exact": exact, "similar": sim_refs}


def coverage(conn, agent_id: str) -> int:
    """Merit-counting evaluations across all buckets."""
    return conn.execute("""SELECT count(*) FROM evaluations e JOIN runs r ON r.run_id=e.run_id
                           WHERE r.agent_id=? AND e.counts_for_merit=1""", (agent_id,)).fetchone()[0]


def cost_vector(conn, agent_id: str, bucket: str, dims=COST_WEIGHTS) -> dict:
    """Mean per-run cost dimensions for this agent in this bucket (None = unknown)."""
    rows = conn.execute(
        """SELECT r.cost FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE r.agent_id=? AND t.bucket=? AND r.ended_at IS NOT NULL
             AND json_extract(r.cost, '$.telemetry') = ?""", (agent_id, bucket, TELEMETRY)).fetchall()
    out = {}
    for dim in dims:
        vals = [v for r in rows if (v := (db.loads(r[0]) or {}).get(dim)) is not None]
        out[dim] = sum(vals) / len(vals) if vals else None
    return out


def economic_scores(cands: list[dict], weights: dict = COST_WEIGHTS) -> dict[str, float | None]:
    """Normalized expected cost per accepted outcome (lower is better); None when nothing is comparable."""
    measured = [c for c in cands if any(c["cost"].get(d) is not None for d in weights)]   # an unmeasured candidate must not void everyone's cost
    dims = [d for d in weights if len(measured) > 1 and all(c["cost"].get(d) is not None for c in measured)]
    if not dims:
        return {c["agent_id"]: None for c in cands}
    scores = {c["agent_id"]: None for c in cands}
    for c in measured:
        s = 0.0
        for d in dims:
            vals = [x["cost"][d] for x in measured]
            lo, hi = min(vals), max(vals)
            s += weights[d] * ((c["cost"][d] - lo) / (hi - lo) if hi > lo else 0.0)
        scores[c["agent_id"]] = (s + 1.0) / c["p_accept"]  # expected runs per accepted outcome = 1/p
    return scores


COST_PRIOR_RUNS = 2   # pseudo-runs at the pool median: one expensive run does not condemn an agent, unknown counts as typical


def attempt_tokens(conn, agent_id: str, weights: dict) -> list[float]:
    """Weighted tokens of every finished executor attempt by this agent, accepted or not (a failed attempt is paid for
    too). ponytail: all buckets pooled, since token appetite is mostly an agent trait; split by bucket once runs allow."""
    adapter = agent_id.split(":")[0]
    return [t for (cost,) in conn.execute("SELECT cost FROM runs WHERE agent_id=? AND ended_at IS NOT NULL AND coalesce(mode, '') != 'verification'",
                                          (agent_id,))
            if (t := economics._attempt_cost(db.loads(cost) or {}, adapter, weights)) is not None]


def relative_costs(conn, agent_ids: list[str], weights: dict) -> dict[str, float]:
    """Each agent's measured tokens per attempt relative to the pool median (1.0 = typical or unmeasured), shrunk
    toward it by COST_PRIOR_RUNS."""
    runs = {a: attempt_tokens(conn, a, weights) for a in agent_ids}
    pooled = [t for v in runs.values() for t in v]
    if not pooled or not (med := statistics.median(pooled)):
        return dict.fromkeys(agent_ids, 1.0)
    return {a: round((COST_PRIOR_RUNS * med + sum(v)) / ((COST_PRIOR_RUNS + len(v)) * med), 3) for a, v in runs.items()}


TYPICAL_SUCCESS_S = 180.0   # cold-start length of a successful run, used until MIN_SAMPLES accepted runs are measured


def typical_success_s(conn, tier: int, bucket: str) -> float:
    """p90 wall time of ACCEPTED runs at this tier: this bucket first, any bucket next, the cold-start default last.
    ponytail: wall time stands in for tokens (the one budget every runtime can be cut on); cap streamed tokens instead
    once every adapter reports live usage."""
    for where, args in (("AND t.bucket=?", (tier, bucket)), ("", (tier,))):
        v = sorted(r[0] for r in conn.execute(
            f"""SELECT json_extract(r.cost, '$.wall_time_s') FROM runs r JOIN tasks t ON t.task_id=r.task_id
                JOIN agents a ON a.agent_id=r.agent_id
                WHERE r.accepted=1 AND coalesce(json_extract(a.metadata, '$.tier'), 2)=? {where}
                  AND json_extract(r.cost, '$.wall_time_s') IS NOT NULL""", args))
        if len(v) >= MIN_SAMPLES:
            return v[min(len(v) - 1, int(0.9 * len(v)))]
    return TYPICAL_SUCCESS_S


MIN_BUDGET_RUNS = 10     # finished runs at a tier before its measured time-to-outcome replaces the closed-form cold start
BUDGET_SLACK = 1.1       # the run that set the budget must finish inside it again, not be cut on jitter
PROPENSITY_DRAWS = 200   # Monte Carlo redraws behind a recorded selection probability (resolution 0.005)


def outcome_times(conn, tier: int, bucket: str) -> list[tuple[float, int]]:
    """(wall seconds, outcome) of finished executor runs at this tier, time-ordered: 1 accepted, 0 rejected, -1 cut by a
    budget (censored). Same ladder as typical_success_s; [] below MIN_BUDGET_RUNS."""
    for where, args in (("AND t.bucket=?", (tier, bucket)), ("", (tier,))):
        v = [(w, -1 if cut else acc) for w, acc, cut in conn.execute(
            f"""SELECT json_extract(r.cost, '$.wall_time_s'), r.accepted, coalesce(json_extract(r.metadata, '$.budget_cut'), 0)
                FROM runs r JOIN tasks t ON t.task_id=r.task_id JOIN agents a ON a.agent_id=r.agent_id
                WHERE r.ended_at IS NOT NULL AND r.accepted IS NOT NULL AND r.mode != 'verification'
                  AND coalesce(json_extract(a.metadata, '$.tier'), 2)=? {where}
                  AND json_extract(r.cost, '$.wall_time_s') IS NOT NULL""", args)]
        if len(v) >= MIN_BUDGET_RUNS:
            return sorted(v, key=lambda r: (r[0], -r[1]))   # at equal times an outcome precedes a cut
    return []


def attempt_budget(conn, pick: dict, tiers: list[int], bucket: str, step: float) -> tuple[float | None, str] | None:
    """Seconds an attempt below the top eligible tier may run before it is cut and the work escalates; None at the top,
    (None, why) when the measured optimum is not to cut. With MIN_BUDGET_RUNS finished runs at the tier, the budget b
    that minimises expected cost on its measured time-to-outcome (in seconds of the cheap tier):
        expected_cost(b) = E[min(T, b)] + (1 - F(b)) * C_up,   F(b) = P(accepted by b),   C_up = ratio * typical upper run
    chosen among the observed accepted times: accepted runs here can take longer than rejected ones, so a cut placed on
    the odds alone removes the successes first. Cold start (too few runs, or none accepted): a cheap attempt that
    succeeds (probability p) saves ratio-1 typical runs, one that fails wastes its whole budget:
        (1-p) * budget = p * (ratio-1) * typical   =>   budget = p/(1-p) * (ratio-1) * typical"""
    if (up := min((t for t in tiers if t > pick["tier"]), default=None)) is None:
        return None
    # note(imara): PENDING replace tier_cost_step with measured price ratio from src/intentocracy/prices.json
    ratio, runs = step ** (up - pick["tier"]), outcome_times(conn, pick["tier"], bucket)
    if not any(k == 1 for _, k in runs):
        typical, p = typical_success_s(conn, pick["tier"], bucket), pick["p_accept"]
        budget = p / (1 - p) * (ratio - 1) * typical
        return budget, f"budget {int(budget)}s = {budget / typical:.1f}x a typical {int(typical)}s success (p {p}, tier {up} costs x{ratio:g})"
    # ponytail: product-limit estimate, one run at a time: a cut leaves the risk set without counting as an outcome, a
    # rejection is a competing outcome. Pooled over the tier's agents and blind past the longest observed run ("no cut"
    # is costed as if every run ended by then), and C_up takes the upper tier's p90 success as certain. A budget also
    # hides every success slower than itself, so it cannot grow back on its own data. Fit per agent and model the
    # upper tier's own failure odds once runs allow.
    # note(imara): PENDING explore longer budgets now and then (randomised, propensity logged) so a budget can grow again
    c_up = ratio * typical_success_s(conn, up, bucket)
    at_risk, alive, f, spent, prev, best = len(runs), 1.0, 0.0, 0.0, 0.0, None
    for t, kind in runs:
        spent, prev = spent + alive * (t - prev), t   # E[min(T, t)] = integral of P(still running)
        if kind == 1:
            f += alive / at_risk
        if kind != -1:
            alive -= alive / at_risk
        at_risk -= 1
        if kind == 1 and (best is None or spent + (1 - f) * c_up < best[0]):
            best = (spent + (1 - f) * c_up, t * BUDGET_SLACK, f)
    if spent + (1 - f) * c_up < best[0]:
        best = (spent + (1 - f) * c_up, None, f)
    cost, budget, f = best
    why = (f"budget {int(budget)}s" if budget else "no budget cut") + (
        f" minimises expected cost on {len(runs)} measured tier-{pick['tier']} runs: {cost:.0f}s with {f:.0%} accepted "
        f"in time vs {c_up:.0f}s straight to tier {up} (x{ratio:g})")
    if cost >= c_up:
        # note(imara): PENDING the cascade gate itself should consume this (skip the cheap tier) once the price table exists
        why += ", cheap-first not supported by the time data"
    return budget, why


def exploration_share(conn, window: int) -> float:
    """Share of recent low-risk routing decisions that explored. Cold start (no history) explores."""
    rows = conn.execute("""SELECT exploration FROM routing_decisions WHERE json_extract(fingerprint, '$.risk')='low'
                           ORDER BY created_at DESC LIMIT ?""", (window,)).fetchall()
    if len(rows) < 5:
        return 0.0
    return sum(r[0] for r in rows) / len(rows)


def local_agents(conn, project_id: str | None) -> set[str]:
    if not project_id:
        return set()
    return {r[0] for r in conn.execute("""SELECT DISTINCT r.agent_id FROM runs r JOIN missions m ON m.mission_id=r.mission_id
                                          WHERE m.project_id=? AND r.accepted=1""", (project_id,))}


ECON_EXPLORATION_RATE = 0.25   # share of recent low-risk decisions that may be cheap-tier exploration


def _economic(conn, cands: list[dict], proven: list[dict], fp: dict, pol: dict):
    """Low-risk S implementation work only. Gates (eligibility, quality floor) already applied by the caller's ranking;
    here expected cost per ACCEPTED outcome decides among candidates whose cost is actually known. Returns
    (pick, why, exploring) or None to leave the decision to the merit ranking."""
    for c in cands:
        c["econ"] = economics.estimate(conn, c["agent_id"], fp, pol["cost_weights"])
    qualified = [c for c in cands if c["p_accept"] >= QUALITY_FLOOR] or cands
    known = sorted((c for c in qualified if c["econ"]["expected_cost"] is not None),
                   key=lambda c: (c["econ"]["expected_cost"], -c["p_accept"], c["tier"], c["agent_id"]))
    incumbent = known[0] if known else max(qualified, key=lambda c: (c["p_accept"], -c["tier"], c["agent_id"]))
    # bounded same-or-cheaper-tier exploration: competent, under-evidenced, not-yet-uneconomic candidates, and only
    # when no strong similar verified history already supports the incumbent. Same tier counts, otherwise a new agent
    # at the incumbent's tier could never gather evidence.
    explorable = [c for c in qualified if c["econ"]["n"] < economics.MIN_N and c["tier"] <= incumbent["tier"]
                  and not economics.uneconomic(c["econ"], incumbent["econ"])]
    if explorable and not proven and exploration_share(conn, pol["exploration_window"]) < pol.get("econ_exploration_rate", ECON_EXPLORATION_RATE):
        pick = min(explorable, key=lambda c: (c["econ"]["n"], c["tier"], c["agent_id"]))
        return pick, (f"cheap-tier exploration: tier {pick['tier']} <= incumbent tier {incumbent['tier']}, "
                      f"{pick['econ']['n']} verified attempts in context ({pick['econ']['level']}), low-risk S work"), True
    if known:   # candidates without cost evidence are not ranked at all; they can only be reached by exploration
        pick, e = known[0], known[0]["econ"]
        vs = f" vs next {known[1]['agent_id']} {known[1]['econ']['expected_cost']}" if len(known) > 1 else "; only candidate with cost evidence"
        return pick, (f"economic: expected cost per accepted outcome {e['expected_cost']} (p {e['p']}, n {e['n']} at {e['level']})" + vs), False
    return None


def _ordinal(n: int) -> str:
    return {1: "1st", 2: "2nd", 3: "3rd"}.get(n, f"{n}th")


def route(conn, task_id: str, fingerprint: dict, candidates: list[dict], excluded: dict | None = None, *,
          similar: list[dict] | None = None, project_id: str | None = None, tiebreak=None,
          busy: set[str] | None = None, enforce_policy: bool = True) -> dict:
    """Default ranking is Thompson sampling: each qualified candidate draws from its Beta merit (AA prior + verified
    evidence), scaled by AA output speed; the draw is seeded by task_id, so a decision is reproducible but repeated
    tasks spread over comparable agents instead of always crowning the same one. Proven agents still win most draws.
    `busy`: agents at capacity. If the pick is busy the next-best eligible agent with a free slot is chosen instead
    (never counted as exploration). Callers guarantee at least one free candidate."""
    bucket, risk = fingerprint["bucket"], fingerprint["risk"]
    if enforce_policy:   # hard category filter before ANY scoring (Thompson, economic, exploration, pin all see only the survivors)
        candidates = routerpolicy.category_filter(conn, bucket, candidates, excluded)
    pol = routerpolicy.apply(conn, policy(conn))   # Sovereign overrides steer the choice; they never widen eligibility
    sim_by_agent: dict[str, dict[str, bool]] = {}
    for s in similar or []:
        sim_by_agent.setdefault(s["agent_id"], {})[s["run_id"]] = s["success"]
    local = local_agents(conn, project_id)
    rng = random.Random(task_id)
    beta = {}   # agent -> (a, b, speed scale): what a propensity redraw needs
    measured = measured_speeds(conn, bucket)
    cands = []
    for a in candidates:
        m = contextual_merit(conn, a["agent_id"], fingerprint, sim_by_agent.get(a["agent_id"], {}), pol["evidence_weights"],
                             pol["evidence_half_life_days"])
        sp, src = priors.speed(a["agent_id"]), "AA"
        if sp is None and (sp := measured.get(a["agent_id"])) is not None:
            src = "measured"
        beta[a["agent_id"]] = (m["a"], m["b"], 1 - SPEED_WEIGHT * (1 - (0.5 if sp is None else sp)))
        cands.append({"agent_id": a["agent_id"], "isolation": a["isolation"], "p_accept": round(m["p"], 4),
                      "sample": round(rng.betavariate(m["a"], m["b"]) * beta[a["agent_id"]][2], 4),
                      "aa_speed": None if sp is None else round(sp, 3), "speed_source": None if sp is None else src,
                      "tier": (a.get("metadata") or {}).get("tier", 2), "coverage": coverage(conn, a["agent_id"]),
                      "verified_runs": m["exact"], "similar_evidence": m["similar"],
                      "local": a["agent_id"] in local,
                      "cost": cost_vector(conn, a["agent_id"], bucket, pol["cost_weights"])})
    scores = economic_scores(cands, pol["cost_weights"])
    rel = relative_costs(conn, [c["agent_id"] for c in cands], pol["cost_weights"])
    for c in cands:
        s = scores[c["agent_id"]]
        c["expected_cost"] = None if s is None else round(s * (pol["locality_discount"] if c["local"] else 1.0), 4)
        c["rel_cost"] = rel[c["agent_id"]]

    tiers = [c["tier"] for c in cands]   # the whole eligible ladder, before the cascade narrows the pool
    # cascade: unless the stakes are high, work starts at the cheapest tier that clears the quality floor, on a budget
    # (attempt_budget), and escalates when it fails. The classifier's complexity gates nothing here: it does not
    # measure size (docs/EVALUATION.md: AUC 0.485 vs realized diff). A Sovereign cost_weight already steers this.
    if risk != "high" and pol["cost_weight"] is None:
        known = [c["expected_cost"] for c in cands if c["expected_cost"] is not None]
        dead = lambda c: economics.uneconomic(economics.estimate(conn, c["agent_id"], fingerprint, pol["cost_weights"]), None)   # 0 accepted of >= 2 attempts here; a budget cut is not an attempt
        ok = [c for c in cands if c["p_accept"] >= QUALITY_FLOOR and not (c["expected_cost"] is not None and c["expected_cost"] > min(known))
              and not dead(c)] or cands   # a cheap agent proved uneconomic does not set the tier
        if not any(c["similar_evidence"] for c in cands):   # verified similar history on any agent is evidence, not a prior to override
            cands = [c for c in cands if c["tier"] <= min(c["tier"] for c in ok)]
    top = max(c["p_accept"] for c in cands)
    near = [c for c in cands if c["p_accept"] >= top - EXPLORE_GAP]   # bounded gap: the bottom of the board is never sampled
    if busy and all(c["agent_id"] in busy for c in near):   # decide to wait before any tie-break call or decision row
        pin_id, locked = routerpolicy.pin_for(pol, bucket)
        if not (locked and pin_id not in busy and any(c["agent_id"] == pin_id for c in cands)):
            raise lanes.SlotWait(f"every leader within {EXPLORE_GAP} p_accept of the best is busy")
    # frontier tier is an escalation path, never an exploration target
    under = [c for c in near if c["verified_runs"] < MIN_SAMPLES and c["tier"] < FRONTIER_TIER and not c["similar_evidence"]
             and c["rel_cost"] <= economics.UNECONOMIC_FACTOR]   # exploration is not spent on an agent already measured token-hungry
    proven = [c for c in cands if any(sim_by_agent.get(c["agent_id"], {}).get(r) for r in c["similar_evidence"])]
    scoped = economics.in_scope(fingerprint, conn)   # in scope, exploration is the bounded cheap-tier kind only
    exploration = (risk == "low" and not scoped and bool(under) and not proven
                   and exploration_share(conn, pol["exploration_window"]) < pol["exploration_rate"])
    qualified = [c for c in near if c["p_accept"] >= QUALITY_FLOOR] or near
    w = pol["cost_weight"]
    thompson = bool(db.get_config(conn, "router.thompson", True))   # revocable: off = the router/4 cost-first ranking
    if w is None and thompson and risk == "high":   # high risk never explores: best mean merit, then known cost
        rank = lambda c: (-c["p_accept"], c["expected_cost"] if c["expected_cost"] is not None else float("inf"),
                          c["tier"], c["isolation"] != "native", c["agent_id"])
    elif w is None and thompson:
        # least expected cost to the first accepted result = try in order of p/c (the classic search index): the draw
        # stands for p, c is the agent's measured tokens per attempt times its tier price. Wrong pick (low p), needless
        # pick (high price) and token-hungry pick (high tokens) all lower the same number. Unknown cost is typical cost,
        # not a handicap (cost-first ranked it last, freezing the incumbent).
        low = min(c["tier"] for c in near)
        for c in near:
            c["index"] = round(c["sample"] / (c["rel_cost"] * pol["tier_cost_step"] ** (c["tier"] - low)), 4)
        rank = lambda c: (-c["index"], -c["p_accept"], c["tier"], c["isolation"] != "native", c["agent_id"])
    elif w is None:
        rank = lambda c: (c["expected_cost"] if c["expected_cost"] is not None else float("inf"),
                          -c["p_accept"], c["tier"], c["isolation"] != "native", c["agent_id"])
    else:   # Sovereign blend: w * normalized expected cost (unknown = worst) + (1-w) * (1 - p_accept)
        known = [c["expected_cost"] for c in qualified if c["expected_cost"] is not None]
        lo, hi = (min(known), max(known)) if known else (0.0, 0.0)
        norm = lambda c: 1.0 if c["expected_cost"] is None else ((c["expected_cost"] - lo) / (hi - lo) if hi > lo else 0.0)
        rank = lambda c: (w * norm(c) + (1 - w) * (1 - c["p_accept"]), c["tier"], c["isolation"] != "native", c["agent_id"])
    econ = _economic(conn, near, proven, fingerprint, pol) if scoped else None
    tie_note, drawn = "", None   # drawn: the pool a Thompson draw ranked, when the draw itself made the pick
    if econ:
        pick, why, exploration = econ
    elif exploration:
        # coverage debt first: the agent with the least evidence anywhere gets the opportunity
        pick = min(under, key=lambda c: (c["verified_runs"], c["coverage"], c["tier"], c["isolation"] != "native",
                                         c["agent_id"]))
        why = f"exploration: {pick['verified_runs']} verified {bucket} runs < {MIN_SAMPLES} on low-risk work"
    else:
        # a semantically similar task this agent already passed under verification is exploited, not re-sampled
        pick = min(pool := [c for c in qualified if c in proven] or qualified, key=rank)
        drawn = pool if w is None and thompson and risk != "high" else None
        swap = tiebreak and tiebreak(qualified, pick, {a["agent_id"]: a for a in candidates})
        if swap and swap != pick["agent_id"]:        # the decision model's choice (agentrouter: pool or tied scope)
            swap_from = pick["agent_id"]
            pick = next(c for c in qualified if c["agent_id"] == swap)
            tie_note, drawn = f"; decision model chose it over the ranker's {swap_from}", None
        basis = (f"Sovereign cost blend, expected cost {pick['expected_cost']}" if w is not None
                 else f"cost-first (Thompson off), expected cost {pick['expected_cost']}" if not thompson
                 else "high risk: best mean merit, no sampling" if risk == "high"
                 else f"Thompson draw {pick['sample']} per cost x{pick['rel_cost']} best of {len(qualified)} qualified"
                      + (f" ({pick['speed_source']} speed {pick['aa_speed']})" if pick["aa_speed"] is not None else ""))
        why = f"p_accept {pick['p_accept']} ({pick['verified_runs']} {bucket} runs"
        if pick["similar_evidence"]:
            why += f", similar verified tasks {', '.join(pick['similar_evidence'][:2])}"
        why += f"); {basis}"
    pin, locked = routerpolicy.pin_for(pol, bucket)
    if pin:   # a pin can only choose among candidates that already passed every gate
        if (pc := next((c for c in cands if c["agent_id"] == pin), None)):
            if not locked and pc["p_accept"] < top - routerpolicy.PIN_GAP:   # stale pin: surfaced, not silently used
                why += (f"; stale pin {pin} ignored: p_accept {pc['p_accept']} trails the best {top} by more than "
                        f"{routerpolicy.PIN_GAP} (add {bucket} to locked_pins to force it)")
                pin = None
            else:
                pick, exploration, tie_note, drawn = pc, False, "", None
                why = f"pinned by Sovereign policy for {bucket} (p_accept {pc['p_accept']}, cost tier {pc['tier']})"
        else:
            why += f"; pin {pin} ignored: {(excluded or {}).get(pin) or 'not eligible (unhealthy, missing permission/role, or breaker tripped)'}"
    if busy and pick["agent_id"] in busy:   # busy-aware fallback: next-best ELIGIBLE agent with a free slot
        # only among the leaders (same EXPLORE_GAP band as sampling): a busy board never hands work to its bottom;
        # if every leader is busy the job waits for a slot (lanes.SlotWait) instead
        order = [pick] + [c for c in sorted((c for c in near if c in qualified), key=rank)
                          + sorted((c for c in near if c not in qualified), key=rank) if c is not pick]
        if (nxt := next((c for c in order if c["agent_id"] not in busy), None)) is None:
            raise lanes.SlotWait(f"every leader within {EXPLORE_GAP} p_accept of the best is busy")
        kind = "pinned agent" if pin and pick["agent_id"] == pin else "best"
        why = f"{kind} {pick['agent_id']} busy -> chose {nxt['agent_id']} ({_ordinal(order.index(nxt) + 1)}); p_accept {nxt['p_accept']}"
        pick, exploration, tie_note, drawn = nxt, False, "", None
    if pol["cost_weight"] is not None and not pin:
        why += f"; Sovereign cost_weight {pol['cost_weight']}"
    if pick["local"]:
        why += "; warm on this project"
    why += tie_note
    # selection probability of every candidate, for off-policy evaluation later: P(ranked first) over redraws from the
    # same Betas on a stream of their own (the pick and the main rng stream are untouched); any other branch is certain.
    # ponytail: given this ledger state and no busy leader; an overridden pick (pin, busy, decision model, exploration,
    # economic) is recorded as certain, log the override's own odds if one ever randomises.
    for c in cands:
        c["propensity"] = 0.0
    if drawn:
        prng = random.Random(f"{task_id}:propensity")
        for _ in range(PROPENSITY_DRAWS):
            redraw = [{**c, "index": round(round(prng.betavariate(*beta[c["agent_id"]][:2]) * beta[c["agent_id"]][2], 4)
                                           / (c["rel_cost"] * pol["tier_cost_step"] ** (c["tier"] - low)), 4)} for c in drawn]
            next(c for c in drawn if c["agent_id"] == min(redraw, key=rank)["agent_id"])["propensity"] += 1 / PROPENSITY_DRAWS
        for c in drawn:
            c["propensity"] = round(c["propensity"], 4)
    else:
        pick["propensity"] = 1.0
    budget = attempt_budget(conn, pick, tiers, bucket, pol["tier_cost_step"]) if risk != "high" else None
    if budget:
        why += f"; {budget[1]}"
    why += f"; {pick['isolation']} isolation; {len(cands)} eligible" + (f", {len(excluded)} excluded" if excluded else "")

    shadow = None
    if not scoped and economics.shadow_scope(fingerprint, conn):   # recorded only; the pick above is final
        shadow = economics.shadow_pick(conn, cands, fingerprint, pol["cost_weights"], QUALITY_FLOOR, pick["agent_id"])
    # lambda rule over the pool the real ranking chose from; recorded only, revocable, never feeds back into the pick
    lam = imara.shadow_pick(conn, qualified, fingerprint, pick["agent_id"], pol["cost_weights"]) \
        if db.get_config(conn, "router.imara_shadow", True) else None

    decision = {
        "routing_id": db.new_id("rte"), "task_id": task_id, "selected_agent_id": pick["agent_id"],
        "shadow_agent_id": None, "exploration": exploration, "task_fingerprint": fingerprint,
        "candidates": cands, "rationale": f"{pick['agent_id']}: {why}",
        "estimated_total_cost": pick["expected_cost"], "estimated_acceptance_probability": pick["p_accept"],
    }
    validate(decision, "routing-decision")
    conn.execute(
        """INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, shadow_agent_id, exploration, fingerprint,
             candidates, rationale, estimated_total_cost, estimated_acceptance_probability, policy_version, created_at)
           VALUES (?,?,?,?,?,?,?,?,?,?,?,?)""",
        (decision["routing_id"], task_id, pick["agent_id"], None, int(exploration), db.dumps(fingerprint),
         db.dumps(cands + [{"excluded": excluded or {}}] + ([{"econ_shadow": shadow}] if shadow else [])
                  + ([{"imara_shadow": lam}] if lam else [])),
         decision["rationale"], pick["expected_cost"],
         pick["p_accept"], POLICY_VERSION, db.now()),
    )
    conn.commit()
    decision["isolation"] = pick["isolation"]
    decision["budget_s"] = budget[0] if budget else None
    return decision


def leaderboard(conn, bucket: str | None = None) -> list[dict]:
    """Task-specific standings: no global winner exists."""
    rows = conn.execute(
        """SELECT t.bucket, r.agent_id,
                  SUM(CASE WHEN e.counts_for_merit=1 THEN 1 ELSE 0 END) AS samples,
                  SUM(CASE WHEN e.counts_for_merit=1 AND e.passed=1 THEN 1 ELSE 0 END) AS wins,
                  COUNT(DISTINCT r.run_id) AS runs,
                  COUNT(DISTINCT CASE WHEN r.accepted=1 THEN r.run_id END) AS accepted,
                  AVG(json_extract(r.cost, '$.wall_time_s')) AS wall_s,
                  AVG(json_extract(r.cost, '$.total_tokens')) AS tokens
           FROM runs r JOIN tasks t ON t.task_id=r.task_id LEFT JOIN evaluations e ON e.run_id=r.run_id
           WHERE r.ended_at IS NOT NULL AND (? IS NULL OR t.bucket=?)
           GROUP BY t.bucket, r.agent_id""", (bucket, bucket)).fetchall()
    out = []
    for r in rows:
        p0 = prior_for(r["agent_id"], r["bucket"])
        a, b = p0[0] + r["wins"], p0[1] + r["samples"] - r["wins"]
        out.append({"bucket": r["bucket"], "agent_id": r["agent_id"], "p_accept": round(a / (a + b), 3),
                    "verified_samples": r["samples"], "wins": r["wins"], "runs": r["runs"], "accepted": r["accepted"],
                    "mean_wall_s": None if r["wall_s"] is None else round(r["wall_s"], 1),
                    "mean_tokens": None if r["tokens"] is None else int(r["tokens"])})
    return sorted(out, key=lambda x: (x["bucket"], -x["p_accept"], x["mean_wall_s"] or 1e9))


def route_cached(conn, task_id: str, fingerprint: dict, candidate: dict, wf: dict) -> dict:
    """A compiled workflow's agent, still eligible, reused without recomputing the routing."""
    al, be, n = merit(conn, candidate["agent_id"], fingerprint["bucket"])
    decision = {
        "routing_id": db.new_id("rte"), "task_id": task_id, "selected_agent_id": candidate["agent_id"],
        "shadow_agent_id": None, "exploration": False, "task_fingerprint": fingerprint,
        "candidates": [{"agent_id": candidate["agent_id"], "p_accept": round(al / (al + be), 4), "verified_runs": n,
                        "propensity": 1.0}],   # a cache hit is a certain pick
        "rationale": (f"{candidate['agent_id']}: workflow cache hit {wf['signature'][:10]} "
                      f"({wf['successes']} verified successes, similarity {wf['similarity']}); "
                      f"{candidate['isolation']} isolation"),
        "estimated_total_cost": None, "estimated_acceptance_probability": round(al / (al + be), 4),
    }
    validate(decision, "routing-decision")
    conn.execute(
        """INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, fingerprint, candidates,
             rationale, estimated_acceptance_probability, policy_version, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)""",
        (decision["routing_id"], task_id, candidate["agent_id"], 0, db.dumps(fingerprint), db.dumps(decision["candidates"]),
         decision["rationale"], decision["estimated_acceptance_probability"], f"{POLICY_VERSION}+workflow", db.now()))
    conn.commit()
    decision["isolation"] = candidate["isolation"]
    return decision
