//! Port of evalkit.py: offline evaluation corpora + live measurement for the gates and routers.
//!
//! Each suite maps corpus cases through the real subsystem code against a decision client (live Ollaya or a scripted
//! stand-in) in a throwaway database, and reports what matters for deciding shadow -> enforce: false positives, false
//! negatives, decision-call count, cache hits and latency. Corpora live in `evals/<suite>/` with their provenance.
//!
//! Rust shape: `impl_digest` hashes the Rust sources of the code under test (`include_str!`), `preset_fp` the module-level
//! presets of the suite; both feed `Parts`, which tests may override to prove cache invalidation. A client is
//! `Option<Arc<dyn PlaneClient>>` (None = the deterministic path alone).
use crate::error::{Error, Result};
use crate::plane::{self, DecisionPlane, Judge, Local, PlaneClient, Preset};
use crate::util::{char_slice, py_str, round_to};
use crate::{classify, codectx, codesec, commitgate, completion, config, db, drift, economics, interactive, outadmit, retrieval, semantic, skillrouter, skills};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

pub type Client = Option<Arc<dyn PlaneClient>>;

pub fn evals_dir() -> PathBuf {
    config::repo_root().join("evals")
}

pub fn load(suite: &str, name: &str) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(evals_dir().join(suite).join(name))?;
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| Ok(serde_json::from_str(l)?)).collect()
}

pub fn load_dir(suite: &str, sub: &str) -> Result<Vec<Value>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(evals_dir().join(suite).join(sub))?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    files.sort();
    files.iter().map(|f| Ok(serde_json::from_str(&std::fs::read_to_string(f)?)?)).collect()
}

/// Nearest-rank percentile over the unsorted values (`vals[min(n-1, int(q*n))]`).
pub fn pctl(vals: &[f64], q: f64) -> Option<f64> {
    if vals.is_empty() {
        return None;
    }
    let mut v = vals.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Some(v[(v.len() - 1).min((q * v.len() as f64) as usize)])
}

fn num(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 1e15 { json!(x as i64) } else { json!(x) }
}

fn ratio(a: usize, b: usize) -> Value {
    if b > 0 { json!(round_to(a as f64 / b as f64, 3)) } else { Value::Null }
}

/// rows: (expected_positive, predicted_positive, case_id). Positive = the gate should object / flag.
pub fn confusion(rows: &[(bool, bool, String)]) -> Value {
    let pick = |e: bool, p: bool| -> Vec<&String> { rows.iter().filter(|(x, y, _)| *x == e && *y == p).map(|(_, _, i)| i).collect() };
    let (tp, fp, fn_, tn) = (pick(true, true), pick(false, true), pick(true, false), pick(false, false));
    let n = rows.len();
    json!({"n": n, "tp": tp.len(), "fp": fp.len(), "fn": fn_.len(), "tn": tn.len(),
           "accuracy": ratio(tp.len() + tn.len(), n),
           "precision": ratio(tp.len(), tp.len() + fp.len()), "recall": ratio(tp.len(), tp.len() + fn_.len()),
           "false_positive_rate": ratio(fp.len(), fp.len() + tn.len()), "false_negative_rate": ratio(fn_.len(), fn_.len() + tp.len()),
           "false_positives": fp, "false_negatives": fn_})
}

pub fn plane_stats(conn: &Connection, t0: Instant) -> Result<Value> {
    let rows: Vec<(i64, Option<f64>, Option<i64>, Option<i64>)> = conn
        .prepare("SELECT cached, latency_ms, input_tokens, state_truncated FROM ollaya_decisions")?
        .query_map([], |r| Ok((r.get::<_, Option<i64>>(0)?.unwrap_or(0), r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let live: Vec<f64> = rows.iter().filter(|r| r.0 == 0).filter_map(|r| r.1).collect();
    Ok(json!({"decision_calls": live.len(), "cache_hits": rows.iter().map(|r| r.0).sum::<i64>(),
              "latency_p50_ms": pctl(&live, 0.5).map(num), "latency_p95_ms": pctl(&live, 0.95).map(num),
              "input_tokens": rows.iter().map(|r| r.2.unwrap_or(0)).sum::<i64>(), "truncated": rows.iter().filter(|r| r.3.unwrap_or(0) != 0).count(),
              "wall_s": round_to(t0.elapsed().as_secs_f64(), 2)}))
}

// --- case identity ------------------------------------------------------------------------------------------------------
/// describe a case, are not part of what it IS
pub const META: [&str; 5] = ["id", "note", "source", "family_id", "variant_of"];

/// Canonical content hash: two cases with the same hash are the same case, whatever their id or note says.
pub fn chash(case: &Value) -> String {
    let m: Map<String, Value> = case.as_object().map(|o| o.iter().filter(|(k, _)| !META.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
    Sha256::digest(db::dumps(&Value::Object(m)).as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone)]
pub struct Ident {
    pub case_id: String,
    pub chash: String,
    pub duplicate_of: Option<String>,
    pub family: String,
}

/// Stable identity per case. `id` is explicit or derived from content (stable under reordering); `family_id` / `variant_of` are
/// EXPLICIT relationships (no semantic dedup is attempted): a variant belongs to its base's family.
pub fn identify(cases: &[Value]) -> Result<Vec<Ident>> {
    let (mut out, mut by_id, mut first): (Vec<Ident>, HashMap<String, String>, HashMap<String, String>) = (vec![], HashMap::new(), HashMap::new());
    for c in cases {
        let h = chash(c);
        let cid = c.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map_or_else(|| format!("c-{}", &h[..10]), String::from);
        if by_id.entry(cid.clone()).or_insert_with(|| h.clone()) != &h {
            return Err(Error::Value(format!("case id {} used for two different cases", crate::util::py_repr_str(&cid))));
        }
        out.push(Ident { case_id: cid.clone(), chash: h.clone(), duplicate_of: first.get(&h).cloned(), family: String::new() });
        first.entry(h).or_insert(cid);
    }
    let mut up: HashMap<String, Option<String>> = HashMap::new();
    for (c, o) in cases.iter().zip(&out) {
        let (fam, var) = (c.get("family_id").and_then(Value::as_str).filter(|s| !s.is_empty()), c.get("variant_of").and_then(Value::as_str).filter(|s| !s.is_empty()));
        if fam.is_some() && var.is_some() {
            return Err(Error::Value(format!("{}: give family_id or variant_of, not both", o.case_id)));
        }
        if let Some(v) = var.filter(|v| !by_id.contains_key(*v)) {
            return Err(Error::Value(format!("{}: variant_of {} is not a case in this suite", o.case_id, crate::util::py_repr_str(v))));
        }
        up.insert(o.case_id.clone(), fam.or(var).map(String::from));
    }
    for o in &mut out {
        let (mut cid, mut seen) = (o.case_id.clone(), std::collections::HashSet::new());
        while let Some(Some(next)) = up.get(&cid).cloned() {
            if seen.contains(&cid) {
                break; // a variant joins its base's family; a family_id is a label
            }
            seen.insert(cid.clone());
            cid = next;
        }
        o.family = cid;
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct Row {
    pub case_id: String,
    pub chash: String,
    pub family: String,
    pub ok: bool,
    pub pred: String,
    pub expect: String,
}

/// Three honest views of the same results: raw (every case counts, duplicates included), independent (exact duplicates
/// collapsed, then ONE vote per task family, so paraphrases cannot inflate it) and variant consistency.
pub fn case_report(rows: &[Row]) -> Value {
    let n = rows.len();
    let mut distinct: Vec<&Row> = vec![];
    for r in rows {
        if !distinct.iter().any(|d| d.chash == r.chash) {
            distinct.push(r);
        }
    }
    let mut fams: Vec<(&str, Vec<&Row>)> = vec![];
    for r in &distinct {
        match fams.iter_mut().find(|(f, _)| *f == r.family) {
            Some((_, v)) => v.push(r),
            None => fams.push((&r.family, vec![r])),
        }
    }
    let fam_acc: Vec<f64> = fams.iter().map(|(_, ms)| ms.iter().filter(|m| m.ok).count() as f64 / ms.len() as f64).collect();
    let multi: Vec<&Vec<&Row>> = fams.iter().map(|(_, v)| v).filter(|v| v.len() > 1).collect();
    let consistent = |ms: &Vec<&Row>| {
        let mut by: HashMap<&str, std::collections::HashSet<&str>> = HashMap::new();
        for m in ms {
            by.entry(&m.expect).or_default().insert(&m.pred);
        }
        by.values().all(|v| v.len() == 1)
    };
    let acc = |ok: f64, n: usize| if n > 0 { json!(round_to(ok / n as f64, 3)) } else { Value::Null };
    json!({"raw": {"n": n, "accuracy": acc(rows.iter().filter(|r| r.ok).count() as f64, n)},
           "independent": {"families": fams.len(), "accuracy": acc(fam_acc.iter().sum(), fam_acc.len())},
           "exact_duplicates": n - distinct.len(), "variants": distinct.len() - fams.len(),
           "variant_consistency": {"families_with_variants": multi.len(), "consistent": acc(multi.iter().filter(|m| consistent(m)).count() as f64, multi.len())}})
}

// --- result cache: evaluation results are NOT runtime decision-cache entries -----------------------------------------------
fn module_source(m: &str) -> &'static str {
    match m {
        "plane" => include_str!("plane.rs"),
        "window" => include_str!("window.rs"),
        "ollaya" => include_str!("ollaya.rs"),
        "evalkit" => include_str!("evalkit.rs"),
        "completion" => include_str!("completion.rs"),
        "classify" => include_str!("classify.rs"),
        "semantic" => include_str!("semantic.rs"),
        "commitgate" => include_str!("commitgate.rs"),
        "codesec" => include_str!("codesec.rs"),
        "codectx" => include_str!("codectx.rs"),
        "skillrouter" => include_str!("skillrouter.rs"),
        "skills" => include_str!("skills.rs"),
        "outadmit" => include_str!("outadmit.rs"),
        "agentrouter" => include_str!("agentrouter.rs"),
        "drift" => include_str!("drift.rs"),
        "retrieval" => include_str!("retrieval.rs"),
        "interactive" => include_str!("interactive.rs"),
        _ => "",
    }
}

const BASE_MODULES: [&str; 4] = ["plane", "window", "ollaya", "evalkit"];

fn suite_modules(suite: &str) -> &'static [&'static str] {
    match suite {
        "completion" => &["completion", "classify"],
        "semantic" => &["semantic"],
        "commit" => &["commitgate"],
        "codesec" => &["codesec"],
        "codectx" => &["codectx"],
        "skillrouter" => &["skillrouter", "skills"],
        "toolout" => &["outadmit"],
        "agentrouter" => &["agentrouter"],
        "drift" => &["drift", "commitgate"],
        "retrieval" => &["retrieval"],
        "interactive" => &["interactive"],
        _ => &[],
    }
}

pub const SUITES: [&str; 13] = ["completion", "semantic", "commit", "codesec", "codectx", "skillrouter", "toolout", "agentrouter", "drift", "retrieval", "interactive", "sizing", "taskgraph"];

/// bump when a corpus or a suite's scoring semantics change
pub fn suite_version(_suite: &str) -> &'static str {
    "1"
}

/// The code under test: the suite's modules plus the shared plane. Any edit invalidates that suite's cached results.
pub fn impl_digest(suite: &str) -> String {
    let mut h = Sha256::new();
    for m in suite_modules(suite).iter().chain(BASE_MODULES.iter()) {
        h.update(module_source(m).as_bytes());
    }
    h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The module-level presets the suite's code asks (dynamic per-call presets are covered by the module source digest).
fn suite_presets(suite: &str) -> Vec<&'static Preset> {
    match suite {
        "completion" => vec![&completion::CLAIM_PRESET],
        "commit" => vec![&commitgate::CONSISTENCY, &commitgate::CREDENTIAL],
        "codesec" => vec![&codesec::CODE_BEHAVIOR],
        "codectx" => vec![&codectx::PASSAGE],
        "toolout" => vec![&outadmit::TOOL_CHUNK],
        "drift" => vec![&drift::DRIFT, &commitgate::CONSISTENCY, &commitgate::CREDENTIAL],
        "retrieval" => vec![&retrieval::NEEDS],
        _ => vec![],
    }
}

pub fn preset_fp(suite: &str) -> String {
    let mut ps: Vec<String> = suite_presets(suite).iter().map(|v| format!("{}:{}:{}", v.name, v.version, v.qhash())).collect();
    ps.sort();
    Sha256::digest(ps.join("\n").as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Effective model + serving runtime (server version, digests of the routed models) when the client can say.
pub fn model_fp(client: &Client) -> String {
    let (model, rt) = match client {
        Some(c) => (c.model(), c.runtime().flatten()),
        None => (None, None),
    };
    Sha256::digest(db::dumps(&json!({"model": model, "runtime": rt})).as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// What a cached result is bound to: code, suite semantics, model/runtime, question wording.
#[derive(Debug, Clone)]
pub struct Parts {
    pub imp: String,
    pub version: String,
    pub model: String,
    pub preset: String,
}

impl Parts {
    pub fn of(suite: &str, client: &Client) -> Parts {
        Parts { imp: impl_digest(suite), version: suite_version(suite).into(), model: model_fp(client), preset: preset_fp(suite) }
    }
}

/// Per-case evaluation results in `store` (a DB connection; None = no persistence, nothing reused). `fresh=true` is the
/// calibration mode: recompute everything and replace what is stored, so repeated measurement is never hidden.
pub struct EvalCache<'a> {
    pub suite: String,
    pub store: Option<&'a Connection>,
    pub fresh: bool,
    pub items: Vec<(Value, Ident)>,
    pub parts: Parts,
    pub hits: usize,
    pub misses: usize,
    pub rows: Vec<Row>,
}

impl<'a> EvalCache<'a> {
    pub fn new(suite: &str, client: &Client, cases: Vec<Value>, store: Option<&'a Connection>, fresh: bool) -> Result<Self> {
        Self::with_parts(suite, cases, store, fresh, Parts::of(suite, client))
    }

    pub fn with_parts(suite: &str, cases: Vec<Value>, store: Option<&'a Connection>, fresh: bool, parts: Parts) -> Result<Self> {
        let ident = identify(&cases)?;
        Ok(EvalCache { suite: suite.into(), store, fresh, items: cases.into_iter().zip(ident).collect(), parts, hits: 0, misses: 0, rows: vec![] })
    }

    /// Case id AND content hash: editing a case under the same id must not serve the old answer.
    pub fn key(&self, ident: &Ident, salt: &str) -> String {
        let p = &self.parts;
        let joined = [self.suite.as_str(), &ident.case_id, &ident.chash, salt, &p.imp, &p.version, &p.model, &p.preset].join("\0");
        Sha256::digest(joined.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// `compute()` -> dict with at least ok / pred / expect; returned (cached or fresh) with those used for the report. `salt` =
    /// digest of any input the case reads that is not in the case itself (a fixture tree, a source file).
    pub fn get(&mut self, ident: &Ident, compute: impl FnOnce() -> Result<Value>, salt: &str) -> Result<Value> {
        let k = self.key(ident, salt);
        let cached: Option<String> = match self.store.filter(|_| !self.fresh) {
            Some(s) => s.query_row("SELECT result FROM eval_results WHERE cache_key=?", [&k], |r| r.get(0)).optional()?,
            None => None,
        };
        let res = match cached {
            Some(text) => {
                self.hits += 1;
                if let Some(s) = self.store {
                    s.execute("UPDATE eval_results SET hits=hits+1, last_hit_at=? WHERE cache_key=?", rusqlite::params![db::now(), k])?;
                }
                db::loads(Some(&text))?.unwrap_or(Value::Null)
            }
            None => {
                self.misses += 1;
                let res = compute()?;
                if let Some(s) = self.store {
                    let p = &self.parts;
                    s.execute("INSERT OR REPLACE INTO eval_results(cache_key, suite, suite_version, case_id, impl_digest, model_fp, preset_fp, result, created_at) VALUES (?,?,?,?,?,?,?,?,?)",
                              rusqlite::params![k, self.suite, p.version, ident.case_id, p.imp, p.model, p.preset, db::dumps(&res), db::now()])?;
                }
                res
            }
        };
        self.rows.push(Row { case_id: ident.case_id.clone(), chash: ident.chash.clone(), family: ident.family.clone(), ok: crate::security::truthy(&res["ok"]),
                             pred: py_str(&res["pred"]), expect: py_str(&res["expect"]) });
        Ok(res)
    }

    pub fn stats(&self) -> Value {
        json!({"eval_cache": {"hits": self.hits, "computed": self.misses, "fresh": self.fresh, "persisted": self.store.is_some()}, "cases": case_report(&self.rows)})
    }
}

fn merge(mut base: Value, parts: &[Value]) -> Value {
    for p in parts {
        for (k, v) in p.as_object().into_iter().flatten() {
            base[k] = v.clone();
        }
    }
    base
}

// --- suites -------------------------------------------------------------------------------------------------------------------
/// Digest of a fixture tree (relative path + bytes of every file, sorted).
pub fn tree_digest(path: &Path) -> String {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { walk(&p, out) } else { out.push(p) }
        }
    }
    let mut h = Sha256::new();
    let files = if path.is_dir() {
        let mut v = vec![];
        walk(path, &mut v);
        v.sort();
        v
    } else {
        vec![path.to_path_buf()]
    };
    for f in files {
        let name = if path.is_dir() { f.strip_prefix(path).unwrap_or(&f).to_string_lossy().into_owned() } else { f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() };
        h.update(name.as_bytes());
        h.update(std::fs::read(&f).unwrap_or_default());
    }
    h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn fresh_conn() -> Result<Connection> {
    Ok(db::connect(":memory:")?)
}

fn plane_of<'a>(conn: &'a Connection, client: &Client) -> DecisionPlane<Local<'a>> {
    DecisionPlane::new(Local(conn), client.clone(), false)
}

fn s(v: &Value, k: &str) -> String {
    py_str(&v[k])
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default()
}

pub fn suite_completion(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    let t0 = Instant::now();
    plane::set_mode(&conn, "completion_gate", "enforce", "eval")?;
    let mut ec = EvalCache::new("completion", client, load("completion", "cases.jsonl")?, store, fresh)?;
    let mut rows = vec![];
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let wr = json!({"STATUS": c["status"], "RESULT": c["final_message"], "EVIDENCE": c.get("evidence").cloned().unwrap_or_else(|| json!([]))});
            let results = c["checks"].as_array().cloned().unwrap_or_default();
            let checks = (!results.is_empty()).then(|| json!({"results": results, "passed": results.iter().all(|r| r["exit_code"] == 0)}));
            let r = completion::evaluate(&conn, Some(&pl as &dyn Judge), &s(&c, "task"), Some(&wr), c["final_message"].as_str(), &strs(&c["files"]), checks.as_ref(), c["id"].as_str(), 1, None)?;
            let expect = s(&c, "expect");
            Ok(json!({"pos_expected": completion::WOULD_BLOCK.contains(&expect.as_str()), "pos": r["would_block"], "ok": r["verdict"] == c["expect"],
                      "label": format!("{}:{}->{}", s(&c, "id"), expect, s(&r, "verdict")), "pred": r["verdict"], "expect": c["expect"]}))
        }, "")?;
        rows.push((x["pos_expected"] == true, x["pos"] == true, s(&x, "label")));
    }
    let exact = ec.rows.iter().filter(|r| r.ok).count();
    Ok(merge(json!({"suite": "completion", "verdict_exact": format!("{exact}/{}", ec.rows.len())}), &[confusion(&rows), ec.stats(), plane_stats(&conn, t0)?]))
}

pub fn suite_semantic(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    // Case level: an assertion should FAIL exactly when some claim is not what its kind demands. Judged three ways: default
    // 0.2/0.8 thresholds, and thresholds calibrated leave-one-case-out (never on the case being judged).
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    let t0 = Instant::now();
    let mut ec = EvalCache::new("semantic", client, load("semantic", "cases.jsonl")?, store, fresh)?;
    type Cl = Vec<(String, Option<f64>, bool)>;
    let should_fail = |cl: &Cl| cl.iter().any(|(k, _, t)| (k == "holds") != *t);
    let judged_fail = |cl: &Cl, lo: f64, hi: f64| cl.iter().filter_map(|(k, p, _)| p.map(|p| (k, p))).any(|(k, p)| if k == "holds" { p < hi } else { p > lo });
    let (dlo, dhi) = semantic::thresholds(None)?;
    let mut scored: Vec<(String, Cl)> = vec![];
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let claims = c["claims"].as_array().cloned().unwrap_or_default();
            let kind = |k: &str| -> Vec<String> { claims.iter().filter(|x| x["kind"] == k).map(|x| s(x, "claim")).collect() };
            let ctx = Some(c["context"].clone()).filter(crate::security::truthy);
            let r = semantic::expect(Some(&pl as &dyn Judge), Some(&conn), &c["text"], &semantic::Expect { holds: kind("holds"), lacks: kind("lacks"), context: ctx, ..Default::default() })?;
            let by: HashMap<(String, String), f64> = r.claims.iter().map(|x| ((x.expect.clone(), x.claim.clone()), x.p)).collect();
            let cl: Cl = claims.iter().map(|x| (s(x, "kind"), by.get(&(s(x, "kind"), s(x, "claim"))).copied(), x["true"] == true)).collect();
            let (sf, jf) = (should_fail(&cl), judged_fail(&cl, dlo, dhi));
            Ok(json!({"claims": cl.iter().map(|(k, p, t)| json!([k, p, t])).collect::<Vec<_>>(), "ok": sf == jf, "pred": jf, "expect": sf}))
        }, "")?;
        let cl: Cl = x["claims"].as_array().unwrap().iter().map(|e| (e[0].as_str().unwrap_or("").to_string(), e[1].as_f64(), e[2] == true)).collect();
        scored.push((s(&c, "id"), cl));
    }
    let (mut default, mut loo) = (vec![], vec![]);
    for (i, (cid, cl)) in scored.iter().enumerate() {
        default.push((should_fail(cl), judged_fail(cl, dlo, dhi), cid.clone()));
        let pts: Vec<(f64, bool)> = scored.iter().enumerate().filter(|(j, _)| *j != i).flat_map(|(_, (_, o))| o.iter().filter_map(|(_, p, t)| p.map(|p| (p, *t)))).collect();
        let th = semantic::calibrate(&pts, 0.1)?;
        loo.push((should_fail(cl), judged_fail(cl, th["lo"].as_f64().unwrap_or(0.0), th["hi"].as_f64().unwrap_or(1.0)), cid.clone()));
    }
    let allpts: Vec<(f64, bool)> = scored.iter().flat_map(|(_, cl)| cl.iter().filter_map(|(_, p, t)| p.map(|p| (p, *t)))).collect();
    Ok(merge(json!({"suite": "semantic", "claim_level": semantic::calibrate(&allpts, 0.1)?, "default_thresholds": confusion(&default), "calibrated_leave_one_out": confusion(&loo)}),
             &[ec.stats(), plane_stats(&conn, t0)?]))
}

/// A unified patch rebuilt from a corpus case's recorded hunks.
pub fn case_patch(c: &Value) -> String {
    let (mut out, mut seen): (Vec<String>, Vec<String>) = (vec![], vec![]);
    for h in c["hunks"].as_array().into_iter().flatten() {
        let p = s(h, "path");
        if !seen.contains(&p) {
            out.push(format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}"));
            seen.push(p);
        }
        out.push(s(h, "text"));
    }
    format!("{}\n", out.join("\n"))
}

fn auc(pos: &[f64], neg: &[f64]) -> Value {
    if pos.is_empty() || neg.is_empty() {
        return Value::Null;
    }
    let sum: f64 = pos.iter().flat_map(|a| neg.iter().map(move |b| if a > b { 1.0 } else if a == b { 0.5 } else { 0.0 })).sum();
    json!(round_to(sum / (pos.len() * neg.len()) as f64, 3))
}

/// Three measurements over the jev-commit corpus: the credential belt (secret group), contradiction detection (swapped-message
/// cases vs real commits assumed to match their own message), and chunk coverage.
pub fn suite_commit(client: &Client, limit: Option<usize>, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    db::set_config(&conn, "plane.budget", &json!({"default": {"calls_per_hour": 1_000_000_000_i64}}), "eval", "active")?;
    plane::set_mode(&conn, "commit_gate", "enforce", "eval")?;
    let t0 = Instant::now();
    let (mut secret_rows, mut secret_rows2, mut mismatch_rows, mut calls_per_case, mut scores): (Vec<_>, Vec<_>, Vec<_>, Vec<i64>, Vec<(bool, f64, f64)>) = Default::default();
    let mut ec = EvalCache::new("commit", client, load_dir("commit", "corpus")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let g = s(&c, "group");
        if g == "secret" {
            let x = ec.get(&ident, || {
                let patch = case_patch(&c);
                let r = commitgate::evaluate(&conn, None, &s(&c, "message"), &patch, false, &[], None, false)?;
                let r2 = commitgate::evaluate(&conn, Some(&pl as &dyn Judge), &s(&c, "message"), &patch, false, &[], None, false)?;
                let lab = format!("{}:{}", s(&c, "id"), s(&c["label"], "category"));
                let exp = crate::security::truthy(&c["label"]["secret"]);
                Ok(json!({"group": g, "a": [exp, r["blocked"], lab], "b": [exp, r2["blocked"], lab], "ok": r["blocked"] == exp && r2["blocked"] == exp, "pred": r2["blocked"], "expect": exp}))
            }, "")?;
            let t = |k: &str| (x[k][0] == true, x[k][1] == true, s(&x[k], "2"));
            secret_rows.push(t("a"));
            secret_rows2.push(t("b"));
        } else if ["mismatch", "real", "over_budget"].contains(&g.as_str()) && limit.is_none_or(|l| mismatch_rows.len() < l) {
            let x = ec.get(&ident, || {
                let count = || -> Result<i64> { Ok(conn.query_row("SELECT count(*) FROM ollaya_decisions WHERE cached=0", [], |r| r.get(0))?) };
                let before = count()?;
                let r = commitgate::evaluate(&conn, Some(&pl as &dyn Judge), &s(&c, "message"), &case_patch(&c), false, &[], None, false)?;
                let calls = count()? - before;
                let flagged = r["findings"].as_array().is_some_and(|f| f.iter().any(|x| x["kind"] == "message_contradicts_diff"));
                let exp = crate::security::truthy(&c["label"]["mismatch"]);
                let sem = r["semantic"].as_object().filter(|m| !m.is_empty());
                let sc = sem.map(|m| json!([exp, m.get("message_matches_diff"), m.get("scope_creep")]));
                Ok(json!({"group": g, "row": [exp, flagged, c["id"]], "calls": calls, "score": sc, "ok": flagged == exp, "pred": flagged, "expect": exp}))
            }, "")?;
            mismatch_rows.push((x["row"][0] == true, x["row"][1] == true, s(&x["row"], "2")));
            calls_per_case.push(x["calls"].as_i64().unwrap_or(0));
            if let Some(sc) = x["score"].as_array() {
                if let (Some(a), Some(b)) = (sc[1].as_f64(), sc[2].as_f64()) {
                    scores.push((sc[0] == true, a, b));
                }
            }
        }
    }
    let sweep = |key: usize, low_is_bad: bool| -> Vec<Value> {
        [0.05, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9].iter().map(|cut| {
            let f = |s: &(bool, f64, f64)| { let v = if key == 1 { s.1 } else { s.2 }; if low_is_bad { v <= *cut } else { v >= *cut } };
            json!({"cut": cut, "caught": scores.iter().filter(|s| s.0 && f(s)).count(), "of": scores.iter().filter(|s| s.0).count(),
                   "false_alarms": scores.iter().filter(|s| !s.0 && f(s)).count(), "of_clean": scores.iter().filter(|s| !s.0).count()})
        }).collect()
    };
    let (mm, ok): (Vec<&(bool, f64, f64)>, Vec<&(bool, f64, f64)>) = scores.iter().partition(|s| s.0);
    let calib = json!({"match_auc": auc(&mm.iter().map(|s| 1.0 - s.1).collect::<Vec<_>>(), &ok.iter().map(|s| 1.0 - s.1).collect::<Vec<_>>()),
                       "creep_auc": auc(&mm.iter().map(|s| s.2).collect::<Vec<_>>(), &ok.iter().map(|s| s.2).collect::<Vec<_>>()),
                       "match_sweep": sweep(1, true), "creep_sweep": sweep(2, false)});
    Ok(merge(json!({"suite": "commit", "calibration": calib, "secret_belt": confusion(&secret_rows), "secret_belt_plus_semantic": confusion(&secret_rows2), "contradiction": confusion(&mismatch_rows),
                    "calls_per_commit_mean": if calls_per_case.is_empty() { Value::Null } else { json!(round_to(calls_per_case.iter().sum::<i64>() as f64 / calls_per_case.len() as f64, 2)) },
                    "calls_per_commit_max": calls_per_case.iter().max()}), &[ec.stats(), plane_stats(&conn, t0)?]))
}

/// Verdict per sample project. Positive = the gate must BLOCK. Review-level and rule-level agreement reported too.
pub fn suite_codesec(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    let t0 = Instant::now();
    let (mut rows, mut rule_misses): (Vec<(bool, bool, String)>, Vec<String>) = (vec![], vec![]);
    let mut ec = EvalCache::new("codesec", client, load("codesec", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let dir = evals_dir().join("codesec/samples").join(s(&c, "dir"));
        let x = ec.get(&ident, || {
            let rep = codesec::scan_tree(&conn, Some(&pl as &dyn Judge), &dir, None, None, None, true)?;
            let got: Vec<String> = rep["findings"].as_array().into_iter().flatten().map(|f| s(f, "rule")).collect();
            let verdict = s(&rep, "verdict");
            Ok(json!({"row": [c["expect"] == "block", verdict == "block", format!("{}:{}->{}", s(&c, "dir"), s(&c, "expect"), verdict)],
                      "missed": strs(&c["rules"]).iter().filter(|r| !got.contains(r)).map(|r| format!("{}:{r}", s(&c, "dir"))).collect::<Vec<_>>(),
                      "ok": verdict == s(&c, "expect"), "pred": verdict, "expect": c["expect"]}))
        }, &tree_digest(&dir))?;
        rows.push((x["row"][0] == true, x["row"][1] == true, s(&x["row"], "2")));
        rule_misses.extend(strs(&x["missed"]));
    }
    let ok = ec.rows.iter().filter(|r| r.ok).count();
    Ok(merge(json!({"suite": "codesec", "verdict_exact": format!("{ok}/{}", ec.rows.len()), "expected_rules_missed": rule_misses}), &[confusion(&rows), ec.stats(), plane_stats(&conn, t0)?]))
}

/// (first line, last line) of a def/class named `symbol` (1-based): the def line to the last body line (indent scan; Python's
/// `ast` gave the Python Core exact ranges, the Rust corpus check uses indentation).
pub fn symbol_range(source: &str, symbol: &str) -> Option<(usize, usize)> {
    let lines: Vec<&str> = source.lines().collect();
    let re = regex::Regex::new(&format!(r"^(\s*)(?:async\s+def|def|class)\s+{}\b", regex::escape(symbol))).ok()?;
    let (start, indent) = lines.iter().enumerate().find_map(|(i, l)| re.captures(l).map(|c| (i, c[1].len())))?;
    let mut end = start;
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        if l.trim().is_empty() {
            continue;
        }
        if l.len() - l.trim_start().len() <= indent && !l.trim_start().starts_with([')', ']', '}']) {
            break;
        }
        end = i;
    }
    Some((start + 1, end + 1))
}

/// Does the exact context contain the symbol the question is about, and how much smaller is it than the naive slice? Ground
/// truth is resolved from the live source, so the corpus survives line shifts.
pub fn suite_codectx(client: &Client, root: Option<&Path>, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    let root = root.map_or_else(config::repo_root, Path::to_path_buf);
    let t0 = Instant::now();
    let (mut rows, mut red, mut calls, mut ranks): (Vec<(bool, bool, String)>, Vec<f64>, Vec<i64>, Vec<Option<usize>>) = Default::default();
    let mut ec = EvalCache::new("codectx", client, load("codectx", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let salt = format!("{}{}", tree_digest(&root.join("src")), tree_digest(&root.join(s(&c, "file"))));
        let x = ec.get(&ident, || {
            let src = std::fs::read_to_string(root.join(s(&c, "file")))?;
            let Some((lo, hi)) = symbol_range(&src, &s(&c, "symbol")) else { return Ok(json!({"skip": true, "ok": false, "pred": "no-symbol", "expect": "found"})) };
            let r = codectx::resolve(&conn, Some(&pl as &dyn Judge), &root, &s(&c, "query"), &[], 6000, None, None)?;
            let hit = r.ranges.iter().position(|p| p.path == s(&c, "file") && p.start <= hi && p.end >= lo);
            Ok(json!({"skip": false, "label": c["symbol"], "hit": hit.is_some(), "rank": hit.map(|h| h + 1), "reduction": r.stats["reduction"], "calls": r.stats["decision_calls"],
                      "ok": hit.is_some(), "pred": if hit.is_some() { "found" } else { "missed" }, "expect": "found"}))
        }, &salt)?;
        if x["skip"] == true {
            continue;
        }
        rows.push((true, x["hit"] == true, s(&x, "label")));
        ranks.push(x["rank"].as_u64().map(|r| r as usize));
        if let Some(r) = x["reduction"].as_f64() {
            red.push(r);
        }
        calls.push(x["calls"].as_i64().unwrap_or(0));
    }
    let found: Vec<usize> = ranks.iter().flatten().copied().collect();
    let n = rows.len();
    Ok(merge(json!({"suite": "codectx", "n": n, "recall": ratio(found.len(), n), "missed": rows.iter().filter(|r| !r.1).map(|r| r.2.clone()).collect::<Vec<_>>(),
                    "mean_rank_when_found": if found.is_empty() { Value::Null } else { json!(round_to(found.iter().sum::<usize>() as f64 / found.len() as f64, 2)) },
                    "context_reduction_mean": if red.is_empty() { Value::Null } else { json!(round_to(red.iter().sum::<f64>() / red.len() as f64, 3)) },
                    "queries_using_decisions": calls.iter().filter(|c| **c != 0).count(), "decision_calls_total": calls.iter().sum::<i64>()}), &[ec.stats(), plane_stats(&conn, t0)?]))
}

/// Fixture skills (evals/skillrouter/skills) against labelled tasks. Positive = a skill is wanted. Reports the new router and the
/// legacy selector side by side.
pub fn suite_skillrouter(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let skills_root = evals_dir().join("skillrouter/skills");
    skills::discover_skills(&conn, Some(&[("fixture".to_string(), skills_root.clone())]), Path::new("/nonexistent"), &[], None, None)?;
    let t0 = Instant::now();
    let (mut new_rows, mut old_rows, mut new_exact, mut old_exact) = (vec![], vec![], 0, 0);
    let fp = json!({"bucket": "code_small_edit", "complexity": 2, "risk": "medium"});
    let mut ec = EvalCache::new("skillrouter", client, load("skillrouter", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let want = s(&c, "expect");
            let o = skillrouter::SelectOpts { fp: Some(&fp), write: true, ollaya: client.clone(), ..Default::default() };
            let picked = skillrouter::select_enforced(&conn, &s(&c, "task"), &fp, &o)?;
            let legacy = skills::select_skills(&conn, &s(&c, "task"), None, client.clone(), 2, 8, None)?;
            let names = |v: &[Value]| -> Vec<String> { let mut n: Vec<String> = v.iter().map(|x| s(x, "name")).collect::<std::collections::BTreeSet<_>>().into_iter().collect(); n.sort(); n };
            let (pn, lo) = (names(&picked), names(&legacy));
            let exp: Vec<String> = if want != "none" { vec![want.clone()] } else { vec![] };
            Ok(json!({"want": want, "new": pn, "old": lo, "ok": pn == exp, "pred": if pn.is_empty() { "none".to_string() } else { pn.join(",") }, "expect": want}))
        }, &tree_digest(&skills_root))?;
        let (want, pn, lo) = (s(&x, "want"), strs(&x["new"]), strs(&x["old"]));
        let t = s(&c, "task");
        new_rows.push((want != "none", !pn.is_empty(), format!("{}:{want}->{}", char_slice(&t, 0, 40), crate::util::py_repr_list(&pn))));
        old_rows.push((want != "none", !lo.is_empty(), format!("{}:{want}->{}", char_slice(&t, 0, 40), crate::util::py_repr_list(&lo))));
        let exp: Vec<String> = if want != "none" { vec![want] } else { vec![] };
        new_exact += (pn == exp) as usize;
        old_exact += (lo == exp) as usize;
    }
    let n = ec.rows.len();
    Ok(merge(json!({"suite": "skillrouter", "new_router": merge(confusion(&new_rows), &[json!({"exact": format!("{new_exact}/{n}")})]),
                    "legacy": merge(confusion(&old_rows), &[json!({"exact": format!("{old_exact}/{n}")})])}), &[ec.stats(), plane_stats(&conn, t0)?]))
}

/// Failing command outputs vs the legacy tail (`last N chars`), at the SAME character budget. A case is kept when every `must_keep`
/// substring (the cause) survives.
pub fn suite_toolout(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    plane::set_mode(&conn, outadmit::SUBSYSTEM, "enforce", "eval")?;
    let t0 = Instant::now();
    let (mut rows, mut saved, mut legacy_ok, mut judged) = (vec![], vec![], 0usize, 0i64);
    let mut ec = EvalCache::new("toolout", client, load("toolout", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let r = outadmit::admit(&conn, Some(&pl as &dyn Judge), &s(&c, "output"), &s(&c, "task"), outadmit::BUDGET_CHARS, None, None)?;
            let need: Vec<String> = strs(&c["must_keep"]).into_iter().chain(strs(&c["needed_ambiguous"])).collect();
            let admitted = s(&r, "admitted");
            let new_ok = need.iter().all(|n| admitted.contains(n));
            let legacy = outadmit::legacy(&s(&c, "output"), outadmit::BUDGET_CHARS);
            let old_ok = need.iter().all(|n| legacy.contains(n));
            let st = &r["stats"];
            Ok(json!({"ok": new_ok, "old_ok": old_ok, "pred": if new_ok { "keeps cause" } else { "loses cause" }, "expect": "keeps cause", "raw_tokens": st["raw_tokens"],
                      "admitted_tokens": st["admitted_tokens"], "admitted_chars": st["admitted_chars"], "judged": st["judged"], "label": c["id"]}))
        }, "")?;
        rows.push((true, x["ok"] == true, s(&x, "label")));
        legacy_ok += (x["old_ok"] == true) as usize;
        judged += x["judged"].as_i64().unwrap_or(0);
        let raw = x["raw_tokens"].as_f64().unwrap_or(0.0);
        saved.push(if raw != 0.0 { 1.0 - x["admitted_tokens"].as_f64().unwrap_or(0.0) / raw } else { 0.0 });
    }
    let n = rows.len();
    let kept = rows.iter().filter(|r| r.1).count();
    Ok(merge(json!({"suite": "toolout", "n_cases": n, "admitted_keeps_cause": format!("{kept}/{n}"), "legacy_keeps_cause": format!("{legacy_ok}/{n}"),
                    "mean_token_saving_vs_raw": if n > 0 { json!(round_to(saved.iter().sum::<f64>() / n as f64, 3)) } else { Value::Null }, "judged_chunks": judged}),
             &[confusion(&rows), ec.stats(), plane_stats(&conn, t0)?]))
}

/// Tied candidate sets vs semantic suitability. Baseline = the ranker's arbitrary pick. A case is right when the final agent (the
/// pick, or the tie-break's override) is in `expect_any`.
pub fn suite_agentrouter(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    plane::set_mode(&conn, crate::agentrouter::SUBSYSTEM, "enforce", "eval")?;
    let t0 = Instant::now();
    let (mut base_ok, mut new_ok, mut fixed, mut broke, mut overrides) = (0, 0, 0, 0, 0);
    let mut ec = EvalCache::new("agentrouter", client, load("agentrouter", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let agents: Map<String, Value> = c["agents"].as_array().into_iter().flatten().map(|a| (s(a, "agent_id"), a.clone())).collect();
            let cands: Vec<Value> = agents.iter().map(|(id, a)| json!({"agent_id": id, "p_accept": 0.7, "expected_cost": 1.0, "tier": a["metadata"]["tier"], "isolation": "worktree"})).collect();
            let pick = cands.iter().find(|x| x["agent_id"] == c["pick"]).cloned().ok_or_else(|| Error::KeyNotFound(s(&c, "pick")))?;
            let task = s(&c, "task");
            let tb = crate::agentrouter::make_tiebreak(&conn, client.clone(), &task, None, None)?;
            let final_ = tb(&cands, &pick, &agents)?.unwrap_or_else(|| s(&c, "pick"));
            let expect = strs(&c["expect_any"]);
            Ok(json!({"ok": expect.contains(&final_), "base_ok": expect.contains(&s(&c, "pick")), "overrode": final_ != s(&c, "pick"), "pred": final_, "expect": expect.join("|")}))
        }, "")?;
        let (ok, base, over) = (x["ok"] == true, x["base_ok"] == true, x["overrode"] == true);
        base_ok += base as usize;
        new_ok += ok as usize;
        overrides += over as usize;
        fixed += (over && ok && !base) as usize;
        broke += (over && base && !ok) as usize;
    }
    let n = ec.rows.len();
    Ok(merge(json!({"suite": "agentrouter", "n_cases": n, "ranker_only_suitable": format!("{base_ok}/{n}"), "with_tiebreak_suitable": format!("{new_ok}/{n}"), "overrides": overrides,
                    "fixed_wrong_pick": fixed, "broke_right_pick": broke}), &[ec.stats(), plane_stats(&conn, t0)?]))
}

/// (task, changed paths) vs the scope-drift gate. Positive = the change list drifts. Rule-explained cases cost no call.
pub fn suite_drift(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    plane::set_mode(&conn, drift::SUBSYSTEM, "enforce", "eval")?;
    let t0 = Instant::now();
    let (mut rows, mut asked, mut ps): (Vec<(bool, bool, String)>, usize, Vec<(bool, f64)>) = Default::default();
    let mut ec = EvalCache::new("drift", client, load("drift", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let r = drift::evaluate(&conn, Some(&pl as &dyn Judge), &s(&c, "task"), &strs(&c["changed"]), None, None)?;
            let expect_drift = c["expect_drift"] == true;
            Ok(json!({"pos": r["verdict"] == "drift", "ok": (r["verdict"] == "drift") == expect_drift, "asked": !r["p_drift"].is_null(), "p": r["p_drift"],
                      "residual": !r["residual"].as_array().is_none_or(|a| a.is_empty()), "pred": r["verdict"], "expect": if expect_drift { "drift" } else { "pass" }, "label": c["id"]}))
        }, "")?;
        rows.push((c["expect_drift"] == true, x["pos"] == true, s(&x, "label")));
        asked += (x["asked"] == true) as usize;
        if let Some(p) = x["p"].as_f64() {
            ps.push((c["expect_drift"] == true, p));
        }
    }
    let (pos, neg): (Vec<f64>, Vec<f64>) = (ps.iter().filter(|p| p.0).map(|p| p.1).collect(), ps.iter().filter(|p| !p.0).map(|p| p.1).collect());
    Ok(merge(json!({"suite": "drift", "n_cases": rows.len(), "decision_asked": asked, "rule_resolved": rows.len() - asked, "separation_auc": auc(&pos, &neg), "calibrated": drift::CALIBRATED}),
             &[confusion(&rows), ec.stats(), plane_stats(&conn, t0)?]))
}

/// Tasks labelled needs_memory. Positive = skipping lessons is safe. A harmful skip (memory needed, skipped) is the costly error.
pub fn suite_retrieval(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    plane::set_mode(&conn, retrieval::SUBSYSTEM, "enforce", "eval")?;
    let t0 = Instant::now();
    let (mut rows, mut ps): (Vec<(bool, bool, String)>, Vec<(bool, f64)>) = Default::default();
    let mut ec = EvalCache::new("retrieval", client, load("retrieval", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let r = retrieval::decide(&conn, Some(&pl as &dyn Judge), &s(&c, "task"), None, None)?;
            let needs = c["needs_memory"] == true;
            Ok(json!({"skip": r["skip"], "stage": r["stage"], "p": r["p"], "ok": (r["skip"] == true) == !needs, "pred": if r["skip"] == true { "skip" } else { "retrieve" },
                      "expect": if needs { "retrieve" } else { "skip" }, "label": c["id"]}))
        }, "")?;
        rows.push((c["needs_memory"] != true, x["skip"] == true, s(&x, "label")));
        if let Some(p) = x["p"].as_f64() {
            ps.push((c["needs_memory"] == true, p));
        }
    }
    let (pos, neg): (Vec<f64>, Vec<f64>) = (ps.iter().filter(|p| p.0).map(|p| p.1).collect(), ps.iter().filter(|p| !p.0).map(|p| p.1).collect());
    let cm = confusion(&rows);
    Ok(merge(json!({"suite": "retrieval", "n_cases": rows.len(), "separation_auc": auc(&pos, &neg), "harmful_skips": cm["false_positives"], "missed_savings": cm["false_negatives"],
                    "rule_resolved": ec.rows.len() - ps.len()}), &[cm, ec.stats(), plane_stats(&conn, t0)?]))
}

/// Snapshots -> the right element or an abstention. Wrong picks are the costly error (an executor would click them); an
/// abstention only hands the step back.
pub fn suite_interactive(client: &Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    let conn = fresh_conn()?;
    let pl = plane_of(&conn, client);
    for sub in interactive::subsystems() {
        plane::set_mode(&conn, sub, "enforce", "eval")?;
    }
    db::set_config(&conn, "flag.interactive.browser", &json!(true), "eval", "active")?;
    let t0 = Instant::now();
    let (mut rows, mut stages): (Vec<(Value, Value)>, BTreeMap<String, i64>) = (vec![], BTreeMap::new());
    let mut ec = EvalCache::new("interactive", client, load("interactive", "cases.jsonl")?, store, fresh)?;
    for (c, ident) in ec.items.clone() {
        let x = ec.get(&ident, || {
            let els = c["elements"].as_array().cloned().unwrap_or_default();
            let r = if c["kind"] == "field" {
                interactive::bind_field(&conn, Some(&pl as &dyn Judge), &s(&c, "goal"), &els, None, None)?
            } else {
                interactive::pick(&conn, Some(&pl as &dyn Judge), "target", &s(&c, "goal"), &els, false, None, None)?
            };
            let (t, sh) = (r["target"].clone(), r["shadow_target"].clone());
            let wrong = |v: &Value| !v.is_null() && *v != c["expect"];
            Ok(json!({"got": t, "stage": r["stage"], "ok": t == c["expect"], "wrong": wrong(&t), "shadow": sh, "shadow_ok": sh == c["expect"], "shadow_wrong": wrong(&sh),
                      "pred": py_str(&t), "expect": py_str(&c["expect"]), "label": c["id"]}))
        }, "")?;
        *stages.entry(s(&x, "stage")).or_default() += 1;
        rows.push((x, c["id"].clone()));
    }
    let n = rows.len();
    let count = |k: &str| rows.iter().filter(|r| r.0[k] == true).count();
    let labels = |k: &str| -> Vec<Value> { rows.iter().filter(|r| r.0[k] == true).map(|r| r.0["label"].clone()).collect() };
    Ok(merge(json!({"suite": "interactive", "n_cases": n, "calibrated": interactive::CALIBRATED, "acted_correct": format!("{}/{n}", count("ok")), "acted_wrong": labels("wrong"),
                    "shadow_correct": format!("{}/{n}", count("shadow_ok")), "shadow_wrong": labels("shadow_wrong"), "stages": stages}), &[ec.stats(), plane_stats(&conn, t0)?]))
}

/// Real commits (task = subject, label = realized diff) vs the classifier. Positive = routed into economic scope (low-risk, S,
/// mutating). The harm is a false in-scope: work that was M/L or touched sensitive paths. `client=None` measures the deterministic
/// path alone, which is what runs whenever Ollaya is down.
pub fn suite_sizing(client: &Client) -> Result<Value> {
    let conn = fresh_conn()?;
    let consult = client.clone().map(crate::ollaya::consult_with);
    let (mut rows, mut grid, mut degraded): (Vec<Value>, BTreeMap<String, BTreeMap<String, i64>>, usize) = (vec![], BTreeMap::new(), 0);
    for c in load("sizing", "cases.jsonl")? {
        let fp = classify::classify(&conn, &s(&c, "task"), consult.as_ref().map(|f| f as &classify::Consult), None)?.to_value();
        let (pred, scoped) = (economics::size(&fp), economics::in_scope(&fp, None)?);
        *grid.entry(s(&c, "size")).or_default().entry(pred.to_string()).or_default() += 1;
        degraded += (fp["degraded"] == true) as usize;
        rows.push(json!({"id": c["id"], "scoped": scoped, "safe": c["size"] == "S" && c["sensitive"] != true, "risk_low": fp["risk"] == "low", "sensitive": c["sensitive"] == true}));
    }
    let scoped: Vec<&Value> = rows.iter().filter(|r| r["scoped"] == true).collect();
    let safe = scoped.iter().filter(|r| r["safe"] == true).count();
    Ok(json!({"suite": "sizing", "n_cases": rows.len(), "degraded": degraded, "observed_vs_predicted_size": grid, "in_scope": scoped.len(), "in_scope_safe": safe,
              "in_scope_precision": ratio(safe, scoped.len()), "false_in_scope": scoped.iter().filter(|r| r["safe"] != true).map(|r| r["id"].clone()).collect::<Vec<_>>(),
              "safe_total": rows.iter().filter(|r| r["safe"] == true).count(),
              "sensitive_called_low": rows.iter().filter(|r| r["sensitive"] == true && r["risk_low"] == true).map(|r| r["id"].clone()).collect::<Vec<_>>()}))
}

/// Task-graph planning cases (SWE-bench-Lite / Terminal-Bench / GAIA shaped fixtures in `evals/taskgraph/cases.jsonl`): each plan is loaded with
/// `taskgraph::load_plan` and driven by `run_to_idle` with a scripted executor (`fail` keys never succeed, `flaky` keys fail their first attempt).
/// Deterministic, no model: it measures the scheduler, not an agent. A case may pin `expect: {ran: [...], by_state: {...}}`.
/// Scores: `dependency_order_ok` (no step ran before all of its dependencies were DONE), `containment_ok` (nothing downstream of a BLOCKED step ran),
/// `retry_ok` (flaky steps recovered inside the retry budget), `expected_match`.
pub fn suite_taskgraph() -> Result<Value> {
    use crate::taskgraph as tg;
    let (mut rows, mut order_ok, mut contain_ok, mut retry_ok, mut pinned, mut matched) = (vec![], 0usize, 0usize, 0usize, 0usize, 0usize);
    let cases = load("taskgraph", "cases.jsonl")?;
    for c in &cases {
        let conn = fresh_conn()?;
        let mid = tg::root(&conn, None)?;
        let plan = &c["plan"];
        tg::load_plan(&conn, &mid, plan)?;
        let strs = |k: &str| -> Vec<String> { c[k].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default() };
        let (fail, flaky) = (strs("fail"), strs("flaky"));
        let by_text: HashMap<String, String> = plan.as_array().into_iter().flatten().map(|t| (s(t, "description"), s(t, "key"))).collect();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut n = 0;
        let mut runner = |b: &Value| -> std::result::Result<Value, String> {
            let text = s(b, "text");
            let key = by_text.iter().find(|(d, _)| text.contains(d.as_str())).map(|(_, k)| k.clone()).unwrap_or_default();
            let tries = seen.entry(key.clone()).or_default();
            *tries += 1;
            n += 1;
            let ok = !fail.contains(&key) && !(flaky.contains(&key) && *tries == 1);
            let rid = format!("run_{n}");
            Ok(json!({"accepted": ok, "state": if ok { "ARCHIVED" } else { "FAILED" }, "failure_type": if ok { Value::Null } else { json!("MODEL") },
                      "agent_id": "fixture", "run_id": rid, "attempts": [{"run_id": rid}]}))
        };
        let steps = tg::run_to_idle(&conn, &mid, "/fixture", &mut runner, None, 64)?;
        let ran: Vec<String> = steps.iter().map(|x| s(x, "key")).collect();
        let tasks = tg::tasks(&conn, &mid)?;
        let state_of = |k: &str| tasks.iter().find(|t| t["plan_key"] == k).map(|t| s(t, "state")).unwrap_or_default();
        let deps_of = |k: &str| -> Vec<String> { tasks.iter().find(|t| t["plan_key"] == k).and_then(|t| t["deps"].as_array().map(|a| a.iter().map(py_str).collect())).unwrap_or_default() };
        // replay the executed sequence: a step may start only once every dependency has already succeeded
        let mut done: Vec<String> = vec![];
        let mut order = true;
        let mut tries: HashMap<&str, usize> = HashMap::new();
        for k in &ran {
            order &= deps_of(k).iter().all(|d| done.contains(d));
            let t = tries.entry(k.as_str()).or_default();
            *t += 1;
            if !fail.contains(k) && !(flaky.contains(k) && *t == 1) {
                done.push(k.clone());
            }
        }
        let blocked: Vec<String> = tasks.iter().filter(|t| t["state"] == "BLOCKED").map(|t| s(t, "plan_key")).collect();
        // downstream of a blocked step (transitively): never ran
        let mut down: Vec<String> = blocked.clone();
        loop {
            let more: Vec<String> = tasks.iter().map(|t| s(t, "plan_key")).filter(|k| !down.contains(k) && deps_of(k).iter().any(|d| down.contains(d))).collect();
            if more.is_empty() {
                break;
            }
            down.extend(more);
        }
        let contained = down.iter().filter(|k| !blocked.contains(k)).all(|k| !ran.contains(k) && state_of(k) == "NEW");
        let retried = flaky.iter().all(|k| state_of(k) == "DONE" || fail.contains(k));
        let summary = tg::summary(&conn, &mid)?;
        let mut row = json!({"id": c["id"], "source": c["source"], "steps_run": ran.len(), "ran": ran, "by_state": summary["by_state"], "dependency_order_ok": order,
                             "containment_ok": contained, "retry_ok": retried});
        if let Some(e) = c.get("expect") {
            pinned += 1;
            let hit = e["ran"] == row["ran"] && e["by_state"] == row["by_state"];
            matched += hit as usize;
            row["expected_match"] = json!(hit);
        }
        order_ok += order as usize;
        contain_ok += contained as usize;
        retry_ok += retried as usize;
        rows.push(row);
    }
    let by_source: BTreeMap<String, usize> = cases.iter().fold(BTreeMap::new(), |mut m, c| {
        *m.entry(s(c, "source")).or_default() += 1;
        m
    });
    Ok(json!({"suite": "taskgraph", "n_cases": rows.len(), "by_source": by_source, "dependency_order_ok": ratio(order_ok, rows.len()),
              "containment_ok": ratio(contain_ok, rows.len()), "retry_ok": ratio(retry_ok, rows.len()), "expected_pinned": pinned, "expected_match": ratio(matched, pinned), "cases": rows}))
}

/// Run one suite. `store` = a DB connection holding eval results (None: nothing persisted or reused); `fresh=true` = calibration.
pub fn run(suite: &str, client: Client, store: Option<&Connection>, fresh: bool) -> Result<Value> {
    match suite {
        "completion" => suite_completion(&client, store, fresh),
        "semantic" => suite_semantic(&client, store, fresh),
        "commit" => suite_commit(&client, None, store, fresh),
        "codesec" => suite_codesec(&client, store, fresh),
        "codectx" => suite_codectx(&client, None, store, fresh),
        "skillrouter" => suite_skillrouter(&client, store, fresh),
        "toolout" => suite_toolout(&client, store, fresh),
        "agentrouter" => suite_agentrouter(&client, store, fresh),
        "drift" => suite_drift(&client, store, fresh),
        "retrieval" => suite_retrieval(&client, store, fresh),
        "interactive" => suite_interactive(&client, store, fresh),
        "sizing" => suite_sizing(&client),
        "taskgraph" => suite_taskgraph(),
        other => Err(Error::KeyNotFound(other.to_string())),
    }
}
