//! Port of db.py: connect/migrate, now/new_id, dumps/loads, record_event, config versions, backup.
use crate::error::Result;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

pub const MIGRATIONS: &[(i32, &str)] = &[
    (1, include_str!("../../../src/intentocracy/migrations/001_core.sql")),
    (2, include_str!("../../../src/intentocracy/migrations/002_memory.sql")),
    (3, include_str!("../../../src/intentocracy/migrations/003_skills_tools.sql")),
    (4, include_str!("../../../src/intentocracy/migrations/004_champions_replay.sql")),
    (5, include_str!("../../../src/intentocracy/migrations/005_workflow_cache.sql")),
    (6, include_str!("../../../src/intentocracy/migrations/006_improvements.sql")),
    (7, include_str!("../../../src/intentocracy/migrations/007_decomposition.sql")),
    (8, include_str!("../../../src/intentocracy/migrations/008_run_semantics.sql")),
    (9, include_str!("../../../src/intentocracy/migrations/009_agent_status.sql")),
    (10, include_str!("../../../src/intentocracy/migrations/010_plane.sql")),
    (11, include_str!("../../../src/intentocracy/migrations/011_plane_window_cache.sql")),
    (12, include_str!("../../../src/intentocracy/migrations/012_pattern_registry.sql")),
    (13, include_str!("../../../src/intentocracy/migrations/013_task_graph.sql")),
    (14, include_str!("../../../src/intentocracy/migrations/014_task_deps.sql")),
    (15, include_str!("../../../src/intentocracy/migrations/015_admission.sql")),
    (16, include_str!("../../../src/intentocracy/migrations/016_followup.sql")),
    (17, include_str!("../../../src/intentocracy/migrations/017_titles.sql")),
    (18, include_str!("../../../src/intentocracy/migrations/018_agent_alerts.sql")),
    (19, include_str!("../../../src/intentocracy/migrations/019_lifecycle.sql")),
];

pub fn connect(path: &str) -> rusqlite::Result<Connection> {
    if path != ":memory:" {
        if let Some(parent) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.set_prepared_statement_cache_capacity(128); // decision-path queries are prepared once per connection
    migrate(&conn)?;
    Ok(conn)
}

pub fn migrate(conn: &Connection) -> rusqlite::Result<i32> {
    let mut current: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (n, sql) in MIGRATIONS {
        if *n > current {
            conn.execute_batch(&format!("BEGIN;\n{sql}\nPRAGMA user_version={n};\nCOMMIT;"))?;
            current = *n;
        }
    }
    Ok(current)
}

/// Python `now()`: UTC, microseconds, trailing Z.
pub fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Python `new_id`: `<prefix>_<first 12 hex of a uuid4>`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// serde Formatter matching Python `json.dumps(sort_keys=True, ensure_ascii=False)`:
/// separators `", "` / `": "`, floats in Python `repr` style. Key order comes from serde_json's BTreeMap
/// (UTF-8 byte order == code point order == Python's sort).
struct PyFormatter;

impl serde_json::ser::Formatter for PyFormatter {
    fn begin_array_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        w.write_all(b": ")
    }
    fn write_f64<W: ?Sized + std::io::Write>(&mut self, w: &mut W, v: f64) -> std::io::Result<()> {
        w.write_all(py_float_repr(v).as_bytes())
    }
    fn write_f32<W: ?Sized + std::io::Write>(&mut self, w: &mut W, v: f32) -> std::io::Result<()> {
        w.write_all(py_float_repr(v as f64).as_bytes())
    }
}

/// Python `repr(float)`: shortest round-trip digits; scientific iff exp10 < -4 or >= 16; exponent `e-05`/`e+16`.
pub fn py_float_repr(v: f64) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    // Shortest round-trip digits, e.g. "1.5e-5". Rust's own shortest form breaks exact decimal ties upwards where
    // Python (David Gay) goes half-even, so search the smallest exact-rounded precision that round-trips instead.
    let e = (0..17)
        .map(|p| format!("{:.p$e}", v.abs()))
        .find(|s| s.parse::<f64>() == Ok(v.abs()))
        .unwrap_or_else(|| format!("{:e}", v.abs()));
    let (mant, exp) = e.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let sign = if v < 0.0 { "-" } else { "" };
    if !(-4..16).contains(&exp) {
        let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
        format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else if exp < 0 {
        format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
    } else {
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            format!("{sign}{digits}{}.0", "0".repeat(int_len - digits.len()))
        } else {
            format!("{sign}{}.{}", &digits[..int_len], &digits[int_len..])
        }
    }
}

/// Python `db.dumps` for JSON values. (`default=str` never triggers: `Value` holds only JSON types; NaN/inf
/// cannot occur in a `Value`.)
pub fn dumps(v: &Value) -> String {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, PyFormatter);
    v.serialize(&mut ser).expect("serializing a Value cannot fail");
    String::from_utf8(buf).expect("json is utf-8")
}

/// Python `db.loads`: `None -> None`, otherwise parse (errors like `json.loads`).
pub fn loads(text: Option<&str>) -> Result<Option<Value>> {
    text.map(|t| serde_json::from_str(t).map_err(Into::into)).transpose()
}

/// Run `f` as one commit unit, like Python's implicit transaction + `conn.commit()`. In autocommit mode it wraps
/// BEGIN/COMMIT (ROLLBACK on error); inside a caller's open transaction it runs `f` and then commits it.
pub fn in_txn<T>(conn: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let owned = conn.is_autocommit();
    if owned {
        // IMMEDIATE: a deferred BEGIN that reads then writes fails with SQLITE_BUSY_SNAPSHOT (no busy-wait) when a sibling thread's
        // connection commits in between; Python only opens its implicit transaction at the first write
        conn.prepare_cached("BEGIN IMMEDIATE")?.execute([])?; // prepared once per connection: transactions are on the decision path
    }
    match f() {
        Ok(v) => {
            conn.prepare_cached("COMMIT")?.execute([])?;
            Ok(v)
        }
        Err(e) => {
            if owned {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(e)
        }
    }
}

/// Foreign keys of an event row (Python keyword args).
#[derive(Default, Clone, Copy)]
pub struct EventRefs<'a> {
    pub intent_id: Option<&'a str>,
    pub mission_id: Option<&'a str>,
    pub task_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub agent_id: Option<&'a str>,
}

/// INSERT only (no commit); building block for `in_txn` composites.
pub fn insert_event(conn: &Connection, kind: &str, payload: Option<&Value>, refs: &EventRefs) -> Result<String> {
    let eid = new_id("evt");
    let empty = json!({});
    conn.execute(
        "INSERT INTO events(event_id, ts, kind, intent_id, mission_id, task_id, run_id, agent_id, payload)
         VALUES (?,?,?,?,?,?,?,?,?)",
        rusqlite::params![eid, now(), kind, refs.intent_id, refs.mission_id, refs.task_id, refs.run_id, refs.agent_id,
                          dumps(payload.unwrap_or(&empty))],
    )?;
    Ok(eid)
}

/// Python `record_event`. `commit=true` commits (see `in_txn`); `commit=false` leaves it to the caller's open
/// transaction (in autocommit mode the row is of course committed immediately).
pub fn record_event(conn: &Connection, kind: &str, payload: Option<&Value>, refs: &EventRefs, commit: bool) -> Result<String> {
    if commit {
        in_txn(conn, || insert_event(conn, kind, payload, refs))
    } else {
        insert_event(conn, kind, payload, refs)
    }
}

/// Python `backup`: online copy of `conn` into the database file `dest`.
pub fn backup(conn: &Connection, dest: &Path) -> Result<()> {
    conn.backup(rusqlite::DatabaseName::Main, dest, None)?;
    Ok(())
}

/// Latest active value of a versioned, tunable setting (`None` where Python returns its default).
pub fn get_config(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let mut st = conn.prepare_cached("SELECT value FROM config_versions WHERE key=? AND status='active' ORDER BY created_at DESC LIMIT 1")?;
    let text: Option<String> = match st.query_row([key], |r| r.get(0)) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    loads(text.as_deref())
}

/// Several `get_config` keys in ONE round trip (decision paths read a handful of tunables per call). Keys with no
/// active value are absent from the map; the newest active row wins, like `get_config`.
pub fn get_configs(conn: &Connection, keys: &[&str]) -> Result<std::collections::HashMap<String, Value>> {
    let mut out = std::collections::HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let sql = format!("SELECT key, value FROM config_versions WHERE key IN ({}) AND status='active' ORDER BY created_at ASC",
                      vec!["?"; keys.len()].join(","));
    let mut st = conn.prepare_cached(&sql)?;
    let rows = st.query_map(rusqlite::params_from_iter(keys.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
    for r in rows {
        let (k, v) = r?;
        if let Some(v) = loads(v.as_deref())? {
            out.insert(k, v);
        } else {
            out.remove(&k);
        }
    }
    Ok(out)
}

pub fn set_config(conn: &Connection, key: &str, value: &Value, reason: &str, status: &str) -> Result<String> {
    let vid = new_id("cfg");
    let prev = get_config(conn, key)?.unwrap_or(Value::Null);
    in_txn(conn, || {
        if status == "active" {
            conn.execute("UPDATE config_versions SET status='superseded' WHERE key=? AND status='active'", [key])?;
        }
        conn.execute(
            "INSERT INTO config_versions(version_id, key, value, previous, reason, status, created_at) VALUES (?,?,?,?,?,?,?)",
            rusqlite::params![vid, key, dumps(value), dumps(&prev), reason, status, now()],
        )?;
        insert_event(
            conn,
            "config.change",
            Some(&json!({"key": key, "version_id": vid, "value": value, "previous": prev, "reason": reason, "status": status})),
            &EventRefs::default(),
        )?;
        Ok(())
    })?;
    Ok(vid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file_db() -> (tempfile::TempDir, Connection) {
        let d = tempfile::tempdir().unwrap();
        let c = connect(d.path().join("home/x.db").to_str().unwrap()).unwrap();
        (d, c)
    }

    #[test]
    fn migrates_to_19_and_is_idempotent() {
        let c = connect(":memory:").unwrap();
        assert_eq!(migrate(&c).unwrap(), 19);
        let n: i64 = c.query_row("SELECT count(*) FROM sqlite_master WHERE type='table'", [], |r| r.get(0)).unwrap();
        assert!(n > 20);
    }

    #[test]
    fn pragmas() {
        let (_d, c) = file_db();
        let j: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        let fk: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!((j.as_str(), fk), ("wal", 1));
    }

    #[test]
    fn dumps_matches_python() {
        // python: json.dumps({"b":1,"a":"ş","c":[1,2,{"z":None,"y":True}],"d":{}}, sort_keys=True, ensure_ascii=False)
        let v = json!({"b":1,"a":"ş","c":[1,2,{"z":null,"y":true}],"d":{}, "e": []});
        assert_eq!(dumps(&v), r#"{"a": "ş", "b": 1, "c": [1, 2, {"y": true, "z": null}], "d": {}, "e": []}"#);
        assert_eq!(dumps(&json!("a\"b\\c\n\u{1}\u{7f}é")), "\"a\\\"b\\\\c\\n\\u0001\u{7f}é\"");
        assert_eq!(dumps(&json!({"é": 1, "z": 2, "Z": 3})), r#"{"Z": 3, "z": 2, "é": 1}"#);
    }

    #[test]
    fn float_repr_matches_python() {
        // expected values produced by python3 repr(float)
        for (v, s) in [
            (1.0, "1.0"), (-1.0, "-1.0"), (0.0, "0.0"), (0.5, "0.5"), (0.1, "0.1"), (1e-5, "1e-05"), (1.5e-5, "1.5e-05"),
            (0.0001, "0.0001"), (0.00012345, "0.00012345"), (1e15, "1000000000000000.0"), (1e16, "1e+16"),
            (1.5e16, "1.5e+16"), (123456789012345680.0, "1.2345678901234568e+17"), (1e22, "1e+22"), (1e100, "1e+100"),
            (1e-100, "1e-100"), (123.456, "123.456"), (100.0, "100.0"), (0.30000000000000004, "0.30000000000000004"),
            (5e-324, "5e-324"), (1.7976931348623157e308, "1.7976931348623157e+308"), (2.5, "2.5"), (-0.0, "-0.0"),
            (9007199254740993.0, "9007199254740992.0"), (-676960324298580.2, "-676960324298580.2"), (999999999999999.9, "999999999999999.9"),
        ] {
            assert_eq!(py_float_repr(v), s, "{v:e}");
        }
        assert_eq!(dumps(&json!({"x": 1.0, "y": 1e-5, "z": 3})), r#"{"x": 1.0, "y": 1e-05, "z": 3}"#);
    }

    #[test]
    fn ids_and_time() {
        let id = new_id("run");
        assert!(id.starts_with("run_") && id.len() == 4 + 12);
        let t = now();
        assert!(t.ends_with('Z') && t.len() == "2026-01-01T00:00:00.000000Z".len());
    }

    #[test]
    fn loads_none_and_json() {
        assert_eq!(loads(None).unwrap(), None);
        assert_eq!(loads(Some("{\"a\": 1}")).unwrap(), Some(json!({"a": 1})));
        assert!(loads(Some("{bad")).is_err());
    }

    #[test]
    fn record_event_and_config_versions() {
        let (_d, c) = file_db();
        let refs = EventRefs { agent_id: Some("a1"), ..Default::default() };
        let id = record_event(&c, "x.y", Some(&json!({"k": 1.0})), &refs, true).unwrap();
        let (kind, payload, agent): (String, String, Option<String>) = c
            .query_row("SELECT kind, payload, agent_id FROM events WHERE event_id=?", [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!((kind.as_str(), payload.as_str(), agent.as_deref()), ("x.y", r#"{"k": 1.0}"#, Some("a1")));

        assert_eq!(get_config(&c, "budget.daily_tokens").unwrap(), None);
        let v1 = set_config(&c, "budget.daily_tokens", &json!(50), "test", "active").unwrap();
        let v2 = set_config(&c, "budget.daily_tokens", &json!(60), "again", "active").unwrap();
        assert_eq!(get_config(&c, "budget.daily_tokens").unwrap(), Some(json!(60)));
        let st: String = c.query_row("SELECT status FROM config_versions WHERE version_id=?", [&v1], |r| r.get(0)).unwrap();
        assert_eq!(st, "superseded");
        let prev: String = c.query_row("SELECT previous FROM config_versions WHERE version_id=?", [&v2], |r| r.get(0)).unwrap();
        assert_eq!(prev, "50");
        let first_prev: String = c.query_row("SELECT previous FROM config_versions WHERE version_id=?", [&v1], |r| r.get(0)).unwrap();
        assert_eq!(first_prev, "null");
        // non-active versions never become the value and never supersede
        set_config(&c, "budget.daily_tokens", &json!(1), "proposal", "proposed").unwrap();
        assert_eq!(get_config(&c, "budget.daily_tokens").unwrap(), Some(json!(60)));
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='config.change'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn foreign_keys_enforced() {
        let (_d, c) = file_db();
        let r = c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m9','nope','NEW','t','t')", []);
        assert!(r.is_err());
    }

    #[test]
    fn backup_restore() {
        let (d, c) = file_db();
        let t = now();
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i1','x','x','low',?)", [&t]).unwrap();
        c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m1','i1','NEW',?,?)", [&t, &t]).unwrap();
        let dest = d.path().join("b.db");
        backup(&c, &dest).unwrap();
        let restored = connect(dest.to_str().unwrap()).unwrap();
        let s: String = restored.query_row("SELECT state FROM missions WHERE mission_id='m1'", [], |r| r.get(0)).unwrap();
        assert_eq!(s, "NEW");
    }
}
