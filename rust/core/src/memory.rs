//! Organizational memory: SQL facts + FTS5 lexical + rebuildable local vectors, fused by RRF. Port of `memory.py`.
//!
//! Lessons, not transcripts: only verified outcomes are promoted, and only compact text is indexed.
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::ollaya;
use crate::security::{redact, truthy};
use crate::util::{prefix, py_str, query_map, query_maps, round_to, suffix};
use regex::Regex;
use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

pub const ENTITY_TYPES: [&str; 8] = ["task_signature", "lesson", "failure_summary", "skill_manifest", "decision_summary",
                                     "artifact_summary", "project_knowledge", "vault_note"];
pub const RRF_K: f64 = 60.0;
pub const CANDIDATES: usize = 20;
const FAILURES_WORTH_REMEMBERING: [&str; 6] = ["MODEL", "VERIFICATION", "PERMISSION", "PROMPT", "CONTEXT", "SKILL"];
const STOPWORDS: [&str; 37] = ["the", "a", "an", "and", "or", "of", "to", "in", "on", "for", "with", "is", "are", "be", "this", "that",
    "it", "what", "how", "do", "does", "from", "by", "as", "at", "bir", "ve", "ile", "bu", "şu", "da", "de", "mi", "ne", "için", "gibi", "olan"];
/// a project-less intent sees no project's memory
pub const GLOBAL_ONLY: &str = "-";

pub(crate) fn stop(t: &str) -> bool {
    STOPWORDS.contains(&t)
}

/// `memory.EmbeddingUnavailable`.
#[derive(Debug)]
pub struct EmbeddingUnavailable(pub String);

/// Anything with `.model` and `.embed()` works (a scripted stand-in in tests).
pub trait Embedder: Send + Sync {
    fn model(&self) -> &str;
    fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f64>>, EmbeddingUnavailable>;
}

/// Any Ollama-compatible /api/embed endpoint.
pub struct OllamaEmbedder {
    pub base_url: String,
    pub model: String,
    pub timeout: f64,
}

impl OllamaEmbedder {
    pub fn new(base_url: &str, model: &str, timeout: f64) -> Self {
        OllamaEmbedder { base_url: base_url.trim_end_matches('/').into(), model: model.into(), timeout }
    }
}

impl Embedder for OllamaEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f64>>, EmbeddingUnavailable> {
        let body = json!({"model": self.model, "input": texts});
        let resp = ollaya::http(&format!("{}/api/embed", self.base_url), Some(&body), self.timeout).map_err(|e| EmbeddingUnavailable(e.to_string()))?;
        let vecs: Vec<Vec<f64>> = resp
            .get("embeddings")
            .and_then(Value::as_array)
            .ok_or_else(|| EmbeddingUnavailable("'embeddings'".into()))?
            .iter()
            .map(|v| v.as_array().map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect()).ok_or_else(|| EmbeddingUnavailable("bad vector".into())))
            .collect::<std::result::Result<_, _>>()?;
        if vecs.len() != texts.len() {
            return Err(EmbeddingUnavailable("embedding count mismatch".into()));
        }
        Ok(vecs)
    }
}

pub fn embedder_from(s: &crate::config::Settings) -> Option<OllamaEmbedder> {
    (s.embed_backend == "ollama").then(|| OllamaEmbedder::new(&s.embed_url, &s.embed_model, s.embed_timeout))
}

/// Retrieved items plus visible degradation notes.
#[derive(Debug, Default)]
pub struct Recall<T> {
    pub items: Vec<T>,
    pub degraded: Vec<String>,
}

pub fn content_hash(text: &str) -> String {
    let norm = text.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    Sha256::digest(norm.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `array("f", vec).tobytes()`: little-endian f32.
fn pack(vec: &[f64]) -> Vec<u8> {
    vec.iter().flat_map(|x| (*x as f32).to_le_bytes()).collect()
}

fn unpack(blob: &[u8]) -> Vec<f64> {
    blob.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c) as f64).collect()
}

pub(crate) fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let (na, nb) = (a.iter().map(|x| x * x).sum::<f64>().sqrt(), b.iter().map(|y| y * y).sum::<f64>().sqrt());
    if na != 0.0 && nb != 0.0 { dot / (na * nb) } else { 0.0 }
}

fn store_vector(conn: &Connection, memory_id: &str, text_hash: &str, model: &str, vec: &[f64]) -> Result<()> {
    conn.execute("INSERT OR REPLACE INTO memory_embeddings(memory_id, model, dim, content_hash, vector, created_at) VALUES (?,?,?,?,?,?)",
                 params![memory_id, model, vec.len() as i64, text_hash, pack(vec), db::now()])?;
    Ok(())
}

pub fn add_memory(conn: &Connection, entity_type: &str, entity_id: &str, text: &str, project_id: Option<&str>, confidence: f64,
                  source_run_id: Option<&str>, embedder: Option<&dyn Embedder>, metadata: Option<&Value>) -> Result<(String, bool)> {
    if !ENTITY_TYPES.contains(&entity_type) {
        return Err(Error::Value(format!("not an embeddable entity type: {entity_type}")));
    }
    let text = redact(text);
    let h = content_hash(&text);
    db::in_txn(conn, || {
        let row: Option<String> = conn.query_row("SELECT memory_id FROM memory_documents WHERE content_hash=?", [&h], |r| r.get(0)).ok();
        if let Some(id) = row {
            // dedupe: same knowledge seen again is re-verification, not a new memory
            conn.execute("UPDATE memory_documents SET last_verified_at=?, confidence=MAX(confidence, ?) WHERE memory_id=?",
                         params![db::now(), confidence, id])?;
            return Ok((id, false));
        }
        let mid = db::new_id("mem");
        let meta = metadata.filter(|m| truthy(m)).cloned().unwrap_or_else(|| json!({}));
        conn.execute(
            "INSERT INTO memory_documents(memory_id, entity_type, entity_id, project_id, text, content_hash, confidence, \
             source_run_id, created_at, last_verified_at, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            params![mid, entity_type, entity_id, project_id, text, h, confidence, source_run_id, db::now(), db::now(), db::dumps(&meta)],
        )?;
        if let Some(e) = embedder {
            match e.embed(std::slice::from_ref(&text)) {
                Ok(v) => match v.first() {
                    Some(vec) => store_vector(conn, &mid, &h, e.model(), vec)?,
                    None => defer(conn, &mid, "list index out of range")?,
                },
                Err(EmbeddingUnavailable(m)) => defer(conn, &mid, &m)?,
            }
        }
        Ok((mid, true))
    })
}

fn defer(conn: &Connection, mid: &str, err: &str) -> Result<()> {
    db::insert_event(conn, "memory.embedding_deferred", Some(&json!({"memory_id": mid, "error": err})), &EventRefs::default())?;
    Ok(())
}

/// User text never reaches FTS5 syntax: tokens are quoted and OR-ed.
pub fn fts_query(text: &str) -> Option<String> {
    static W: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());
    let mut toks: Vec<String> = Vec::new();
    for m in W.find_iter(&text.to_lowercase()) {
        let t = m.as_str();
        if t.chars().count() > 1 && !stop(t) && !toks.iter().any(|x| x == t) {
            toks.push(t.to_string());
        }
    }
    let q = toks.iter().take(16).map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(" OR ");
    (!q.is_empty()).then_some(q)
}

fn long_words(s: &str) -> HashSet<String> {
    static W4: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w{4,}").unwrap());
    W4.find_iter(&s.to_lowercase()).map(|m| m.as_str().to_string()).collect()
}

/// FTS ORs the query tokens, so one shared word retrieves anything. A hit is relevant if the vector search found it, or
/// it shares enough distinctive words (>3 chars; 2, or 1 when the query is tiny) with the query.
pub fn relevant(query: &str, hit: &Value) -> bool {
    if hit["sources"].as_array().is_some_and(|s| s.iter().any(|x| x == "vector")) {
        return true;
    }
    let qt: HashSet<String> = long_words(query).into_iter().filter(|w| !stop(w)).collect();
    let shared = qt.intersection(&long_words(hit["text"].as_str().unwrap_or(""))).count();
    shared >= if qt.len() <= 2 { 1 } else { 2 }
}

fn filters(entity_types: Option<&[&str]>, project_id: Option<&str>) -> (String, Vec<String>) {
    let mut sql = " AND m.superseded_by IS NULL AND (m.ttl_days IS NULL OR julianday('now') - julianday(m.created_at) <= m.ttl_days)".to_string();
    let mut args: Vec<String> = vec![];
    if let Some(t) = entity_types.filter(|t| !t.is_empty()) {
        sql += &format!(" AND m.entity_type IN ({})", vec!["?"; t.len()].join(","));
        args.extend(t.iter().map(|s| s.to_string()));
    }
    match project_id {
        Some(GLOBAL_ONLY) => sql += " AND m.project_id IS NULL",
        Some(p) if !p.is_empty() => {
            sql += " AND (m.project_id = ? OR m.project_id IS NULL)";
            args.push(p.into());
        }
        _ => {}
    }
    (sql, args)
}

/// Reciprocal rank fusion; insertion order is kept (Python dict) because ties are broken by it.
pub fn rrf(rankings: &[&[String]]) -> Vec<(String, f64)> {
    let mut scores: Vec<(String, f64)> = vec![];
    for ranking in rankings {
        for (rank, mid) in ranking.iter().enumerate() {
            let add = 1.0 / (RRF_K + rank as f64 + 1.0);
            match scores.iter_mut().find(|(m, _)| m == mid) {
                Some((_, s)) => *s += add,
                None => scores.push((mid.clone(), 0.0 + add)),
            }
        }
    }
    scores
}

pub struct SearchOpts<'a> {
    pub embedder: Option<&'a dyn Embedder>,
    pub k: usize,
    pub max_chars: usize,
    pub entity_types: Option<&'a [&'a str]>,
    pub project_id: Option<&'a str>,
}

impl Default for SearchOpts<'_> {
    fn default() -> Self {
        SearchOpts { embedder: None, k: 5, max_chars: 1500, entity_types: None, project_id: None }
    }
}

pub fn search(conn: &Connection, query: &str, o: &SearchOpts) -> Result<Recall<Value>> {
    let (wh, args) = filters(o.entity_types, o.project_id);
    let (mut lexical, mut semantic, mut degraded): (Vec<String>, Vec<String>, Vec<String>) = (vec![], vec![], vec![]);
    if let Some(q) = fts_query(query) {
        let sql = format!("SELECT m.memory_id FROM memory_fts JOIN memory_documents m ON m.rowid = memory_fts.rowid \
                           WHERE memory_fts MATCH ? {wh} ORDER BY bm25(memory_fts) LIMIT {CANDIDATES}");
        let mut st = conn.prepare(&sql)?;
        lexical = st.query_map(params_from_iter(std::iter::once(&q).chain(args.iter())), |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    }
    match o.embedder {
        None => degraded.push("vector: no embedding provider configured (FTS5 only)".into()),
        Some(e) => {
            let attempt = || -> Result<std::result::Result<Vec<String>, EmbeddingUnavailable>> {
                let qv = match e.embed(&[query.to_string()]) {
                    Ok(mut v) if !v.is_empty() => v.swap_remove(0),
                    Ok(_) => return Ok(Err(EmbeddingUnavailable("list index out of range".into()))),
                    Err(x) => return Ok(Err(x)),
                };
                let sql = format!("SELECT m.memory_id, e.vector FROM memory_embeddings e JOIN memory_documents m ON m.memory_id=e.memory_id \
                                   WHERE e.model=? AND e.content_hash=m.content_hash {wh}");
                let mut st = conn.prepare(&sql)?;
                let rows: Vec<(String, Vec<u8>)> = st
                    .query_map(params_from_iter(std::iter::once(e.model().to_string()).chain(args.iter().cloned())), |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                // ponytail: brute-force cosine over the promoted corpus; add sqlite-vec when it exceeds ~50k documents
                let mut sims: Vec<(f64, String)> = rows.into_iter().map(|(id, b)| (cosine(&qv, &unpack(&b)), id)).collect();
                sims.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.1.cmp(&a.1)));
                Ok(Ok(sims.into_iter().take(CANDIDATES).filter(|(s, _)| *s > 0.3).map(|(_, id)| id).collect()))
            };
            match attempt()? {
                Ok(v) => semantic = v,
                Err(EmbeddingUnavailable(m)) => degraded.push(format!("vector: unavailable ({}); FTS5 only", prefix(&m, 80))),
            }
        }
    }
    let mut fused = rrf(&[&lexical, &semantic]);
    if fused.is_empty() {
        return Ok(Recall { items: vec![], degraded });
    }
    let sql = format!("SELECT * FROM memory_documents WHERE memory_id IN ({})", vec!["?"; fused.len()].join(","));
    let rows = query_maps(conn, &sql, params_from_iter(fused.iter().map(|(m, _)| m.clone())))?;
    let row_of = |mid: &str| rows.iter().find(|r| r["memory_id"] == mid).expect("fused id has a row");
    let weight = |mid: &str, s: f64| s * (0.5 + 0.5 * row_of(mid)["confidence"].as_f64().unwrap_or(0.0));
    fused.sort_by(|a, b| weight(&b.0, b.1).partial_cmp(&weight(&a.0, a.1)).unwrap_or(std::cmp::Ordering::Equal)); // stable = Python reverse sort
    let (mut out, mut used) = (Vec::<Value>::new(), 0usize);
    for (mid, score) in fused.iter().take(o.k) {
        let r = row_of(mid);
        let text = r["text"].as_str().unwrap_or("");
        let n = text.chars().count();
        if used + n > o.max_chars && !out.is_empty() {
            break;
        }
        used += n;
        let sources: Vec<&str> = [("fts", &lexical), ("vector", &semantic)].iter().filter(|(_, l)| l.contains(mid)).map(|(s, _)| *s).collect();
        out.push(json!({"memory_id": mid, "entity_type": r["entity_type"], "text": text, "entity_id": r["entity_id"],
                        "metadata": db::loads(r["metadata"].as_str())?.unwrap_or(Value::Null),
                        "score": round_to(*score, 5), "sources": sources}));
    }
    if !out.is_empty() {
        db::in_txn(conn, || {
            let sql = format!("UPDATE memory_documents SET uses = uses + 1 WHERE memory_id IN ({})", vec!["?"; out.len()].join(","));
            conn.execute(&sql, params_from_iter(out.iter().map(|o| o["memory_id"].as_str().unwrap_or("").to_string())))?;
            Ok(())
        })?;
    }
    Ok(Recall { items: out, degraded })
}

pub fn lessons_for(conn: &Connection, text: &str, project_id: Option<&str>, embedder: Option<&dyn Embedder>, k: usize, max_chars: usize)
    -> Result<Recall<String>> {
    let types = ["task_signature", "lesson", "failure_summary", "decision_summary", "project_knowledge"];
    let hits = search(conn, text, &SearchOpts { embedder, k, max_chars, entity_types: Some(&types), project_id })?;
    let items = hits.items.iter().filter(|h| relevant(text, h)).map(|h| h["text"].as_str().unwrap_or("").to_string()).collect();
    Ok(Recall { items, degraded: hits.degraded })
}

fn run_context(conn: &Connection, run_id: &str) -> Result<Option<Map<String, Value>>> {
    query_map(conn,
        "SELECT r.*, t.bucket, t.fingerprint, i.raw_request, i.risk, m.project_id FROM runs r \
         JOIN tasks t ON t.task_id=r.task_id JOIN missions m ON m.mission_id=r.mission_id \
         JOIN intents i ON i.intent_id=m.intent_id WHERE r.run_id=?", [run_id])
}

fn opt_str(v: &Value) -> Option<&str> {
    v.as_str()
}

/// Promotion pipeline: candidate -> dedupe -> classify -> verified only -> promote -> index.
pub fn learn_from_run(conn: &Connection, run_id: &str, embedder: Option<&dyn Embedder>) -> Result<Vec<String>> {
    let Some(r) = run_context(conn, run_id)? else { return Ok(vec![]) };
    let verified = query_maps(conn, "SELECT evaluator_type FROM evaluations WHERE run_id=? AND passed=1 AND evaluator_type IN ('deterministic','human')", [run_id])?;
    if !truthy(&r["accepted"]) || verified.is_empty() {
        return Ok(vec![]); // self-report alone never becomes organizational knowledge
    }
    let vtype = py_str(&verified[0]["evaluator_type"]);
    let wr = db::loads(r["worker_return"].as_str())?.filter(truthy).unwrap_or_else(|| json!({}));
    let meta = db::loads(r["metadata"].as_str())?.filter(truthy).unwrap_or_else(|| json!({}));
    let checks = meta.get("checks").filter(|c| truthy(c)).and_then(Value::as_array).map(|a| a.iter().map(py_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
    let evidence = wr.get("EVIDENCE").filter(|e| truthy(e)).and_then(Value::as_array).map(|a| a.iter().take(4).map(py_str).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    let result = wr.get("RESULT").filter(|e| truthy(e)).map(py_str).unwrap_or_default();
    let text = format!("[{}/{}] \"{}\" was accepted from {} (verified by {}{}). Result: {}{}",
        py_str(&r["bucket"]), py_str(&r["risk"]), prefix(&py_str(&r["raw_request"]), 200), py_str(&r["agent_id"]), vtype,
        if checks.is_empty() { String::new() } else { format!(": {checks}") }, prefix(&result, 400),
        if evidence.is_empty() { String::new() } else { format!(" Evidence: {evidence}.") });
    let conf = if vtype == "human" { 0.9 } else { 0.8 };
    let (mid, created) = add_memory(conn, "task_signature", run_id, &text, opt_str(&r["project_id"]), conf, Some(run_id), embedder,
                                    Some(&json!({"agent_id": r["agent_id"], "bucket": r["bucket"]})))?;
    if created {
        db::in_txn(conn, || {
            conn.execute("INSERT INTO lessons(lesson_id, memory_id, scope, source_run_id, created_at) VALUES (?,?,?,?,?)",
                         params![db::new_id("les"), mid, format!("project:{}", py_str(&r["project_id"])), run_id, db::now()])?;
            Ok(())
        })?;
    }
    Ok(vec![mid])
}

pub fn learn_from_failure(conn: &Connection, run_id: &str, embedder: Option<&dyn Embedder>) -> Result<Vec<String>> {
    let Some(r) = run_context(conn, run_id)? else { return Ok(vec![]) };
    if !r["failure_type"].as_str().is_some_and(|f| FAILURES_WORTH_REMEMBERING.contains(&f)) {
        return Ok(vec![]);
    }
    let ev = query_map(conn, "SELECT evidence FROM evaluations WHERE run_id=? ORDER BY created_at DESC LIMIT 1", [run_id])?;
    let e = match &ev {
        Some(m) => db::loads(m["evidence"].as_str())?.unwrap_or(Value::Null),
        None => json!({}),
    };
    let results: Vec<&Value> = e.get("checks").filter(|c| truthy(c)).and_then(|c| c.get("results")).filter(|c| truthy(c)).and_then(Value::as_array)
        .map(|a| a.iter().collect()).unwrap_or_default();
    let mut detail = results.iter().take(2)
        .map(|c| format!("`{}` exit {}: {}", py_str(&c["cmd"]), py_str(&c["exit_code"]), suffix(&py_str(&c["tail"]), 160)))
        .collect::<Vec<_>>().join("; ");
    if detail.is_empty() {
        detail = e.get("error").filter(|x| truthy(x)).map(py_str).unwrap_or_default();
    }
    let text = format!("[{}/{}] \"{}\" failed with {} ({}). {}", py_str(&r["bucket"]), py_str(&r["risk"]),
                       prefix(&py_str(&r["raw_request"]), 200), py_str(&r["agent_id"]), py_str(&r["failure_type"]), prefix(&detail, 400));
    let (mid, _) = add_memory(conn, "failure_summary", run_id, &text, opt_str(&r["project_id"]), 0.7, Some(run_id), embedder,
                              Some(&json!({"agent_id": r["agent_id"]})))?;
    Ok(vec![mid])
}

/// Rebuild vectors from canonical text. Losing the vector index never loses organizational truth.
pub fn reindex(conn: &Connection, embedder: &dyn Embedder, batch: usize) -> Result<usize> {
    let rows = query_maps(conn,
        "SELECT m.memory_id, m.text, m.content_hash FROM memory_documents m \
         LEFT JOIN memory_embeddings e ON e.memory_id=m.memory_id AND e.model=? \
         WHERE e.memory_id IS NULL OR e.content_hash != m.content_hash", [embedder.model()])?;
    for chunk in rows.chunks(batch.max(1)) {
        let texts: Vec<String> = chunk.iter().map(|r| py_str(&r["text"])).collect();
        let vecs = embedder.embed(&texts).map_err(|e| Error::Unavailable(e.0))?;
        db::in_txn(conn, || {
            for (r, vec) in chunk.iter().zip(vecs) {
                store_vector(conn, r["memory_id"].as_str().unwrap_or(""), r["content_hash"].as_str().unwrap_or(""), embedder.model(), &vec)?;
            }
            Ok(())
        })?;
    }
    Ok(rows.len())
}

pub fn store_artifact(conn: &Connection, home: &Path, content: &[u8], run_id: Option<&str>, media_type: &str, summary: Option<&str>) -> Result<String> {
    let sha: String = Sha256::digest(content).iter().map(|b| format!("{b:02x}")).collect();
    let path = home.join("artifacts").join(&sha[..2]).join(&sha);
    if !path.exists() {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, content)?;
    }
    db::in_txn(conn, || {
        conn.execute("INSERT OR IGNORE INTO artifacts(artifact_id, path, size, media_type, run_id, summary, created_at) VALUES (?,?,?,?,?,?,?)",
                     params![sha, path.to_string_lossy(), content.len() as i64, media_type, run_id, summary, db::now()])?;
        Ok(())
    })?;
    Ok(sha)
}

/// FTS and vector health separately, plus the retrieval mode the next search will actually use.
pub fn health(conn: &Connection, embedder: Option<&dyn Embedder>) -> Result<Value> {
    let count = |sql: &str, p: &[&str]| -> Result<i64> { Ok(conn.query_row(sql, params_from_iter(p.iter()), |r| r.get(0))?) };
    let docs = count("SELECT count(*) FROM memory_documents", &[])?;
    let live = count("SELECT count(*) FROM memory_documents WHERE superseded_by IS NULL", &[])?;
    let fts_rows = count("SELECT count(*) FROM memory_fts", &[])?;
    // a broken FTS index is a health finding, not a crash
    let fts_ok = conn.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH '\"health\"' LIMIT 1")
        .and_then(|mut s| s.query_map([], |r| r.get::<_, i64>(0)).map(|rows| rows.count())).is_ok() && fts_rows == docs;
    let mut out = json!({"documents": docs, "live_documents": live, "stale_superseded": docs - live,
                         "fts": {"rows": fts_rows, "status": if fts_ok { "healthy" } else { "inconsistent (rebuild)" }}});
    let Some(e) = embedder else {
        out["vector"] = json!({"status": "not configured"});
        out["mode"] = json!("fts_only: no embedding provider configured");
        out["embedder"] = json!("not configured");
        return Ok(out);
    };
    let embedded = count("SELECT count(*) FROM memory_embeddings e JOIN memory_documents m ON m.memory_id=e.memory_id \
                          WHERE e.model=? AND e.content_hash=m.content_hash", &[e.model()])?;
    let status = match e.embed(&["health".to_string()]) {
        Ok(_) => "healthy".to_string(),
        Err(EmbeddingUnavailable(m)) => format!("unavailable: {}", prefix(&m, 80)),
    };
    out["vector"] = json!({"status": status, "model": e.model(), "embedded": embedded,
                           "coverage": if docs > 0 { json!(round_to(embedded as f64 / docs as f64, 3)) } else { Value::Null }});
    out["embedded"] = json!(embedded);
    out["embedder"] = json!(status);
    out["mode"] = json!(if status == "healthy" { "hybrid (FTS5 + vectors, RRF)".to_string() } else { format!("fts_only: vector {status}") });
    Ok(out)
}

/// Verified outcomes of semantically/lexically similar past tasks: evidence for routing, not context.
pub fn similar_outcomes(conn: &Connection, text: &str, embedder: Option<&dyn Embedder>, project_id: Option<&str>, k: usize) -> Result<Vec<Value>> {
    let types = ["task_signature", "failure_summary"];
    let hits = search(conn, text, &SearchOpts { embedder, k, max_chars: 20_000, entity_types: Some(&types), project_id })?;
    Ok(hits.items.iter()
        .filter_map(|h| {
            let agent = h["metadata"].get("agent_id").filter(|a| truthy(a))?;
            Some(json!({"run_id": h["entity_id"], "agent_id": agent, "success": h["entity_type"] == "task_signature", "score": h["score"]}))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::mem;

    const GROUPS: [&[&str]; 3] = [&["car", "automobile", "vehicle"], &["timeout", "latency", "slow"], &["router", "routing", "dispatch"]];

    struct Fake {
        down: bool,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl Fake {
        fn up() -> Fake { Fake { down: false, calls: Default::default() } }
        fn down() -> Fake { Fake { down: true, calls: Default::default() } }
    }
    impl Embedder for Fake {
        fn model(&self) -> &str { "fake-embed" }
        fn embed(&self, texts: &[String]) -> std::result::Result<Vec<Vec<f64>>, EmbeddingUnavailable> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.down {
                return Err(EmbeddingUnavailable("connection refused".into()));
            }
            Ok(texts.iter().map(|t| {
                let lower = t.to_lowercase().replace('.', " ");
                let words: Vec<&str> = lower.split_whitespace().collect();
                let mut v: Vec<f64> = GROUPS.iter().map(|g| if words.iter().any(|w| g.contains(w)) { 1.0 } else { 0.0 }).collect();
                v.push(0.01);
                v
            }).collect())
        }
    }

    fn add(c: &Connection, ty: &str, id: &str, text: &str, e: Option<&dyn Embedder>) -> (String, bool) {
        add_memory(c, ty, id, text, None, 0.5, None, e, None).unwrap()
    }
    fn sources(h: &Value) -> Vec<String> {
        h["sources"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
    }
    fn s(c: &Connection, q: &str, e: Option<&dyn Embedder>) -> Recall<Value> {
        search(c, q, &SearchOpts { embedder: e, ..Default::default() }).unwrap()
    }

    #[test]
    fn fts_query_sanitized() {
        let c = mem();
        add(&c, "lesson", "x", "pool timeout: \"OperationalError\" (NEAR) in db.connect AND retries", None);
        for q in ["OperationalError: \"pool\" (NEAR) AND OR *", "db.connect()", "-- ; DROP"] {
            s(&c, q, None); // must not raise
        }
        assert_eq!(s(&c, "OperationalError \"pool\"", None).items[0]["entity_type"], "lesson");
        assert_eq!(fts_query("!!! ??"), None);
    }

    #[test]
    fn rrf_merge() {
        let (a, b): (Vec<String>, Vec<String>) = (["a", "b", "c"].map(String::from).to_vec(), ["c", "a"].map(String::from).to_vec());
        let sc = rrf(&[&a, &b]);
        let get = |k: &str| sc.iter().find(|(m, _)| m == k).unwrap().1;
        let best = sc.iter().max_by(|x, y| x.1.partial_cmp(&y.1).unwrap()).unwrap();
        assert_eq!(best.0, "a");
        assert!(get("c") > get("b"));
    }

    #[test]
    fn dedupe_by_hash() {
        let c = mem();
        let (m1, c1) = add(&c, "lesson", "x", "Profile checkout before resizing the pool.", None);
        let (m2, c2) = add(&c, "lesson", "y", "profile  checkout before resizing the POOL.", None);
        assert!(m1 == m2 && c1 && !c2);
    }

    #[test]
    fn rejects_non_embeddable_types() {
        let c = mem();
        assert!(matches!(add_memory(&c, "raw_event_log", "x", "everything", None, 0.5, None, None, None), Err(Error::Value(_))));
    }

    #[test]
    fn semantic_hit_without_lexical_overlap() {
        let c = mem();
        let e = Fake::up();
        add(&c, "lesson", "x", "Car repair needs the torque table.", Some(&e));
        let hits = s(&c, "automobile", Some(&e));
        assert!(!hits.items.is_empty() && sources(&hits.items[0]) == ["vector"] && hits.degraded.is_empty());
    }

    #[test]
    fn vector_down_fts_only() {
        let c = mem();
        add(&c, "lesson", "x", "router dispatch uses Beta priors", Some(&Fake::down()));
        let hits = s(&c, "router priors", Some(&Fake::down()));
        assert_eq!(sources(&hits.items[0]), ["fts"]);
        assert!(hits.degraded[0].contains("unavailable"));
        assert!(s(&c, "router", None).degraded[0].contains("no embedding provider"));
    }

    #[test]
    fn reindex_rebuilds() {
        let c = mem();
        for i in 0..3 {
            add(&c, "lesson", &i.to_string(), &format!("lesson number {i} about latency"), None);
        }
        let e = Fake::up();
        assert_eq!(reindex(&c, &e, 32).unwrap(), 3);
        assert_eq!(reindex(&c, &e, 32).unwrap(), 0);
        c.execute("DELETE FROM memory_embeddings", []).unwrap();
        assert_eq!(reindex(&c, &e, 32).unwrap(), 3);
        assert_eq!(sources(&s(&c, "slow", Some(&e)).items[0]), ["vector"]);
    }

    #[test]
    fn budget_limits_context() {
        let c = mem();
        for i in 0..10 {
            add(&c, "lesson", &i.to_string(), &format!("router lesson {i} {}", "x".repeat(300)), None);
        }
        let hits = search(&c, "router lesson", &SearchOpts { k: 10, max_chars: 700, ..Default::default() }).unwrap();
        assert!((1..=2).contains(&hits.items.len()));
    }

    #[test]
    fn artifact_content_addressed() {
        let c = mem();
        let home = crate::util::TempDir::new("mem-home-").unwrap();
        let a = store_artifact(&c, &home.0, b"big output", None, "text/plain", None).unwrap();
        let b = store_artifact(&c, &home.0, b"big output", None, "text/plain", None).unwrap();
        assert_eq!(a, b);
        let p: String = c.query_row("SELECT path FROM artifacts WHERE artifact_id=?", [&a], |r| r.get(0)).unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), "big output");
    }

    #[test]
    fn vectors_round_trip_as_f32_and_health_reports_mode() {
        let c = mem();
        assert_eq!(unpack(&pack(&[0.5, -2.0, 0.25])), [0.5, -2.0, 0.25]);
        let h = health(&c, None).unwrap();
        assert_eq!(h["mode"], "fts_only: no embedding provider configured");
        add(&c, "lesson", "x", "latency lesson", None);
        let e = Fake::up();
        let h = health(&c, Some(&e)).unwrap();
        assert_eq!((h["vector"]["status"].as_str(), h["vector"]["coverage"].as_f64()), (Some("healthy"), Some(0.0)));
        assert_eq!(h["fts"]["status"], "healthy");
        assert_eq!(health(&c, Some(&Fake::down())).unwrap()["mode"], "fts_only: vector unavailable: connection refused");
    }

    #[test]
    fn lessons_for_filters_irrelevant_hits_and_similar_outcomes_need_agent() {
        let c = mem();
        add_memory(&c, "task_signature", "run1", "explain the routing in app.py", None, 0.8, None, None, Some(&json!({"agent_id": "claude:a"}))).unwrap();
        add(&c, "lesson", "l", "completely unrelated gardening advice about routing", None);
        let l = lessons_for(&c, "explain the routing in app.py please", None, None, 3, 1200).unwrap();
        assert!(l.items.iter().any(|t| t.contains("explain the routing")));
        let sim = similar_outcomes(&c, "explain the routing in app.py", None, None, 5).unwrap();
        assert_eq!(sim.len(), 1);
        assert_eq!((sim[0]["run_id"].as_str(), sim[0]["agent_id"].as_str(), sim[0]["success"].as_bool()), (Some("run1"), Some("claude:a"), Some(true)));
    }

    #[test]
    fn memory_search_project_filter() {
        let c = mem();
        for (id, path) in [("p1", "/a"), ("p2", "/b")] {
            c.execute("INSERT INTO projects(project_id, path, name, created_at, updated_at) VALUES (?,?,?,?,?)", params![id, path, id, db::now(), db::now()]).unwrap();
        }
        add_memory(&c, "lesson", "1", "zebra stripes alpha", Some("p1"), 0.5, None, None, None).unwrap();
        add_memory(&c, "lesson", "2", "zebra stripes beta", Some("p2"), 0.5, None, None, None).unwrap();
        let texts = |project: Option<&str>| -> std::collections::BTreeSet<String> {
            let r = search(&c, "zebra", &SearchOpts { project_id: project, ..Default::default() }).unwrap();
            r.items.iter().map(|i| i["text"].as_str().unwrap().to_string()).collect()
        };
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(texts(None), set(&["zebra stripes alpha", "zebra stripes beta"]));
        assert_eq!(texts(Some("p1")), set(&["zebra stripes alpha"]));
        assert_eq!(texts(Some("nope")), set(&[]));
    }
}
