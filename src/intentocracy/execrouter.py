"""Adaptive Execution Router: reasoning-effort selection and attempt-level escalation / de-escalation.

Mechanism rebuilt from jev-opus (WXK-AI/jev-opus, MIT) and cross-checked against the cost evidence published by
codex-jev-router (suenot, MIT): effort is re-decided as evidence arrives — a failing check raises it relative to what
was already tried on that failure, environment blockers hold it, lowering needs positive evidence — and routing is only
worth keeping if it lowers COST PER ACCEPTED OUTCOME against a fixed strong-executor baseline (their audit found
model-routing that lost to one strong agent). So here: every decision is versioned, recorded with its arm, a holdout
share keeps the control policy alive even when enforced, and `metrics.py` reports the comparison.

Intentocracy runs one-shot workers, so a "step" is an attempt: the Steward's autonomous retry after a failed
verification is where escalation happens. Thresholds, the bucket map and the effort ceilings are our own; the only
Ollaya call is a failure-nature triage for failures the deterministic patterns cannot classify.
"""
import hashlib
import re

from . import db, plane
from .plane import Preset, choice

EFFORTS = ("low", "medium", "high", "xhigh", "max")
SUPPORTED = {"claude": EFFORTS, "codex": EFFORTS[:4]}   # opencode / agy expose no effort control: runtime default
POLICY_VERSION = "effort/1"
DEFAULT_BOUNDS = {"min": "low", "max": "high"}          # xhigh / max only when the Sovereign raises the ceiling
DEFAULT_CONFIG = {"bounds": DEFAULT_BOUNDS, "holdout_pct": 20, "min_samples": 5, "quality_floor": 0.7}

# complexity (Ollaya task-router score 0..3) -> starting effort; buckets cap or floor it
BASE = {0: "low", 1: "low", 2: "medium", 3: "high"}
CAP = {"research": "medium", "extraction": "medium", "other": "medium", "code_small_edit": "high"}
FLOOR = {"debugging": "medium", "architecture": "medium", "planning": "medium", "authorized_reverse_engineering": "medium",
         "code_repo_change": "medium"}

FAILURE_KIND = Preset("failure-nature", "1", {"nature": choice(
    "What kind of problem does this failing check output show?",
    {"environment": "missing tool, network, permission, credential or service problem unrelated to the code",
     "logic_bug": "the code behaves wrongly: assertion mismatch, wrong result, exception from the code under test",
     "build_error": "the project does not compile, type-check or import",
     "flaky_or_timing": "nondeterministic, timing or ordering related failure",
     "missing_context": "the agent evidently lacked information about the project or the requirement"})})
plane.register(FAILURE_KIND)

# deterministic classification of failure text, conservative: a real code failure is never called environmental
# (patterns follow the categories used by jev-opus; written fresh for Python and for the runners Intentocracy sees)
ENVIRONMENT = [re.compile(p, re.I) for p in (
    r"\bE(?:NOTFOUND|CONNREFUSED|CONNRESET|TIMEDOUT|AI_AGAIN|HOSTUNREACH|NETUNREACH)\b",
    r"could not resolve host|temporary failure in name resolution|connection (?:refused|reset|timed out)|no route to host",
    r"\b(?:EACCES|EPERM)\b|permission denied|operation not permitted",
    r"command not found|is not recognized as|no such command|missing binary",
    r"invalid (?:api[ _-]?key|access token|credentials?)|authentication (?:failed|error)|credentials? (?:missing|expired)",
    r"rate limit(?:ed)?|too many requests|service unavailable|bad gateway|quota")]
BUILD = [re.compile(p, re.I) for p in (r"\bSyntaxError\b", r"\bModuleNotFoundError\b|\bImportError\b", r"error TS\d{4,}",
                                       r"^error(?:\[E\d+\])?: ", r"cannot find symbol|undefined reference|compilation failed")]
FLAKY = [re.compile(p, re.I) for p in (r"\btimed? ?out\b", r"flaky|intermittent|race condition", r"passed on rerun")]


def failure_kind(tail: str | None) -> str:
    """'environment' | 'build_error' | 'flaky_or_timing' | 'logic_bug' | 'unknown' from the failure text alone."""
    t = tail or ""
    if any(p.search(t) for p in ENVIRONMENT):
        return "environment"
    if any(p.search(t) for p in BUILD):
        return "build_error"
    if any(p.search(t) for p in FLAKY):
        return "flaky_or_timing"
    if re.search(r"AssertionError|assert |FAILED|\d+ failed|Expected|expected .* (?:got|but)", t):
        return "logic_bug"
    return "unknown"


def rank(e: str) -> int:
    return EFFORTS.index(e)


def config(conn) -> dict:
    return {**DEFAULT_CONFIG, **(db.get_config(conn, "execrouter.config") or {})}


def supported(agent: dict) -> tuple:
    return SUPPORTED.get(agent.get("adapter"), ())


def clamp(effort: str, agent: dict, bounds: dict) -> str | None:
    """Within the Sovereign's bounds and what this runtime can actually be told. None = runtime default (no control)."""
    sup = supported(agent)
    if not sup:
        return None
    lo, hi = sorted((rank(bounds["min"]), rank(bounds["max"])))
    r = min(max(rank(effort), lo), hi)
    r = min(r, rank(sup[-1]))
    return EFFORTS[r]


def initial(fp: dict) -> tuple[str, list[str]]:
    """Starting effort from the task's own evidence: difficulty, bucket, stakes."""
    comp = max(0, min(3, int(fp.get("complexity") or 0)))
    r = rank(BASE[comp])
    why = [f"complexity {comp} -> {EFFORTS[r]}"]
    bucket = fp.get("bucket")
    if bucket in CAP and r > rank(CAP[bucket]):
        r = rank(CAP[bucket])
        why.append(f"{bucket} capped at {CAP[bucket]}")
    if bucket in FLOOR and comp >= 1 and r < rank(FLOOR[bucket]):
        r = rank(FLOOR[bucket])
        why.append(f"{bucket} floor {FLOOR[bucket]}")
    if fp.get("risk") in ("high", "critical"):
        r = max(r + 1, rank("medium"))
        why.append(f"{fp['risk']} risk -> +1")
    return EFFORTS[min(r, rank("xhigh"))], why


def escalate(history: list[dict], base: str, current: str | None, *, kinds: list[str] | None = None) -> dict:
    """Effort for the next attempt. `history` = this mission's failed attempts (orchestrator failure evidence plus the
    effort each ran at). Mirrors the evidence rules of jev-opus: failures escalate relative to what was already tried
    on THEM, environment blockers hold, a repeated identical failure jumps and asks for a stronger executor."""
    kinds = kinds or [failure_kind(" ".join((c.get("tail") or "") for c in h.get("checks", [])) + " " + " ".join(h.get("unmet", [])))
                      for h in history]
    cur = rank(current or base)
    why: list[str] = []
    if not history:
        return {"effort": EFFORTS[cur], "reasons": ["first attempt"], "stronger_executor": False, "stalled": False}
    last, kind = history[-1], kinds[-1]
    tried = [rank(h["effort"]) for h in history if h.get("effort") in EFFORTS]
    sigs = [h.get("signature") for h in history]
    stalled = len(sigs) >= 2 and sigs[-1] == sigs[-2]
    r = cur
    if kind == "environment":
        why.append("environment blocker -> hold effort")
    elif last.get("execution") not in (None, "completed"):
        why.append(f"execution {last['execution']} (contract/format, not reasoning) -> hold effort")
    else:
        r = max(cur, (max(tried) if tried else cur) + 1)
        why.append(f"failure lost at {EFFORTS[max(tried)] if tried else EFFORTS[cur]} -> {EFFORTS[min(r, 4)]}")
        if stalled:
            r = max(r, cur + 2)
            why.append("same failure signature twice -> jump")
    if kind == "flaky_or_timing" and not stalled:
        r = min(r, cur)
        why.append("flaky/timing failure: more thinking is not the remedy -> hold")
    return {"effort": EFFORTS[min(r, 4)], "reasons": why, "stronger_executor": bool(stalled and kind != "environment"),
            "stalled": stalled}


def learned(conn, agent_id: str, bucket: str, bounds: dict, cfg: dict) -> tuple[str | None, dict]:
    """De-escalation by evidence: the cheapest effort at which this agent has a verified accept rate in this bucket at
    or above the floor, with enough samples. Beta(2,2) prior so a few lucky runs cannot lower the effort."""
    rows = conn.execute(
        """SELECT json_extract(r.metadata,'$.effort.applied') AS e, r.accepted, json_extract(r.cost,'$.total_tokens') AS tok
           FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE r.agent_id=? AND t.bucket=? AND r.verified=1 AND r.accepted IS NOT NULL AND r.mode='primary'
             AND json_extract(r.metadata,'$.effort.applied') IS NOT NULL""", (agent_id, bucket)).fetchall()
    by: dict[str, list] = {}
    for r in rows:
        by.setdefault(r["e"], []).append(r)
    stats = {}
    for e, rs in by.items():
        wins = sum(1 for r in rs if r["accepted"])
        stats[e] = {"n": len(rs), "p": round((2 + wins) / (4 + len(rs)), 3)}
    ok = [e for e, s in stats.items() if s["n"] >= cfg["min_samples"] and s["p"] >= cfg["quality_floor"]
          and rank(bounds["min"]) <= rank(e) <= rank(bounds["max"])]
    return (min(ok, key=rank) if ok else None), stats


def holdout(key: str, pct: int) -> bool:
    """Deterministic control assignment: stable for a given intent, ~pct% of intents."""
    return int(hashlib.sha256(key.encode()).hexdigest()[:8], 16) % 100 < pct


def decide(conn, pl: plane.DecisionPlane | None, *, agent: dict, fp: dict, history: list[dict] | None = None,
           intent_id: str, run_id: str | None = None, text: str = "") -> dict:
    """The router's decision for one attempt. `applied` is what the executor is told (None = runtime default);
    `recommended` is what the policy wants. They differ in shadow mode and for the holdout arm."""
    mode, cfg = plane.mode(conn, "adaptive_router"), config(conn)
    out = {"policy": POLICY_VERSION, "mode": mode, "recommended": None, "applied": None, "arm": "control",
           "reasons": [], "stronger_executor": False, "learned": None}
    if mode == "off" or not supported(agent):
        out["reasons"].append("router off" if mode == "off" else f"{agent.get('adapter')} exposes no effort control")
        return out
    bounds = cfg["bounds"]
    base, why = initial(fp)
    cur = base
    best, stats = learned(conn, agent["agent_id"], fp["bucket"], bounds, cfg)
    if best is not None and not history and rank(best) < rank(base):
        cur, why = best, why + [f"verified evidence: {best} is enough for this agent in {fp['bucket']} {stats[best]}"]
        out["learned"] = {"effort": best, "stats": stats}
    if history:
        kinds = []
        for h in history:
            k = failure_kind(" ".join((c.get("tail") or "") for c in h.get("checks", [])) + " " + " ".join(h.get("unmet", [])))
            if k == "unknown" and pl is not None and h.get("checks"):   # the one place a semantic judgment is needed
                d = pl.try_ask(FAILURE_KIND, "\n".join((c.get("tail") or "")[-600:] for c in h["checks"][:2]),
                               subsystem="adaptive_router")
                k = d["nature"].value if d else "unknown"
            kinds.append(k)
        prev_eff = history[-1].get("effort") or base
        step = escalate(history, base, prev_eff, kinds=kinds)
        cur, why = step["effort"], why + step["reasons"]
        out["stronger_executor"] = step["stronger_executor"]
    rec = clamp(cur, agent, bounds)
    out["recommended"], out["reasons"] = rec, why
    treat = mode == "enforce" and not (not history and holdout(intent_id, cfg["holdout_pct"]))
    out["arm"] = "treatment" if treat else ("holdout" if mode == "enforce" else "shadow")
    out["applied"] = rec if treat else None
    plane.record_finding(conn, "adaptive_router", ("run", run_id) if run_id else None, verdict=f"effort={rec}",
                         would_block=False, enforced=treat,
                         deterministic={"base": base, "recommended": rec, "applied": out["applied"], "arm": out["arm"],
                                        "reasons": why, "policy": POLICY_VERSION, "attempt": len(history or []) + 1,
                                        "agent": agent["agent_id"], "bucket": fp["bucket"]},
                         mode_="enforce" if mode == "enforce" else "shadow")
    return out
