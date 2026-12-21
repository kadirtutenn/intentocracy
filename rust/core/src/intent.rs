//! Port of intent.py: intent normalization and project resolution.
use crate::config::{expanduser, realpath};
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::mandate::validate;
use crate::registry::system_run;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

pub const SKIP_DIRS: [&str; 11] = [".git", "node_modules", ".venv", "venv", "__pycache__", "build", "dist", ".next", "Pods", "DerivedData", "target"];
pub const MAX_FILES: usize = 5000;

fn lang_of(suffix: &str) -> Option<&'static str> {
    Some(match suffix {
        ".py" => "python", ".ts" | ".tsx" => "typescript", ".js" | ".jsx" => "javascript", ".swift" => "swift", ".go" => "go",
        ".rs" => "rust", ".java" => "java", ".kt" => "kotlin", ".dart" => "dart", ".rb" => "ruby", ".php" => "php",
        ".cs" => "csharp", ".cpp" => "cpp", ".c" => "c", ".m" => "objc",
        _ => return None,
    })
}

/// `git -C path args`: stripped stdout on exit 0, else None (also on spawn failure / 15 s timeout).
fn git(path: &Path, args: &[&str]) -> Option<String> {
    let p = path.to_string_lossy();
    let mut cmd = vec!["git", "-C", p.as_ref()];
    cmd.extend(args);
    let out = system_run(&cmd, Duration::from_secs(15)).ok()?;
    (out.code == 0).then(|| out.stdout.trim().to_string())
}

/// `Path(name).suffix`
fn suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[i..],
        _ => "",
    }
}

/// Most common language among the first MAX_FILES files (top-down walk; directory entries visited in name order).
/// ponytail: sampled scan; use `git ls-files` stats if mis-detections show up.
pub fn dominant_language(path: &Path) -> Option<&'static str> {
    let mut counts: Vec<(&'static str, usize)> = Vec::new(); // insertion order, like Counter
    let mut seen = 0usize;
    let mut stack = vec![path.to_path_buf()];
    'walk: while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let (mut dirs, mut files) = (Vec::new(), Vec::new());
        for e in entries {
            let is_dir = std::fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false);
            let is_link = e.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            if is_dir { dirs.push((e, is_link)) } else { files.push(e) }
        }
        for e in files {
            if let Some(l) = lang_of(suffix(&e.file_name().to_string_lossy())) {
                match counts.iter_mut().find(|(k, _)| *k == l) {
                    Some(c) => c.1 += 1,
                    None => counts.push((l, 1)),
                }
            }
            seen += 1;
            if seen >= MAX_FILES {
                break 'walk;
            }
        }
        // os.walk: pruned dirs (skip list, dotdirs) are not descended; symlinked dirs are listed but not followed
        let keep: Vec<_> = dirs.into_iter().filter(|(e, link)| {
            let n = e.file_name().to_string_lossy().into_owned();
            !SKIP_DIRS.contains(&n.as_str()) && !n.starts_with('.') && !link
        }).collect();
        for (e, _) in keep.into_iter().rev() {
            stack.push(e.path());
        }
    }
    let mut best: Option<(&'static str, usize)> = None;
    for (k, n) in counts {
        if best.is_none_or(|(_, bn)| n > bn) {
            best = Some((k, n));
        }
    }
    best.map(|(k, _)| k)
}

pub fn resolve_project(conn: &Connection, path: &str) -> Result<Value> {
    let p = realpath(&expanduser(path));
    if !p.is_dir() {
        return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("project path not found: {}", p.display()))));
    }
    let top = git(&p, &["rev-parse", "--show-toplevel"]);
    let is_git = top.is_some_and(|t| realpath(Path::new(&t)) == p);
    let sha = if is_git { git(&p, &["rev-parse", "HEAD"]).filter(|s| !s.is_empty()) } else { None };
    let commits: i64 = if sha.is_some() { git(&p, &["rev-list", "--count", "HEAD"]).and_then(|s| s.parse().ok()).unwrap_or(0) } else { 0 };
    let lang = dominant_language(&p);
    let stage = if lang.is_none() { "greenfield" } else if commits < 20 { "prototype" } else { "active_development" };
    let t = db::now();
    let ps = p.to_string_lossy().into_owned();
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let pid = db::in_txn(conn, || {
        let existing: Option<String> = match conn.query_row("SELECT project_id FROM projects WHERE path=?", [&ps], |r| r.get(0)) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        let pid = existing.unwrap_or_else(|| db::new_id("prj"));
        // RETURNING: a concurrent mission may have inserted this path first; its id wins
        Ok(conn.query_row(
            "INSERT INTO projects(project_id, path, name, stage, dominant_language, git_sha, metadata, created_at, updated_at)
             VALUES (?,?,?,?,?,?,?,?,?)
             ON CONFLICT(path) DO UPDATE SET stage=excluded.stage, dominant_language=excluded.dominant_language,
               git_sha=excluded.git_sha, metadata=excluded.metadata, updated_at=excluded.updated_at
             RETURNING project_id",
            rusqlite::params![pid, ps, name, stage, lang, sha, db::dumps(&json!({"is_git": is_git, "commits": commits})), t, t],
            |r| r.get::<_, String>(0))?)
    })?;
    Ok(json!({"project_id": pid, "path": ps, "name": name, "stage": stage, "dominant_language": lang, "git_sha": sha, "is_git": is_git}))
}

static FILLER_LEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:hey|hi|hello|merhaba|selam|please|l[üu]tfen|can you|could you|would you|can u)\b[,:!\s]*)+").unwrap()
});
static FILLER_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:[,\s]+(?:please|l[üu]tfen|thanks|thank you|te[şs]ekk[üu]rler|sa[ğg]ol))+[.!\s]*$").unwrap()
});

/// Deterministic goal rewrite: whitespace collapsed, greeting/politeness framing dropped, one line. The raw request is
/// stored separately and never altered; an empty result falls back to it.
pub fn normalize_goal(text: &str) -> String {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lead = FILLER_LEAD.replace(&t, "").into_owned();
    let mut t2 = FILLER_TAIL.replace_all(&lead, "").trim_matches(&[' ', ',', ':'][..]).to_string();
    if lead != t {
        t2 = t2.trim_end_matches('?').trim().to_string(); // "can you X?" is a request for X
    }
    if t2.chars().count() >= 3 { t2 } else { t }
}

/// A system-level intent has no repository: an empty scratch directory stands in as cwd, project_id stays NULL.
pub fn no_project(home: &Path) -> Result<Value> {
    let d = home.join("scratch");
    std::fs::create_dir_all(&d)?;
    Ok(json!({"project_id": null, "path": d.to_string_lossy(), "name": "none", "stage": "greenfield", "dominant_language": null,
              "git_sha": null, "is_git": false}))
}

/// `goal` is the work when it is not the text itself (a bare follow-up continues its parent's goal).
pub fn create_intent(conn: &Connection, intent_id: &str, text: &str, risk: &str, project: &Value, verify_cmds: &[String], goal: Option<&str>) -> Result<Value> {
    let text = crate::security::redact(text);
    let goal = goal.map_or_else(|| text.clone(), crate::security::redact);
    let pid = project.get("project_id").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
    let has_project = crate::security::truthy(&pid);
    let mut constraints = vec!["Stay within the mandate's permissions".to_string()];
    if has_project {
        let mut c = "Preserve the project's existing stack".to_string();
        if let Some(l) = project.get("dominant_language").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            c.push_str(&format!(" ({l})"));
        }
        constraints.push(c);
    }
    let success: Vec<String> = if verify_cmds.is_empty() {
        vec!["Return contract filled with checkable evidence".into()]
    } else {
        verify_cmds.iter().map(|c| format!("`{c}` exits 0")).collect()
    };
    let intent = json!({
        "intent_id": intent_id, "raw_request_ref": format!("intents/{intent_id}"), "desired_outcome": normalize_goal(&goal),
        "constraints": constraints, "priorities": ["correctness", "cost"], "risk": risk, "project_id": pid,
        "success_criteria": success,
    });
    validate(&intent, "intent")?;
    db::in_txn(conn, || {
        conn.execute(
            "INSERT INTO intents(intent_id, raw_request, desired_outcome, constraints, priorities, success_criteria, risk,
                                 project_id, created_at) VALUES (?,?,?,?,?,?,?,?,?)
             ON CONFLICT(intent_id) DO UPDATE SET raw_request=excluded.raw_request, desired_outcome=excluded.desired_outcome,
               constraints=excluded.constraints, priorities=excluded.priorities, success_criteria=excluded.success_criteria,
               risk=excluded.risk, classification_status='classified', project_id=excluded.project_id",
            rusqlite::params![intent_id, text, intent["desired_outcome"].as_str(), db::dumps(&intent["constraints"]),
                              db::dumps(&intent["priorities"]), db::dumps(&intent["success_criteria"]), risk,
                              pid.as_str(), db::now()])?;
        let refs = EventRefs { intent_id: Some(intent_id), ..Default::default() };
        db::insert_event(conn, "intent.created", Some(&json!({"text": text, "risk": risk})), &refs)?;
        Ok(())
    })?;
    Ok(intent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{git_repo, mem};
    use crate::util::TempDir;

    #[test]
    fn normalize_goal_cases() {
        for (raw, goal) in [("  Please   fix the login bug  ", "fix the login bug"), ("can you explain the router?", "explain the router"),
                            ("Merhaba, lütfen README'yi özetle, teşekkürler", "README'yi özetle"), ("fix", "fix")] {
            assert_eq!(normalize_goal(raw), goal, "{raw}");
        }
    }

    #[test]
    fn resolve_project_git_language_and_idempotent() {
        let c = mem();
        let t = TempDir::new("int-").unwrap();
        let repo = git_repo(&t.0.join("proj"));
        let p = resolve_project(&c, repo.to_str().unwrap()).unwrap();
        assert_eq!((p["is_git"].as_bool(), p["dominant_language"].as_str(), p["git_sha"].as_str().map(str::len)), (Some(true), Some("python"), Some(40)));
        assert_eq!(resolve_project(&c, repo.to_str().unwrap()).unwrap()["project_id"], p["project_id"]);
        assert!(resolve_project(&c, "/definitely/not/here").is_err());
    }

    #[test]
    fn plain_dir_is_not_git_and_empty_is_greenfield() {
        let c = mem();
        let t = TempDir::new("int-").unwrap();
        std::fs::create_dir(t.0.join("plain")).unwrap();
        let p = resolve_project(&c, t.0.join("plain").to_str().unwrap()).unwrap();
        assert_eq!((p["is_git"].as_bool(), p["stage"].as_str(), p["git_sha"].is_null()), (Some(false), Some("greenfield"), true));
        let np = no_project(&t.0).unwrap();
        assert!(np["project_id"].is_null() && Path::new(np["path"].as_str().unwrap()).is_dir());
    }

    #[test]
    fn create_intent_records_event_and_returns_fields() {
        let c = mem();
        let t = TempDir::new("int-").unwrap();
        let p = resolve_project(&c, git_repo(&t.0.join("proj")).to_str().unwrap()).unwrap();
        let i = create_intent(&c, "int_1", "explain app.py", "low", &p, &["pytest -q".to_string()], None).unwrap();
        assert_eq!(i["intent_id"], "int_1");
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='intent.created'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
