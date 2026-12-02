//! Skill Commons: every skill on the machine indexed once, bodies loaded lazily, lift measured. Also the tool/MCP
//! registry (discoverable globally, injected only when a mandate needs it). Port of skills.py.
//!
//! Wiring to U6: `discover_skills(.., roots = None, ..)` takes the vault's skill roots and the vault note indexer as
//! arguments (`vault.skill_roots(conn)`, `vault.index_notes(conn, embedder)` land with the vault module).
use crate::db::{self, EventRefs};
use crate::error::Result;
use crate::memory::{self, Embedder, SearchOpts};
use crate::plane::{choice, AskError, AskOpts, DecisionPlane, Local, PlaneClient, Preset};
use crate::security::redact;
use crate::util::{char_slice, py_str, query_maps};
use regex::Regex;
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

pub const PROJECT_SKILL_DIRS: [&str; 4] = [".claude/skills", ".opencode/skill", ".opencode/skills", ".agents/skills"];
pub const MAX_FRAGMENT: usize = 1200;
/// ranked first by both FTS and vectors
pub const STRONG_MATCH: f64 = 2.0 / (memory::RRF_K + 1.0) - 1e-9;

/// `SKILL_ROOTS` for a home directory (source -> root).
pub fn skill_roots(home: &Path) -> Vec<(String, PathBuf)> {
    [("claude", ".claude/skills"), ("claude-plugin", ".claude/plugins"), ("codex", ".codex/skills"), ("agents", ".agents/skills"), ("opencode", ".config/opencode")]
        .iter().map(|(s, p)| (s.to_string(), home.join(p))).collect()
}

static FM_BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^---\n(.*?)\n---").unwrap());
static FM_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z_][\w-]*):\s*(.*)$").unwrap());
static FM_STRIP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^---\n.*?\n---\n").unwrap());

/// Minimal YAML front matter: `key: value` and folded/literal blocks (`>`/`|`).
pub fn frontmatter(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(m) = FM_BLOCK.captures(text) else { return out };
    let (mut key, mut buf): (Option<String>, Option<Vec<String>>) = (None, None);
    for line in crate::util::py_splitlines(&m[1]) {
        match FM_KEY.captures(line).filter(|_| !line.starts_with(' ')) {
            Some(km) => {
                if let (Some(k), Some(b)) = (&key, &buf) {
                    if !b.is_empty() {
                        out.insert(k.clone(), b.join(" ").trim().to_string());
                    }
                }
                let (k, val) = (km[1].to_string(), km[2].trim().to_string());
                if [">", "|", ">-", "|-", ""].contains(&val.as_str()) {
                    key = Some(k);
                    buf = Some(vec![]);
                } else {
                    out.insert(k, val.trim_matches(['"', '\'']).to_string());
                    key = None;
                    buf = None;
                }
            }
            None => {
                if let (Some(_), Some(b)) = (&key, buf.as_mut()) {
                    b.push(line.trim().to_string());
                }
            }
        }
    }
    if let (Some(k), Some(b)) = (&key, &buf) {
        if !b.is_empty() {
            out.insert(k.clone(), b.join(" ").trim().to_string());
        }
    }
    out
}

fn read_lossy(p: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(p)?).into_owned())
}

/// Skill/vault note text without front matter. It goes into worker prompts, i.e. to model providers: redacted.
pub fn body(path: &str) -> Result<String> {
    let text = read_lossy(Path::new(path))?;
    Ok(redact(FM_STRIP.replace(&text, "").trim()))
}

fn rglob_skill_md(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p); // symlinked directories are not followed (pathlib's `**`)
            } else if e.file_name() == "SKILL.md" && !ft.is_dir() {
                out.push(p);
            }
        }
    }
    out.sort(); // Path ordering compares components, like Python's sorted(Path)
    out
}

pub fn scan(roots: &[(String, PathBuf)]) -> Vec<Value> {
    let mut found = vec![];
    for (source, root) in roots {
        if !root.is_dir() {
            continue;
        }
        for f in rglob_skill_md(root) {
            let rel = f.strip_prefix(root).unwrap_or(&f);
            let comps: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            if comps[..comps.len().saturating_sub(1)].iter().any(|p| p.starts_with('.')) {
                continue; // .trash, caches and other hidden dirs are not live skills
            }
            let Ok(text) = read_lossy(&f) else { continue };
            let fm = frontmatter(&text);
            let name = fm.get("name").filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| f.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            let Some(desc) = fm.get("description").filter(|d| !d.is_empty()) else { continue };
            let path = f.to_string_lossy().into_owned();
            let sha1: String = Sha1::digest(path.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            let digest: String = Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            found.push(json!({"skill_id": format!("{source}:{name}:{}", &sha1[..6]), "name": name, "source": source, "path": path, "version": fm.get("version"),
                              "digest": digest, "description": char_slice(desc, 0, 1000), "estimated_context_cost": text.chars().count() / 4}));
        }
    }
    found
}

/// Upsert; unchanged digests are skipped; vanished skills go unhealthy; manifests become searchable memory.
/// `roots = None` scans the machine (`home` roots + `vault_roots`) and runs `index_notes` (the vault indexer).
pub fn discover_skills(conn: &Connection, roots: Option<&[(String, PathBuf)]>, home: &Path, vault_roots: &[(String, PathBuf)], embedder: Option<&dyn Embedder>,
                       index_notes: Option<&dyn Fn(&Connection) -> Result<()>>) -> Result<Value> {
    let t = db::now();
    let found = match roots {
        Some(r) => scan(r),
        None => {
            let mut all = skill_roots(home);
            all.extend(vault_roots.iter().cloned()); // the vault is read-only
            let f = scan(&all);
            if let Some(idx) = index_notes {
                idx(conn)?;
            }
            f
        }
    };
    let (mut new, mut changed) = (0, 0);
    for s in &found {
        let sid = s["skill_id"].as_str().unwrap_or("");
        let row: Option<String> = conn.prepare_cached("SELECT digest FROM skills WHERE skill_id=?")?.query_row([sid], |r| r.get(0)).ok();
        if row.as_deref() == s["digest"].as_str() {
            conn.execute("UPDATE skills SET last_seen=?, healthy=1 WHERE skill_id=?", params![t, sid])?;
            continue;
        }
        new += row.is_none() as i64;
        changed += row.is_some() as i64;
        conn.execute(
            "INSERT INTO skills(skill_id, name, source, path, version, digest, description, estimated_context_cost, last_seen, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(skill_id) DO UPDATE SET digest=excluded.digest, description=excluded.description, version=excluded.version,
               estimated_context_cost=excluded.estimated_context_cost, last_seen=excluded.last_seen, healthy=1",
            params![sid, s["name"].as_str(), s["source"].as_str(), s["path"].as_str(), s["version"].as_str(), s["digest"].as_str(), s["description"].as_str(),
                    s["estimated_context_cost"].as_i64(), t, t])?;
        let old: Option<String> = conn.prepare_cached("SELECT memory_id FROM memory_documents WHERE entity_type='skill_manifest' AND entity_id=? AND superseded_by IS NULL")?
            .query_row([sid], |r| r.get(0)).ok();
        let (mid, _) = memory::add_memory(conn, "skill_manifest", sid, &format!("skill {}: {}", py_str(&s["name"]), py_str(&s["description"])), None, 0.6, None, embedder, None)?;
        if let Some(o) = old.filter(|o| *o != mid) {
            conn.execute("UPDATE memory_documents SET superseded_by=? WHERE memory_id=?", params![mid, o])?;
        }
    }
    let seen: std::collections::HashSet<&str> = found.iter().filter_map(|s| s["skill_id"].as_str()).collect();
    let healthy: Vec<String> = conn.prepare_cached("SELECT skill_id FROM skills WHERE healthy=1")?.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    let gone: Vec<&String> = healthy.iter().filter(|s| !seen.contains(s.as_str())).collect();
    for sid in &gone {
        conn.execute("UPDATE skills SET healthy=0 WHERE skill_id=?", [sid])?;
    }
    // manifests with no healthy copy left are retired from retrieval; a copy coming back revives them
    let healthy_match = "EXISTS (SELECT 1 FROM skills s WHERE s.healthy=1 AND memory_documents.text = 'skill ' || s.name || ': ' || s.description)";
    db::in_txn(conn, || {
        conn.execute(&format!("UPDATE memory_documents SET superseded_by='retired' WHERE entity_type='skill_manifest' AND superseded_by IS NULL AND NOT {healthy_match}"), [])?;
        conn.execute(&format!("UPDATE memory_documents SET superseded_by=NULL WHERE entity_type='skill_manifest' AND superseded_by='retired' AND {healthy_match}"), [])?;
        Ok(())
    })?;
    let summary = json!({"found": found.len(), "new": new, "changed": changed, "gone": gone.len()});
    db::record_event(conn, "skills.discovery", Some(&summary), &EventRefs::default(), true)?;
    Ok(summary)
}

pub fn project_roots(project_path: &str) -> Vec<(String, PathBuf)> {
    PROJECT_SKILL_DIRS.iter().filter(|d| Path::new(project_path).join(d).is_dir()).map(|d| (format!("project:{d}"), Path::new(project_path).join(d))).collect()
}

/// Retrieval narrows, Ollaya judges relevance (one relative choice + "none"), history breaks ties.
pub fn select_skills(conn: &Connection, text: &str, embedder: Option<&dyn Embedder>, ollaya: Option<Arc<dyn PlaneClient>>, k: usize, candidates: usize,
                     intent_id: Option<&str>) -> Result<Vec<Value>> {
    let types = ["skill_manifest"];
    let hits = memory::search(conn, text, &SearchOpts { embedder, k: candidates * 4, max_chars: 40_000, entity_types: Some(&types), project_id: None })?;
    let mut cands: Vec<Map<String, Value>> = vec![];
    for h in &hits.items {
        // manifests are deduplicated by content, so map back by text: any healthy copy of that skill qualifies
        let rows = query_maps(conn,
            "SELECT s.* FROM skills s JOIN memory_documents m ON m.text = 'skill ' || s.name || ': ' || s.description WHERE m.memory_id=? AND s.healthy=1 ORDER BY s.source LIMIT 1",
            [h["memory_id"].as_str()])?;
        if let Some(mut row) = rows.into_iter().next() {
            if !cands.iter().any(|c| c["skill_id"] == row["skill_id"]) {
                row.insert("retrieval".into(), h["score"].clone());
                cands.push(row);
            }
        }
        if cands.len() == candidates {
            break;
        }
    }
    if cands.is_empty() {
        return Ok(vec![]);
    }
    let strong = |c: &Map<String, Value>| c["retrieval"].as_f64().unwrap_or(0.0) >= STRONG_MATCH;
    let fallback = |c: Vec<Map<String, Value>>| -> Vec<Map<String, Value>> { c.into_iter().take(1).filter(|c| strong(c)).collect() };
    match ollaya {
        Some(client) => {
            // one relative choice (+ "none"): measured far better calibrated than per-skill yes/no questions
            let mut crit: Map<String, Value> = cands.iter().enumerate().map(|(i, c)| (format!("s{i}"), json!(format!("{}: {}", py_str(&c["name"]), char_slice(&py_str(&c["description"]), 0, 160))))).collect();
            crit.insert("none".into(), json!("none of these skills is needed for this task"));
            let pl = DecisionPlane::new(Local(conn), Some(client), false);
            let preset = Preset::new("skill-router", "2026-10-06.2", json!({"skill": choice("Which skill is most relevant?", Value::Object(crit))}));
            let mut o = AskOpts::new("skill_router");
            o.intent_id = intent_id.map(String::from);
            match pl.ask(&preset, &json!(text), &o) {
                Ok(d) => {
                    let a = &d["skill"];
                    let probs = if a.probabilities.is_empty() { Map::from_iter([(py_str(&a.value), json!(a.confidence))]) } else { a.probabilities.clone() };
                    let none_p = probs.get("none").and_then(Value::as_f64).unwrap_or(0.0);
                    for (i, c) in cands.iter_mut().enumerate() {
                        c.insert("relevance".into(), json!(probs.get(&format!("s{i}")).and_then(Value::as_f64).unwrap_or(0.0)));
                    }
                    cands = if a.value != "none" { cands.into_iter().filter(|c| c["relevance"].as_f64().unwrap_or(0.0) > none_p).collect() } else { vec![] };
                }
                Err(AskError::Unavailable(_)) => cands = fallback(cands),
                Err(AskError::Other(e)) => return Err(e),
            }
        }
        None => cands = fallback(cands),
    }
    let key = |c: &Map<String, Value>| -> (f64, f64, f64) {
        let lift = c.get("skill_lift").and_then(Value::as_f64).unwrap_or(0.0);
        (-lift, -c.get("relevance").and_then(Value::as_f64).unwrap_or(0.0), -c["retrieval"].as_f64().unwrap_or(0.0))
    };
    cands.sort_by(|a, b| { let (x, y) = (key(a), key(b)); x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal) });
    Ok(cands.into_iter().take(k).map(Value::Object).collect())
}

/// The skill's body bounded to `max_chars`, cut at a line end with a pointer to the full file.
pub fn fragment(skill: &Value, max_chars: usize) -> String {
    let path = skill["path"].as_str().unwrap_or("");
    let Ok(b) = body(path) else { return String::new() };
    if b.chars().count() <= max_chars {
        return b;
    }
    let cut = char_slice(&b, 0, max_chars);
    let head = cut.rsplit_once('\n').map_or(cut.as_str(), |(h, _)| h);
    format!("{head}\n[... full skill at {path}]")
}

/// Accepted rate with the skill minus without it, same bucket, verified runs only.
pub fn skill_lift(conn: &Connection, skill_id: &str, bucket: &str, min_samples: usize) -> Result<Option<f64>> {
    let mut st = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM json_each(r.metadata, '$.skills') j WHERE j.value=?) AS used, r.accepted
         FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE t.bucket=? AND r.verified=1 AND r.accepted IS NOT NULL")?;
    let rows = st.query_map(params![skill_id, bucket], |r| Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
    let w: Vec<i64> = rows.iter().filter(|r| r.0).map(|r| r.1).collect();
    let wo: Vec<i64> = rows.iter().filter(|r| !r.0).map(|r| r.1).collect();
    if w.len() < min_samples || wo.len() < min_samples {
        return Ok(None);
    }
    let lift = w.iter().sum::<i64>() as f64 / w.len() as f64 - wo.iter().sum::<i64>() as f64 / wo.len() as f64;
    conn.execute("UPDATE skills SET skill_lift=? WHERE skill_id=?", params![crate::util::round_to(lift, 4), skill_id])?;
    Ok(Some(lift))
}

fn toml_to_json(v: &toml::Value) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// MCP servers configured for the runtimes. Recorded, never injected wholesale.
pub fn discover_tools(conn: &Connection, home: &Path) -> Result<usize> {
    let t = db::now();
    let mut found: Vec<(&str, String, Map<String, Value>)> = vec![];
    if let Some(Value::Object(servers)) = std::fs::read_to_string(home.join(".claude.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.get("mcpServers").cloned()) {
        for (name, cfg) in servers {
            found.push(("claude", name, cfg.as_object().cloned().unwrap_or_default()));
        }
    }
    if let Some(servers) = std::fs::read_to_string(home.join(".codex/config.toml")).ok().and_then(|s| s.parse::<toml::Table>().ok()).and_then(|t| t.get("mcp_servers").and_then(|s| s.as_table().cloned())) {
        for (name, cfg) in servers {
            // never copy env (secrets)
            let m = toml_to_json(&cfg).as_object().cloned().unwrap_or_default().into_iter().filter(|(k, _)| k != "env").collect();
            found.push(("codex", name, m));
        }
    }
    for (source, name, cfg) in &found {
        let clean: Map<String, Value> = cfg.iter().filter(|(k, _)| *k != "env" && *k != "headers").map(|(k, v)| (k.clone(), v.clone())).collect();
        conn.execute(
            "INSERT INTO tools(tool_id, kind, name, source, manifest, last_seen, created_at) VALUES (?,?,?,?,?,?,?)
             ON CONFLICT(tool_id) DO UPDATE SET manifest=excluded.manifest, last_seen=excluded.last_seen, healthy=1",
            params![format!("mcp:{source}:{name}"), "mcp", name, source, db::dumps(&Value::Object(clean)), t, t])?;
    }
    Ok(found.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{mem, scripted::*, verified_run, agent};
    use crate::util::TempDir;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evals/skillrouter/skills")
    }

    fn indexed(c: &Connection) -> Value {
        discover_skills(c, Some(&[("fixture".to_string(), fixture_root())]), Path::new("/nonexistent"), &[], None, None).unwrap()
    }

    fn skill(dir: &Path, name: &str, desc: &str) {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\nbody of {name}\n")).unwrap();
    }

    #[test]
    fn frontmatter_handles_plain_quoted_and_folded_values() {
        let fm = frontmatter("---\nname: \"python-testing\"\ndescription: >\n  Write pytest tests\n  and fixtures\nversion: 1.2\n---\nbody");
        assert_eq!(fm["name"], "python-testing");
        assert_eq!(fm["description"], "Write pytest tests and fixtures");
        assert_eq!(fm["version"], "1.2");
        assert!(frontmatter("no front matter").is_empty());
    }

    #[test]
    fn body_strips_front_matter_and_redacts() {
        let t = TempDir::new("skills-body-").unwrap();
        let f = t.0.join("SKILL.md");
        std::fs::write(&f, format!("---\nname: x\n---\nuse token sk-ant-{} here\n", "B".repeat(40))).unwrap();
        let b = body(f.to_str().unwrap()).unwrap();
        assert!(b.starts_with("use token") && !b.contains("sk-ant-BBBB") && !b.contains("name: x"));
    }

    #[test]
    fn discovery_indexes_skips_unchanged_and_retires_the_vanished() {
        let c = mem();
        let t = TempDir::new("skills-disc-").unwrap();
        skill(&t.0, "alpha", "alpha does alpha things");
        skill(&t.0, "beta", "beta handles beta cases");
        std::fs::create_dir_all(t.0.join(".trash/gone")).unwrap();
        std::fs::write(t.0.join(".trash/gone/SKILL.md"), "---\nname: gone\ndescription: hidden\n---\n").unwrap();
        std::fs::create_dir_all(t.0.join("nodesc")).unwrap();
        std::fs::write(t.0.join("nodesc/SKILL.md"), "---\nname: nodesc\n---\n").unwrap();
        let roots = vec![("test".to_string(), t.0.clone())];
        let run = |c: &Connection| discover_skills(c, Some(&roots), Path::new("/x"), &[], None, None).unwrap();
        assert_eq!(run(&c), json!({"found": 2, "new": 2, "changed": 0, "gone": 0}));
        assert_eq!(run(&c), json!({"found": 2, "new": 0, "changed": 0, "gone": 0})); // unchanged digests are skipped
        let manifests = |c: &Connection| -> i64 { c.query_row("SELECT count(*) FROM memory_documents WHERE entity_type='skill_manifest' AND superseded_by IS NULL", [], |r| r.get(0)).unwrap() };
        assert_eq!(manifests(&c), 2);
        skill(&t.0, "alpha", "alpha was rewritten");
        assert_eq!(run(&c)["changed"], 1);
        assert_eq!(manifests(&c), 2);
        std::fs::remove_dir_all(t.0.join("beta")).unwrap();
        assert_eq!(run(&c), json!({"found": 1, "new": 0, "changed": 0, "gone": 1}));
        assert_eq!(manifests(&c), 1); // the vanished skill's manifest is out of retrieval
        let healthy: i64 = c.query_row("SELECT count(*) FROM skills WHERE healthy=1", [], |r| r.get(0)).unwrap();
        assert_eq!(healthy, 1);
        skill(&t.0, "beta", "beta handles beta cases"); // a copy coming back revives it
        assert_eq!(run(&c)["found"], 2);
        assert_eq!(manifests(&c), 2);
        let id: String = c.query_row("SELECT skill_id FROM skills WHERE name='alpha'", [], |r| r.get(0)).unwrap();
        assert!(Regex::new(r"^test:alpha:[0-9a-f]{6}$").unwrap().is_match(&id));
    }

    #[test]
    fn fixture_skills_index_and_the_legacy_selector_picks_with_a_judge() {
        let c = mem();
        let out = indexed(&c);
        assert!(out["found"].as_i64().unwrap() >= 5, "{out}");
        let judge = Scripted::new(|_, q| {
            let crit = q["skill"]["criteria"].as_object().unwrap();
            let key = crit.iter().find(|(_, v)| v.as_str().unwrap().starts_with("python-testing:")).map_or("none", |(k, _)| k.as_str()).to_string();
            let mut m = Map::new();
            m.insert(key.clone(), json!(0.8));
            m.insert("none".into(), json!(0.2));
            json!({"skill": choice_ans(&key, Value::Object(m))})
        });
        let got = select_skills(&c, "fix flaky pytest fixtures", None, Some(judge), 2, 8, None).unwrap();
        assert_eq!(got[0]["name"], "python-testing");
        // no judge: only a strong lexical+vector match survives; the lexical-only rank cannot reach it
        assert!(select_skills(&c, "fix flaky pytest fixtures", None, None, 2, 8, None).unwrap().len() <= 1);
        assert!(select_skills(&c, "zzzz qqqq", None, None, 2, 8, None).unwrap().is_empty());
        let none = Scripted::new(|_, _| json!({"skill": choice_ans("none", json!({"none": 0.9, "s0": 0.1}))}));
        assert!(select_skills(&c, "fix typo", None, Some(none), 2, 8, None).unwrap().is_empty());
    }

    #[test]
    fn fragment_is_bounded_with_a_pointer_to_the_full_skill() {
        let t = TempDir::new("skills-frag-").unwrap();
        let f = t.0.join("SKILL.md");
        let lines: Vec<String> = (0..100).map(|i| format!("line number {i} of the skill")).collect();
        std::fs::write(&f, format!("---\nname: x\ndescription: d\n---\n{}", lines.join("\n"))).unwrap();
        let s = json!({"path": f.to_str().unwrap()});
        let frag = fragment(&s, 300);
        assert!(frag.contains("[... full skill at") && frag.chars().count() < 400 && frag.starts_with("line number 0"));
        assert!(fragment(&s, 100_000).ends_with("of the skill"));
        assert_eq!(fragment(&json!({"path": "/nonexistent/SKILL.md"}), 100), "");
    }

    #[test]
    fn skill_lift_is_accepted_rate_with_minus_without() {
        let c = mem();
        agent(&c, "a:x", 0);
        for i in 0..8 {
            let rid = verified_run(&c, "a:x", "testing", i < 6, None, 1, None); // with the skill: 6/8 accepted
            c.execute("UPDATE runs SET metadata=? WHERE run_id=?", params![db::dumps(&json!({"skills": ["sk1"]})), rid]).unwrap();
        }
        assert_eq!(skill_lift(&c, "sk1", "testing", 3).unwrap(), None); // nothing without the skill yet
        for i in 0..4 {
            verified_run(&c, "a:x", "testing", i < 1, None, 1, None); // without: 1/4
        }
        c.execute("INSERT INTO skills(skill_id, name, source, path, digest, description, last_seen, created_at) VALUES ('sk1','n','s','/p','d','x',?,?)", params![db::now(), db::now()]).unwrap();
        let lift = skill_lift(&c, "sk1", "testing", 3).unwrap().unwrap();
        assert!((lift - (0.75 - 0.25)).abs() < 1e-9);
        let stored: f64 = c.query_row("SELECT skill_lift FROM skills WHERE skill_id='sk1'", [], |r| r.get(0)).unwrap();
        assert_eq!(stored, 0.5);
    }

    #[test]
    fn tools_are_recorded_without_secrets() {
        let c = mem();
        let h = TempDir::new("skills-tools-").unwrap();
        std::fs::write(h.0.join(".claude.json"), r#"{"mcpServers": {"fs": {"command": "npx", "env": {"TOKEN": "s"}, "headers": {"A": "b"}}}}"#).unwrap();
        std::fs::create_dir_all(h.0.join(".codex")).unwrap();
        std::fs::write(h.0.join(".codex/config.toml"), "[mcp_servers.git]\ncommand = \"git-mcp\"\nargs = [\"--x\"]\n[mcp_servers.git.env]\nKEY = \"secret\"\n").unwrap();
        assert_eq!(discover_tools(&c, &h.0).unwrap(), 2);
        let m: String = c.query_row("SELECT manifest FROM tools WHERE tool_id='mcp:claude:fs'", [], |r| r.get(0)).unwrap();
        assert_eq!(m, "{\"command\": \"npx\"}");
        let m: String = c.query_row("SELECT manifest FROM tools WHERE tool_id='mcp:codex:git'", [], |r| r.get(0)).unwrap();
        assert!(m.contains("git-mcp") && !m.contains("secret"));
        assert_eq!(discover_tools(&c, &h.0).unwrap(), 2); // idempotent upsert
        let n: i64 = c.query_row("SELECT count(*) FROM tools", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        assert_eq!(discover_tools(&c, Path::new("/nonexistent")).unwrap(), 0);
    }

    #[test]
    fn project_roots_lists_existing_skill_dirs() {
        let t = TempDir::new("skills-proj-").unwrap();
        std::fs::create_dir_all(t.0.join(".claude/skills")).unwrap();
        let r = project_roots(t.0.to_str().unwrap());
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].0, "project:.claude/skills");
    }
}
