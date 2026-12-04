"""Sovereign-editable routing policy + the router's mechanism catalogue (GET /router/overview, POST /router/policy).

Stored as one versioned config key (`router.operator_policy` in config_versions, like night.enabled / plane.mode.*), so every
change is reversible and also an event. The policy can only STEER choices among agents that already passed the
constitutional, permission, health and breaker gates; it never widens eligibility."""
from . import db, ollaya, registry

KEY = "router.operator_policy"
DEFAULTS = {"pinned": {}, "excluded_agents": [], "exploration_rate": None, "cost_weight": None,   # None = built-in constant
            "category_exclusions": {}, "category_pins": {}, "locked_pins": []}
PIN_GAP = 0.15   # a (soft) pin whose p_accept trails the best eligible candidate by more than this is stale and ignored
# The one task type -> broad category table. Order is display order.
CATEGORIES = {
    "coding": ("Coding", ["code_repo_change", "code_small_edit", "debugging", "testing", "devops", "code_review", "implementation"]),
    "architecture": ("Architecture", ["architecture", "planning"]),
    "research": ("Research", ["research", "extraction", "data_analysis"]),
    "writing": ("Writing", ["writing"]),
    "security": ("Security", ["authorized_reverse_engineering"]),
    "reasoning": ("Intelligence / reasoning", ["other", "verification"]),
}
FAMILIES = {"claude": "Claude", "codex": "Codex", "opencode": "OpenCode", "agy": "Antigravity"}


class NoEligible(Exception):
    """Policy removed every candidate; carries the human reason."""


def category_of(bucket: str) -> str:
    return next((c for c, (_, tt) in CATEGORIES.items() if bucket in tt), "reasoning")


def family_of(agent_id: str) -> str:
    return agent_id.split(":", 1)[0]


def _check_cat(name, v):
    if not isinstance(v, dict):
        raise ValueError(f"{name} must be an object {{category: ...}}")
    if (bad := [c for c in v if c not in CATEGORIES]):
        raise ValueError(f"unknown category {bad}; known: {sorted(CATEGORIES)}")
RANGES = {"exploration_rate": (0.0, 0.5), "cost_weight": (0.0, 1.0)}


def get(conn) -> dict:
    return {**DEFAULTS, **(db.get_config(conn, KEY) or {})}


def validate(conn, body: dict) -> dict:
    """Returns the normalized subset to merge; raises ValueError with a clear message."""
    unknown = set(body) - set(DEFAULTS)
    if unknown:
        raise ValueError(f"unknown field(s): {sorted(unknown)}; allowed: {sorted(DEFAULTS)}")
    agents = {a["agent_id"] for a in registry.all_agents(conn)}
    out = {}
    if "pinned" in body:
        p = body["pinned"]
        if not isinstance(p, dict):
            raise ValueError("pinned must be an object {bucket: agent_id}")
        for b, a in p.items():
            if b not in ollaya.BUCKETS:
                raise ValueError(f"unknown bucket {b!r}; known: {sorted(ollaya.BUCKETS)}")
            if a not in agents:
                raise ValueError(f"unknown agent {a!r} pinned for bucket {b!r}")
        out["pinned"] = dict(p)
    if "excluded_agents" in body:
        e = body["excluded_agents"]
        if not isinstance(e, list) or not all(isinstance(x, str) for x in e):
            raise ValueError("excluded_agents must be a list of agent ids")
        if (bad := [x for x in e if x not in agents]):
            raise ValueError(f"unknown agent(s) in excluded_agents: {bad}")
        out["excluded_agents"] = sorted(set(e))
    if "category_exclusions" in body:
        ce = body["category_exclusions"]
        _check_cat("category_exclusions", ce)
        norm = {}
        for c, v in ce.items():
            if not isinstance(v, dict) or set(v) - {"families", "agents"}:
                raise ValueError(f"category_exclusions[{c!r}] must be {{families: [...], agents: [...]}}")
            fam, ag = v.get("families") or [], v.get("agents") or []
            if not all(isinstance(x, str) for x in fam + ag):
                raise ValueError(f"category_exclusions[{c!r}]: families/agents must be lists of strings")
            if (bad := [f for f in fam if f not in FAMILIES]):
                raise ValueError(f"unknown family {bad}; known: {sorted(FAMILIES)}")
            if (bad := [x for x in ag if x not in agents]):
                raise ValueError(f"unknown agent(s) in category_exclusions[{c!r}]: {bad}")
            if fam or ag:
                norm[c] = {"families": sorted(set(fam)), "agents": sorted(set(ag))}
        out["category_exclusions"] = norm
    if "category_pins" in body:
        cp = body["category_pins"]
        _check_cat("category_pins", cp)
        for c, a in cp.items():
            if a not in agents:
                raise ValueError(f"unknown agent {a!r} pinned for category {c!r}")
        out["category_pins"] = dict(cp)
    if "locked_pins" in body:
        lp = body["locked_pins"]
        if not isinstance(lp, list) or (bad := [x for x in lp if x not in ollaya.BUCKETS and x not in CATEGORIES]):
            raise ValueError("locked_pins must be a list of bucket or category ids (a locked pin is used even when its merit is low)")
        out["locked_pins"] = sorted(set(lp))
    for k, (lo, hi) in RANGES.items():
        if k in body:
            v = body[k]
            if v is not None and (isinstance(v, bool) or not isinstance(v, (int, float)) or not lo <= v <= hi):
                raise ValueError(f"{k} must be a number in [{lo}, {hi}] or null")
            out[k] = v
    return out


def set_policy(conn, body: dict) -> dict:
    change = validate(conn, body)
    before = get(conn)
    after = {**before, **change}
    db.set_config(conn, KEY, after, reason="set by the Sovereign")
    db.record_event(conn, "router.policy_changed", {"before": before, "after": after})
    return after


def apply(conn, pol: dict) -> dict:
    """Router weights with the operator's overrides; also returns the pins for route()."""
    op = get(conn)
    out = {**pol, "pinned": op["pinned"], "category_pins": op["category_pins"], "locked_pins": op["locked_pins"]}
    if op["exploration_rate"] is not None:
        out["exploration_rate"] = out["econ_exploration_rate"] = op["exploration_rate"]
    out["cost_weight"] = op["cost_weight"]
    return out


def drop_excluded(conn, candidates: list[dict], excluded: dict) -> list[dict]:
    """Operator exclusions, applied after the safety gates (they can only remove candidates)."""
    ex = set(get(conn)["excluded_agents"])
    for c in candidates:
        if c["agent_id"] in ex:
            excluded[c["agent_id"]] = "excluded by Sovereign routing policy"
    return [c for c in candidates if c["agent_id"] not in ex]


def category_filter(conn, bucket: str, candidates: list[dict], excluded: dict | None = None) -> list[dict]:
    """Hard filter, before any scoring: per-category family/agent exclusions. Raises NoEligible with the reason if nothing is left."""
    cat = category_of(bucket)
    ce = get(conn)["category_exclusions"].get(cat) or {}
    fam, ag = set(ce.get("families", [])), set(ce.get("agents", []))
    keep = []
    for c in candidates:
        if c["agent_id"] in ag or family_of(c["agent_id"]) in fam:
            if excluded is not None:
                excluded[c["agent_id"]] = f"excluded for {cat} tasks by Sovereign category policy"
        else:
            keep.append(c)
    if candidates and not keep:
        raise NoEligible(f"every eligible agent is excluded for {cat} tasks by the Sovereign category policy "
                         f"(families {sorted(fam)}, agents {sorted(ag)}); edit via POST /router/policy category_exclusions")
    return keep


def pin_for(op: dict, bucket: str) -> tuple[str | None, bool]:
    """(pinned agent, locked) for a task type: the bucket pin wins over its category pin."""
    cat = category_of(bucket)
    if (a := op["pinned"].get(bucket)):
        return a, bucket in op["locked_pins"]
    if (a := op["category_pins"].get(cat)):
        return a, cat in op["locked_pins"]
    return None, False


def pin_status(conn) -> list[dict]:
    """Every pin with its health and merit gap, so a stale or unhealthy pin is visible instead of silently used."""
    from . import router
    op, board = get(conn), {}
    for r in router.leaderboard(conn):
        board.setdefault(r["bucket"], {})[r["agent_id"]] = r["p_accept"]
    health = {a["agent_id"]: a["status"] for a in registry.all_agents(conn)}
    out = []
    pins = [("bucket", b, a, b) for b, a in op["pinned"].items()] + [("category", c, a, None) for c, a in op["category_pins"].items()]
    for scope, key, agent, bucket in pins:
        bs = [bucket] if bucket else CATEGORIES[key][1]
        rows = {b: board.get(b, {}) for b in bs}
        best = max((max(r.values()) for r in rows.values() if r), default=None)
        mine = max((r[agent] for r in rows.values() if agent in r), default=None)
        locked = key in op["locked_pins"]
        if health.get(agent) != "healthy":
            state, why = "unhealthy", f"pinned agent is {health.get(agent, 'unknown')}; the router falls back"
        elif agent in op["excluded_agents"]:
            state, why = "excluded", "pinned agent is also in excluded_agents"
        elif not locked and best is not None and mine is not None and mine < best - PIN_GAP:
            state, why = "stale", f"p_accept {mine} trails the best {best} by more than {PIN_GAP}; ignored unless locked"
        else:
            state, why = "ok", None
        out.append({"scope": scope, "key": key, "agent_id": agent, "state": state, "detail": why, "locked": locked,
                    "p_accept": mine, "best_p_accept": best})
    return out


def categories(conn) -> dict:
    op, agents = get(conn), registry.all_agents(conn)
    fams = [{"id": f, "label": lbl, "agents": sum(family_of(a["agent_id"]) == f for a in agents),
             "healthy": sum(family_of(a["agent_id"]) == f and a["status"] == "healthy" for a in agents)} for f, lbl in FAMILIES.items()]
    cats = [{"id": c, "label": lbl, "task_types": list(tt),
             "exclude": {"families": [], "agents": [], **op["category_exclusions"].get(c, {})},
             "pin": op["category_pins"].get(c), "locked": c in op["locked_pins"]} for c, (lbl, tt) in CATEGORIES.items()]
    return {"categories": cats, "families": fams}


def overview(conn) -> dict:
    from . import economics, plane
    on = lambda key: bool(db.get_config(conn, key, True))
    m = lambda i, n, k, mod, d, ins, outs, en=True, ed=False: {
        "id": i, "name": n, "kind": k, "module": mod, "description": d, "inputs": ins, "outputs": outs, "enabled": en, "editable": ed}
    mechs = [
        m("classify", "Classification", "classifier", "classify.py",
          "Deterministic EN+TR rules set the risk floor and bucket; Ollaya only fills in above a confidence threshold, else conservative medium.",
          ["intent text"], ["bucket", "risk", "complexity"]),
        m("gates", "Authority gates", "safety gate", "gates.py / security.py",
          "Risk approval, write authority, privileged-capability grants and spend budget. Never bypassable by routing policy.",
          ["risk", "capabilities", "grants"], ["allow | block"]),
        m("eligibility", "Eligibility filters", "filter", "router.py / registry.py / breakers.py",
          "Only healthy agents with a closed circuit that can enforce the needed mode (read/write, role, unfiltered lane) survive; identical-failure breakers drop agents per mandate.",
          ["agents", "risk", "write"], ["eligible agents", "exclusion reasons"]),
        m("exclusions", "Operator exclusions", "filter", "routerpolicy.py",
          "Agents the Sovereign excluded are removed after the safety gates.", ["excluded_agents"], ["eligible agents"], True, True),
        m("pin", "Bucket pin", "override", "router.py",
          "A pinned agent wins its bucket only if it is still eligible; otherwise the router falls back and records why.",
          ["pinned", "eligible agents"], ["selected agent"], True, True),
        m("merit", "Merit (Beta scoring)", "scorer", "router.py / priors.py",
          "Partially pooled Beta evidence of verified outcomes per bucket and risk, similar tasks weighted up, with family and external benchmark priors for unmeasured agents.",
          ["verified evaluations", "similar outcomes", "priors"], ["p_accept"]),
        m("cost", "Cost tier and expected cost", "scorer", "router.py / economics.py",
          "Min-max normalized cost dimensions (known-for-all only) divided by p_accept give expected cost per accepted outcome; ties fall to cost tier.",
          ["cost vectors", "p_accept"], ["expected_cost"], True, True),
        m("exploration", "Exploration", "explorer", "router.py",
          "Low-risk work may go to an under-measured non-frontier agent while the recent exploration share is below the rate.",
          ["verified runs", "exploration share"], ["exploration pick"], True, True),
        m("economic", "Economic routing (S work)", "scorer", "economics.py",
          "Low-risk small implementation work is routed on expected cost per accepted outcome with bounded cheap-tier exploration.",
          ["cost evidence"], ["pick"], on("router.economic")),
        m("agentrouter", "Agent decision model", "decision model", "agentrouter.py",
          "Ollaya chooses the agent from the qualified pool, seeing each candidate's measured evidence; a 20% holdout keeps "
          "the Thompson ranker as the control arm so the gap is measured. Shadow records, enforce applies.",
          ["qualified candidates", "measured evidence"], ["agent"], plane.mode(conn, "agent_router") != "off"),
        m("execrouter", "Execution effort", "escalation", "execrouter.py",
          "Chooses reasoning effort per attempt and escalates after failed verification, with a holdout control arm.",
          ["complexity", "failure nature"], ["effort"]),
        m("skillrouter", "Skill selection", "selector", "skillrouter.py",
          "Shortlists skills by retrieval and verified evidence, optionally judged by Ollaya.", ["intent text", "bucket"], ["skills"],
          plane.mode(conn, "skill_router") != "off"),
        m("champions", "Champions and shadow", "evidence", "champions.py",
          "Tracks the champion per bucket and queues shadow challengers on medium-risk work; evidence only, never changes the pick.",
          ["verified outcomes"], ["champion", "shadow agent"]),
        m("shadow_econ", "Economic shadow (M work)", "evidence", "economics.py",
          "Records what economic routing would have picked on medium-risk work; never applied (ADR-013).",
          ["cost evidence"], ["econ_shadow"], on("router.economic_shadow")),
        m("acceptance_router", "Acceptance authority", "router", "acceptrouter.py",
          "For results the evidence left open: auto, independent reviewer or the Sovereign, by expected cost plus the loss of "
          "a wrong acceptance. Auto-accept needs a threshold certified on a random audit sample (>= 5%, a gate rule).",
          ["verified merit", "audited verdicts", "review cost"], ["authority", "audit draw"],
          plane.mode(conn, "acceptance_router") != "off"),
        m("verification", "Verification gate", "safety gate", "verify.py",
          "Deterministic checks decide acceptance; only verified outcomes count for merit.", ["checks", "worker result"], ["accepted", "merit evidence"]),
    ]
    pol = get(conn)
    return {"mechanisms": mechs, "policy": pol, "buckets": sorted(ollaya.BUCKETS), **categories(conn),
            "pins": {"count": len(pol["pinned"]) + len(pol["category_pins"]), "bucket_pins": len(pol["pinned"]),
                     "category_pins": len(pol["category_pins"]), "task_types": len(ollaya.BUCKETS), "status": pin_status(conn)},
            "agents": sorted(a["agent_id"] for a in registry.all_agents(conn))}
