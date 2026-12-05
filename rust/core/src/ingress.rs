//! Intent Ingress: what a Notch/Dashboard composer may add to a plain intent: a follow-up link and attached files (port
//! of ingress.py). A follow-up is a NEW intent through the same pipeline as any CLI submission. It carries context,
//! never authority: permission flags come only from the request itself, and the parent mission and its mandate are
//! never touched.
//!
//! Deviation: `mimetypes.guess_type` is a built-in table of the common extensions (Python also reads the system mime
//! files); unknown types fall back exactly like Python (`text/plain` for text, `application/octet-stream` otherwise).
use crate::config::expanduser;
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::memory::store_artifact;
use crate::security::{redact, truthy};
use crate::util::{char_slice, py_repr_list, py_str};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const MAX_ARTIFACT_BYTES: u64 = 10_000_000;
pub const INLINE_CHARS: usize = 4000;
const SECRET_DIRS: [&str; 7] = [".ssh", ".aws", ".gnupg", ".kube", ".docker", "Keychains", ".password-store"];
static SECRET_NAMES: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"^(\.env.*|\.netrc|\.git-credentials|\.pgpass|\.npmrc|\.pypirc|id_(rsa|dsa|ecdsa|ed25519)|.*\.(pem|key|p12|pfx|keychain-db))$").unwrap());
pub const ORIGINS: [&str; 4] = ["api", "cli", "dashboard", "notch"];

fn guess_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_lowercase();
    Some(match ext.as_str() {
        "txt" | "text" | "log" | "conf" | "ini" | "cfg" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "py" => "text/x-python",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "js" | "mjs" => "text/javascript",
        "xml" => "text/xml",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "sh" => "application/x-sh",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        _ => return None,
    })
}

/// `data[:65536].decode("utf-8")` succeeds and carries no NUL (a multi-byte char cut at the slice end counts as binary,
/// exactly like Python).
fn is_text(data: &[u8]) -> bool {
    let head = &data[..data.len().min(65536)];
    std::str::from_utf8(head).is_ok() && !head.contains(&0)
}

fn resolve(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// ArtifactRef -> `{artifact_id, name, media_type, size}`. `{"path": ...}` ingests a local file into the
/// content-addressed store (secrets redacted from text); `{"artifact_id": ...}` references one already stored.
pub fn attach(conn: &Connection, home: &Path, refs: &[Value]) -> Result<Vec<Value>> {
    let mut out = vec![];
    for r in refs {
        let Some(m) = r.as_object() else {
            return Err(Error::Value("an artifact ref must be an object with `path` or `artifact_id`".into()));
        };
        let name_of = |default: String| m.get("name").filter(|n| truthy(n)).map_or(default, py_str);
        if let Some(aid) = m.get("artifact_id").filter(|a| truthy(a)) {
            let aid = py_str(aid);
            let row: Option<(String, Option<String>, Option<i64>)> = conn.prepare_cached("SELECT artifact_id, media_type, size FROM artifacts WHERE artifact_id=?")?
                .query_row([&aid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok();
            let Some((id, media, size)) = row else { return Err(Error::Value(format!("unknown artifact {aid}"))) };
            out.push(json!({"artifact_id": id, "name": name_of(char_slice(&id, 0, 12)), "media_type": media, "size": size}));
            continue;
        }
        let p = expanduser(&m.get("path").filter(|p| truthy(p)).map_or(String::new(), py_str));
        let pname = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !p.is_file() {
            return Err(Error::Value(format!("attachment not found: {}", if p.as_os_str().is_empty() { ".".into() } else { p.display().to_string() })));
        }
        let rp = resolve(&p);
        let rname = rp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if rp.components().any(|c| SECRET_DIRS.contains(&c.as_os_str().to_string_lossy().as_ref())) || SECRET_NAMES.is_match(&rname) {
            return Err(Error::Value(format!("refusing to attach a credential file: {pname}")));
        }
        if std::fs::metadata(&p)?.len() > MAX_ARTIFACT_BYTES {
            return Err(Error::Value(format!("attachment too large (> {} MB): {pname}", MAX_ARTIFACT_BYTES / 1_000_000)));
        }
        let mut data = std::fs::read(&p)?;
        let text = is_text(&data);
        let mut media = guess_type(&pname).map(String::from).unwrap_or_else(|| if text { "text/plain".into() } else { "application/octet-stream".into() });
        if text {
            data = redact(&String::from_utf8_lossy(&data)).into_bytes();
            if !media.starts_with("text/") {
                media = "text/plain".into();
            }
        }
        let sha = store_artifact(conn, home, &data, None, &media, Some(&format!("attachment {pname}")))?;
        out.push(json!({"artifact_id": sha, "name": name_of(pname.clone()), "media_type": media, "size": data.len()}));
    }
    Ok(out)
}

pub fn link_artifacts(conn: &Connection, intent_id: &str, refs: &[Value]) -> Result<()> {
    db::in_txn(conn, || {
        for r in refs {
            conn.execute("INSERT OR IGNORE INTO intent_artifacts(intent_id, artifact_id, name, created_at) VALUES (?,?,?,?)",
                         params![intent_id, r["artifact_id"].as_str(), r["name"].as_str(), db::now()])?;
        }
        if !refs.is_empty() {
            let ids: Vec<&Value> = refs.iter().map(|r| &r["artifact_id"]).collect();
            db::insert_event(conn, "intent.artifacts_attached", Some(&json!({"artifacts": ids})), &EventRefs { intent_id: Some(intent_id), ..Default::default() })?;
        }
        Ok(())
    })
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `re.search(rf"(?<![\w-]){re.escape(needle)}(?![\w-])", hay)`
fn has_token(hay: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(pos) = hay[from..].find(needle) {
        let (s, e) = (from + pos, from + pos + needle.len());
        let before_ok = hay[..s].chars().next_back().is_none_or(|c| !is_word(c) && c != '-');
        let after_ok = hay[e..].chars().next().is_none_or(|c| !is_word(c) && c != '-');
        if before_ok && after_ok {
            return true;
        }
        from = s + hay[s..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// No project given (Notch/Dashboard): a known project NAMED in the text wins (longest name). Anything else stays
/// unresolved (None): guessing from history bound system questions to whatever repo was touched last.
pub fn infer_project(conn: &Connection, text: &str) -> Result<Option<(String, String)>> {
    let low = text.to_lowercase();
    let mut st = conn.prepare_cached("SELECT name, path FROM projects")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
    let mut named: Vec<(String, String)> = rows.into_iter().filter(|(n, _)| n.chars().count() > 2 && has_token(&low, &n.to_lowercase())).collect();
    named.sort_by_key(|(n, _)| std::cmp::Reverse(n.chars().count()));
    Ok(named.into_iter().next().map(|(_, p)| (p, "named".to_string())))
}

/// The acceptance guarantee: the moment Core returns a mission_id it is already a row (state NEW), so it is queryable
/// while queued, survives a restart (recover() fails NEW missions) and every later write upserts onto it. One
/// transaction: the intent, the mission and the event land together or not at all.
pub fn accept(conn: &Connection, body: &Value) -> Result<()> {
    let t = db::now();
    let text = redact(&py_str(&body["text"]));
    db::in_txn(conn, || {
        // risk 'low' is only the NOT NULL placeholder: classification_status='pending' says it is not a classification
        conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, classification_status, idempotency_key, created_at) VALUES (?,?,?,?,'pending',?,?)",
                     params![body["intent_id"].as_str(), text, text, "low", body.get("idempotency_key").and_then(Value::as_str), t])?;
        conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)",
                     params![body["mission_id"].as_str(), body["intent_id"].as_str(), "NEW", t, t])?;
        if let Some(f) = body.get("follow_up_of").filter(|f| truthy(f)) {
            conn.execute("UPDATE missions SET follow_up_of=? WHERE mission_id=?", params![f.as_str(), body["mission_id"].as_str()])?;
        }
        db::insert_event(conn, "intent.accepted", Some(&json!({"origin": body["origin"]})),
                         &EventRefs { intent_id: body["intent_id"].as_str(), mission_id: body["mission_id"].as_str(), ..Default::default() })?;
        Ok(())
    })
}

/// True when a human granted write to this mission or an earlier one it continues (follow-up or re-run after a
/// grant). Read from the grant records, never from any text: a follow-up of approved work is not asked again.
pub fn granted_write(conn: &Connection, mission_id: Option<&str>) -> Result<bool> {
    let mut m = mission_id.filter(|m| !m.is_empty()).map(String::from);
    for _ in 0..10 { // bounded: a cycle in the links never spins
        let Some(id) = m else { return Ok(false) };
        if conn.prepare_cached("SELECT 1 FROM events WHERE mission_id=? AND kind='mission.transition'
                                AND json_extract(payload, '$.grant.allow_write')")?.exists([&id])? {
            return Ok(true);
        }
        m = conn.prepare_cached("SELECT coalesce(parent_mission_id, follow_up_of) FROM missions WHERE mission_id=?")?
            .query_row([&id], |r| r.get::<_, Option<String>>(0)).optional()?.flatten();
    }
    Ok(false)
}

pub type FirstFn<'a> = dyn Fn(&Connection, &str) -> Result<Option<(String, String)>> + 'a;

/// The first mission of an idempotency key (a resend returns it instead of creating a second one).
pub fn first(conn: &Connection, key: &str) -> Result<Option<(String, String)>> {
    Ok(conn.prepare_cached("SELECT i.intent_id, m.mission_id FROM intents i JOIN missions m ON m.intent_id=i.intent_id WHERE i.idempotency_key=? ORDER BY m.created_at LIMIT 1")?
        .query_row([key], |r| Ok((r.get(0)?, r.get(1)?))).ok())
}

/// Validate and normalize a submission BEFORE it is queued (errors are the caller's, not a dangling job). A follow-up
/// inherits the parent's project when none is given; attachments become ArtifactRefs. Authority flags are untouched.
pub fn prepare(conn: &Connection, home: &Path, body: &Value) -> Result<Value> {
    prepare_with(conn, home, body, &first)
}

/// `prepare` with the duplicate lookup injected (tests make the racing request see nothing the first time).
pub fn prepare_with(conn: &Connection, home: &Path, body: &Value, first_of: &FirstFn<'_>) -> Result<Value> {
    let mut body = body.as_object().cloned().unwrap_or_default();
    let get = |b: &serde_json::Map<String, Value>, k: &str| b.get(k).filter(|v| truthy(v)).cloned();
    if let Some(parent) = get(&body, "follow_up_of") {
        let pid = py_str(&parent);
        let row: Option<Option<String>> = conn.prepare_cached("SELECT p.path FROM missions m LEFT JOIN projects p ON p.project_id=m.project_id WHERE m.mission_id=?")?
            .query_row([&pid], |r| r.get(0)).ok();
        let Some(path) = row else { return Err(Error::Value(format!("follow_up_of: unknown mission {pid}"))) };
        if get(&body, "project").is_none() {
            body.insert("project".into(), json!(path));
        }
    }
    let origin = get(&body, "origin").map_or("api".to_string(), |o| py_str(&o));
    if !ORIGINS.contains(&origin.as_str()) {
        return Err(Error::Value(format!("origin must be one of {}", py_repr_list(&ORIGINS))));
    }
    let text = body.get("text").map(py_str).ok_or_else(|| Error::KeyNotFound("text".into()))?;
    if get(&body, "project").is_none() && (origin == "notch" || origin == "dashboard") {
        // the human states intent, not a path
        match infer_project(conn, &text)? {
            Some((p, how)) => {
                body.insert("project".into(), json!(p));
                body.insert("project_how".into(), json!(how));
            }
            None => {
                body.insert("project".into(), Value::Null);
                body.insert("project_how".into(), json!("unresolved"));
            }
        }
    } else if get(&body, "project").is_some() {
        body.entry("project_how").or_insert(json!("explicit"));
    } else {
        body.insert("project_how".into(), json!("unresolved"));
    }
    body.insert("origin".into(), json!(origin));
    let key = get(&body, "idempotency_key").map(|k| py_str(&k));
    let dup = |b: &serde_json::Map<String, Value>, d: (String, String)| -> Value {
        let mut b = b.clone();
        b.insert("intent_id".into(), json!(d.0));
        b.insert("mission_id".into(), json!(d.1));
        b.insert("duplicate".into(), json!(true));
        Value::Object(b)
    };
    if let Some(k) = &key {
        if let Some(d) = first_of(conn, k)? {
            return Ok(dup(&body, d)); // a resend returns the first mission instead of creating a second one
        }
    }
    body.insert("intent_id".into(), json!(db::new_id("int")));
    body.insert("mission_id".into(), json!(db::new_id("mis"))); // returned with the 202; the run uses them
    let refs: Vec<Value> = body.get("artifacts").and_then(Value::as_array).cloned().unwrap_or_default();
    body.insert("artifact_refs".into(), json!(attach(conn, home, &refs)?));
    let as_value = Value::Object(body.clone());
    match accept(conn, &as_value) {
        Ok(()) => Ok(as_value),
        Err(Error::Sql(rusqlite::Error::SqliteFailure(e, _))) if e.code == rusqlite::ErrorCode::ConstraintViolation => {
            if let Some(k) = &key {
                if let Some(d) = first_of(conn, k)? {
                    return Ok(dup(&body, d)); // a concurrent resend won the unique index: same answer, not a 500
                }
            }
            Err(Error::Sql(rusqlite::Error::SqliteFailure(e, None)))
        }
        Err(e) => Err(e),
    }
}

/// Mandate inputs describing the prior mission and the attached files (bounded; text is inlined, binaries by reference).
pub fn context(conn: &Connection, follow_up_of: Option<&str>, refs: &[Value]) -> Result<Vec<Value>> {
    let mut inputs = vec![];
    if let Some(f) = follow_up_of.filter(|f| !f.is_empty()) {
        let row: Option<(String, String, Option<String>, Option<String>)> = conn.prepare_cached(
            "SELECT m.state, i.raw_request, r.worker_return, json_extract(r.metadata, '$.acceptance_state')
             FROM missions m JOIN intents i ON i.intent_id=m.intent_id LEFT JOIN runs r ON r.mission_id=m.mission_id
             WHERE m.mission_id=? ORDER BY r.started_at DESC LIMIT 1")?.query_row([f], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ok();
        if let Some((state, req, wr, acc)) = row {
            let result = match wr.as_deref().filter(|w| !w.is_empty()) {
                Some(w) => db::loads(Some(w))?.filter(truthy).and_then(|v| v.get("RESULT").cloned()),
                None => None,
            };
            let mut s = format!("This continues mission {f} (state {state}");
            if let Some(a) = acc.filter(|a| !a.is_empty()) {
                s.push_str(&format!(", acceptance {a}"));
            }
            s.push_str(&format!("). Earlier request: {}", char_slice(&req, 0, 500)));
            if let Some(r) = result.filter(truthy) {
                s.push_str(&format!(" Earlier result: {}", char_slice(&py_str(&r), 0, 800)));
            }
            inputs.push(json!({"type": "followup", "text": redact(&s)}));
        }
    }
    for r in refs {
        let mut text = Value::Null;
        if r["media_type"].as_str().is_some_and(|m| m.starts_with("text/")) {
            let row: Option<String> = conn.prepare_cached("SELECT path FROM artifacts WHERE artifact_id=?")?.query_row([r["artifact_id"].as_str()], |r| r.get(0)).ok();
            if let Some(p) = row.filter(|p| Path::new(p).exists()) {
                text = json!(char_slice(&String::from_utf8_lossy(&std::fs::read(p)?), 0, INLINE_CHARS));
            }
        }
        inputs.push(json!({"type": "attachment", "name": r["name"], "artifact_id": r["artifact_id"], "media_type": r["media_type"], "size": r["size"], "text": text}));
    }
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{git_repo, mem};
    use crate::util::TempDir;

    fn home() -> TempDir {
        TempDir::new("ingress-home-").unwrap()
    }

    #[test]
    fn ingress_never_guesses_a_project_and_allocates_ids() {
        let c = mem();
        let h = home();
        c.execute("INSERT INTO projects(project_id, name, path, created_at, updated_at) VALUES ('p1','recent','/tmp/x/recent',?,?)", [db::now(), db::now()]).unwrap();
        let body = prepare(&c, &h.0, &json!({"text": "what is an API?", "origin": "dashboard"})).unwrap();
        assert!(body["project"].is_null() && body["project_how"] == "unresolved");
        assert!(body["intent_id"].as_str().unwrap().starts_with("int_") && body["mission_id"].as_str().unwrap().starts_with("mis_"));
        let named = prepare(&c, &h.0, &json!({"text": "explain recent app", "origin": "dashboard"})).unwrap();
        assert!(named["project"].as_str().unwrap().ends_with("/recent") && named["project_how"] == "named");
        let cli = prepare(&c, &h.0, &json!({"text": "explain recent app"})).unwrap();
        assert!(cli["project"].is_null() && cli["project_how"] == "unresolved"); // only Notch/Dashboard infer
        let t = TempDir::new("ingress-p-").unwrap();
        let explicit = prepare(&c, &h.0, &json!({"text": "explain app.py", "project": git_repo(&t.0.join("p")).to_string_lossy()})).unwrap();
        assert_eq!(explicit["project_how"], "explicit");
        assert!(matches!(prepare(&c, &h.0, &json!({"text": "x", "origin": "email"})), Err(Error::Value(m)) if m == "origin must be one of ['api', 'cli', 'dashboard', 'notch']"));
    }

    #[test]
    fn accepted_mission_is_a_row_before_it_runs_and_unclassified_is_pending() {
        let c = mem();
        let body = prepare(&c, &home().0, &json!({"text": "explain app.py"})).unwrap();
        let st: String = c.query_row("SELECT state FROM missions WHERE mission_id=?", [body["mission_id"].as_str()], |r| r.get(0)).unwrap();
        assert_eq!(st, "NEW"); // queryable while still queued
        let cs: String = c.query_row("SELECT classification_status FROM intents WHERE intent_id=?", [body["intent_id"].as_str()], |r| r.get(0)).unwrap();
        assert_eq!(cs, "pending");
        let ev: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='intent.accepted' AND mission_id=?", [body["mission_id"].as_str()], |r| r.get(0)).unwrap();
        assert_eq!(ev, 1);
    }

    #[test]
    fn acceptance_is_atomic() {
        let c = mem();
        let t = db::now();
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('int_old','x','x','low',?)", [&t]).unwrap();
        c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('mis_a','int_old','NEW',?,?)", [&t, &t]).unwrap();
        // the mission insert collides: the intent that went in before it must not stay
        assert!(accept(&c, &json!({"text": "x", "intent_id": "int_a", "mission_id": "mis_a", "origin": "api"})).is_err());
        let n: i64 = c.query_row("SELECT count(*) FROM intents WHERE intent_id='int_a'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn resend_with_idempotency_key_returns_first_mission() {
        let c = mem();
        let h = home();
        let a = prepare(&c, &h.0, &json!({"text": "what is an API?", "idempotency_key": "k1"})).unwrap();
        let b = prepare(&c, &h.0, &json!({"text": "what is an API?", "idempotency_key": "k1"})).unwrap();
        assert!(b["duplicate"] == true && b["mission_id"] == a["mission_id"] && a.get("duplicate").is_none());
        let n: i64 = c.query_row("SELECT count(*) FROM missions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn concurrent_resend_loses_the_index_race_gracefully() {
        let c = mem();
        let h = home();
        let first_one = prepare(&c, &h.0, &json!({"text": "what is an API?", "idempotency_key": "k9"})).unwrap();
        let calls = std::cell::Cell::new(0);
        // the racing request ran its duplicate check before the first one committed: it saw nothing
        let seen = |c: &Connection, k: &str| -> Result<Option<(String, String)>> {
            calls.set(calls.get() + 1);
            if calls.get() > 1 { first(c, k) } else { Ok(None) }
        };
        let again = prepare_with(&c, &h.0, &json!({"text": "what is an API?", "idempotency_key": "k9"}), &seen).unwrap();
        assert!(again["duplicate"] == true && again["mission_id"] == first_one["mission_id"]);
    }

    #[test]
    fn credential_files_are_never_attached() {
        let c = mem();
        let h = home();
        let t = TempDir::new("ingress-cred-").unwrap();
        for name in ["id_ed25519", "server.pem", ".netrc", ".git-credentials", "login.keychain-db", ".env.local"] {
            let f = t.0.join(name);
            std::fs::write(&f, "secret").unwrap();
            match attach(&c, &h.0, &[json!({"path": f.to_string_lossy()})]) {
                Err(Error::Value(m)) => assert!(m.contains("credential"), "{name}: {m}"),
                other => panic!("{name}: {other:?}"),
            }
        }
        assert!(matches!(attach(&c, &h.0, &[json!("x")]), Err(Error::Value(_))));
        assert!(matches!(attach(&c, &h.0, &[json!({"path": "/nonexistent/zzz"})]), Err(Error::Value(m)) if m.starts_with("attachment not found")));
    }

    #[test]
    fn text_attachments_are_redacted_stored_inlined_and_referenced() {
        let c = mem();
        let h = home();
        let t = TempDir::new("ingress-att-").unwrap();
        let f = t.0.join("notes.txt");
        std::fs::write(&f, format!("deploy key sk-ant-{}\nhello", "A".repeat(40))).unwrap();
        let bin = t.0.join("blob.bin");
        std::fs::write(&bin, [0u8, 1, 2, 255]).unwrap();
        let refs = attach(&c, &h.0, &[json!({"path": f.to_string_lossy()}), json!({"path": bin.to_string_lossy(), "name": "my blob"})]).unwrap();
        assert_eq!((refs[0]["media_type"].as_str(), refs[0]["name"].as_str()), (Some("text/plain"), Some("notes.txt")));
        assert_eq!((refs[1]["media_type"].as_str(), refs[1]["name"].as_str()), (Some("application/octet-stream"), Some("my blob")));
        let again = attach(&c, &h.0, &[json!({"artifact_id": refs[0]["artifact_id"]})]).unwrap();
        assert_eq!(again[0]["size"], refs[0]["size"]);
        assert_eq!(again[0]["name"].as_str().unwrap().len(), 12);
        assert!(matches!(attach(&c, &h.0, &[json!({"artifact_id": "nope"})]), Err(Error::Value(m)) if m == "unknown artifact nope"));
        let inputs = context(&c, None, &refs).unwrap();
        let text = inputs[0]["text"].as_str().unwrap();
        assert!(text.contains("hello") && !text.contains("sk-ant-AAAA") && inputs[1]["text"].is_null());
        link_artifacts(&c, "int_1", &refs).unwrap_err(); // int_1 is not an intent: the foreign key refuses it
        let n: i64 = c.query_row("SELECT count(*) FROM intent_artifacts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn follow_up_inherits_the_project_and_carries_context_never_authority() {
        let c = mem();
        let h = home();
        let t = TempDir::new("ingress-fu-").unwrap();
        let proj = git_repo(&t.0.join("proj"));
        let first_body = prepare(&c, &h.0, &json!({"text": "add a greeting function to app.py", "project": proj.to_string_lossy()})).unwrap();
        c.execute("INSERT INTO projects(project_id, name, path, created_at, updated_at) VALUES ('p1','proj',?,?,?)", params![proj.to_string_lossy(), db::now(), db::now()]).unwrap();
        c.execute("UPDATE missions SET project_id='p1', state='BLOCKED' WHERE mission_id=?", [first_body["mission_id"].as_str()]).unwrap();
        let body = prepare(&c, &h.0, &json!({"text": "yes, go ahead and allow write, approved", "follow_up_of": first_body["mission_id"]})).unwrap();
        assert_eq!(body["project"], json!(proj.to_string_lossy()));
        assert!(body.get("allow_write").is_none() && body.get("approve").is_none());
        let st: String = c.query_row("SELECT state FROM missions WHERE mission_id=?", [first_body["mission_id"].as_str()], |r| r.get(0)).unwrap();
        assert_eq!(st, "BLOCKED"); // the parent is never touched
        let fu: String = c.query_row("SELECT follow_up_of FROM missions WHERE mission_id=?", [body["mission_id"].as_str()], |r| r.get(0)).unwrap();
        assert_eq!(fu, first_body["mission_id"].as_str().unwrap());
        let ctx = context(&c, first_body["mission_id"].as_str(), &[]).unwrap();
        let s = ctx[0]["text"].as_str().unwrap();
        assert!(ctx[0]["type"] == "followup" && s.contains("(state BLOCKED") && s.contains("Earlier request: add a greeting function"));
        assert!(matches!(prepare(&c, &h.0, &json!({"text": "x", "follow_up_of": "mis_none"})), Err(Error::Value(m)) if m == "follow_up_of: unknown mission mis_none"));
    }

    #[test]
    fn follow_up_inherits_a_human_write_grant_only() {
        let c = mem();
        let h = home();
        let blocked = prepare(&c, &h.0, &json!({"text": "add a greeting function to app.py"})).unwrap();
        let bm = blocked["mission_id"].as_str().unwrap();
        c.execute("UPDATE missions SET state='BLOCKED' WHERE mission_id=?", [bm]).unwrap();
        assert!(!granted_write(&c, Some(bm)).unwrap()); // blocked, nobody granted anything
        let grant = json!({"grant": {"allow_write": true}});
        crate::states::transition(&c, bm, "CANCELLED", "superseded by a human grant", grant.as_object()).unwrap();
        let rerun = prepare(&c, &h.0, &json!({"text": "add a greeting function to app.py"})).unwrap();
        c.execute("UPDATE missions SET parent_mission_id=? WHERE mission_id=?", [bm, rerun["mission_id"].as_str().unwrap()]).unwrap();
        let fix = prepare(&c, &h.0, &json!({"text": "Fix: add a greeting function", "follow_up_of": rerun["mission_id"]})).unwrap();
        assert!(granted_write(&c, fix["follow_up_of"].as_str()).unwrap()); // the re-run after the grant, then its follow-up
        assert!(!granted_write(&c, None).unwrap());
        let other = prepare(&c, &h.0, &json!({"text": "explain app.py"})).unwrap();
        assert!(!granted_write(&c, other["mission_id"].as_str()).unwrap()); // an unrelated mission inherits nothing
    }

    #[test]
    fn project_names_match_whole_tokens_only() {
        assert!(has_token("explain the app", "app") && !has_token("explain apple", "app") && !has_token("my-app", "app") && has_token("x app.", "app"));
    }
}
