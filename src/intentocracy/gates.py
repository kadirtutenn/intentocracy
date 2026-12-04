"""Human Authority Gates: the only conditions that may stop autonomous execution and ask the Sovereign.

Once autonomous execution is authorized, routine reversible engineering decisions are not the Sovereign's: failed
tests, bad or incomplete agent output, verification failures, retries, rerouting, choosing between eligible agents and
narrowing technique while preserving intent are all handled by the Steward. Authority is not."""
from . import db

GATES = {
    "write_authority": "intent modifies files and no write grant was given",
    "risk_approval": "destructive/critical-risk work needs explicit approval",
    "privileged_capability": "privileged capability without an active grant",
    "authorization_incomplete": "an authorization was started but is incomplete",
    "policy_violation": "the request asks for an action the policy prohibits",
    "spend_authority": "the Sovereign's token budget is exhausted",
    "acceptance_authority": "the required risk cannot be resolved by deterministic checks or independent verification",
}


# Bounds of the Acceptance Authority Router (acceptrouter.py). Rules, not learned: the router optimizes inside them and
# can never move them, because whatever learns from acceptance must not also choose how it is audited.
AUDIT_FLOOR = 0.05                          # share of would-be auto-accepts that always goes to an independent audit
ROUTABLE_ACCEPTANCE_RISKS = {"low", "medium"}   # high/critical: the Sovereign decides, the router is not consulted


def needs_risk_approval(risk: str) -> bool:
    """Risk classification alone is not authority. Only critical (destructive / irreversible / financial) work needs the
    Sovereign's approval; high-risk work runs reversibly in a worktree, demands independent verification, and meets its
    own gates (privileged capability, acceptance) only if it actually needs new authority."""
    return risk == "critical"


def raise_gate(conn, mission_id: str, kind: str, reason: str, **payload) -> None:
    """Record that execution stopped for a genuine Human Authority Gate (the one place that says so)."""
    if kind not in GATES:
        raise ValueError(f"{kind!r} is not a Human Authority Gate")
    intent_id = conn.execute("SELECT intent_id FROM missions WHERE mission_id=?", (mission_id,)).fetchone()[0]
    db.record_event(conn, "gate.raised", {"gate": kind, "reason": reason, **payload}, intent_id=intent_id,
                    mission_id=mission_id)
