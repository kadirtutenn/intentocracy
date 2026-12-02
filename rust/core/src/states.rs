//! Port of states.py: mission state machine. No hidden state: every transition is recorded.
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub const MAIN: [&str; 10] = ["NEW", "CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING", "VERIFYING", "ACCEPTED", "LEARNING", "ARCHIVED"];
pub const EXCEPTIONAL: [&str; 4] = ["BLOCKED", "FAILED", "CANCELLED", "QUARANTINED"];
pub const TERMINAL: [&str; 2] = ["ARCHIVED", "CANCELLED"];

pub static TRANSITIONS: LazyLock<HashMap<&'static str, HashSet<&'static str>>> = LazyLock::new(|| {
    let mut t: HashMap<&str, HashSet<&str>> = HashMap::new();
    for i in 0..MAIN.len() - 1 {
        t.insert(MAIN[i], HashSet::from([MAIN[i + 1]]));
    }
    t.get_mut("VERIFYING").unwrap().insert("FAILED");
    t.insert("BLOCKED", HashSet::from(["CLASSIFIED", "PLANNED", "BUDGETED", "READY"]));
    t.insert("FAILED", HashSet::from(["READY", "ARCHIVED"]));
    t.insert("QUARANTINED", HashSet::from(["READY", "ARCHIVED"]));
    let keys: Vec<&str> = t.keys().copied().collect();
    for s in keys {
        for e in EXCEPTIONAL {
            if e != s {
                t.get_mut(s).unwrap().insert(e);
            }
        }
    }
    t.insert("ARCHIVED", HashSet::new());
    t.insert("CANCELLED", HashSet::new());
    t
});

/// Whether `frm -> to` is a legal transition (unknown `frm` is never legal).
pub fn allowed(frm: &str, to: &str) -> bool {
    TRANSITIONS.get(frm).is_some_and(|s| s.contains(to))
}

/// Python `transition(conn, mission_id, to, reason="", **payload)`; `payload` keys override from/to/reason like
/// Python's `{..., **payload}`.
pub fn transition(conn: &Connection, mission_id: &str, to: &str, reason: &str, payload: Option<&Map<String, Value>>) -> Result<()> {
    let (frm, intent_id): (String, String) = match conn.query_row(
        "SELECT state, intent_id FROM missions WHERE mission_id=?", [mission_id], |r| Ok((r.get(0)?, r.get(1)?))) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err(Error::KeyNotFound(mission_id.to_string())),
        Err(e) => return Err(e.into()),
    };
    if !allowed(&frm, to) {
        return Err(Error::IllegalTransition(format!("{frm} -> {to}")));
    }
    let mut body = Map::new();
    body.insert("from".into(), json!(frm));
    body.insert("to".into(), json!(to));
    body.insert("reason".into(), json!(reason));
    if let Some(p) = payload {
        body.extend(p.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    db::in_txn(conn, || {
        conn.execute("UPDATE missions SET state=?, updated_at=? WHERE mission_id=?", rusqlite::params![to, db::now(), mission_id])?;
        db::insert_event(conn, "mission.transition", Some(&Value::Object(body)),
                         &EventRefs { intent_id: Some(&intent_id), mission_id: Some(mission_id), ..Default::default() })?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{mission, mem};

    #[test]
    fn state_machine_legal_and_illegal() {
        let c = mem();
        mission(&c);
        transition(&c, "m1", "CLASSIFIED", "", None).unwrap();
        assert!(matches!(transition(&c, "m1", "ACCEPTED", "", None), Err(Error::IllegalTransition(m)) if m == "CLASSIFIED -> ACCEPTED"));
        transition(&c, "m1", "BLOCKED", "", None).unwrap();
        transition(&c, "m1", "READY", "", None).unwrap();
        transition(&c, "m1", "CANCELLED", "", None).unwrap();
        assert!(matches!(transition(&c, "m1", "READY", "", None), Err(Error::IllegalTransition(_))));
        assert!(matches!(transition(&c, "nope", "READY", "", None), Err(Error::KeyNotFound(_))));
    }

    #[test]
    fn transition_writes_event() {
        let c = mem();
        mission(&c);
        transition(&c, "m1", "CLASSIFIED", "r", None).unwrap();
        let p: String = c.query_row("SELECT payload FROM events WHERE mission_id='m1' AND kind='mission.transition'", [], |r| r.get(0)).unwrap();
        assert_eq!(p, r#"{"from": "NEW", "reason": "r", "to": "CLASSIFIED"}"#);
        let extra = json!({"why": 1}).as_object().unwrap().clone();
        transition(&c, "m1", "PLANNED", "", Some(&extra)).unwrap();
        let p: String = c.query_row("SELECT payload FROM events WHERE kind='mission.transition' ORDER BY ts DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        assert!(p.contains(r#""why": 1"#));
    }

    #[test]
    fn table_shape_matches_python() {
        assert!(allowed("NEW", "CLASSIFIED") && allowed("NEW", "BLOCKED") && !allowed("NEW", "NEW") && !allowed("NEW", "PLANNED"));
        assert!(allowed("VERIFYING", "FAILED") && allowed("VERIFYING", "ACCEPTED") && allowed("BLOCKED", "READY"));
        assert!(!allowed("BLOCKED", "BLOCKED") && !allowed("BLOCKED", "RUNNING") && allowed("FAILED", "ARCHIVED") && allowed("QUARANTINED", "READY"));
        assert!(!allowed("ARCHIVED", "READY") && !allowed("CANCELLED", "READY") && !allowed("BOGUS", "READY"));
        assert!(allowed("FAILED", "QUARANTINED") && !allowed("FAILED", "FAILED"));
    }
}
