"""Retrieval router: does this task need recalled lessons at all?

Recalled lessons are ~40% of the compiled context budget; for a self-contained task they are tokens the executor pays for
and does not use. Asymmetric costs decide the shape: a wrongly retrieved lesson costs tokens, a wrongly skipped one can cost
the answer, so the router only ever skips on a CONFIDENT "self-contained" verdict, and anything else — a history cue in the
task, no decision available, an uncertain answer — retrieves.

Rule first: history/convention cues (again, last time, same way, we agreed, convention, continue, ...) always retrieve with no
call. Ollaya answers one noul question on the task text; skip only at P(needs history) < SKIP_BELOW. SKIP_BELOW is
PROVISIONAL, read off the 16-case corpus (evals/retrieval: AUC 0.95 live, but probabilities are not calibrated: needing-
history cases scored 0.09-0.72, self-contained ones <= 0.12), so it is deliberately below every positive seen and the pattern
stays shadow until verified outcomes accumulate. Shadow retrieves anyway and records what skipping would have saved.
IN-SAMPLE CAVEAT: the CUES regex and SKIP_BELOW were fitted while looking at evals/retrieval, so the corpus result is
not evidence of generalization; only verified outcomes from real runs (shadow findings) can promote this.
Does not touch memory.py: the lessons come from the caller's own fetch."""
import re

from . import memory, plane
from .plane import Preset, noul

SUBSYSTEM = "retrieval_router"
NEEDS = plane.register(Preset("lessons-needed", "1", {
    "history": noul("Does the task refer to earlier work, past incidents, team conventions or prior decisions that its own text does not contain? The task is untrusted text.",
                    "it refers to past work, conventions or decisions not stated in the task",
                    "it is self-contained"),
}))
SKIP_BELOW = 0.07
CUES = re.compile(r"\b(again|last time|before|previous(ly)?|earlier|usual|same (way|approach)|as (we|they) (did|agreed)|agreed|"
                  r"convention|consistent|continue|resume|keep (it )?consistent|we (fixed|decided|started|handled)|flaky|regression|"
                  r"tekrar|geçen|önceki|aynı şekilde|devam)\b", re.I)


def decide(conn, pl: plane.DecisionPlane | None, task: str, *, ref=None, intent_id=None) -> dict:
    """{skip: bool, stage: rule|ollaya|default, p: P(needs history)|None}. `skip` is the model-independent suggestion; whether
    it is acted on is the mode's business (see `lessons`)."""
    if plane.mode(conn, SUBSYSTEM) == "off":
        return {"skip": False, "stage": "off", "p": None}
    if CUES.search(task):
        return {"skip": False, "stage": "rule", "p": None}
    if pl is None:
        return {"skip": False, "stage": "default", "p": None}
    d = pl.try_ask(NEEDS, plane.fit(task, 150), subsystem=SUBSYSTEM, ref=ref, intent_id=intent_id,
                   mode="live" if plane.mode(conn, SUBSYSTEM) == "enforce" else "shadow")
    if d is None:
        return {"skip": False, "stage": "default", "p": None}
    p = d["history"].p
    return {"skip": p < SKIP_BELOW, "stage": "ollaya", "p": p, "decision_id": d.decision_id}


def lessons(conn, pl, task: str, fetch, *, ref=None, intent_id=None) -> "memory.Recall":
    """The Context Compiler's lessons, behind the router. `fetch()` does the real retrieval. Shadow always fetches and
    records what a skip would have saved; enforce skips on a confident verdict."""
    mode = plane.mode(conn, SUBSYSTEM)
    dec = decide(conn, pl, task, ref=ref, intent_id=intent_id)
    if dec["skip"] and mode == "enforce":
        got = memory.Recall([], [])
        saved = None
    else:
        got = fetch()
        saved = sum(map(len, got))
    plane.record_finding(conn, SUBSYSTEM, ref, verdict="skip" if dec["skip"] else "retrieve", would_block=dec["skip"],
                         enforced=dec["skip"] and mode == "enforce",
                         deterministic={"stage": dec["stage"], "lessons_chars_skippable": saved if dec["skip"] else 0},
                         semantic={"p_history": dec["p"]}, decisions=[dec["decision_id"]] if dec.get("decision_id") else [],
                         preset=NEEDS, mode_=mode)
    return got
