//! Port of dbview.py: read-only ledger browser: allowlisted tables, parameterised SQL, read-only connection, redaction.
use crate::error::{Error, Result};
use regex::{Regex, RegexBuilder};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::LazyLock;

pub const MAX_LIMIT: i64 = 200;
pub const MAX_CELL: usize = 2048;

const MISSIONS: &str = "(SELECT mission_id FROM missions WHERE project_id IN (@@))";
const INTENTS: &str = "(SELECT intent_id FROM intents WHERE project_id IN (@@))";

fn tasks() -> String {
    format!("(SELECT task_id FROM tasks WHERE mission_id IN {MISSIONS})")
}
fn runs() -> String {
    format!("(SELECT run_id FROM runs WHERE mission_id IN {MISSIONS})")
}

/// table -> project filter SQL (one `@@` per use), or None = global. Scope reaches tables that only link through
/// mission / task / run / intent joins; a table with no project link stays global and says why (`global_reason`).
/// Order is the order `tables()` reports.
static TABLES: LazyLock<Vec<(&'static str, Option<String>)>> = LazyLock::new(|| {
    let (t, r) = (tasks(), runs());
    let s = |x: &str| Some(x.to_string());
    vec![
        ("missions", s("project_id IN (@@)")),
        ("tasks", Some(format!("mission_id IN {MISSIONS}"))),
        ("task_deps", Some(format!("task_id IN {t}"))),
        ("mandates", Some(format!("task_id IN {t}"))),
        ("runs", Some(format!("mission_id IN {MISSIONS}"))),
        ("events", Some(format!("mission_id IN {MISSIONS}"))),
        ("evaluations", Some(format!("run_id IN {r}"))),
        ("failures", Some(format!("run_id IN {r}"))),
        ("routing_decisions", Some(format!("task_id IN {t}"))),
        ("context_samples", Some(format!("run_id IN {r}"))),
        ("artifacts", Some(format!("run_id IN {r}"))),
        ("intents", s("project_id IN (@@)")),
        ("intent_artifacts", Some(format!("intent_id IN {INTENTS}"))),
        ("projects", s("project_id IN (@@)")),
        ("memory_documents", s("project_id IN (@@)")),
        ("lessons", Some(format!("source_run_id IN {r}"))),
        ("workflow_cache", s("project_id IN (@@)")),
        ("night_replay_queue", Some(format!("source_run_id IN {r}"))),
        ("ollaya_decisions", Some(format!("task_id IN {t} OR intent_id IN {INTENTS}"))),
        ("gate_findings", Some(format!("(ref_type='run' AND ref_id IN {r}) OR (ref_type='task' AND ref_id IN {t}) OR (ref_type='intent' AND ref_id IN {INTENTS})"))),
        ("agents", None), ("champions", None), ("skills", None), ("tools", None), ("models", None), ("permissions", None),
        ("config_versions", None), ("improvements", None), ("pattern_registry", None), ("decision_cache", None), ("eval_results", None),
    ]
});

/// why a table is not narrowed by project
fn global_reason(table: &str) -> Option<&'static str> {
    Some(match table {
        "agents" => "agent registry: shared by every project",
        "champions" => "per-bucket champion agents: cross-project",
        "skills" => "skill commons: machine-wide",
        "tools" => "tool/MCP registry: machine-wide",
        "models" => "model catalogue: machine-wide",
        "permissions" => "capability grants are subject-scoped, not project-scoped",
        "config_versions" => "system configuration history",
        "improvements" => "self-improvement ledger: system-wide",
        "pattern_registry" => "pattern registry: system-wide",
        "decision_cache" => "Ollaya decision cache is keyed by question, not project",
        "eval_results" => "evaluation-suite cache is keyed by suite/case, not project",
        _ => return None,
    })
}

/// Python: `env|token|secret|credential|password|passwd|prompt|api_?key|(?<!plan)_key$|^key$` (case-insensitive).
/// The lookbehind alternative is checked by hand (the regex crate has no lookaround).
fn secretish(name: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        RegexBuilder::new(r"env|token|secret|credential|password|passwd|prompt|api_?key|^key$").case_insensitive(true).build().unwrap()
    });
    if RE.is_match(name) {
        return true;
    }
    let low = name.to_lowercase();
    low.strip_suffix("_key").is_some_and(|head| !head.ends_with("plan"))
}

fn filter_of(table: &str) -> Option<&'static Option<String>> {
    TABLES.iter().find(|(t, _)| *t == table).map(|(_, f)| f)
}

pub fn ro(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        format!("file:{}?mode=ro", db_path.display()),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.pragma_update(None, "query_only", 1)?;
    Ok(conn)
}

/// (visible columns as (name, type), redacted column names)
type Cols = (Vec<(String, String)>, Vec<String>);

fn cols(conn: &Connection, table: &str) -> Result<Cols> {
    let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?; // table is allowlisted
    let all: Vec<(String, String)> = st
        .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default())))?
        .collect::<std::result::Result<_, _>>()?;
    let redacted = all.iter().filter(|c| secretish(&c.0)).map(|c| c.0.clone()).collect();
    Ok((all.into_iter().filter(|c| !secretish(&c.0)).collect(), redacted))
}

/// Project ids a `project` argument stands for: an id, a name (every project of that name) or a path.
pub fn resolve(conn: &Connection, project: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare("SELECT project_id FROM projects WHERE project_id=? OR name=? OR path=?")?;
    let ids: Vec<String> = st.query_map([project, project, project], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    Ok(if ids.is_empty() { vec!["\0unknown".to_string()] } else { ids })
}

fn where_clause(conn: &Connection, table: &str, project: Option<&str>) -> Result<(String, Vec<String>)> {
    let Some(Some(f)) = filter_of(table) else { return Ok((String::new(), vec![])) };
    let Some(project) = project.filter(|p| !p.is_empty()) else { return Ok((String::new(), vec![])) };
    let ids = resolve(conn, project)?;
    let uses = f.matches("@@").count();
    let params = std::iter::repeat_n(ids.clone(), uses).flatten().collect();
    Ok((format!(" WHERE {}", f.replace("@@", &vec!["?"; ids.len()].join(","))), params))
}

fn cell(v: rusqlite::types::ValueRef) -> Value {
    use rusqlite::types::ValueRef::*;
    match v {
        Null => Value::Null,
        Integer(i) => json!(i),
        Real(f) => json!(f),
        Text(t) => {
            let s = String::from_utf8_lossy(t);
            if s.chars().count() > MAX_CELL {
                json!(format!("{}…", crate::util::prefix(&s, MAX_CELL)))
            } else {
                json!(s)
            }
        }
        Blob(b) => json!(format!("<blob {} bytes>", b.len())),
    }
}

pub fn tables(db_path: &Path, project: Option<&str>) -> Result<Value> {
    let conn = ro(db_path)?;
    let mut out = Vec::new();
    for (t, f) in TABLES.iter() {
        let (columns, _) = cols(&conn, t)?;
        if columns.is_empty() {
            continue; // table absent from this schema version
        }
        let (w, p) = where_clause(&conn, t, project)?;
        let n: i64 = conn.query_row(&format!("SELECT count(*) FROM {t}{w}"), rusqlite::params_from_iter(p), |r| r.get(0))?;
        out.push(json!({"name": t, "columns": columns.iter().map(|(c, ty)| json!({"name": c, "type": ty})).collect::<Vec<_>>(), "row_count": n,
                        "project_scoped": f.is_some(), "scope": if f.is_some() { "project" } else { "global" }, "global_reason": global_reason(t)}));
    }
    Ok(json!({"tables": out}))
}

/// `Error::KeyNotFound(table)` (Python `UnknownTable`, a KeyError) for tables outside the allowlist.
pub fn rows(db_path: &Path, table: &str, project: Option<&str>, limit: i64, offset: i64) -> Result<Value> {
    let Some(f) = filter_of(table) else { return Err(Error::KeyNotFound(table.to_string())) };
    let (limit, offset) = (limit.clamp(1, MAX_LIMIT), offset.max(0));
    let conn = ro(db_path)?;
    let (columns, redacted) = cols(&conn, table)?;
    let (w, p) = where_clause(&conn, table, project)?;
    let total: i64 = conn.query_row(&format!("SELECT count(*) FROM {table}{w}"), rusqlite::params_from_iter(p.iter()), |r| r.get(0))?;
    let sel = columns.iter().map(|(c, _)| format!("\"{c}\"")).collect::<Vec<_>>().join(", ");
    let mut st = conn.prepare(&format!("SELECT {sel} FROM {table}{w} ORDER BY rowid DESC LIMIT ? OFFSET ?"))?;
    let mut params: Vec<rusqlite::types::Value> = p.into_iter().map(rusqlite::types::Value::Text).collect();
    params.extend([limit.into(), offset.into()]);
    let n = columns.len();
    let mut data: Vec<Value> = Vec::new();
    let mut q = st.query(rusqlite::params_from_iter(params))?;
    while let Some(r) = q.next()? {
        data.push(Value::Array((0..n).map(|i| cell(r.get_ref_unwrap(i))).collect()));
    }
    Ok(json!({"table": table, "columns": columns.iter().map(|c| &c.0).collect::<Vec<_>>(), "rows": data, "total": total, "redacted": redacted,
              "project_scoped": f.is_some(), "scope": if f.is_some() { "project" } else { "global" }, "global_reason": global_reason(table)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn ledger() -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("l.db");
        let c = db::connect(path.to_str().unwrap()).unwrap();
        for (pid, name) in [("p1", "alpha"), ("p2", "beta")] {
            let t = db::now();
            c.execute("INSERT INTO projects(project_id,path,name,created_at,updated_at) VALUES (?,?,?,?,?)", rusqlite::params![pid, format!("/{name}"), name, t, t]).unwrap();
            c.execute("INSERT INTO intents(intent_id,raw_request,desired_outcome,risk,project_id,created_at) VALUES (?,?,?,?,?,?)", rusqlite::params![format!("i{pid}"), "x", "y", "low", pid, t]).unwrap();
            c.execute("INSERT INTO missions(mission_id,intent_id,project_id,state,created_at,updated_at) VALUES (?,?,?,?,?,?)", rusqlite::params![format!("m{pid}"), format!("i{pid}"), pid, "DONE", t, t]).unwrap();
            c.execute("INSERT INTO events(event_id,ts,kind,mission_id,payload) VALUES (?,?,?,?,?)", rusqlite::params![format!("e{pid}"), t, "k", format!("m{pid}"), "{}"]).unwrap();
        }
        c.execute("INSERT INTO agents(agent_id,adapter,display_name,metadata,created_at) VALUES ('a','a','a','{}',?)", [db::now()]).unwrap();
        c.execute("INSERT INTO events(event_id,ts,kind,payload) VALUES ('big',?,?,?)", rusqlite::params![db::now(), "k", "z".repeat(5000)]).unwrap();
        (d, path)
    }

    #[test]
    fn db_allowlist_filter_redaction_readonly() {
        let (_d, ledger) = ledger();
        assert!(matches!(rows(&ledger, "sqlite_master", None, 50, 0), Err(Error::KeyNotFound(_))));
        assert!(matches!(rows(&ledger, "missions; DROP TABLE missions", None, 50, 0), Err(Error::KeyNotFound(_))));
        let r = rows(&ledger, "missions", Some("alpha"), 50, 0).unwrap();
        assert_eq!((r["total"].as_i64(), r["project_scoped"].as_bool(), r["rows"][0][0].as_str()), (Some(1), Some(true), Some("mp1")));
        assert_eq!(rows(&ledger, "events", Some("alpha"), 50, 0).unwrap()["total"], 1); // joined via mission; unlinked events excluded
        assert_eq!(rows(&ledger, "agents", Some("alpha"), 50, 0).unwrap()["project_scoped"], false);
        let allev = rows(&ledger, "events", None, 9999, 0).unwrap();
        assert_eq!(allev["total"], 3);
        let pi = allev["columns"].as_array().unwrap().iter().position(|c| c == "payload").unwrap();
        let big = allev["rows"].as_array().unwrap().iter().find(|r| r[0] == "big").unwrap();
        let cellv = big[pi].as_str().unwrap();
        assert!(cellv.chars().count() == 2049 && cellv.ends_with('…'));
        let runs = rows(&ledger, "runs", None, 50, 0).unwrap();
        assert!(runs["redacted"].as_array().unwrap().contains(&json!("environment")));
        assert!(!runs["columns"].as_array().unwrap().contains(&json!("environment")));
        let tb = tables(&ledger, Some("alpha")).unwrap();
        let by = |n: &str| tb["tables"].as_array().unwrap().iter().find(|t| t["name"] == n).unwrap().clone();
        assert_eq!((by("missions")["row_count"].as_i64(), by("agents")["project_scoped"].as_bool()), (Some(1), Some(false)));
        assert!(!by("runs")["columns"].as_array().unwrap().iter().any(|c| c["name"] == "environment"));
        assert_eq!(by("agents")["global_reason"], "agent registry: shared by every project");
        assert_eq!(by("missions")["global_reason"], Value::Null);
        // read-only connection
        assert!(ro(&ledger).unwrap().execute("DELETE FROM missions", []).is_err());
        // unknown project name matches nothing
        assert_eq!(rows(&ledger, "missions", Some("nope"), 50, 0).unwrap()["total"], 0);
        // limit/offset clamping and ordering
        let one = rows(&ledger, "events", None, 0, -5).unwrap();
        assert_eq!(one["rows"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn secret_column_rule_matches_the_python_regex() {
        for s in ["environment", "api_key", "apikey", "token_count", "password", "system_prompt", "key", "foo_key", "KEY"] {
            assert!(secretish(s), "{s}");
        }
        for s in ["plan_key", "keyboard", "monkey", "mission_id", "payload"] {
            assert!(!secretish(s), "{s}");
        }
    }
}
