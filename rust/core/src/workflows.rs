//! Port of workflows.py: workflow cache: repeated work compiles into a reusable plan and gets cheaper.
//!
//! A hit skips Ollaya classification, skill selection and routing computation. Invalidation is material, not cosmetic: files
//! the workflow touched, dependency manifests, project stage, agent or skill versions, agent availability and routing policy.
//! The git SHA is kept as evidence only: an unrelated commit keeps the cache.
use crate::error::Result;
use crate::memory::{self, Embedder};
use crate::ollaya::CONTRACT_VERSION;
use crate::util::{py_str, query_maps, round_to};
use crate::{classify, db, router};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

pub const MANIFESTS: [&str; 13] = ["pyproject.toml", "uv.lock", "requirements.txt", "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "Cargo.toml",
                                   "Cargo.lock", "go.mod", "go.sum", "Package.swift", "Gemfile.lock"];
/// keyword Jaccard
pub const MIN_SIMILARITY: f64 = 0.6;
/// when an embedder is available
pub const MIN_COSINE: f64 = 0.85;
pub const MAX_FAILURE_RATE: f64 = 0.4;
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());

pub fn keywords(text: &str) -> HashSet<String> {
    WORD.find_iter(&text.to_lowercase()).map(|m| m.as_str().to_string()).filter(|t| t.chars().count() > 2 && !memory::stop(t)).collect()
}

fn hex16(b: &[u8]) -> String {
    Sha256::digest(b).iter().take(8).map(|x| format!("{x:02x}")).collect()
}

pub fn signature(project_id: &str, fp: &Value, checks: &[String]) -> String {
    let mut c = checks.to_vec();
    c.sort();
    let core = json!([project_id, fp["bucket"], fp["risk"], fp.get("mutates").is_some_and(crate::security::truthy), fp.get("stage").cloned().unwrap_or(Value::Null), c]);
    Sha256::digest(db::dumps(&core).as_bytes()).iter().take(12).map(|x| format!("{x:02x}")).collect()
}

fn hash_file(p: &Path) -> Option<String> {
    std::fs::read(p).ok().map(|b| hex16(&b))
}

/// `git show ref:f` hashed; ponytail: no timeout (a local object read), unlike the 60 s guard of workspace git.
fn hash_at(project_path: &str, ref_: &str, f: &str) -> Option<String> {
    let out = Command::new("git").args(["show", &format!("{ref_}:{f}")]).current_dir(project_path).output().ok()?;
    out.status.success().then(|| hex16(&out.stdout))
}

/// Hashes of the touched files and manifests in the tree the work starts from: the checkout for HEAD, otherwise `ref` (a
/// subtask runs on an integrated branch, not on what the main checkout holds).
pub fn material_state(project_path: &str, touched: &[String], ref_: &str) -> Map<String, Value> {
    let root = Path::new(project_path);
    if ref_ == "HEAD" {
        let mut files: BTreeSet<String> = touched.iter().cloned().collect();
        files.extend(MANIFESTS.iter().filter(|m| root.join(m).exists()).map(|m| m.to_string()));
        return files.into_iter().map(|f| { let h = hash_file(&root.join(&f)); (f, json!(h)) }).collect();
    }
    let mut files: BTreeSet<String> = touched.iter().cloned().collect();
    files.extend(MANIFESTS.iter().map(|m| m.to_string()));
    files.into_iter().map(|f| { let h = hash_at(project_path, ref_, &f); (f, h) }).filter(|(f, h)| h.is_some() || touched.contains(f)).map(|(f, h)| (f, json!(h))).collect()
}

pub fn environment(conn: &Connection, agent_id: &str, skill_ids: &[String]) -> Result<Value> {
    let version: Option<Option<String>> = conn.prepare_cached("SELECT version FROM agents WHERE agent_id=?")?.query_row([agent_id], |r| r.get(0)).optional()?;
    let mut digests = Map::new();
    let sql = format!("SELECT skill_id, digest FROM skills WHERE skill_id IN ({})", vec!["?"; skill_ids.len()].join(","));
    let mut st = conn.prepare_cached(&sql)?;
    for r in st.query_map(rusqlite::params_from_iter(skill_ids.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
        let (id, d) = r?;
        digests.insert(id, json!(d));
    }
    Ok(json!({"agent_version": version.flatten(), "skills": digests, "policy": router::POLICY_VERSION, "contracts": CONTRACT_VERSION}))
}

fn obj(v: &Value) -> Value {
    db::loads(v.as_str()).ok().flatten().filter(crate::security::truthy).unwrap_or_else(|| json!({}))
}

/// Why a cached workflow can no longer be trusted, if it can't. `wf` is a `workflow_cache` row as an object.
pub fn invalid_reason(conn: &Connection, wf: &Value, project: &Value, ref_: &str) -> Result<Option<String>> {
    let env = obj(&wf["environment"]);
    let agent_id = py_str(&wf["agent_id"]);
    let agent: Option<(Option<String>, Option<i64>)> = conn.prepare_cached("SELECT version, healthy FROM agents WHERE agent_id=?")?.query_row([&agent_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((version, healthy)) = agent.filter(|a| a.1.unwrap_or(0) != 0) else { return Ok(Some(format!("agent {agent_id} unavailable"))) };
    if version.as_deref() != env["agent_version"].as_str() {
        return Ok(Some(format!("agent version changed ({} -> {})", py_str(&env["agent_version"]), version.as_deref().unwrap_or("None"))));
    }
    let _ = healthy;
    for (sid, digest) in env["skills"].as_object().into_iter().flatten() {
        let row: Option<(Option<String>, Option<i64>)> = conn.prepare_cached("SELECT digest, healthy FROM skills WHERE skill_id=?")?.query_row([sid], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if !row.is_some_and(|(d, h)| h.unwrap_or(0) != 0 && d.as_deref() == digest.as_str()) {
            return Ok(Some(format!("skill {sid} changed")));
        }
    }
    if env["policy"] != router::POLICY_VERSION {
        return Ok(Some("routing policy changed".into()));
    }
    let fp = obj(&wf["fingerprint"]);
    if fp.get("stage").filter(|v| !v.is_null()) != project.get("stage").filter(|v| !v.is_null()) {
        return Ok(Some(format!("project stage changed ({} -> {})", py_str(&fp["stage"]), py_str(&project["stage"]))));
    }
    let then = obj(&wf["material"]);
    let then = then.as_object().cloned().unwrap_or_default();
    let touched: Vec<String> = then.keys().filter(|f| !MANIFESTS.contains(&f.as_str())).cloned().collect();
    let now = material_state(project["path"].as_str().unwrap_or(""), &touched, ref_);
    let get = |m: &Map<String, Value>, f: &str| m.get(f).filter(|v| !v.is_null()).cloned();
    let changed: BTreeSet<&String> = then.keys().chain(now.keys()).filter(|f| get(&then, f) != get(&now, f)).collect();
    if !changed.is_empty() {
        return Ok(Some(format!("material files changed: {}", changed.into_iter().take(5).cloned().collect::<Vec<_>>().join(", "))));
    }
    let (s, f) = (wf["successes"].as_i64().unwrap_or(0), wf["failures"].as_i64().unwrap_or(0));
    if s + f >= 3 && f as f64 / (s + f) as f64 > MAX_FAILURE_RATE {
        return Ok(Some(format!("failure rate {f}/{}", s + f)));
    }
    Ok(None)
}

pub(crate) fn similarity(text: &str, exemplar: &str, embedder: Option<&dyn Embedder>) -> f64 {
    if let Some(e) = embedder {
        if let Ok(v) = e.embed(&[text.to_string(), exemplar.to_string()]) {
            if v.len() == 2 {
                return memory::cosine(&v[0], &v[1]);
            }
        }
    }
    let (ka, kb) = (keywords(text), keywords(exemplar));
    let u = ka.union(&kb).count();
    if u > 0 { ka.intersection(&kb).count() as f64 / u as f64 } else { 0.0 }
}

/// Best valid cached workflow for a same-shape intent, or None. Invalid entries are retired on sight. `checks` are the
/// checks this run will plan anyway: the check set must be identical, so a similar text never lends its checks.
pub fn lookup(conn: &Connection, text: &str, project: &Value, write: bool, checks: &[String], embedder: Option<&dyn Embedder>, ref_: &str) -> Result<Option<Value>> {
    let threshold = if embedder.is_some() { MIN_COSINE } else { MIN_SIMILARITY };
    let floor = classify::rule_risk(text);
    let order = |r: &str| classify::RISK_ORDER.iter().position(|x| *x == r).unwrap_or(usize::MAX);
    let mut mine = checks.to_vec();
    mine.sort();
    let (mut best, mut best_sim): (Option<Map<String, Value>>, f64) = (None, 0.0);
    let rows = query_maps(conn, "SELECT * FROM workflow_cache WHERE project_id=? AND invalidated_at IS NULL AND successes > 0 ORDER BY last_used DESC LIMIT 25", [project["project_id"].as_str()])?;
    for wf in rows {
        let wfv = Value::Object(wf.clone());
        let fp = obj(&wfv["fingerprint"]);
        let mut theirs: Vec<String> = db::loads(wfv["checks"].as_str())?.and_then(|v| v.as_array().map(|a| a.iter().map(py_str).collect())).unwrap_or_default();
        theirs.sort();
        if fp.get("mutates").is_some_and(crate::security::truthy) != write || mine != theirs {
            continue;
        }
        if floor.is_some_and(|f| order(f) > order(fp["risk"].as_str().unwrap_or(""))) {
            continue; // a hard risk rule outranks any cached plan
        }
        let sim = similarity(text, &py_str(&wfv["exemplar"]), embedder);
        if sim < threshold || sim <= best_sim {
            continue;
        }
        if let Some(why) = invalid_reason(conn, &wfv, project, ref_)? {
            conn.execute("UPDATE workflow_cache SET invalidated_at=?, invalid_reason=? WHERE signature=?", rusqlite::params![db::now(), why, py_str(&wfv["signature"])])?;
            db::record_event(conn, "workflow.invalidated", Some(&json!({"signature": wfv["signature"], "reason": why})), &Default::default(), true)?;
            continue;
        }
        (best, best_sim) = (Some(wf), sim);
    }
    let Some(mut best) = best else { return Ok(None) };
    conn.execute("UPDATE workflow_cache SET hits=hits+1, last_used=? WHERE signature=?", rusqlite::params![db::now(), py_str(&best["signature"])])?;
    for k in ["fingerprint", "skills", "checks"] {
        let v = db::loads(best[k].as_str())?.unwrap_or(Value::Null);
        best.insert(k.into(), v);
    }
    best.insert("similarity".into(), json!(round_to(best_sim, 3)));
    Ok(Some(Value::Object(best)))
}

/// Verified outcomes compile into (or score) a workflow signature.
pub fn record(conn: &Connection, run_id: &str, project: &Value, fp: &Value, text: &str, accepted: bool, ref_: &str) -> Result<Option<String>> {
    let (agent_id, meta, verified): (String, Option<String>, i64) = conn.query_row("SELECT agent_id, metadata, verified FROM runs WHERE run_id=?", [run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let meta = db::loads(meta.as_deref())?.filter(crate::security::truthy).unwrap_or_else(|| json!({}));
    let checks: Vec<String> = meta["checks"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
    if verified == 0 || checks.is_empty() {
        return Ok(None); // only deterministically verified work becomes a reusable workflow
    }
    let mut fpx = fp.clone();
    fpx["stage"] = project.get("stage").cloned().unwrap_or(Value::Null);
    let sig = signature(&py_str(&project["project_id"]), &fpx, &checks);
    let wf: Option<i64> = conn.prepare_cached("SELECT 1 FROM workflow_cache WHERE signature=?")?.query_row([&sig], |r| r.get(0)).optional()?;
    if wf.is_none() && !accepted {
        return Ok(None);
    }
    if wf.is_none() {
        let touched: Option<Option<String>> = conn
            .prepare_cached("SELECT json_extract(evidence, '$.changed_files') FROM evaluations WHERE run_id=? AND evaluator_type='deterministic'")?
            .query_row([run_id], |r| r.get(0))
            .optional()?;
        let touched: Vec<String> = touched.flatten().and_then(|t| db::loads(Some(&t)).ok().flatten()).and_then(|v| v.as_array().map(|a| a.iter().map(py_str).collect())).unwrap_or_default();
        let skills: Vec<String> = meta["skills"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
        let n = conn.execute(
            "INSERT OR IGNORE INTO workflow_cache(signature, project_id, exemplar, fingerprint, agent_id, skills, checks, environment, material, successes, created_at, last_used)
             VALUES (?,?,?,?,?,?,?,?,?,1,?,?)",
            rusqlite::params![sig, py_str(&project["project_id"]), text, db::dumps(&fpx), agent_id, db::dumps(&json!(skills)), db::dumps(&json!(checks)),
                              db::dumps(&environment(conn, &agent_id, &skills)?), db::dumps(&Value::Object(material_state(project["path"].as_str().unwrap_or(""), &touched, ref_))),
                              db::now(), db::now()])?;
        if n > 0 {
            db::record_event(conn, "workflow.compiled", Some(&json!({"signature": sig, "agent_id": agent_id})), &db::EventRefs { run_id: Some(run_id), ..Default::default() }, true)?;
        } else {
            // a concurrent mission may have compiled the same signature first: then this is just a success
            conn.execute("UPDATE workflow_cache SET successes=successes+1, last_used=? WHERE signature=?", rusqlite::params![db::now(), sig])?;
        }
    } else {
        let col = if accepted { "successes" } else { "failures" };
        conn.execute(&format!("UPDATE workflow_cache SET {col}={col}+1, last_used=? WHERE signature=?"), rusqlite::params![db::now(), sig])?;
    }
    Ok(Some(sig))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, git_repo, mem, verified_run};
    use std::path::PathBuf;

    fn git(p: &Path, a: &[&str]) {
        assert!(Command::new("git").args(a).current_dir(p).output().unwrap().status.success(), "git {a:?}");
    }
    fn commit_file(p: &Path, name: &str, content: &str) {
        std::fs::write(p.join(name), content).unwrap();
        git(p, &["add", "-A"]);
        git(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", &format!("edit {name}")]);
    }
    const CHECK: &str = "grep -q greet app.py";
    fn fp() -> Value {
        json!({"bucket": "code_small_edit", "risk": "low", "complexity": 1, "mutates": true})
    }
    fn project(p: &Path) -> Value {
        json!({"project_id": "p1", "path": p.to_str().unwrap(), "stage": "mvp"})
    }
    /// Compile one workflow the way a verified, accepted run would.
    fn compiled(c: &Connection, p: &Path, text: &str, skills: &[&str]) -> String {
        agent(c, "claude:default@haiku", 0);
        let rid = verified_run(c, "claude:default@haiku", "code_small_edit", true, None, 1, None);
        c.execute("UPDATE runs SET metadata=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"checks": [CHECK], "skills": skills})), rid]).unwrap();
        c.execute("UPDATE evaluations SET evidence=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"changed_files": ["app.py"]})), rid]).unwrap();
        record(c, &rid, &project(p), &fp(), text, true, "HEAD").unwrap().expect("compiled")
    }
    fn setup() -> (Connection, tempfile::TempDir, PathBuf) {
        let c = mem();
        c.execute("INSERT INTO projects(project_id, path, name, created_at, updated_at) VALUES ('p1','/x','x',?,?)", [db::now(), db::now()]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let repo = git_repo(&tmp.path().join("proj"));
        (c, tmp, repo)
    }
    fn hit(c: &Connection, repo: &Path, text: &str, checks: &[&str]) -> Option<Value> {
        let checks: Vec<String> = checks.iter().map(|s| s.to_string()).collect();
        lookup(c, text, &project(repo), true, &checks, None, "HEAD").unwrap()
    }

    #[test]
    fn cache_hit_for_a_same_shape_intent_counts_hits_and_successes() {
        let (c, _t, repo) = setup();
        compiled(&c, &repo, "add a greet function to app.py", &[]);
        let h = hit(&c, &repo, "add a greet function in app.py", &[CHECK]).expect("hit");
        assert!(h["similarity"].as_f64().unwrap() >= MIN_SIMILARITY && h["agent_id"] == "claude:default@haiku");
        let (hits, successes): (i64, i64) = c.query_row("SELECT hits, successes FROM workflow_cache", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((hits, successes), (1, 1));
        // a second verified success on the same signature is scored, not duplicated
        let rid = verified_run(&c, "claude:default@haiku", "code_small_edit", true, None, 1, None);
        c.execute("UPDATE runs SET metadata=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"checks": [CHECK]})), rid]).unwrap();
        record(&c, &rid, &project(&repo), &fp(), "x", true, "HEAD").unwrap();
        let s: i64 = c.query_row("SELECT successes FROM workflow_cache", [], |r| r.get(0)).unwrap();
        assert_eq!(s, 2);
    }

    #[test]
    fn unrelated_commit_keeps_cache_material_change_invalidates() {
        let (c, _t, repo) = setup();
        compiled(&c, &repo, "add a greet function to app.py", &[]);
        commit_file(&repo, "NOTES.md", "unrelated\n");
        assert!(hit(&c, &repo, "add a greet function to app.py", &[CHECK]).is_some());
        commit_file(&repo, "app.py", "print('changed by a human')\n");
        assert!(hit(&c, &repo, "add a greet function to app.py", &[CHECK]).is_none());
        let reason: String = c.query_row("SELECT invalid_reason FROM workflow_cache WHERE invalidated_at IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert!(reason.contains("app.py"), "{reason}");
    }

    #[test]
    fn invalidation_on_skill_change() {
        let (c, _t, repo) = setup();
        let t = db::now();
        c.execute("INSERT INTO skills(skill_id, name, source, path, digest, description, last_seen, created_at) VALUES ('s1','s','t','/nope','d1','x',?,?)", [&t, &t]).unwrap();
        compiled(&c, &repo, "add a greet function to app.py", &["s1"]);
        assert!(hit(&c, &repo, "add a greet function to app.py", &[CHECK]).is_some());
        c.execute("UPDATE skills SET digest='d2' WHERE skill_id='s1'", []).unwrap();
        assert!(hit(&c, &repo, "add a greet function to app.py", &[CHECK]).is_none());
        let r: String = c.query_row("SELECT invalid_reason FROM workflow_cache", [], |r| r.get(0)).unwrap();
        assert!(r.contains("skill s1 changed"));
    }

    #[test]
    fn rule_floor_beats_cached_plan_and_similar_text_never_lends_its_checks() {
        let (c, _t, repo) = setup();
        compiled(&c, &repo, "add a greet function to app.py", &[]);
        // same shape, but this run plans no checks: the compiled check must not become its contract
        assert!(hit(&c, &repo, "add a greet function in app.py", &[]).is_none());
        assert!(hit(&c, &repo, "add a greet function in app.py", &[CHECK]).is_some());
        // a hard risk rule (production deploy) outranks any cached low-risk plan
        assert!(hit(&c, &repo, "add a greet function to app.py and deploy to production", &[CHECK]).is_none());
    }

    #[test]
    fn a_failing_workflow_and_a_gone_agent_are_retired() {
        let (c, _t, repo) = setup();
        let sig = compiled(&c, &repo, "add a greet function to app.py", &[]);
        c.execute("UPDATE workflow_cache SET failures=3 WHERE signature=?", [&sig]).unwrap();
        assert!(hit(&c, &repo, "add a greet function to app.py", &[CHECK]).is_none());
        let r: String = c.query_row("SELECT invalid_reason FROM workflow_cache", [], |r| r.get(0)).unwrap();
        assert!(r.starts_with("failure rate 3/4"), "{r}");
        let (c2, _t2, repo2) = setup();
        compiled(&c2, &repo2, "add a greet function to app.py", &[]);
        c2.execute("UPDATE agents SET healthy=0", []).unwrap();
        assert!(hit(&c2, &repo2, "add a greet function to app.py", &[CHECK]).is_none());
        let r: String = c2.query_row("SELECT invalid_reason FROM workflow_cache", [], |r| r.get(0)).unwrap();
        assert!(r.contains("unavailable"));
        // unverified or failed-first runs never compile
        let rid = verified_run(&c2, "claude:default@haiku", "code_small_edit", false, None, 1, None);
        c2.execute("UPDATE runs SET metadata=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"checks": ["other"]})), rid]).unwrap();
        assert_eq!(record(&c2, &rid, &project(&repo2), &fp(), "t", false, "HEAD").unwrap(), None);
    }

    #[test]
    fn material_is_read_at_the_base_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = git_repo(&tmp.path().join("proj"));
        git(&proj, &["branch", "old"]);
        commit_file(&proj, "app.py", "print('new')\n");
        let (p, t) = (proj.to_str().unwrap(), vec!["app.py".to_string()]);
        let (old, head, explicit) = (material_state(p, &t, "old"), material_state(p, &t, "HEAD"), material_state(p, &t, "HEAD"));
        assert!(old != head && head == explicit);
        assert!(signature("p", &fp(), &["b".into(), "a".into()]) == signature("p", &fp(), &["a".into(), "b".into()]));
    }
}
