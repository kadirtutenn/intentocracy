//! Port of maintenance.py: hourly upkeep (self-tuning, permission expiry, worktree prune, memory TTL and reindex).
//! Never spends agent tokens.
use crate::error::Result;
use crate::memory::{self, Embedder};
use crate::{db, improve};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

pub fn run(conn: &Connection, embedder: Option<&dyn Embedder>) -> Result<Value> {
    let mut out = Map::new();
    let mut tuning = improve::evaluate_observing(conn)?;
    tuning.extend(improve::tune(conn)?.into_iter().map(|i| json!({"applied": i})));
    out.insert("tuning".into(), json!(tuning));
    if let Some(e) = embedder {
        match memory::reindex(conn, e, 32) {
            Ok(n) => {
                out.insert("reindexed".into(), json!(n));
            }
            Err(crate::error::Error::Unavailable(m)) => {
                out.insert("reindex".into(), json!(format!("skipped: {m}")));
            }
            Err(e) => return Err(e),
        }
    }
    let expired: Vec<String> = {
        let mut st = conn.prepare(
            "SELECT permission_id FROM permissions WHERE revoked_at IS NULL AND expires_at IS NOT NULL
             AND expires_at <= ? AND permission_id NOT IN
             (SELECT json_extract(payload, '$.permission_id') FROM events WHERE kind='security.expired')")?;
        let rows = st.query_map([db::now()], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for pid in &expired {
        db::record_event(conn, "security.expired", Some(&json!({"permission_id": pid})), &Default::default(), true)?;
    }
    out.insert("expired_permissions".into(), json!(expired.len()));
    let paths: Vec<String> = {
        let mut st = conn.prepare("SELECT DISTINCT path FROM projects")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for path in paths {
        // one hung repo (network mount, lock) must not stall the rest of maintenance: workspace::git times out at 60 s
        let _ = crate::workspace::git(&["-C", &path, "worktree", "prune"], None);
    }
    let stale = conn.execute(
        "UPDATE memory_documents SET superseded_by='expired' WHERE superseded_by IS NULL
         AND ttl_days IS NOT NULL AND julianday('now') - julianday(created_at) > ttl_days", [])?;
    out.insert("stale_memories".into(), json!(stale));
    Ok(Value::Object(out))
}
