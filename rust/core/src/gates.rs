//! Port of gates.py: Human Authority Gates, the only conditions that may stop autonomous execution and ask the
//! Sovereign. Routine reversible engineering decisions are the Steward's; authority is not.
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

pub const GATES: [(&str, &str); 7] = [
    ("write_authority", "intent modifies files and no write grant was given"),
    ("risk_approval", "destructive/critical-risk work needs explicit approval"),
    ("privileged_capability", "privileged capability without an active grant"),
    ("authorization_incomplete", "an authorization was started but is incomplete"),
    ("policy_violation", "the request asks for an action the policy prohibits"),
    ("spend_authority", "the Sovereign's token budget is exhausted"),
    ("acceptance_authority", "the required risk cannot be resolved by deterministic checks or independent verification"),
];

// Bounds of the Acceptance Authority Router (acceptrouter.rs). Rules, not learned: the router optimizes inside them and
// can never move them, because whatever learns from acceptance must not also choose how it is audited.
/// share of would-be auto-accepts that always goes to an independent audit
pub const AUDIT_FLOOR: f64 = 0.05;
/// high/critical: the Sovereign decides, the router is not consulted
pub const ROUTABLE_ACCEPTANCE_RISKS: [&str; 2] = ["low", "medium"];

/// Risk classification alone is not authority. Only critical (destructive / irreversible / financial) work needs
/// the Sovereign's approval.
pub fn needs_risk_approval(risk: &str) -> bool {
    risk == "critical"
}

/// Record that execution stopped for a genuine Human Authority Gate (the one place that says so).
pub fn raise_gate(conn: &Connection, mission_id: &str, kind: &str, reason: &str, payload: Option<&Map<String, Value>>) -> Result<()> {
    if !GATES.iter().any(|(k, _)| *k == kind) {
        return Err(Error::Value(format!("{kind:?} is not a Human Authority Gate")));
    }
    let intent_id: Option<String> = match conn.query_row("SELECT intent_id FROM missions WHERE mission_id=?", [mission_id], |r| r.get(0)) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err(Error::KeyNotFound(mission_id.to_string())),
        Err(e) => return Err(e.into()),
    };
    let mut body = Map::new();
    body.insert("gate".into(), json!(kind));
    body.insert("reason".into(), json!(reason));
    if let Some(p) = payload {
        body.extend(p.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    db::record_event(conn, "gate.raised", Some(&Value::Object(body)),
                     &EventRefs { intent_id: intent_id.as_deref(), mission_id: Some(mission_id), ..Default::default() }, true)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{mem, mission};

    #[test]
    fn only_critical_needs_approval() {
        assert!(needs_risk_approval("critical"));
        for r in ["low", "medium", "high", ""] {
            assert!(!needs_risk_approval(r));
        }
    }

    #[test]
    fn raise_gate_records_event_and_rejects_unknown() {
        let c = mem();
        mission(&c);
        let extra = json!({"capabilities": ["network"]}).as_object().unwrap().clone();
        raise_gate(&c, "m1", "privileged_capability", "needs network", Some(&extra)).unwrap();
        let (p, intent): (String, Option<String>) = c
            .query_row("SELECT payload, intent_id FROM events WHERE kind='gate.raised' AND mission_id='m1'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(p, r#"{"capabilities": ["network"], "gate": "privileged_capability", "reason": "needs network"}"#);
        assert_eq!(intent.as_deref(), Some("i1"));
        assert!(matches!(raise_gate(&c, "m1", "made_up", "x", None), Err(Error::Value(_))));
        assert!(matches!(raise_gate(&c, "nope", "write_authority", "x", None), Err(Error::KeyNotFound(_))));
        assert_eq!(GATES.len(), 7);
    }
}
