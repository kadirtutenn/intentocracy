//! Port of vault.py: the Caroline vault as a READ-ONLY source of technical skills and knowledge (ADR-024).
//!
//! Skills/*/SKILL.md join the Skill Commons as source "caroline". Knowledge and lesson notes are indexed as short manifests
//! (`vault_note`: title + summary, a pointer to the file) and their body is read lazily, one bounded fragment per selected
//! note, when a mandate needs it. Privacy is an allowlist, not a blocklist: only the technical/business folders below are
//! ever read; Personal, Mental, Life, Finance, Inbox, Ingestion, daily, Sessions... are never touched. Nothing here writes to
//! the vault. Path: env INTENTOCRACY_VAULT, else config `vault.path`, else the default below.
//!
//! Rust shape: every function that reads the vault takes its root explicitly (`root()` resolves it from env/config), so the
//! context compiler and tests never depend on process-global environment.
use crate::error::Result;
use crate::memory::{self, Embedder, SearchOpts};
use crate::security::truthy;
use crate::util::char_slice;
use crate::{config, db, skills};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const NOTE_GLOBS: [&str; 8] = ["Knowledge/Technical", "Knowledge/Design", "Knowledge/Security-Privacy", "Knowledge/Business", "Lessons/Technical", "Lessons/Business",
                                   "Lessons/process", "Lessons/data"];
pub const PROJECT_LESSONS: &str = "Projects/*/lessons.md";
pub const MAX_NOTES: usize = 400;
pub const SUMMARY_CHARS: usize = 300;

pub fn default_root() -> PathBuf {
    config::home_dir().join("Desktop/projects/personal/caroline/vault")
}

/// `raw` = env INTENTOCRACY_VAULT (caller supplies it) else config `vault.path`, else the default; None when not a directory.
pub fn locate(conn: Option<&Connection>, env: Option<&str>) -> Result<Option<PathBuf>> {
    let raw = match env.filter(|e| !e.is_empty()) {
        Some(e) => Some(e.to_string()),
        None => match conn {
            Some(c) => db::get_config(c, "vault.path")?.filter(truthy).and_then(|v| v.as_str().map(String::from)),
            None => None,
        },
    };
    let p = raw.map_or_else(default_root, |r| config::expanduser(&r));
    Ok(p.is_dir().then_some(p))
}

pub fn root(conn: Option<&Connection>) -> Result<Option<PathBuf>> {
    locate(conn, std::env::var("INTENTOCRACY_VAULT").ok().as_deref())
}

/// `{"caroline": <root>/Skills}` as the skill-scan root list.
pub fn skill_roots_at(root: Option<&Path>) -> Vec<(String, PathBuf)> {
    match root {
        Some(r) if r.join("Skills").is_dir() => vec![("caroline".into(), r.join("Skills"))],
        _ => vec![],
    }
}

fn private(text: &str) -> bool {
    let fm = skills::frontmatter(text);
    let low = |k: &str| fm.get(k).map(|v| v.to_lowercase());
    matches!(low("private").as_deref(), Some("true" | "yes")) || matches!(low("privacy").as_deref(), Some("private" | "personal"))
}

/// `sorted(dir.rglob("*.md"))`: Path ordering compares component by component.
fn rglob_md(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => rglob_md(&p, out),
            Ok(_) if p.extension().is_some_and(|x| x == "md") => out.push(p),
            _ => {}
        }
    }
}

fn comps(p: &Path) -> Vec<std::ffi::OsString> {
    p.components().map(|c| c.as_os_str().to_os_string()).collect()
}

pub fn note_files(r: &Path) -> Vec<PathBuf> {
    let mut files = vec![];
    for g in NOTE_GLOBS {
        let mut v = vec![];
        rglob_md(&r.join(g), &mut v);
        v.sort_by_key(|p| comps(p));
        files.extend(v.into_iter().filter(|f| f.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase() != "index.md")));
    }
    let mut proj: Vec<PathBuf> = std::fs::read_dir(r.join("Projects")).into_iter().flatten().flatten().map(|e| e.path().join("lessons.md")).filter(|p| p.is_file()).collect();
    proj.sort_by_key(|p| comps(p));
    files.extend(proj);
    files.retain(|f| !f.strip_prefix(r).unwrap_or(f).components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')));
    files.truncate(MAX_NOTES);
    files
}

static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#\s+(.+)$").unwrap());
static NOISE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#.*$|[#>*`|-]").unwrap());

/// (entity_id, text) of one note, or None when it is private/empty. Reads the file once; only the head is kept.
pub fn manifest(path: &Path, r: &Path) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
    if private(&text) {
        return None;
    }
    let body = skills::body(&path.to_string_lossy()).ok()?;
    let rel = path.strip_prefix(r).ok()?;
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let title = TITLE.captures(&body).map_or(stem, |c| c[1].trim().to_string());
    let squashed = NOISE.replace_all(&body, " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let parent = rel.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Some((rel.to_string_lossy().into_owned(), format!("vault {parent} note {title}: {}", char_slice(&squashed, 0, SUMMARY_CHARS))))
}

/// Index the vault's notes as `vault_note` manifests; returns how many were new.
pub fn index_notes_at(conn: &Connection, root: Option<&Path>, embedder: Option<&dyn Embedder>) -> Result<usize> {
    let Some(r) = root else { return Ok(0) };
    let mut n = 0;
    for f in note_files(r) {
        if let Some((id, text)) = manifest(&f, r) {
            n += memory::add_memory(conn, "vault_note", &id, &text, None, 0.5, None, embedder, None)?.1 as usize;
        }
    }
    Ok(n)
}

/// `skills.discover_skills(conn)` on this machine: the home skill roots plus the vault's Skills (as "caroline") and its notes.
pub fn discover(conn: &Connection, home: &Path, root: Option<&Path>, embedder: Option<&dyn Embedder>) -> Result<Value> {
    let vr = skill_roots_at(root);
    skills::discover_skills(conn, None, home, &vr, embedder, Some(&|c: &Connection| index_notes_at(c, root, embedder).map(|_| ())))
}

/// Relevant notes as [{name, text}], each body read lazily and cut to MAX_FRAGMENT (and to what is left of `max_chars`).
pub fn notes_for(conn: &Connection, root: Option<&Path>, text: &str, embedder: Option<&dyn Embedder>, k: usize, max_chars: usize) -> Result<Vec<Value>> {
    let Some(r) = root else { return Ok(vec![]) };
    // opt-in (config vault.notes=true): measured on the live vault, the top note was off-topic for most tasks
    // (similarity to the task barely above the corpus median), so notes cost tokens and mislead by default
    if !db::get_config(conn, "vault.notes")?.is_some_and(|v| truthy(&v)) {
        return Ok(vec![]);
    }
    let (mut out, mut left) = (vec![], max_chars);
    let types = ["vault_note"];
    let canon_root = r.canonicalize().unwrap_or_else(|_| r.to_path_buf());
    for h in memory::search(conn, text, &SearchOpts { embedder, k, max_chars: 40_000, entity_types: Some(&types), project_id: None })?.items {
        let id = h["entity_id"].as_str().unwrap_or("");
        let Ok(f) = r.join(id).canonicalize() else { continue };
        if !f.starts_with(&canon_root) || f == canon_root || !f.is_file() || left < 200 {
            continue; // never follow a path out of the vault
        }
        let frag = char_slice(&skills::body(&f.to_string_lossy())?, 0, skills::MAX_FRAGMENT.min(left));
        left -= frag.chars().count();
        out.push(json!({"name": format!("vault:{id}"), "text": frag}));
    }
    Ok(out)
}

/// Test fixture shared with the context tests.
#[cfg(test)]
pub(crate) fn tests_make_vault(tmp: &Path) -> PathBuf {
    tests::make_vault(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::mem;
    use std::collections::{BTreeMap, BTreeSet};

    const SKILL: &str = "---\nname: vault-skill\ndescription: Tune sqlite wal checkpoints for write heavy workloads\n---\nUse PRAGMA wal_autocheckpoint.\n";

    pub(super) fn make_vault(tmp: &Path) -> PathBuf {
        let v = tmp.join("vault");
        std::fs::create_dir_all(v.join("Skills/vault-skill")).unwrap();
        std::fs::write(v.join("Skills/vault-skill/SKILL.md"), SKILL).unwrap();
        let long = format!("# SQLite WAL\nWAL checkpoint starvation happens with long readers. {}", "x ".repeat(2000));
        for (rel, text) in [
            ("Knowledge/Technical/sqlite.md", long.as_str()),
            ("Lessons/Technical/Software-Engineering/idx.md", "# Index lesson\nCheck the query plan before adding an index."),
            ("Knowledge/Personal/diary.md", "# Diary\nsqlite WAL private feelings"),
            ("Lessons/Personal/secret.md", "# Secret\nsqlite WAL secret"),
            ("Inbox/raw.md", "# Raw\nsqlite WAL inbox"),
            ("daily/2026-10-26.md", "sqlite WAL daily"),
            ("Knowledge/Technical/hidden.md", "---\nprivate: true\n---\n# Hid\nsqlite WAL hidden"),
            ("Projects/app/lessons.md", "# App lessons\nsqlite WAL busy_timeout must be set per connection."),
        ] {
            let p = v.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        v
    }

    fn snapshot(v: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = vec![];
        rglob_md(v, &mut files);
        files.into_iter().map(|p| { let b = std::fs::read(&p).unwrap(); (p, b) }).collect()
    }

    #[test]
    fn vault_skills_are_indexed_as_caroline_and_private_folders_never_are() {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let v = make_vault(tmp.path());
        let before = snapshot(&v);
        discover(&c, &tmp.path().join("home"), Some(&v), None).unwrap();
        let src: String = c.query_row("SELECT source FROM skills WHERE name='vault-skill'", [], |r| r.get(0)).unwrap();
        assert_eq!(src, "caroline");
        let ids: BTreeSet<String> = c.prepare("SELECT entity_id FROM memory_documents WHERE entity_type='vault_note'").unwrap()
            .query_map([], |r| r.get(0)).unwrap().collect::<std::result::Result<_, _>>().unwrap();
        assert_eq!(ids, BTreeSet::from(["Knowledge/Technical/sqlite.md".to_string(), "Lessons/Technical/Software-Engineering/idx.md".to_string(), "Projects/app/lessons.md".to_string()]));
        assert!(snapshot(&v) == before); // read-only: not one byte written
    }

    #[test]
    fn notes_are_lazy_and_bounded() {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let v = make_vault(tmp.path());
        discover(&c, &tmp.path().join("home"), Some(&v), None).unwrap();
        assert!(notes_for(&c, Some(&v), "sqlite WAL checkpoint starvation", None, 2, 1200).unwrap().is_empty()); // opt-in
        db::set_config(&c, "vault.notes", &json!(true), "t", "active").unwrap();
        let notes = notes_for(&c, Some(&v), "sqlite WAL checkpoint starvation", None, 2, skills::MAX_FRAGMENT).unwrap();
        assert!(!notes.is_empty() && notes.iter().all(|n| n["text"].as_str().unwrap().chars().count() <= skills::MAX_FRAGMENT) && notes[0]["name"].as_str().unwrap().starts_with("vault:"));
        db::set_config(&c, "vault.notes", &json!(false), "t", "active").unwrap();
        assert!(notes_for(&c, Some(&v), "sqlite WAL checkpoint starvation", None, 2, 1200).unwrap().is_empty()); // revocable
    }

    #[test]
    fn no_vault_is_a_no_op() {
        let c = mem();
        let nowhere = tempfile::tempdir().unwrap().path().join("no-vault");
        assert!(locate(Some(&c), Some(nowhere.to_str().unwrap())).unwrap().is_none());
        assert!(skill_roots_at(None).is_empty() && notes_for(&c, None, "anything", None, 2, 1200).unwrap().is_empty());
    }

    #[test]
    fn a_note_cannot_point_out_of_the_vault() {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let v = make_vault(tmp.path());
        let outside = tmp.path().join("outside.md");
        std::fs::write(&outside, "# Outside\nsqlite WAL escape").unwrap();
        memory::add_memory(&c, "vault_note", "../outside.md", "vault x note Outside: sqlite WAL escape", None, 0.5, None, None, None).unwrap();
        let notes = notes_for(&c, Some(&v), "sqlite WAL escape", None, 5, 1200).unwrap();
        assert!(notes.iter().all(|n| !n["name"].as_str().unwrap().contains("outside")));
    }
}
