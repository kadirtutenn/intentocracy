"""Mission state machine. No hidden state: every transition is recorded."""
from . import db

MAIN = ["NEW", "CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "ACCEPTED", "LEARNING", "ARCHIVED"]
EXCEPTIONAL = ["BLOCKED", "FAILED", "CANCELLED", "QUARANTINED"]
TERMINAL = {"ARCHIVED", "CANCELLED"}

TRANSITIONS: dict[str, set[str]] = {s: {MAIN[i + 1]} for i, s in enumerate(MAIN[:-1])}
TRANSITIONS["VERIFYING"] |= {"FAILED"}
TRANSITIONS["BLOCKED"] = {"CLASSIFIED", "PLANNED", "BUDGETED", "READY"}
TRANSITIONS["FAILED"] = {"READY", "ARCHIVED"}
TRANSITIONS["QUARANTINED"] = {"READY", "ARCHIVED"}
for s in TRANSITIONS:
    TRANSITIONS[s] |= {"BLOCKED", "FAILED", "CANCELLED", "QUARANTINED"} - {s}
TRANSITIONS["ARCHIVED"] = set()
TRANSITIONS["CANCELLED"] = set()


class IllegalTransition(Exception):
    pass


def transition(conn, mission_id: str, to: str, reason: str = "", **payload) -> None:
    row = conn.execute("SELECT state, intent_id FROM missions WHERE mission_id=?", (mission_id,)).fetchone()
    if row is None:
        raise KeyError(mission_id)
    frm = row["state"]
    if to not in TRANSITIONS.get(frm, set()):
        raise IllegalTransition(f"{frm} -> {to}")
    conn.execute("UPDATE missions SET state=?, updated_at=? WHERE mission_id=?", (to, db.now(), mission_id))
    db.record_event(conn, "mission.transition", {"from": frm, "to": to, "reason": reason, **payload},
                    intent_id=row["intent_id"], mission_id=mission_id)
