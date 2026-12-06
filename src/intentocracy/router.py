"""Economic routing: eligibility first, then contextual merit, then normalized cost.

Merit is contextual: evidence from the same bucket and risk counts fully, the same bucket partially,
other buckets only as a weak prior, and verified outcomes of semantically similar past tasks count
strongly. Heterogeneous cost dimensions are never summed raw: each is min-max normalized within the
candidate set, only dimensions known for every candidate are compared, and they are combined with
explicit versioned weights. Unknown stays unknown.
"""
import random
import statistics

from . import db, economics, lanes, priors, routerpolicy
from .adapters import TELEMETRY
from .mandate import validate

POLICY_VERSION = "router/7"   # /7: busy fallback stays among the leaders (else wait), one merit vote per run; /6: measured speed where AA has none, context-window fit gate; /5: Thompson x AA speed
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
    measured = measured_speeds(conn, bucket)
    cands = []
    for a in candidates:
        m = contextual_merit(conn, a["agent_id"], fingerprint, sim_by_agent.get(a["agent_id"], {}), pol["evidence_weights"],
                             pol["evidence_half_life_days"])
        sp, src = priors.speed(a["agent_id"]), "AA"
        if sp is None and (sp := measured.get(a["agent_id"])) is not None:
            src = "measured"
        cands.append({"agent_id": a["agent_id"], "isolation": a["isolation"], "p_accept": round(m["p"], 4),
                      "sample": round(rng.betavariate(m["a"], m["b"]) * (1 - SPEED_WEIGHT * (1 - (0.5 if sp is None else sp))), 4),
                      "aa_speed": None if sp is None else round(sp, 3), "speed_source": None if sp is None else src,
                      "tier": (a.get("metadata") or {}).get("tier", 2), "coverage": coverage(conn, a["agent_id"]),
                      "verified_runs": m["exact"], "similar_evidence": m["similar"],
                      "local": a["agent_id"] in local,
                      "cost": cost_vector(conn, a["agent_id"], bucket, pol["cost_weights"])})
    scores = economic_scores(cands, pol["cost_weights"])
    for c in cands:
        s = scores[c["agent_id"]]
        c["expected_cost"] = None if s is None else round(s * (pol["locality_discount"] if c["local"] else 1.0), 4)

    top = max(c["p_accept"] for c in cands)
    near = [c for c in cands if c["p_accept"] >= top - EXPLORE_GAP]   # bounded gap: the bottom of the board is never sampled
    if busy and all(c["agent_id"] in busy for c in near):   # decide to wait before any tie-break call or decision row
        pin_id, locked = routerpolicy.pin_for(pol, bucket)
        if not (locked and pin_id not in busy and any(c["agent_id"] == pin_id for c in cands)):
            raise lanes.SlotWait(f"every leader within {EXPLORE_GAP} p_accept of the best is busy")
    # frontier tier is an escalation path, never an exploration target
    easy = risk != "high" and fingerprint.get("complexity", 2) <= 1   # trivial work: the cheapest tier does it (risk defaults to medium without Ollaya)
    cheapest = min(c["tier"] for c in near)
    under = [c for c in near if c["verified_runs"] < MIN_SAMPLES and c["tier"] < FRONTIER_TIER and not c["similar_evidence"]
             and (not easy or c["tier"] <= cheapest)]
    proven = [c for c in cands if any(sim_by_agent.get(c["agent_id"], {}).get(r) for r in c["similar_evidence"])]
    scoped = economics.in_scope(fingerprint, conn)   # in scope, exploration is the bounded cheap-tier kind only
    exploration = (risk == "low" and not scoped and bool(under) and not proven
                   and exploration_share(conn, pol["exploration_window"]) < pol["exploration_rate"])
    qualified = [c for c in near if c["p_accept"] >= QUALITY_FLOOR] or near
    w = pol["cost_weight"]
    if easy and w is None:   # a Sovereign cost_weight already steers the trade-off; without one, take the cheapest tier
        qualified = [c for c in qualified if c["tier"] <= min(q["tier"] for q in qualified)]
    thompson = bool(db.get_config(conn, "router.thompson", True))   # revocable: off = the router/4 cost-first ranking
    if w is None and thompson and risk == "high":   # high risk never explores: best mean merit, then known cost
        rank = lambda c: (-c["p_accept"], c["expected_cost"] if c["expected_cost"] is not None else float("inf"),
                          c["tier"], c["isolation"] != "native", c["agent_id"])
    elif w is None and thompson:   # unknown cost is not a handicap here (cost-first ranked it last, freezing the incumbent)
        rank = lambda c: (-c["sample"], -c["p_accept"], c["tier"], c["isolation"] != "native", c["agent_id"])
    elif w is None:
        rank = lambda c: (c["expected_cost"] if c["expected_cost"] is not None else float("inf"),
                          -c["p_accept"], c["tier"], c["isolation"] != "native", c["agent_id"])
    else:   # Sovereign blend: w * normalized expected cost (unknown = worst) + (1-w) * (1 - p_accept)
        known = [c["expected_cost"] for c in qualified if c["expected_cost"] is not None]
        lo, hi = (min(known), max(known)) if known else (0.0, 0.0)
        norm = lambda c: 1.0 if c["expected_cost"] is None else ((c["expected_cost"] - lo) / (hi - lo) if hi > lo else 0.0)
        rank = lambda c: (w * norm(c) + (1 - w) * (1 - c["p_accept"]), c["tier"], c["isolation"] != "native", c["agent_id"])
    econ = _economic(conn, near, proven, fingerprint, pol) if scoped else None
    tie_note = ""
    if econ:
        pick, why, exploration = econ
    elif exploration:
        # coverage debt first: the agent with the least evidence anywhere gets the opportunity
        pick = min(under, key=lambda c: (c["verified_runs"], c["coverage"], c["tier"], c["isolation"] != "native",
                                         c["agent_id"]))
        why = f"exploration: {pick['verified_runs']} verified {bucket} runs < {MIN_SAMPLES} on low-risk work"
    else:
        # a semantically similar task this agent already passed under verification is exploited, not re-sampled
        pick = min([c for c in qualified if c in proven] or qualified, key=rank)
        swap = tiebreak and tiebreak(qualified, pick, {a["agent_id"]: a for a in candidates})
        if swap and swap != pick["agent_id"]:        # the decision model's choice (agentrouter: pool or tied scope)
            swap_from = pick["agent_id"]
            pick = next(c for c in qualified if c["agent_id"] == swap)
            tie_note = f"; decision model chose it over the ranker's {swap_from}"
        basis = (f"Sovereign cost blend, expected cost {pick['expected_cost']}" if w is not None
                 else f"cost-first (Thompson off), expected cost {pick['expected_cost']}" if not thompson
                 else "high risk: best mean merit, no sampling" if risk == "high"
                 else f"Thompson draw {pick['sample']} best of {len(qualified)} qualified"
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
                pick, exploration, tie_note = pc, False, ""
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
        pick, exploration, tie_note = nxt, False, ""
    if pol["cost_weight"] is not None and not pin:
        why += f"; Sovereign cost_weight {pol['cost_weight']}"
    if pick["local"]:
        why += "; warm on this project"
    why += tie_note
    why += f"; {pick['isolation']} isolation; {len(cands)} eligible" + (f", {len(excluded)} excluded" if excluded else "")

    shadow = None
    if not scoped and economics.shadow_scope(fingerprint, conn):   # recorded only; the pick above is final
        shadow = economics.shadow_pick(conn, cands, fingerprint, pol["cost_weights"], QUALITY_FLOOR, pick["agent_id"])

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
         db.dumps(cands + [{"excluded": excluded or {}}] + ([{"econ_shadow": shadow}] if shadow else [])),
         decision["rationale"], pick["expected_cost"],
         pick["p_accept"], POLICY_VERSION, db.now()),
    )
    conn.commit()
    decision["isolation"] = pick["isolation"]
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
        "candidates": [{"agent_id": candidate["agent_id"], "p_accept": round(al / (al + be), 4), "verified_runs": n}],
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
