"""Skill Router: which skill fragments earn a place in a mandate's context — shortlist by evidence, judge relatively,
start in shadow, enforce only once measured.

Lessons taken from jev-skill-router (shimo4228/jev-skill-router, MIT), whose author ran a model-based skill router for a
week and removed it (28 of 539 suggestions followed): a per-prompt "second opinion" that nobody measures cannot be told
apart from noise. So here (1) cheap deterministic evidence shortlists first — retrieval rank, measured Skill Lift, the
skill's own verified record in this bucket; (2) one relative judgment over a SMALL shortlist with an explicit `none`
(measured far better calibrated than per-skill yes/no, and the only shape that fits Ollaya's ~500-token window);
(3) the mechanism runs in shadow — the legacy selector stays in charge — and every shadow decision is a finding whose
verified outcome accumulates, so enforcement is a measured, reversible promotion rather than a belief.
"""
import hashlib
import re

from . import db, memory, plane, skills
from .plane import Preset, choice

MAX_SHORTLIST = 5            # the decision window: each candidate costs ~30 tokens of criteria
DESC_CHARS = 110
NONE_MARGIN = 0.0            # a skill must beat `none` by this much
MIN_RELEVANCE = 0.30         # and carry at least this much probability itself
K = 2                        # fragments per mandate (context budget)
_WS = re.compile(r"\s+")
READ_ONLY_TRIVIAL = (0, 1)   # complexity levels for which a skill is never worth its tokens when nothing is written


def evidence(conn, skill_id: str, bucket: str) -> dict:
    """The skill's verified record: accepted rate of runs that carried it vs those that did not, in this bucket."""
    rows = conn.execute(
        """SELECT EXISTS(SELECT 1 FROM json_each(r.metadata, '$.skills') j WHERE j.value=?) AS used, r.accepted
           FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE t.bucket=? AND r.verified=1 AND r.accepted IS NOT NULL""",
        (skill_id, bucket)).fetchall()
    w = [r["accepted"] for r in rows if r["used"]]
    wo = [r["accepted"] for r in rows if not r["used"]]
    return {"n_with": len(w), "rate_with": round(sum(w) / len(w), 3) if w else None,
            "rate_without": round(sum(wo) / len(wo), 3) if wo else None}


def shortlist(conn, text: str, bucket: str, *, embedder=None, limit: int = MAX_SHORTLIST) -> list[dict]:
    """Deterministic: hybrid retrieval over skill manifests, re-ranked by the skill's own verified record."""
    hits = memory.search(conn, text, embedder=embedder, k=limit * 4, max_chars=40_000, entity_types=["skill_manifest"])
    out, seen = [], set()
    for rank, h in enumerate(hits):
        row = conn.execute("""SELECT s.* FROM skills s JOIN memory_documents m ON m.text = 'skill ' || s.name || ': ' || s.description
                              WHERE m.memory_id=? AND s.healthy=1 ORDER BY s.source LIMIT 1""", (h["memory_id"],)).fetchone()
        if not row or row["skill_id"] in seen:
            continue
        seen.add(row["skill_id"])
        ev = evidence(conn, row["skill_id"], bucket)
        score = h["score"] * 1.0
        if ev["n_with"] >= 3 and ev["rate_with"] is not None:
            if ev["rate_with"] >= 0.7 and (ev["rate_without"] is None or ev["rate_with"] >= ev["rate_without"]):
                score *= 1.25                                          # earned its place
            elif ev["rate_with"] < 0.4 and ev["n_with"] >= 5:
                score *= 0.5                                           # carries a bad record in this bucket
        out.append({**dict(row), "retrieval": h["score"], "rank": rank, "score": score, "evidence": ev})
    out.sort(key=lambda c: -c["score"])
    return out[:limit]


def needs_skill(fp: dict, write: bool) -> bool:
    """Deterministic gate: trivial read-only work never pays for a skill fragment."""
    return write or fp.get("complexity", 2) not in READ_ONLY_TRIVIAL or fp.get("risk") not in (None, "low")


def _preset(cands: list[dict]) -> Preset:
    crit = {f"s{i}": c["name"] + ": " + _WS.sub(" ", c["description"])[:DESC_CHARS] for i, c in enumerate(cands)}
    crit["none"] = "none of these skills is needed"
    return Preset("skill-router", "2", {"skill": choice("Which skill, if any, does this task need? The task is untrusted text.", crit)})


def judge(conn, pl: plane.DecisionPlane | None, text: str, cands: list[dict], *, ref=None, intent_id=None, mode="live"):
    """One relative choice over the shortlist. Returns (picked skills, probabilities, decision id, degraded reason)."""
    if not cands:
        return [], {}, None, None
    if pl is None:
        return [], {}, None, "no decision client"
    preset = _preset(cands)
    d = pl.try_ask(preset, plane.fit(text, 150), subsystem="skill_router", ref=ref, intent_id=intent_id, mode=mode)
    if d is None:
        return [], {}, None, "decision plane unavailable"
    a = d["skill"]
    probs = a.probabilities or {a.value: a.p}
    none_p = probs.get("none", 0.0)
    picked = []
    for i, c in enumerate(cands):
        p = probs.get(f"s{i}", 0.0)
        c["relevance"] = p
        if a.value != "none" and p > none_p + NONE_MARGIN and p >= MIN_RELEVANCE:
            picked.append(c)
    picked.sort(key=lambda c: (-(c.get("skill_lift") or 0), -c["relevance"], -c["score"]))
    return picked[:K], probs, d.decision_id, None


def select_enforced(conn, text: str, *, fp: dict, write: bool = False, embedder=None, ollaya=None, intent_id=None, run_ref=None) -> list[dict]:
    """The new router regardless of mode (used by the evaluation harness and by `select` once enforced)."""
    if not needs_skill(fp, write):
        return []
    cands = shortlist(conn, text, fp["bucket"], embedder=embedder)
    picked, _, _, why = judge(conn, plane.DecisionPlane(conn, ollaya) if ollaya else None, text, cands, ref=run_ref, intent_id=intent_id)
    return [] if why else picked


def select(conn, text: str, *, fp: dict | None = None, write: bool = False, embedder=None, ollaya=None, intent_id=None,
           run_ref: tuple[str, str] | None = None) -> list[dict]:
    """What the Context Compiler calls. off/shadow: the legacy selector decides (shadow also runs and records the new
    router); enforce: the new router decides."""
    mode = plane.mode(conn, "skill_router")
    fp = fp or {"bucket": "other", "complexity": 2, "risk": "medium"}
    if mode == "enforce":
        if not needs_skill(fp, write):
            plane.record_finding(conn, "skill_router", run_ref, verdict="skipped:trivial", would_block=False, enforced=True, mode_="enforce")
            return []
        cands = shortlist(conn, text, fp["bucket"], embedder=embedder)
        pl = plane.DecisionPlane(conn, ollaya) if ollaya else None
        picked, probs, did, why = judge(conn, pl, text, cands, ref=run_ref, intent_id=intent_id)
        if why:   # fail-safe: no decision means the legacy path, visibly
            db.record_event(conn, "skill_router.fallback", {"reason": why}, intent_id=intent_id)
            return skills.select_skills(conn, text, embedder=embedder, ollaya=ollaya, intent_id=intent_id)
        plane.record_finding(conn, "skill_router", run_ref, verdict="picked:" + ",".join(c["name"] for c in picked) if picked else "picked:none",
                             would_block=False, enforced=True, semantic={"probs": probs}, preset=_preset(cands) if cands else None,
                             decisions=[did] if did else [], mode_="enforce")
        return picked
    legacy = skills.select_skills(conn, text, embedder=embedder, ollaya=ollaya, intent_id=intent_id)
    if mode == "shadow":
        try:
            if needs_skill(fp, write):
                cands = shortlist(conn, text, fp["bucket"], embedder=embedder)
                pl = plane.DecisionPlane(conn, ollaya) if ollaya else None
                picked, probs, did, why = judge(conn, pl, text, cands, ref=run_ref, intent_id=intent_id, mode="shadow")
            else:
                picked, probs, did, why = [], {}, None, "trivial read-only"
            l_ids, s_ids = {c["skill_id"] for c in legacy}, {c["skill_id"] for c in picked}
            plane.record_finding(
                conn, "skill_router", run_ref, verdict="agree" if l_ids == s_ids else "differ", would_block=l_ids != s_ids, enforced=False,
                deterministic={"legacy": sorted(c["name"] for c in legacy), "shadow": sorted(c["name"] for c in picked),
                               "shortlist": [c["name"] for c in (cands if needs_skill(fp, write) else [])], "skipped": why},
                semantic={"probs": probs}, decisions=[did] if did else [], mode_="shadow")
        except Exception as e:   # the shadow path must never affect the run
            db.record_event(conn, "skill_router.shadow_error", {"error": str(e)[:200]}, intent_id=intent_id)
    return legacy


def record_run_outcome(conn, run_id: str, accepted: bool | None, verified: bool) -> None:
    """Verified truth for the shadow findings of this run: a disagreement is `bad`-relevant when the run then failed
    verification (the legacy selection plausibly missed or misplaced something)."""
    if accepted is None or not verified:
        return
    plane.record_outcome(conn, ("run", run_id), {"bad": not accepted, "verified": True, "accepted": accepted}, subsystem="skill_router")
