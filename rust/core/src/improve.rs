//! Port of improve.py: bounded, reversible self-improvement. Only operationally measurable changes; no improvement theatre.
//!
//! Each tuning: needs enough verified evidence, stays inside hard bounds, is versioned in config_versions, observed over a
//! window of new verified runs, and rolled back automatically on regression. Protected changes (constitution, privileges,
//! secrets, production authority) are proposals for the Sovereign.
use crate::error::Error;
use crate::{db, router};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

/// verified runs in scope before anything is tuned
pub const MIN_EVIDENCE: i64 = 20;
/// new verified runs observed after a change
pub const WINDOW: i64 = 10;
pub const REGRESSION_TOLERANCE: f64 = 0.1;
pub const PROTECTED: [&str; 6] = ["constitution", "security.", "permissions.", "secrets.", "production.", "privileges."];
pub const BOUNDS: [(&str, (f64, f64)); 2] = [("exploration_rate", (0.1, 0.5)), ("evidence_weights.similar", (0.4, 1.0))];

#[derive(Debug)]
pub enum ImproveError {
    /// `improve.Protected`
    Protected(String),
    /// Python `KeyError` of the BOUNDS lookup
    NoBounds(String),
    Db(Error),
}
impl From<ImproveError> for Error {
    fn from(e: ImproveError) -> Self {
        match e {
            ImproveError::Protected(m) => Error::Value(m),
            ImproveError::NoBounds(k) => Error::KeyNotFound(k),
            ImproveError::Db(e) => e,
        }
    }
}
impl From<Error> for ImproveError {
    fn from(e: Error) -> Self {
        ImproveError::Db(e)
    }
}
impl From<rusqlite::Error> for ImproveError {
    fn from(e: rusqlite::Error) -> Self {
        ImproveError::Db(e.into())
    }
}
type Res<T> = std::result::Result<T, ImproveError>;

fn is_protected(path: &str) -> bool {
    let full = format!("router.policy.{path}");
    PROTECTED.iter().any(|p| path.starts_with(p) || full.starts_with(p))
}

/// (accept rate of verified primary routed runs, n). `where_` / `limit` are internal fragments, never user input.
pub fn accept_rate(conn: &Connection, since: Option<&str>, where_: &str, limit: Option<i64>) -> Res<(Option<f64>, i64)> {
    let sql = format!(
        "SELECT r.accepted FROM runs r JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
         WHERE r.verified=1 AND r.accepted IS NOT NULL AND r.mode='primary' AND {where_} {} ORDER BY r.started_at DESC {}",
        if since.is_some() { "AND r.started_at >= ?" } else { "" }, limit.map_or(String::new(), |l| format!("LIMIT {l}")));
    let mut st = conn.prepare_cached(&sql)?;
    let rows: Vec<i64> = match since {
        Some(s) => st.query_map([s], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?,
        None => st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?,
    };
    Ok(((!rows.is_empty()).then(|| rows.iter().sum::<i64>() as f64 / rows.len() as f64), rows.len() as i64))
}

pub fn propose(conn: &Connection, key: &str, new_value: &Value, rationale: &str) -> Res<String> {
    let iid = db::new_id("imp");
    conn.execute("INSERT INTO improvements(improvement_id, kind, key, new_value, rationale, started_at, status) VALUES (?,?,?,?,?,?,?)",
                 rusqlite::params![iid, "proposal", key, db::dumps(new_value), rationale, db::now(), "proposed"])?;
    db::record_event(conn, "improve.proposal", Some(&json!({"improvement_id": iid, "key": key, "rationale": rationale})), &Default::default(), true)?;
    Ok(iid)
}

/// `path` like 'exploration_rate' or 'evidence_weights.similar' inside router.policy. "" = no change needed.
pub fn apply_tuning(conn: &Connection, path: &str, new_value: f64, rationale: &str, baseline: Option<f64>, evidence_n: i64) -> Res<String> {
    if is_protected(path) {
        return Err(ImproveError::Protected(path.into()));
    }
    let (lo, hi) = BOUNDS.iter().find(|(k, _)| *k == path).map(|(_, b)| *b).ok_or_else(|| ImproveError::NoBounds(path.into()))?;
    let new_value = crate::util::round_to(new_value.max(lo).min(hi), 3);
    let current = db::get_config(conn, "router.policy")?.filter(crate::security::truthy).unwrap_or_else(|| json!({}));
    let old_effective = router::policy(conn)?;
    let mut updated: Map<String, Value> = current.as_object().cloned().unwrap_or_default();
    let old = if let Some((group, k)) = path.split_once('.') {
        let mut g = current.get(group).and_then(Value::as_object).cloned().unwrap_or_default();
        g.insert(k.into(), json!(new_value));
        updated.insert(group.into(), Value::Object(g));
        old_effective[group][k].clone()
    } else {
        updated.insert(path.into(), json!(new_value));
        old_effective[path].clone()
    };
    if old.as_f64() == Some(new_value) {
        return Ok(String::new());
    }
    db::set_config(conn, "router.policy", &Value::Object(updated), &format!("auto-tune {path}: {rationale}"), "active")?;
    let iid = db::new_id("imp");
    conn.execute(
        "INSERT INTO improvements(improvement_id, kind, key, old_value, new_value, rationale, baseline, evidence_n, window, started_at, status) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![iid, "tuning", format!("router.policy.{path}"), db::dumps(&old), db::dumps(&json!(new_value)), rationale, baseline, evidence_n, WINDOW, db::now(), "observing"])?;
    db::record_event(conn, "improve.applied", Some(&json!({"improvement_id": iid, "key": path, "old": old, "new": new_value, "baseline": baseline})), &Default::default(), true)?;
    Ok(iid)
}

pub fn rollback(conn: &Connection, improvement_id: &str, reason: &str) -> Res<()> {
    let (key, old_value): (String, Option<String>) = conn.query_row("SELECT key, old_value FROM improvements WHERE improvement_id=?", [improvement_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let path = key.strip_prefix("router.policy.").unwrap_or(&key);
    let mut current: Map<String, Value> = db::get_config(conn, "router.policy")?.filter(crate::security::truthy).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let old = db::loads(old_value.as_deref())?.unwrap_or(Value::Null);
    if let Some((group, k)) = path.split_once('.') {
        let mut g = current.get(group).and_then(Value::as_object).cloned().unwrap_or_default();
        g.insert(k.into(), old);
        current.insert(group.into(), Value::Object(g));
    } else {
        current.insert(path.into(), old);
    }
    db::set_config(conn, "router.policy", &Value::Object(current), &format!("rollback {improvement_id}: {reason}"), "active")?;
    conn.execute("UPDATE improvements SET status='rolled_back', decided_at=? WHERE improvement_id=?", rusqlite::params![db::now(), improvement_id])?;
    db::record_event(conn, "improve.rolled_back", Some(&json!({"improvement_id": improvement_id, "reason": reason})), &Default::default(), true)?;
    Ok(())
}

/// Close observation windows: keep what held up, roll back measurable regressions.
pub fn evaluate_observing(conn: &Connection) -> Res<Vec<Value>> {
    let observing: Vec<(String, String, Option<f64>, i64)> = conn
        .prepare("SELECT improvement_id, started_at, baseline, window FROM improvements WHERE status='observing'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<i64>>(3)?.unwrap_or(0))))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = vec![];
    for (id, started, baseline, window) in observing {
        let (rate, n) = accept_rate(conn, Some(&started), "1=1", None)?;
        if n < window {
            continue;
        }
        conn.execute("UPDATE improvements SET observed=? WHERE improvement_id=?", rusqlite::params![rate, id])?;
        match (baseline, rate) {
            (Some(b), Some(r)) if r < b - REGRESSION_TOLERANCE => {
                rollback(conn, &id, &format!("acceptance {r:.2} < baseline {b:.2}"))?;
                out.push(json!({"improvement_id": id, "decision": "rolled_back"}));
            }
            _ => {
                conn.execute("UPDATE improvements SET status='kept', decided_at=? WHERE improvement_id=?", rusqlite::params![db::now(), id])?;
                db::record_event(conn, "improve.kept", Some(&json!({"improvement_id": id, "observed": rate})), &Default::default(), true)?;
                out.push(json!({"improvement_id": id, "decision": "kept"}));
            }
        }
    }
    Ok(out)
}

/// Evidence-gated proposals for the tunables. One change at a time per key.
pub fn tune(conn: &Connection) -> Res<Vec<String>> {
    let observing: Option<i64> = conn.query_row("SELECT 1 FROM improvements WHERE status='observing' LIMIT 1", [], |r| r.get(0)).ok();
    if observing.is_some() {
        return Ok(vec![]); // never stack changes: attribution would be impossible
    }
    let mut applied = vec![];
    let pol = router::policy(conn)?;
    let (explore, n_e) = accept_rate(conn, None, "rd.exploration=1", Some(40))?;
    let (exploit, n_x) = accept_rate(conn, None, "rd.exploration=0", Some(40))?;
    if n_e + n_x >= MIN_EVIDENCE && n_e >= 5 && n_x >= 5 {
        let (overall, _) = accept_rate(conn, None, "1=1", Some(40))?;
        let (ex, ep) = (explore.unwrap_or(0.0), exploit.unwrap_or(0.0));
        let step = if ex >= ep + 0.2 {
            Some((0.05, "explored agents beat current choices: explore more"))
        } else if ex < ep - 0.2 {
            Some((-0.05, "exploration fails far more often than exploitation: explore less"))
        } else if n_e >= 15 {
            Some((-0.05, "explorers perform like champions: cold start is ending, explore less"))
        } else {
            None
        };
        if let Some((step, why)) = step {
            let iid = apply_tuning(conn, "exploration_rate", pol["exploration_rate"].as_f64().unwrap_or(0.35) + step,
                                   &format!("{why} (explore {ex:.2} n={n_e}, exploit {ep:.2} n={n_x})"), overall, n_e + n_x)?;
            if !iid.is_empty() {
                applied.push(iid);
            }
        }
    }
    let (sim, n_s) = accept_rate(conn, None, "rd.rationale LIKE '%similar verified tasks%'", Some(40))?;
    if applied.is_empty() && n_s >= 10 {
        let (overall, n_all) = accept_rate(conn, None, "1=1", Some(40))?;
        if n_all >= MIN_EVIDENCE {
            let w = pol["evidence_weights"]["similar"].as_f64().unwrap_or(0.8);
            let s = sim.unwrap_or(0.0);
            let delta = if s >= 0.85 { 0.1 } else if s < 0.6 { -0.1 } else { 0.0 };
            if delta != 0.0 {
                let iid = apply_tuning(conn, "evidence_weights.similar", w + delta, &format!("similar-evidence routes accepted {s:.2} (n={n_s})"), overall, n_all)?;
                if !iid.is_empty() {
                    applied.push(iid);
                }
            }
        }
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem, verified_run};

    fn routed_run(c: &Connection, agent_id: &str, exploration: bool, accepted: bool) {
        let rid = verified_run(c, agent_id, "research", accepted, None, 1, None);
        let rte = db::new_id("rte");
        let tid: String = c.query_row("SELECT task_id FROM runs WHERE run_id=?", [&rid], |r| r.get(0)).unwrap();
        c.execute("INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, exploration, rationale, created_at) VALUES (?,?,?,?,?,?)",
                  rusqlite::params![rte, tid, agent_id, exploration as i64, "x", db::now()]).unwrap();
        c.execute("UPDATE runs SET metadata=json_set(metadata, '$.routing_id', ?), mode='primary' WHERE run_id=?", rusqlite::params![rte, rid]).unwrap();
    }

    #[test]
    fn tuning_needs_evidence() {
        let c = mem();
        assert!(tune(&c).unwrap().is_empty());
        let n: i64 = c.query_row("SELECT count(*) FROM improvements", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn change_versioned_observed_and_rolled_back() {
        let c = mem();
        agent(&c, "a:1", 0);
        for i in 0..30 {
            routed_run(&c, "a:1", i % 2 == 0, true); // explorers succeed as often as champions: cold start ending -> explore less
        }
        let applied = tune(&c).unwrap();
        assert_eq!(applied.len(), 1);
        assert!((router::policy(&c).unwrap()["exploration_rate"].as_f64().unwrap() - 0.30).abs() < 1e-9);
        assert!(tune(&c).unwrap().is_empty()); // never stack a second change while one is observing
        for _ in 0..10 {
            routed_run(&c, "a:1", false, false); // the window shows a regression
        }
        assert_eq!(evaluate_observing(&c).unwrap()[0]["decision"], "rolled_back");
        assert!((router::policy(&c).unwrap()["exploration_rate"].as_f64().unwrap() - 0.35).abs() < 1e-9);
        let versions: i64 = c.query_row("SELECT count(*) FROM config_versions WHERE key='router.policy'", [], |r| r.get(0)).unwrap();
        assert_eq!(versions, 2); // applied + rollback, both versioned
    }

    #[test]
    fn a_held_up_change_is_kept() {
        let c = mem();
        agent(&c, "a:1", 0);
        for i in 0..30 {
            routed_run(&c, "a:1", i % 2 == 0, true);
        }
        tune(&c).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        for _ in 0..10 {
            routed_run(&c, "a:1", false, true);
        }
        assert_eq!(evaluate_observing(&c).unwrap()[0]["decision"], "kept");
    }

    #[test]
    fn tuning_bounded() {
        let c = mem();
        assert!(matches!(apply_tuning(&c, "quality_floor", 0.1, "x", None, 99), Err(ImproveError::NoBounds(_))));
    }

    #[test]
    fn protected_change_is_proposal_only() {
        let c = mem();
        assert!(matches!(apply_tuning(&c, "security.grant_secrets", 1.0, "x", None, 99), Err(ImproveError::Protected(_))));
        let iid = propose(&c, "constitution.article_I", &json!("anything"), "an agent suggested this").unwrap();
        let row: (String, String) = c.query_row("SELECT kind, status FROM improvements WHERE improvement_id=?", [&iid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, ("proposal".to_string(), "proposed".to_string()));
    }
}
