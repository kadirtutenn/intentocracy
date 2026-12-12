"""Expected cost of reaching an ACCEPTED outcome, estimated per context from this ledger's own verified runs.

Context ladder (narrowest sufficiently supported level wins, broader only when necessary, never other buckets):
    agent x bucket x risk x size  ->  agent x bucket x risk  ->  agent x bucket
Each estimate carries its evidence count `n`, a probability interval and a `sparse` flag. Cost is KNOWN only when at
least MIN_N attempts at that level reported usage/2 components; otherwise it is None and nothing is imputed (unknown
stays unknown), so a candidate with no cost evidence is never ranked as cheap or as free.

    expected_cost = cost_per_attempt / p_accept        (geometric: a flaky cheap executor is expensive per accepted result)

cost_per_attempt is in fresh-input-token equivalents with the router's explicit weights; cache reads are weighted as
cache traffic, never as fresh input, and runtimes whose cache semantics are unverified (agy) contribute no cache term.
No dollar price is ever invented: money is not part of the estimate."""
from . import db

MIN_N = 3
CACHE_TRUSTED = {"claude", "codex", "opencode"}   # cache_read measured as separate from fresh input (LESSONS: usage/2)
EXCLUDED_FAILURES = ("ENVIRONMENT",)               # provider trouble and crashes are not the executor's economics
UNECONOMIC_FACTOR = 1.5                            # a candidate whose realized cost exceeds the incumbent's by this is dropped


def size(fp: dict) -> str:
    c = fp.get("complexity") or 1
    return "S" if c <= 2 else "M" if c == 3 else "L"


def in_scope(fp: dict, conn=None) -> bool:
    """Economic routing applies only to low-risk, S-sized implementation work (and only while not revoked)."""
    on = db.get_config(conn, "router.economic", True) if conn is not None else True
    return bool(on) and fp.get("risk") == "low" and size(fp) == "S" and bool(fp.get("mutates"))


def shadow_scope(fp: dict, conn=None) -> bool:
    """M-size shadow: medium-risk mutating work, any predicted size (the classifier's complexity carries no signal:
    evals/sizing). Recorded beside the real decision and never applied; the realized diff is the size label."""
    on = db.get_config(conn, "router.economic_shadow", True) if conn is not None else True
    return bool(on) and fp.get("risk") == "medium" and bool(fp.get("mutates"))


def shadow_pick(conn, cands: list[dict], fp: dict, weights: dict, quality_floor: float, actual: str) -> dict:
    """What `_economic` would pick (no exploration) over the same eligible candidates, without touching them."""
    ests = {c["agent_id"]: estimate(conn, c["agent_id"], fp, weights) for c in cands}
    qualified = [c for c in cands if c["p_accept"] >= quality_floor] or cands
    known = sorted((c for c in qualified if ests[c["agent_id"]]["expected_cost"] is not None),
                   key=lambda c: (ests[c["agent_id"]]["expected_cost"], -c["p_accept"], c["tier"], c["agent_id"]))
    if not known:
        return {"pick": None, "agrees": None, "reason": "no candidate has cost evidence"}
    e = ests[known[0]["agent_id"]]
    return {"pick": e["agent_id"], "agrees": e["agent_id"] == actual, "expected_cost": e["expected_cost"], "p": e["p"],
            "n": e["n"], "level": e["level"], "actual_expected_cost": ests[actual]["expected_cost"]}


def recorded(conn, key: str):
    """(decision, shadow) for every decision that recorded `key`, oldest first, with the routed run's verdict."""
    for r in conn.execute("""SELECT d.task_id, d.selected_agent_id, d.candidates, d.created_at,
                                    (SELECT accepted FROM runs x WHERE x.task_id=d.task_id AND x.mode='primary'
                                       AND x.ended_at IS NOT NULL ORDER BY x.started_at DESC LIMIT 1) AS accepted
                             FROM routing_decisions d WHERE d.candidates LIKE ? ORDER BY d.created_at""", (f"%{key}%",)):
        if (sh := next((c[key] for c in db.loads(r["candidates"]) if key in c), None)):
            yield {"task_id": r["task_id"], "routed": r["selected_agent_id"], "accepted": r["accepted"]}, sh


SHADOW_MIN_COMPARABLE = 20   # necessary, not sufficient, before anyone considers enforcing M-size economic routing


def shadow_report(conn) -> dict:
    """Shadow picks vs what was routed and realized. Counterfactual outcomes are unobserved by construction: only the
    routed agent ran, so a disagreement shows where a decision would change, not that it would have been better."""
    rows = [{**r, **sh} for r, sh in recorded(conn, "econ_shadow")]
    comparable = [x for x in rows if x["agrees"] is not None]
    dis = [x for x in comparable if not x["agrees"]]
    return {"decisions": len(rows), "comparable": len(comparable), "agree": len(comparable) - len(dis),
            "disagree": len(dis), "no_cost_evidence": len(rows) - len(comparable),
            "routed_accepted_on_disagreement": sum(1 for x in dis if x["accepted"] == 1),
            "disagreements": [{k: x[k] for k in ("task_id", "routed", "pick", "expected_cost", "actual_expected_cost", "accepted")}
                              for x in dis[-20:]],
            "enforce_ready": False,   # a Human Authority Gate (ADR-013), never derived from a threshold
            "min_comparable": SHADOW_MIN_COMPARABLE}


def _attempt_cost(cost: dict, adapter: str, weights: dict) -> float | None:
    f, o, c = cost.get("input_fresh_tokens"), cost.get("output_tokens"), cost.get("cache_read_tokens")
    if f is None or o is None:
        return None
    cache = c if (adapter in CACHE_TRUSTED and c is not None) else 0
    written = cost.get("cache_write_tokens") or 0   # input processed uncached and stored: fresh input, not free (claude: ~8k per run)
    return weights["input_fresh_tokens"] * (f + written) + weights["output_tokens"] * o + weights["cache_read_tokens"] * cache


def _rows(conn, agent_id: str | None) -> list[dict]:   # None: every agent
    return [dict(r) for r in conn.execute(
        """SELECT r.agent_id, r.accepted, r.cost, r.failure_type, t.bucket, json_extract(t.fingerprint,'$.risk') AS risk,
                  json_extract(t.fingerprint,'$.complexity') AS cx
           FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE coalesce(?, r.agent_id)=r.agent_id AND r.mode='primary' AND r.ended_at IS NOT NULL AND r.accepted IS NOT NULL
             AND coalesce(json_extract(r.metadata,'$.role'),'') != 'planner'
             AND coalesce(json_extract(r.metadata,'$.budget_cut'),0) = 0""", (agent_id,))]   # the router ended a cut run: censored, not an attempt that failed


def estimate(conn, agent_id: str, fp: dict, weights: dict) -> dict:
    adapter = agent_id.split(":")[0]
    rows = [r for r in _rows(conn, agent_id) if r["failure_type"] not in EXCLUDED_FAILURES]
    sz = size(fp)
    levels = [("bucket+risk+size", lambda r: r["bucket"] == fp["bucket"] and r["risk"] == fp["risk"] and size({"complexity": r["cx"]}) == sz),
              ("bucket+risk", lambda r: r["bucket"] == fp["bucket"] and r["risk"] == fp["risk"]),
              ("bucket", lambda r: r["bucket"] == fp["bucket"])]
    chosen = ("none", [])
    for name, pred in levels:
        sel = [r for r in rows if pred(r)]
        if len(sel) >= MIN_N:
            chosen = (name, sel)
            break
        if len(sel) > len(chosen[1]):
            chosen = (name, sel)            # nothing sufficiently supported: keep the best-supported level, flagged sparse
    level, sel = chosen
    n, wins = len(sel), sum(r["accepted"] for r in sel)
    a, b = 1.0 + wins, 1.0 + n - wins       # uniform prior: sparse evidence stays wide
    p = a / (a + b)
    sd = (a * b / ((a + b) ** 2 * (a + b + 1))) ** 0.5
    costs = [c for r in sel if (c := _attempt_cost(db.loads(r["cost"]) or {}, adapter, weights)) is not None]
    walls = [w for r in sel if (w := (db.loads(r["cost"]) or {}).get("wall_time_s")) is not None]
    ver = [v for r in sel if (v := (db.loads(r["cost"]) or {}).get("verification_cost_s")) is not None]
    known = len(costs) >= MIN_N
    per_attempt = sum(costs) / len(costs) if known else None
    return {"agent_id": agent_id, "level": level, "n": n, "wins": wins, "n_cost": len(costs), "sparse": n < MIN_N,
            "p": round(p, 4), "p_lo": round(max(0.0, p - 1.28 * sd), 4), "p_hi": round(min(1.0, p + 1.28 * sd), 4),
            "expected_attempts": round(1 / p, 2), "cost_per_attempt": None if per_attempt is None else round(per_attempt),
            "expected_cost": None if per_attempt is None else round(per_attempt / p),
            "latency_s": round(sum(walls) / len(walls), 1) if len(walls) >= MIN_N else None,
            "verification_s": round(sum(ver) / len(ver), 2) if len(ver) >= MIN_N else None}


def uneconomic(est: dict, incumbent: dict | None) -> str | None:
    """Stop rule for exploration: repeated evidence that this candidate is not worth another attempt."""
    if est["n"] >= 2 and est["wins"] == 0 and est["level"] != "none":
        return f"{est['wins']}/{est['n']} accepted"
    if incumbent and incumbent["expected_cost"] and est["expected_cost"] and est["expected_cost"] > UNECONOMIC_FACTOR * incumbent["expected_cost"]:
        return f"expected cost {est['expected_cost']} > {UNECONOMIC_FACTOR}x incumbent {incumbent['expected_cost']}"
    return None


MIN_PAIRED_KEYS = 20   # below this a baseline comparison is reported as descriptive only


def baseline_report(conn) -> dict:
    """Static selection vs evidence-driven selection on PAIRED observations: a key (benchmark id, else task) that >=2
    agents ran with a verified verdict. `static:<agent>` always uses that agent (keys it did not run are not scored);
    `evidence` replays the ledger in time order and, per key, picks the agent with the lowest expected cost per accepted
    outcome estimated from runs that finished BEFORE the key (no look-ahead; unknown cost is not ranked). Outcomes of
    the unchosen agents are never imputed. Reports cost per accepted outcome, never a significance claim."""
    rows = [dict(r) for r in conn.execute(
        """SELECT r.agent_id, r.accepted, r.started_at, r.cost, r.failure_type,
                  coalesce(json_extract(r.metadata,'$.benchmark'), r.task_id) AS k
           FROM runs r WHERE r.mode IN ('primary','replay','shadow') AND r.ended_at IS NOT NULL AND r.accepted IS NOT NULL
             AND coalesce(json_extract(r.metadata,'$.role'),'') != 'planner' ORDER BY r.started_at""")]
    rows = [r for r in rows if r["failure_type"] not in EXCLUDED_FAILURES]
    by_key: dict[str, list[dict]] = {}
    for r in rows:
        r["tok"] = (db.loads(r["cost"]) or {}).get("total_tokens")
        by_key.setdefault(r["k"], []).append(r)
    paired = {k: v for k, v in by_key.items() if len({x["agent_id"] for x in v}) >= 2}

    def tally(picks):   # picks: list of run rows chosen by a policy
        acc = [p for p in picks if p["accepted"]]
        toks = [p["tok"] for p in picks if p["tok"] is not None]
        return {"keys": len(picks), "accepted": len(acc),
                "tokens_per_accepted": round(sum(toks) / len(acc)) if acc and len(toks) == len(picks) else None}

    agents = sorted({r["agent_id"] for v in paired.values() for r in v})
    static = {a: tally([min((r for r in v if r["agent_id"] == a), key=lambda r: r["started_at"])
                        for v in paired.values() if any(r["agent_id"] == a for r in v)]) for a in agents}
    chosen, no_evidence = [], 0
    for k, v in sorted(paired.items(), key=lambda kv: min(r["started_at"] for r in kv[1])):
        t0 = min(r["started_at"] for r in v)
        best = None
        for a in {r["agent_id"] for r in v}:
            prior = [r for r in rows if r["agent_id"] == a and r["started_at"] < t0 and r["tok"] is not None]
            if len(prior) < MIN_N:
                continue
            p = (1 + sum(r["accepted"] for r in prior)) / (2 + len(prior))
            cost = sum(r["tok"] for r in prior) / len(prior) / p
            if best is None or (cost, a) < best[:2]:
                best = (cost, a)
        if best is None:
            no_evidence += 1
        else:
            chosen.append(min((r for r in v if r["agent_id"] == best[1]), key=lambda r: r["started_at"]))
    return {"paired_keys": len(paired), "agents": len(agents), "static": static,
            "evidence": {**tally(chosen), "no_evidence_keys": no_evidence},
            "descriptive_only": len(paired) < MIN_PAIRED_KEYS, "min_paired_keys": MIN_PAIRED_KEYS}
