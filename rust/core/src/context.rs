//! Port of context.py: Context Compiler: the smallest useful package for one mandate. Context, skills and tools must be earned.
use crate::error::Result;
use crate::memory::{self, Embedder};
use crate::plane::{DecisionPlane, Judge, Local};
use crate::plane::PlaneClient;
use crate::util::char_slice;
use crate::{autocompact, retrieval, skills, vault};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub const CHARS_PER_TOKEN: i64 = 4;
pub const SHARE_PROJECT: f64 = 0.15;
pub const SHARE_LESSONS: f64 = 0.40;
pub const SHARE_SKILLS: f64 = 0.45;
pub const SKIP: [&str; 5] = [".git", "node_modules", ".venv", "__pycache__", ".DS_Store"];

pub fn project_state(project: &Value, max_entries: usize) -> String {
    let p = Path::new(project["path"].as_str().unwrap_or(""));
    let mut entries: Vec<String> = std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|e| !SKIP.contains(&e.as_str())).collect()).unwrap_or_default();
    entries.sort();
    let extra = if entries.len() > max_entries { format!(", ... (+{})", entries.len() - max_entries) } else { String::new() };
    let lang = project["dominant_language"].as_str().filter(|l| !l.is_empty()).unwrap_or("unknown stack");
    let git = project["git_sha"].as_str().filter(|g| !g.is_empty()).map_or("none".to_string(), |g| char_slice(g, 0, 10));
    format!("project {} ({lang}, stage {}, git {git}); top level: {}{extra}", crate::util::py_str(&project["name"]), crate::util::py_str(&project["stage"]),
            entries.iter().take(max_entries).cloned().collect::<Vec<_>>().join(", "))
}

pub struct CompileOpts<'a> {
    pub text: &'a str,
    pub project: &'a Value,
    pub embedder: Option<&'a dyn Embedder>,
    pub ollaya: Option<Arc<dyn PlaneClient>>,
    pub budget_tokens: i64,
    pub intent_id: Option<&'a str>,
    pub with_skills: bool,
    /// the vault to read notes from (`vault::root`); None = no vault
    pub vault_root: Option<&'a Path>,
}

impl<'a> CompileOpts<'a> {
    pub fn new(text: &'a str, project: &'a Value) -> Self {
        CompileOpts { text, project, embedder: None, ollaya: None, budget_tokens: 1500, intent_id: None, with_skills: true, vault_root: None }
    }
}

pub fn compile_context(conn: &Connection, o: &CompileOpts) -> Result<Value> {
    let budget_tokens = o.budget_tokens.min(autocompact::cap(conn)?); // ADR-024: never past the context cap
    let budget = (budget_tokens * CHARS_PER_TOKEN) as f64;
    let state = char_slice(&project_state(o.project, 25), 0, (budget * SHARE_PROJECT) as usize);
    let pl = o.ollaya.as_ref().map(|c| DecisionPlane::new(Local(conn), Some(c.clone()), true));
    let ref_ = o.intent_id.map(|i| ("intent", i));
    let pid = o.project["project_id"].as_str().filter(|p| !p.is_empty()).unwrap_or(memory::GLOBAL_ONLY);
    let lessons = retrieval::lessons(conn, pl.as_ref().map(|p| p as &dyn Judge), o.text,
        || memory::lessons_for(conn, o.text, Some(pid), o.embedder, 3, (budget * SHARE_LESSONS) as usize), ref_, o.intent_id)?;
    let (mut chosen, mut frags, mut left) = (vec![], vec![], (budget * SHARE_SKILLS) as usize);
    if o.with_skills {
        for s in skills::select_skills(conn, o.text, o.embedder, o.ollaya.clone(), 2, 8, o.intent_id)? {
            let frag = skills::fragment(&s, skills::MAX_FRAGMENT.min(left));
            if frag.is_empty() || frag.chars().count() > left {
                continue;
            }
            left -= frag.chars().count();
            chosen.push(json!({"skill_id": s["skill_id"], "name": s["name"], "digest": s["digest"], "path": s["path"]}));
            frags.push(json!({"name": s["name"], "text": frag}));
        }
    }
    let mut notes = vec![];
    if o.with_skills {
        // vault notes ride the skills share: earned by relevance, read lazily, bounded by what is left
        notes = vault::notes_for(conn, o.vault_root, o.text, o.embedder, 2, left)?;
    }
    let chars = |v: &[Value]| v.iter().map(|n| n["text"].as_str().unwrap_or("").chars().count()).sum::<usize>();
    let used = state.chars().count() + chars(&notes) + lessons.items.iter().map(|l| l.chars().count()).sum::<usize>() + chars(&frags);
    Ok(json!({"project_state": state, "lessons": lessons.items, "skills": chosen, "skill_fragments": frags, "notes": notes,
              "degraded": lessons.degraded, "tokens_estimate": used as i64 / CHARS_PER_TOKEN, "budget_tokens": budget_tokens}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{git_repo, mem};

    #[test]
    fn context_respects_budget() {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let repo = git_repo(&tmp.path().join("proj"));
        let p = crate::intent::resolve_project(&c, repo.to_str().unwrap()).unwrap();
        for i in 0..20 {
            memory::add_memory(&c, "lesson", &i.to_string(), &format!("routing lesson {i}: {}", "detail ".repeat(60)), None, 0.5, None, None, None).unwrap();
        }
        let root = tmp.path().join("skills/routing-guide");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("SKILL.md"), format!("---\nname: routing-guide\ndescription: >\n  routing lesson guide\n  second line of the description.\nversion: 1.0\n---\n# routing-guide\n{}", "step\n".repeat(2000))).unwrap();
        skills::discover_skills(&c, Some(&[("t".to_string(), tmp.path().join("skills"))]), tmp.path(), &[], None, None).unwrap();
        let mut o = CompileOpts::new("routing lesson", &p);
        o.budget_tokens = 400;
        let ctx = compile_context(&c, &o).unwrap();
        assert!(ctx["tokens_estimate"].as_i64().unwrap() <= 400);
        assert!(!ctx["lessons"].as_array().unwrap().is_empty() && ctx["skill_fragments"].as_array().unwrap().len() <= 1);
        assert!(ctx["project_state"].as_str().unwrap().contains("proj"));
    }

    #[test]
    fn notes_ride_the_skills_share_and_count_in_the_estimate() {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let v = vault::tests_make_vault(tmp.path());
        vault::discover(&c, &tmp.path().join("home"), Some(&v), None).unwrap();
        let project = json!({"path": tmp.path().to_str().unwrap(), "name": "p", "project_id": "p"});
        let mut o = CompileOpts::new("sqlite WAL checkpoint starvation", &project);
        o.vault_root = Some(&v);
        let ctx = compile_context(&c, &o).unwrap();
        let notes = ctx["notes"].as_array().unwrap();
        assert!(!notes.is_empty());
        assert!(ctx["tokens_estimate"].as_i64().unwrap() >= notes.iter().map(|n| n["text"].as_str().unwrap().chars().count() as i64).sum::<i64>() / 4);
        o.vault_root = None; // no vault: no notes
        assert!(compile_context(&c, &o).unwrap()["notes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn compile_context_keeps_working_behind_the_router() {
        use crate::testutil::scripted::*;
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let project = json!({"project_id": "p", "name": "p", "path": tmp.path().to_str().unwrap(), "stage": "x"});
        let j: Arc<dyn PlaneClient> = Scripted::new(|_, _| json!({"history": noul_ans(0.5)}));
        let mut o = CompileOpts::new("reverse a string", &project);
        (o.ollaya, o.intent_id, o.with_skills) = (Some(j), Some("int_9"), false);
        let ctx = compile_context(&c, &o).unwrap();
        assert!(ctx["lessons"] == json!([]) && ctx.get("degraded").is_some());
        let n: i64 = c.query_row("SELECT count(*) FROM gate_findings WHERE subsystem=? AND ref_id='int_9'", [crate::retrieval::SUBSYSTEM], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
}
