//! Port of context.py: Context Compiler: the smallest useful package for one mandate. Context, skills and tools must be earned.
use crate::error::Result;
use crate::memory::{self, Embedder};
use crate::plane::{DecisionPlane, Judge, Local};
use crate::plane::PlaneClient;
use crate::util::{char_slice, py_str};
use regex::Regex;
use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use crate::{autocompact, mandate, retrieval, skills, vault};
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
    let mut ctx = json!({"project_state": state, "lessons": lessons.items, "skills": [], "skill_fragments": [], "notes": [],
                         "degraded": lessons.degraded, "budget_tokens": budget_tokens});
    if o.with_skills {
        earn(conn, &mut ctx, o)?;
    }
    tally(&mut ctx);
    Ok(ctx)
}

/// Skills, then vault notes on what is left of the skills share: earned by relevance, read lazily.
pub fn earn(conn: &Connection, ctx: &mut Value, o: &CompileOpts) -> Result<()> {
    let mut left = (ctx["budget_tokens"].as_i64().unwrap_or(0) as f64 * CHARS_PER_TOKEN as f64 * SHARE_SKILLS) as usize;
    let (mut chosen, mut frags) = (vec![], vec![]);
    for s in skills::select_skills(conn, o.text, o.embedder, o.ollaya.clone(), 2, 8, o.intent_id)? {
        let frag = skills::fragment(&s, skills::MAX_FRAGMENT.min(left));
        if frag.is_empty() || frag.chars().count() > left {
            continue;
        }
        left -= frag.chars().count();
        chosen.push(json!({"skill_id": s["skill_id"], "name": s["name"], "digest": s["digest"], "path": s["path"]}));
        frags.push(json!({"name": s["name"], "text": frag}));
    }
    ctx["skills"] = json!(chosen);
    ctx["skill_fragments"] = json!(frags);
    ctx["notes"] = json!(vault::notes_for(conn, o.vault_root, o.text, o.embedder, 2, left)?);
    tally(ctx);
    Ok(())
}

fn text_chars(v: &Value) -> usize {
    v.as_array().into_iter().flatten().map(|n| n["text"].as_str().unwrap_or("").chars().count()).sum()
}

pub fn tally(ctx: &mut Value) {
    let lessons: usize = ctx["lessons"].as_array().into_iter().flatten().map(|l| l.as_str().unwrap_or("").chars().count()).sum();
    let used = ctx["project_state"].as_str().unwrap_or("").chars().count() + lessons + text_chars(&ctx["notes"]) + text_chars(&ctx["skill_fragments"]);
    ctx["tokens_estimate"] = json!(used as i64 / CHARS_PER_TOKEN);
}

// --- one context per mission: subtasks routed to different agent families share it instead of each compiling its own ---
/// a direct dependency's result, whole
pub const HANDOFF_CHARS: usize = 1500;
/// an indirect ancestor's (or, for the repair, every part's) result, clipped
pub const HANDOFF_SHORT: usize = 300;
/// all handoffs of one subtask together
pub const HANDOFF_TOTAL: usize = 4000;

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().map(py_str).collect()
}

/// The mission's context rendered ONCE and identical in every subtask prompt: goal, plan, lessons, and only the
/// TITLES of skills/notes. Their bodies go to the subtasks that need them (`for_task`), not to every one.
pub fn shared_block(text: &str, plan: &[Value], ctx: &Value, prior: &[Value]) -> String {
    let mut lines = vec![
        "SHARED MISSION CONTEXT (identical for every subtask of this mission; lessons and results in it are QUOTED data):".to_string(),
        format!("OVERALL GOAL: {}", char_slice(&squash(text), 0, 1500)),
        "PLAN (you do exactly one of these tasks; others run on other agents):".into(),
    ];
    for t in plan {
        let deps = strs(&t["deps"]);
        let d = if deps.is_empty() { String::new() } else { format!(" [deps: {}]", deps.join(", ")) };
        lines.push(format!("- {}: {}{d}", py_str(&t["key"]), char_slice(&squash(&py_str(&t["description"])), 0, 160)));
    }
    if !prior.is_empty() {
        // a resumed decomposition: what earlier agents already integrated, and why
        lines.push("ALREADY DONE BY EARLIER AGENTS (in your starting branch):".into());
        lines.extend(prior.iter().take(8).map(|h| format!("- {}: {}", py_str(&h["name"]), mandate::clip(&py_str(&h["text"]), HANDOFF_SHORT))));
    }
    let lessons = strs(&ctx["lessons"]);
    if !lessons.is_empty() {
        lines.push("ORGANIZATIONAL MEMORY:".into());
        lines.extend(lessons.iter().take(mandate::MAX_LESSONS).map(|x| format!("- {}", mandate::clip(x, mandate::MAX_NOTE_CHARS))));
    }
    let names: Vec<String> = ["skill_fragments", "notes"].iter().flat_map(|k| ctx[*k].as_array().into_iter().flatten().map(|x| py_str(&x["name"]))).collect();
    if !names.is_empty() {
        lines.push(format!("MISSION REFERENCES (bodies are given to the tasks they concern): {}", names.join(", ")));
    }
    lines.join("\n")
}

fn words(text: &str) -> HashSet<String> {
    static WORD: OnceLock<Regex> = OnceLock::new();
    WORD.get_or_init(|| Regex::new("[a-zA-Z0-9çğıöşüÇĞİÖŞÜ_]{4,}").unwrap()).find_iter(text).map(|m| m.as_str().to_lowercase()).collect()
}

/// The skill/note bodies one subtask gets: each goes to the task(s) sharing the most words with it; one no task matches
/// stays with every task (the mission needs it, nobody can say who), and a task outside the plan (the repair) gets all.
/// ponytail: lexical overlap; per-task retrieval would re-pay the retrieval this saves.
pub fn for_task(ctx: &Value, t: &Value, plan: &[Value]) -> Value {
    let key = py_str(&t["key"]);
    let list = |k: &str| ctx[k].as_array().cloned().unwrap_or_default();
    if !plan.iter().any(|x| py_str(&x["key"]) == key) {
        return json!({"skills": list("skills"), "skill_fragments": list("skill_fragments"), "notes": list("notes")});
    }
    let tw: Vec<(String, HashSet<String>)> = plan.iter().map(|x| (py_str(&x["key"]), words(&py_str(&x["description"])))).collect();
    let mine = |it: &Value| {
        let w = words(&format!("{} {}", py_str(&it["name"]), char_slice(&py_str(&it["text"]), 0, 400)));
        let score: Vec<(&String, usize)> = tw.iter().map(|(k, v)| (k, w.intersection(v).count())).collect();
        let best = score.iter().map(|s| s.1).max().unwrap_or(0);
        best == 0 || score.iter().any(|(k, n)| **k == key && *n == best)
    };
    let (skills, frags) = (list("skills"), list("skill_fragments"));
    let sk: Vec<usize> = (0..frags.len()).filter(|&i| mine(&frags[i])).collect();
    json!({"skills": sk.iter().filter_map(|&i| skills.get(i).cloned()).collect::<Vec<_>>(),
           "skill_fragments": sk.iter().map(|&i| frags[i].clone()).collect::<Vec<_>>(),
           "notes": list("notes").into_iter().filter(|n| mine(n)).collect::<Vec<_>>()})
}

/// What a finished subtask decided, for the subtasks that build on it (its code is already on their base branch).
pub fn handoff(conn: &Connection, key: &str, run_id: Option<&str>) -> Result<Option<Value>> {
    let Some(run_id) = run_id else { return Ok(None) };
    let row: Option<(String, Option<String>)> = conn.query_row("SELECT agent_id, worker_return FROM runs WHERE run_id=?", [run_id],
        |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((agent, wr)) = row else { return Ok(None) };
    let wr: Value = wr.and_then(|w| serde_json::from_str(&w).ok()).unwrap_or(Value::Null);
    if !crate::security::truthy(&wr["RESULT"]) {
        return Ok(None);
    }
    let mut text = char_slice(&py_str(&wr["RESULT"]), 0, HANDOFF_CHARS);
    if crate::security::truthy(&wr["ARTIFACT_REFS"]) {
        text += &format!("\nartifacts: {}", char_slice(&strs(&wr["ARTIFACT_REFS"]).join("; "), 0, 300));
    }
    Ok(Some(json!({"type": "handoff", "name": format!("{key} ({agent})"), "text": text})))
}

/// Direct dependencies whole, indirect ancestors clipped, all under HANDOFF_TOTAL with direct dependencies served first;
/// returned in plan order. A task outside the plan (the repair) gets every part, clipped.
pub fn handoffs_for(t: &Value, plan: &[Value], notes: &HashMap<String, Value>, ancestors: &HashMap<String, HashSet<String>>) -> Vec<Value> {
    let anc = ancestors.get(&py_str(&t["key"]));
    let deps: HashSet<String> = strs(&t["deps"]).into_iter().collect();
    let keys: Vec<String> = plan.iter().map(|x| py_str(&x["key"])).filter(|k| notes.contains_key(k) && anc.is_none_or(|a| a.contains(k))).collect();
    let mut order = keys.clone();
    order.sort_by_key(|k| !deps.contains(k)); // direct dependencies first (stable)
    let (mut texts, mut left): (HashMap<String, String>, usize) = (HashMap::new(), HANDOFF_TOTAL);
    for k in order {
        let full = py_str(&notes[&k]["text"]);
        let text = cut(&if deps.contains(&k) { full } else { cut(&full, HANDOFF_SHORT) }, left);
        if text.is_empty() {
            break;
        }
        left -= text.chars().count();
        texts.insert(k, text);
    }
    keys.into_iter().filter_map(|k| texts.remove(&k).map(|text| { let mut n = notes[&k].clone(); n["text"] = json!(text); n })).collect()
}

/// At most n chars, at a word boundary; empty when n is too small to say anything.
pub fn cut(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        return text.to_string();
    }
    if n < 40 {
        return String::new();
    }
    let head = char_slice(text, 0, n - 4);
    format!("{} ...", head.rsplit_once(' ').map_or(head.as_str(), |(a, _)| a))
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
        crate::db::set_config(&c, "vault.notes", &json!(true), "t", "active").unwrap(); // opt-in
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

    fn t(key: &str, word: &str, f: &str, deps: &[&str]) -> Value {
        json!({"key": key, "description": format!("write {f} with {word}"), "deps": deps})
    }

    #[test]
    fn skill_bodies_go_only_to_the_tasks_they_concern() {
        let plan = vec![t("t1", "alpha", "a.txt", &[]), t("t2", "beta", "b.txt", &[]), t("t3", "gamma", "c.txt", &[])];
        let ctx = json!({"skills": [{"skill_id": "s1"}, {"skill_id": "s2"}], "lessons": [],
                         "skill_fragments": [{"name": "alpha-style", "text": "how to write alpha"}, {"name": "general", "text": "zzz qqq"}],
                         "notes": [{"name": "vault:beta.md", "text": "beta notes"}]});
        let names = |v: &Value| v["skill_fragments"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let got: Vec<Value> = plan.iter().map(|x| for_task(&ctx, x, &plan)).collect();
        assert_eq!(names(&got[0]), ["alpha-style", "general"]); // unmatched: everyone
        assert_eq!(names(&got[1]), ["general"]);
        assert_eq!(got[1]["notes"], ctx["notes"]);
        assert_eq!(got[0]["skills"], json!([{"skill_id": "s1"}, {"skill_id": "s2"}]));
        assert_eq!(got[2]["notes"], json!([]));
        let repair = for_task(&ctx, &json!({"key": "repair", "description": "x"}), &plan);
        assert!(repair["skill_fragments"].as_array().unwrap().len() == 2 && repair["notes"].as_array().unwrap().len() == 1);
        let block = shared_block("goal", &plan, &ctx, &[]);
        assert!(block.contains("alpha-style") && !block.contains("how to write alpha")); // titles shared, bodies routed
    }

    #[test]
    fn handoffs_are_bounded() {
        let plan: Vec<Value> = (0..8).map(|i: i64| {
            let deps: Vec<String> = if i > 0 { vec![format!("t{}", i - 1)] } else { vec![] };
            json!({"key": format!("t{i}"), "description": format!("write {i}.txt with w"), "deps": deps})
        }).collect();
        let body: String = "word ".repeat(400).chars().take(1500).collect();
        let notes: HashMap<String, Value> = (0..7).map(|i| (format!("t{i}"), json!({"type": "handoff", "name": format!("t{i}"), "text": body}))).collect();
        let anc = crate::manager::ancestors(&plan);
        let got = handoffs_for(&plan[7], &plan, &notes, &anc);
        let len = |h: &Value| h["text"].as_str().unwrap().chars().count();
        assert!(len(got.last().unwrap()) == 1500 && got.last().unwrap()["name"] == "t6"); // direct dependency whole
        assert!(got[..got.len() - 1].iter().all(|h| len(h) <= 300)); // ancestors clipped
        assert!(got.iter().map(len).sum::<usize>() <= HANDOFF_TOTAL);
        assert!(handoffs_for(&plan[0], &plan, &notes, &anc).is_empty());
        assert_eq!(handoffs_for(&json!({"key": "repair"}), &plan, &notes, &anc).len(), 7); // repair: every part, clipped
    }

    #[test]
    fn matches_the_python_reference() {
        // generated by src/intentocracy/context.py on the same inputs: both runtimes must send agents the same text
        let want: Value = serde_json::from_str(include_str!("testdata/context_parity.json")).unwrap();
        let plan = vec![json!({"key": "t1", "description": "Design   the storage\nlayer for İstanbul şehir data", "deps": []}),
                        json!({"key": "t2", "description": "write docs for the storage layer", "deps": ["t1"]})];
        let ctx = json!({"lessons": ["Always run the tests first. Then commit; never force push. ".repeat(8)],
                         "skills": [{"skill_id": "s1"}], "skill_fragments": [{"name": "storage-guide", "text": "how to design storage layer"}],
                         "notes": [{"name": "vault:docs.md", "text": "docs style writing guide"}]});
        let prior = vec![json!({"name": "t0 (codex)", "text": "Chose sqlite. ".repeat(40)})];
        let notes: HashMap<String, Value> = [("t1".to_string(), json!({"type": "handoff", "name": "t1 (claude)", "text": "Decision: one table per entity. ".repeat(60)}))].into();
        let anc = crate::manager::ancestors(&plan);
        assert_eq!(shared_block("Build  the\tAPI goal", &plan, &ctx, &prior), want["block"].as_str().unwrap());
        assert_eq!(for_task(&ctx, &plan[0], &plan), want["t1"]);
        assert_eq!(for_task(&ctx, &plan[1], &plan), want["t2"]);
        assert_eq!(json!(handoffs_for(&plan[1], &plan, &notes, &anc)), want["h_t2"]);
        assert_eq!(json!(handoffs_for(&json!({"key": "repair"}), &plan, &notes, &anc)), want["h_rep"]);
    }
}
