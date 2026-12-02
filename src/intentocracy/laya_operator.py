"""Laya Operator over the graph: next-task tie-break, decomposition need, challenger value.

Advisory plane decisions (deterministic first, abstain when unreliable), recorded with
downstream acceptance. Acceptance is advisory only: deterministic order wins when Laya
abstains or is unavailable.
"""
from typing import Any

from . import db, plane
from .plane import Preset, choice, noul

SUBSYSTEM = "operator"

# Ensure subsystem has a default mode in plane
if SUBSYSTEM not in plane.DEFAULT_MODES:
    plane.DEFAULT_MODES[SUBSYSTEM] = "shadow"


def _tiebreak_preset(tasks: list[dict]) -> Preset:
    crit = {f"t{i}": str(t.get("description", t.get("task_id", f"task_{i}")))[:120]
            for i, t in enumerate(tasks)}
    return Preset(
        "operator-next-task",
        "1",
        {"task": choice("Which task from the graph should execute next? Graph state and dependencies consider priority.", crit)},
    )


DECOMPOSITION_PRESET = Preset(
    "operator-decomposition-need",
    "1",
    {"needs_decomposition": noul("Does this task need decomposition into smaller atomic sub-tasks?", "decompose", "atomic")},
)

CHALLENGER_PRESET = Preset(
    "operator-challenger-value",
    "1",
    {"valuable": noul("Does running a challenger agent for this task add expected value or learning?", "valuable", "redundant")},
)


def _norm_ref(ref: tuple[str, str] | str | None, default_id: str | None = None) -> tuple[str, str] | None:
    if ref is None:
        return ("task", default_id) if default_id else None
    if isinstance(ref, str):
        if ref.startswith("run_"):
            return ("run", ref)
        if ref.startswith("mis_"):
            return ("mission", ref)
        return ("task", ref)
    if isinstance(ref, (list, tuple)) and len(ref) >= 2:
        return (str(ref[0]), str(ref[1]))
    return ("task", str(ref))


def next_task_tiebreak(
    conn,
    ollaya: Any,
    tasks: list[dict],
    *,
    ref: tuple[str, str] | str | None = None,
    mission_id: str | None = None,
    intent_id: str | None = None,
    subsystem: str = SUBSYSTEM,
) -> dict | None:
    """Select next task from a candidate set of ready tasks on the graph.

    Deterministic first: tasks[0] is the deterministic leader.
    Advisory only: deterministic order wins when Laya abstains, is unavailable, or mode is shadow.
    """
    if not tasks:
        return None
    if len(tasks) == 1:
        return tasks[0]

    deterministic_pick = tasks[0]
    task_ref = _norm_ref(ref, deterministic_pick.get("task_id"))
    mode = plane.mode(conn, subsystem)
    if mode == "off":
        return deterministic_pick

    verdict = "no_decision"
    probs: dict[str, float] = {}
    did = None
    chosen = None
    would_block = False

    preset = _tiebreak_preset(tasks[:5])
    pl = plane.DecisionPlane(conn, ollaya) if ollaya is not None else None

    if pl is not None:
        state_summary = "Graph ready tasks: " + "; ".join(
            f"{t.get('task_id', i)}: {t.get('description', '')[:80]}" for i, t in enumerate(tasks[:5])
        )
        d = pl.try_ask(
            preset,
            plane.fit(state_summary, 200),
            subsystem=subsystem,
            ref=task_ref,
            intent_id=intent_id,
            mode="live" if mode == "enforce" else "shadow",
        )
        if d is not None:
            a = d["task"]
            probs, did = a.probabilities or {a.value: a.p}, d.decision_id
            val = str(a.value)
            idx = int(val[1:]) if val.startswith("t") and val[1:].isdigit() else 0
            # Abstain logic: must beat deterministic pick (t0) by at least 0.15 margin
            p_pick = probs.get(f"t{idx}", a.p)
            p_det = probs.get("t0", 0.0)
            if idx != 0 and idx < len(tasks) and p_pick >= p_det + 0.15:
                chosen = tasks[idx]
                verdict = "differ"
                would_block = True
            else:
                verdict = "agree"

    plane.record_finding(
        conn,
        subsystem,
        task_ref,
        verdict=verdict,
        would_block=would_block,
        enforced=bool(chosen) and mode == "enforce",
        deterministic={"pick": deterministic_pick.get("task_id", 0), "tasks": [t.get("task_id") for t in tasks]},
        semantic={"probs": probs, "chosen": chosen.get("task_id") if chosen else None},
        decisions=[did] if did else [],
        preset=preset,
        mode_=mode,
    )

    if mode == "enforce" and chosen is not None:
        return chosen
    return deterministic_pick


def decomposition_need(
    conn,
    ollaya: Any,
    task: dict | str,
    *,
    ref: tuple[str, str] | str | None = None,
    intent_id: str | None = None,
    subsystem: str = SUBSYSTEM,
) -> bool:
    """Advisory decision on whether a task needs decomposition into atomic sub-tasks.

    Deterministic first: complexity heuristic or False.
    Advisory only: deterministic decision wins when Laya abstains or is unavailable.
    """
    desc = task.get("description", str(task)) if isinstance(task, dict) else str(task)
    deterministic_need = False
    if isinstance(task, dict) and task.get("complexity", 1) >= 3:
        deterministic_need = True

    default_id = task.get("task_id") if isinstance(task, dict) else None
    task_ref = _norm_ref(ref, default_id)

    mode = plane.mode(conn, subsystem)
    if mode == "off":
        return deterministic_need

    verdict = "no_decision"
    probs: dict[str, float] = {}
    did = None
    laya_recommendation = None
    would_block = False

    pl = plane.DecisionPlane(conn, ollaya) if ollaya is not None else None
    if pl is not None:
        d = pl.try_ask(
            DECOMPOSITION_PRESET,
            plane.fit(desc, 200),
            subsystem=subsystem,
            ref=task_ref,
            intent_id=intent_id,
            mode="live" if mode == "enforce" else "shadow",
        )
        if d is not None:
            a = d["needs_decomposition"]
            probs, did = a.probabilities or {"decompose": a.p, "atomic": 1.0 - a.p}, d.decision_id
            if 0.4 <= a.p <= 0.6:
                verdict = "abstain"
            else:
                laya_recommendation = (a.p > 0.6)
                verdict = "differ" if (laya_recommendation != deterministic_need) else "agree"
                would_block = (laya_recommendation != deterministic_need)

    plane.record_finding(
        conn,
        subsystem,
        task_ref,
        verdict=verdict,
        would_block=would_block,
        enforced=(laya_recommendation is not None) and (mode == "enforce"),
        deterministic={"need": deterministic_need},
        semantic={"probs": probs, "recommendation": laya_recommendation},
        decisions=[did] if did else [],
        preset=DECOMPOSITION_PRESET,
        mode_=mode,
    )

    if mode == "enforce" and laya_recommendation is not None:
        return laya_recommendation
    return deterministic_need


def challenger_value(
    conn,
    ollaya: Any,
    task: dict | str,
    *,
    champion_id: str | None = None,
    challenger_id: str | None = None,
    ref: tuple[str, str] | str | None = None,
    intent_id: str | None = None,
    subsystem: str = SUBSYSTEM,
) -> bool:
    """Advisory decision on whether running a challenger agent adds expected value.

    Deterministic first: default False.
    Advisory only: deterministic decision wins when Laya abstains or is unavailable.
    """
    desc = task.get("description", str(task)) if isinstance(task, dict) else str(task)
    deterministic_val = False

    default_id = task.get("task_id") if isinstance(task, dict) else None
    task_ref = _norm_ref(ref, default_id)

    mode = plane.mode(conn, subsystem)
    if mode == "off":
        return deterministic_val

    verdict = "no_decision"
    probs: dict[str, float] = {}
    did = None
    laya_recommendation = None
    would_block = False

    pl = plane.DecisionPlane(conn, ollaya) if ollaya is not None else None
    if pl is not None:
        state_text = f"Task: {desc[:150]}. Champion: {champion_id or 'none'}, Challenger: {challenger_id or 'none'}"
        d = pl.try_ask(
            CHALLENGER_PRESET,
            plane.fit(state_text, 200),
            subsystem=subsystem,
            ref=task_ref,
            intent_id=intent_id,
            mode="live" if mode == "enforce" else "shadow",
        )
        if d is not None:
            a = d["valuable"]
            probs, did = a.probabilities or {"valuable": a.p, "redundant": 1.0 - a.p}, d.decision_id
            if 0.4 <= a.p <= 0.6:
                verdict = "abstain"
            else:
                laya_recommendation = (a.p > 0.6)
                verdict = "differ" if (laya_recommendation != deterministic_val) else "agree"
                would_block = (laya_recommendation != deterministic_val)

    plane.record_finding(
        conn,
        subsystem,
        task_ref,
        verdict=verdict,
        would_block=would_block,
        enforced=(laya_recommendation is not None) and (mode == "enforce"),
        deterministic={"valuable": deterministic_val},
        semantic={"probs": probs, "recommendation": laya_recommendation},
        decisions=[did] if did else [],
        preset=CHALLENGER_PRESET,
        mode_=mode,
    )

    if mode == "enforce" and laya_recommendation is not None:
        return laya_recommendation
    return deterministic_val


def mark_downstream_acceptance(
    conn,
    ref: tuple[str, str] | str,
    accepted: bool = True,
    *,
    evidence: dict | None = None,
    subsystem: str | None = SUBSYSTEM,
) -> dict:
    """Record downstream verification / execution outcome against the operator decision ref.

    Binds verified outcome to gate_findings and ollaya_decisions.
    """
    norm_ref = _norm_ref(ref)
    if not norm_ref:
        raise ValueError("ref must specify a valid target")

    outcome = {
        "accepted": bool(accepted),
        "bad": not bool(accepted),
        "evidence": evidence or {},
        "marked_at": db.now(),
    }

    updated_findings = plane.record_outcome(conn, norm_ref, outcome, subsystem=subsystem)

    if norm_ref[0] == "task":
        conn.execute("UPDATE tasks SET state=? WHERE task_id=?",
                     ("DONE" if accepted else "FAILED", norm_ref[1]))
    elif norm_ref[0] == "run":
        conn.execute("UPDATE runs SET accepted=?, verified=1 WHERE run_id=?",
                     (int(accepted), norm_ref[1]))

    db.record_event(conn, "operator.downstream_acceptance", {
        "ref_type": norm_ref[0],
        "ref_id": norm_ref[1],
        "accepted": bool(accepted),
        "updated_findings": updated_findings,
    })
    conn.commit()

    return {
        "ref": norm_ref,
        "accepted": bool(accepted),
        "updated_findings": updated_findings,
        "outcome": outcome,
    }


record_downstream_acceptance = mark_downstream_acceptance


class LayaOperator:
    """Laya Operator over the graph.

    Advisory decisions: next-task tie-break, decomposition need, challenger value.
    Acceptance: advisory only; deterministic order wins when Laya abstains or is unavailable.
    """

    def __init__(self, conn, ollaya: Any = None, subsystem: str = SUBSYSTEM):
        self.conn = conn
        self.ollaya = ollaya
        self.subsystem = subsystem

    def next_task_tiebreak(self, tasks: list[dict], **kw) -> dict | None:
        return next_task_tiebreak(self.conn, self.ollaya, tasks, subsystem=self.subsystem, **kw)

    def decomposition_need(self, task: dict | str, **kw) -> bool:
        return decomposition_need(self.conn, self.ollaya, task, subsystem=self.subsystem, **kw)

    def challenger_value(self, task: dict | str, **kw) -> bool:
        return challenger_value(self.conn, self.ollaya, task, subsystem=self.subsystem, **kw)

    def mark_downstream_acceptance(self, ref: tuple[str, str] | str, accepted: bool = True, **kw) -> dict:
        return mark_downstream_acceptance(self.conn, ref, accepted, subsystem=self.subsystem, **kw)

    def record_downstream_acceptance(self, ref: tuple[str, str] | str, accepted: bool = True, **kw) -> dict:
        return mark_downstream_acceptance(self.conn, ref, accepted, subsystem=self.subsystem, **kw)
