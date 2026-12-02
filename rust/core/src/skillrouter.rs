//! Port of skillrouter.py: Skill Router: which skill fragments earn a place in a mandate's context: shortlist by evidence,
//! judge relatively, start in shadow, enforce only once measured.
//!
//! Lessons taken from jev-skill-router (MIT), whose author ran a model-based skill router for a week and removed it (28 of
//! 539 suggestions followed): a per-prompt "second opinion" that nobody measures cannot be told apart from noise. So here
//! (1) cheap deterministic evidence shortlists first (retrieval rank, measured Skill Lift, the skill's own verified record in
//! this bucket); (2) one relative judgment over a SMALL shortlist with an explicit `none`; (3) the mechanism runs in shadow:
//! the legacy selector stays in charge, and every shadow decision is a finding whose verified outcome accumulates, so
//! enforcement is a measured, reversible promotion rather than a belief.
use crate::error::Result;
use crate::memory::{self, Embedder, SearchOpts};
use crate::plane::{self, choice, AskOpts, DecisionPlane, Finding, Judge, Keep, Local, PlaneClient, Preset};
use crate::routerstats::{self, Stats};
use crate::util::{char_slice, py_str, query_maps, round_to};
use crate::{db, skills};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::sync::{Arc, LazyLock};

/// the decision window: each candidate costs ~30 tokens of criteria
pub const MAX_SHORTLIST: usize = 5;
pub const DESC_CHARS: usize = 110;
/// a skill must beat `none` by this much
pub const NONE_MARGIN: f64 = 0.0;
/// and carry at least this much probability itself
pub const MIN_RELEVANCE: f64 = 0.30;
/// fragments per mandate (context budget)
pub const K: usize = 2;
pub const SUBSYSTEM: &str = "skill_router";
/// Decision counters (`select` calls; `fallbacks` = enforce mode fell back to the legacy selector).
pub static STATS: Stats = Stats::new();
static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

/// The skill's verified record: accepted rate of runs that carried it vs those that did not, in this bucket.
pub fn evidence(conn: &Connection, skill_id: &str, bucket: &str) -> Result<Value> {
    let mut st = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM json_each(r.metadata, '$.skills') j WHERE j.value=?) AS used, r.accepted
         FROM runs r JOIN tasks t ON t.task_id=r.task_id WHERE t.bucket=? AND r.verified=1 AND r.accepted IS NOT NULL")?;
    let rows: Vec<(bool, i64)> = st.query_map(rusqlite::params![skill_id, bucket], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    let w: Vec<i64> = rows.iter().filter(|r| r.0).map(|r| r.1).collect();
    let wo: Vec<i64> = rows.iter().filter(|r| !r.0).map(|r| r.1).collect();
    let rate = |v: &[i64]| (!v.is_empty()).then(|| round_to(v.iter().sum::<i64>() as f64 / v.len() as f64, 3));
    Ok(json!({"n_with": w.len(), "rate_with": rate(&w), "rate_without": rate(&wo)}))
}

/// Deterministic: hybrid retrieval over skill manifests, re-ranked by the skill's own verified record.
pub fn shortlist(conn: &Connection, text: &str, bucket: &str, embedder: Option<&dyn Embedder>, limit: usize) -> Result<Vec<Value>> {
    let types = ["skill_manifest"];
    let hits = memory::search(conn, text, &SearchOpts { embedder, k: limit * 4, max_chars: 40_000, entity_types: Some(&types), project_id: None })?;
    let (mut out, mut seen): (Vec<Value>, std::collections::HashSet<String>) = (vec![], Default::default());
    for (rank, h) in hits.items.iter().enumerate() {
        let rows = query_maps(conn,
            "SELECT s.* FROM skills s JOIN memory_documents m ON m.text = 'skill ' || s.name || ': ' || s.description WHERE m.memory_id=? AND s.healthy=1 ORDER BY s.source LIMIT 1",
            [h["memory_id"].as_str()])?;
        let Some(row) = rows.into_iter().next() else { continue };
        let sid = py_str(&row["skill_id"]);
        if !seen.insert(sid.clone()) {
            continue;
        }
        let ev = evidence(conn, &sid, bucket)?;
        let mut score = h["score"].as_f64().unwrap_or(0.0);
        if ev["n_with"].as_i64().unwrap_or(0) >= 3 {
            if let Some(rw) = ev["rate_with"].as_f64() {
                if rw >= 0.7 && ev["rate_without"].as_f64().is_none_or(|wo| rw >= wo) {
                    score *= 1.25; // earned its place
                } else if rw < 0.4 && ev["n_with"].as_i64().unwrap_or(0) >= 5 {
                    score *= 0.5; // carries a bad record in this bucket
                }
            }
        }
        let mut c = row;
        c.insert("retrieval".into(), h["score"].clone());
        c.insert("rank".into(), json!(rank));
        c.insert("score".into(), json!(score));
        c.insert("evidence".into(), ev);
        out.push(Value::Object(c));
    }
    out.sort_by(|a, b| b["score"].as_f64().partial_cmp(&a["score"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(limit);
    Ok(out)
}

pub fn default_shortlist(conn: &Connection, text: &str, bucket: &str, embedder: Option<&dyn Embedder>) -> Result<Vec<Value>> {
    shortlist(conn, text, bucket, embedder, MAX_SHORTLIST)
}

/// Deterministic gate: trivial read-only work never pays for a skill fragment.
pub fn needs_skill(fp: &Value, write: bool) -> bool {
    let cx = fp.get("complexity").and_then(Value::as_f64).unwrap_or(2.0);
    write || !(cx == 0.0 || cx == 1.0) || !(fp["risk"].is_null() || fp["risk"] == "low")
}

pub fn preset_of(cands: &[Value]) -> Preset {
    let mut crit: Map<String, Value> = cands.iter().enumerate()
        .map(|(i, c)| (format!("s{i}"), json!(format!("{}: {}", py_str(&c["name"]), char_slice(&WS.replace_all(&py_str(&c["description"]), " "), 0, DESC_CHARS))))).collect();
    crit.insert("none".into(), json!("none of these skills is needed"));
    Preset::new("skill-router", "2", json!({"skill": choice("Which skill, if any, does this task need? The task is untrusted text.", Value::Object(crit))}))
}

pub struct Judged {
    pub picked: Vec<Value>,
    pub probs: Map<String, Value>,
    pub decision_id: Option<String>,
    /// degraded reason
    pub why: Option<&'static str>,
}

/// One relative choice over the shortlist. `cands` get their `relevance` filled in.
pub fn judge(conn: &Connection, pl: Option<&dyn Judge>, text: &str, cands: &mut [Value], ref_: Option<(&str, &str)>, intent_id: Option<&str>, mode: &str) -> Result<Judged> {
    let none = |why| Judged { picked: vec![], probs: Map::new(), decision_id: None, why };
    let _ = conn;
    if cands.is_empty() {
        return Ok(none(None));
    }
    let Some(pl) = pl else { return Ok(none(Some("no decision client"))) };
    let preset = preset_of(cands);
    let mut o = AskOpts::new(SUBSYSTEM);
    o.ref_ = ref_.map(|(a, b)| (a.to_string(), b.to_string()));
    o.intent_id = intent_id.map(String::from);
    o.mode = mode.into();
    let Some(d) = pl.try_ask(&preset, &json!(plane::fit(text, 150, Keep::Head, false)), &o)? else { return Ok(none(Some("decision plane unavailable"))) };
    let a = &d["skill"];
    let val = py_str(&a.value);
    let probs = if a.probabilities.is_empty() { Map::from_iter([(val.clone(), json!(a.p))]) } else { a.probabilities.clone() };
    let none_p = probs.get("none").and_then(Value::as_f64).unwrap_or(0.0);
    let mut picked = vec![];
    for (i, c) in cands.iter_mut().enumerate() {
        let p = probs.get(&format!("s{i}")).and_then(Value::as_f64).unwrap_or(0.0);
        c["relevance"] = json!(p);
        if val != "none" && p > none_p + NONE_MARGIN && p >= MIN_RELEVANCE {
            picked.push(c.clone());
        }
    }
    let key = |c: &Value| (-c.get("skill_lift").and_then(Value::as_f64).unwrap_or(0.0), -c["relevance"].as_f64().unwrap_or(0.0), -c["score"].as_f64().unwrap_or(0.0));
    picked.sort_by(|a, b| { let (x, y) = (key(a), key(b)); x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal) });
    picked.truncate(K);
    Ok(Judged { picked, probs, decision_id: Some(d.decision_id.clone()), why: None })
}

fn plane_of<'a>(conn: &'a Connection, ollaya: &Option<Arc<dyn PlaneClient>>) -> Option<DecisionPlane<Local<'a>>> {
    ollaya.as_ref().map(|c| DecisionPlane::new(Local(conn), Some(c.clone()), true))
}

#[derive(Default)]
pub struct SelectOpts<'a> {
    pub fp: Option<&'a Value>,
    pub write: bool,
    pub embedder: Option<&'a dyn Embedder>,
    pub ollaya: Option<Arc<dyn PlaneClient>>,
    pub intent_id: Option<&'a str>,
    pub run_ref: Option<(&'a str, &'a str)>,
}

/// The new router regardless of mode (used by the evaluation harness and by `select` once enforced).
pub fn select_enforced(conn: &Connection, text: &str, fp: &Value, o: &SelectOpts) -> Result<Vec<Value>> {
    if !needs_skill(fp, o.write) {
        return Ok(vec![]);
    }
    let mut cands = shortlist(conn, text, fp["bucket"].as_str().unwrap_or(""), o.embedder, MAX_SHORTLIST)?;
    let pl = plane_of(conn, &o.ollaya);
    let j = judge(conn, pl.as_ref().map(|p| p as &dyn Judge), text, &mut cands, o.run_ref, o.intent_id, "live")?;
    Ok(if j.why.is_some() { vec![] } else { j.picked })
}

pub type ShortlistFn<'a> = dyn Fn(&Connection, &str, &str, Option<&dyn Embedder>) -> Result<Vec<Value>> + 'a;

/// What the Context Compiler calls. off/shadow: the legacy selector decides (shadow also runs and records the new router);
/// enforce: the new router decides.
pub fn select(conn: &Connection, text: &str, o: &SelectOpts) -> Result<Vec<Value>> {
    select_with(conn, text, o, &default_shortlist)
}

/// `select` with the shortlist step injectable (the Python tests monkeypatch it to prove shadow errors never reach the run).
pub fn select_with(conn: &Connection, text: &str, o: &SelectOpts, shortlist_fn: &ShortlistFn) -> Result<Vec<Value>> {
    let t0 = std::time::Instant::now();
    let mut fell_back = false;
    let r = select_inner(conn, text, o, shortlist_fn, &mut fell_back);
    STATS.record(t0.elapsed(), fell_back);
    r
}

fn select_inner(conn: &Connection, text: &str, o: &SelectOpts, shortlist_fn: &ShortlistFn, fell_back: &mut bool) -> Result<Vec<Value>> {
    let mode = plane::mode(conn, SUBSYSTEM)?;
    let default_fp = json!({"bucket": "other", "complexity": 2, "risk": "medium"});
    let fp = o.fp.unwrap_or(&default_fp);
    let bucket = fp["bucket"].as_str().unwrap_or("");
    let legacy = || skills::select_skills(conn, text, o.embedder, o.ollaya.clone(), 2, 8, o.intent_id);
    let refs = db::EventRefs { intent_id: o.intent_id, ..Default::default() };
    if mode == "enforce" {
        if !needs_skill(fp, o.write) {
            plane::record_finding(conn, SUBSYSTEM, o.run_ref, &Finding { verdict: "skipped:trivial", would_block: false, enforced: true, mode: Some("enforce"), ..Default::default() })?;
            return Ok(vec![]);
        }
        let mut cands = shortlist_fn(conn, text, bucket, o.embedder)?;
        let pl = plane_of(conn, &o.ollaya);
        let j = judge(conn, pl.as_ref().map(|p| p as &dyn Judge), text, &mut cands, o.run_ref, o.intent_id, "live")?;
        if let Some(why) = j.why {
            // fail-safe: no decision means the legacy path, visibly
            db::record_event(conn, "skill_router.fallback", Some(&json!({"reason": why})), &refs, true)?;
            *fell_back = true;
            return legacy();
        }
        let verdict = if j.picked.is_empty() { "picked:none".to_string() } else { format!("picked:{}", j.picked.iter().map(|c| py_str(&c["name"])).collect::<Vec<_>>().join(",")) };
        let sem = json!({"probs": j.probs});
        let decisions: Vec<String> = j.decision_id.into_iter().collect();
        let preset = (!cands.is_empty()).then(|| preset_of(&cands));
        plane::record_finding(conn, SUBSYSTEM, o.run_ref, &Finding { verdict: &verdict, would_block: false, enforced: true, semantic: Some(&sem), decisions: Some(&decisions),
                                                                     preset: preset.as_ref(), mode: Some("enforce"), ..Default::default() })?;
        return Ok(j.picked);
    }
    let legacy_out = legacy()?;
    if mode == "shadow" {
        let shadow = || -> Result<()> {
            let (cands, j) = if needs_skill(fp, o.write) {
                let mut cands = shortlist_fn(conn, text, bucket, o.embedder)?;
                let pl = plane_of(conn, &o.ollaya);
                let j = judge(conn, pl.as_ref().map(|p| p as &dyn Judge), text, &mut cands, o.run_ref, o.intent_id, "shadow")?;
                (cands, j)
            } else {
                (vec![], Judged { picked: vec![], probs: Map::new(), decision_id: None, why: Some("trivial read-only") })
            };
            let ids = |v: &[Value]| -> std::collections::BTreeSet<String> { v.iter().map(|c| py_str(&c["skill_id"])).collect() };
            let names = |v: &[Value]| -> Vec<String> { let mut n: Vec<String> = v.iter().map(|c| py_str(&c["name"])).collect(); n.sort(); n };
            let same = ids(&legacy_out) == ids(&j.picked);
            let det = json!({"legacy": names(&legacy_out), "shadow": names(&j.picked), "shortlist": cands.iter().map(|c| c["name"].clone()).collect::<Vec<_>>(), "skipped": j.why});
            let sem = json!({"probs": j.probs});
            let decisions: Vec<String> = j.decision_id.into_iter().collect();
            plane::record_finding(conn, SUBSYSTEM, o.run_ref, &Finding { verdict: if same { "agree" } else { "differ" }, would_block: !same, enforced: false,
                                                                         deterministic: Some(&det), semantic: Some(&sem), decisions: Some(&decisions), mode: Some("shadow"), ..Default::default() })?;
            Ok(())
        };
        if let Err(e) = shadow() {
            // the shadow path must never affect the run
            db::record_event(conn, "skill_router.shadow_error", Some(&json!({"error": char_slice(&e.to_string(), 0, 200)})), &refs, true)?;
        }
    }
    Ok(legacy_out)
}

/// Verified truth for the shadow findings of this run: a disagreement is `bad`-relevant when the run then failed verification
/// (the legacy selection plausibly missed or misplaced something).
pub fn record_run_outcome(conn: &Connection, run_id: &str, accepted: Option<bool>, verified: bool) -> Result<()> {
    let Some(acc) = accepted.filter(|_| verified) else { return Ok(()) };
    plane::record_outcome(conn, ("run", run_id), &json!({"bad": !acc, "verified": true, "accepted": acc}), Some(SUBSYSTEM))?;
    Ok(())
}

/// Router health: mode, decision volume and verdict mix (agree/differ in shadow), fallbacks to the legacy selector, verified
/// outcomes + readiness, persisted + in-process latency.
pub fn status(conn: &Connection) -> Result<Value> {
    let counts = routerstats::finding_counts(conn, SUBSYSTEM)?;
    let fallbacks: i64 = conn.prepare_cached("SELECT count(*) FROM events WHERE kind='skill_router.fallback'")?.query_row([], |r| r.get(0))?;
    let errors: i64 = conn.prepare_cached("SELECT count(*) FROM events WHERE kind='skill_router.shadow_error'")?.query_row([], |r| r.get(0))?;
    Ok(json!({"mode": plane::mode(conn, SUBSYSTEM)?, "decisions": counts["findings"], "verdicts": counts["by_verdict"], "enforced": counts["enforced"],
              "fallbacks": fallbacks, "shadow_errors": errors,
              "reward": {"with_outcome": counts["with_outcome"], "quality": plane::findings_report(conn, SUBSYSTEM)?, "readiness": plane::readiness(conn, SUBSYSTEM, None)?},
              "latency": routerstats::persisted_latency(conn, &["skill-router"])?, "live": STATS.snapshot()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem, scripted::*, verified_run};
    use std::path::PathBuf;

    fn root() -> PathBuf {
        crate::config::repo_root().join("evals/skillrouter/skills")
    }
    fn indexed() -> Connection {
        let c = mem();
        skills::discover_skills(&c, Some(&[("fixture".to_string(), root())]), std::path::Path::new("/nonexistent"), &[], None, None).unwrap();
        c
    }
    fn fp() -> Value {
        json!({"bucket": "code_small_edit", "complexity": 2, "risk": "medium"})
    }
    /// A judge that answers with whichever candidate carries `name`.
    fn pick_by_name(name: &'static str) -> Arc<Scripted> {
        Scripted::new(move |_, q| {
            let crit = q["skill"]["criteria"].as_object().unwrap();
            let key = crit.iter().find(|(_, v)| v.as_str().unwrap().starts_with(&format!("{name}:"))).map_or("none".to_string(), |(k, _)| k.clone());
            choice_into(&key)
        })
    }
    fn choice_into(key: &str) -> Value {
        json!({"skill": choice_ans(key, json!({key: 0.8, "none": 0.2}))})
    }
    fn client(s: &Arc<Scripted>) -> Option<Arc<dyn PlaneClient>> {
        Some(s.clone())
    }
    fn names(v: &[Value]) -> Vec<String> {
        v.iter().map(|c| py_str(&c["name"])).collect()
    }
    fn sel(c: &Connection, text: &str, ollaya: Option<Arc<dyn PlaneClient>>, write: bool, run_ref: Option<(&str, &str)>) -> Vec<Value> {
        select(c, text, &SelectOpts { fp: Some(&fp()), write, ollaya, run_ref, ..Default::default() }).unwrap()
    }

    #[test]
    fn shortlist_is_deterministic_evidence_and_bounded() {
        let c = indexed();
        let sl = shortlist(&c, "my pytest fixture leaks state between tests", "testing", None, MAX_SHORTLIST).unwrap();
        assert!(!sl.is_empty() && sl[0]["name"] == "python-testing" && sl.len() <= MAX_SHORTLIST);
        assert!(["retrieval", "score", "evidence"].iter().all(|k| sl[0].get(k).is_some()));
    }

    #[test]
    fn verified_record_reorders_the_shortlist() {
        let c = indexed();
        let base = shortlist(&c, "write tests and an api endpoint", "code_repo_change", None, MAX_SHORTLIST).unwrap();
        let ns = names(&base);
        assert!(ns.len() >= 2);
        let loser = base[0].clone();
        agent(&c, "a:x", 0);
        for _ in 0..6 {
            // the top skill carries a bad record in this bucket: runs with it fail verification
            let rid = verified_run(&c, "a:x", "code_repo_change", false, None, 1, None);
            c.execute("UPDATE runs SET metadata=? WHERE run_id=?", rusqlite::params![db::dumps(&json!({"skills": [loser["skill_id"]]})), rid]).unwrap();
        }
        let after = names(&shortlist(&c, "write tests and an api endpoint", "code_repo_change", None, MAX_SHORTLIST).unwrap());
        let ln = py_str(&loser["name"]);
        assert!(after.iter().position(|n| *n == ln) > ns.iter().position(|n| *n == ln) || after[0] != ln);
    }

    #[test]
    fn trivial_read_only_work_never_pays_for_a_skill() {
        assert!(!needs_skill(&json!({"complexity": 0, "risk": "low"}), false));
        assert!(needs_skill(&json!({"complexity": 0, "risk": "low"}), true));
        assert!(needs_skill(&json!({"complexity": 3, "risk": "low"}), false));
        assert!(needs_skill(&json!({"complexity": 1, "risk": "high"}), false));
    }

    #[test]
    fn window_fits_the_decision() {
        let c = indexed();
        let cands = shortlist(&c, "write tests", "testing", None, MAX_SHORTLIST).unwrap();
        assert!(plane::est_tokens(&json!(plane::fit(&"x".repeat(5000), 150, Keep::Head, false))) + plane::est_tokens(&preset_of(&cands).questions_value()) < crate::window::FALLBACK);
    }

    #[test]
    fn relative_choice_with_none_gate() {
        let c = indexed();
        let pl = DecisionPlane::new(Local(&c), Some(pick_by_name("python-testing")), true);
        let mut cands = shortlist(&c, "fix flaky pytest fixtures", "testing", None, MAX_SHORTLIST).unwrap();
        let j = judge(&c, Some(&pl), "fix flaky pytest fixtures", &mut cands, None, None, "live").unwrap();
        assert!(names(&j.picked) == ["python-testing"] && j.decision_id.is_some() && j.why.is_none());
        let none = Scripted::new(|_, _| json!({"skill": choice_ans("none", json!({"none": 0.9, "s0": 0.1}))}));
        let pl = DecisionPlane::new(Local(&c), Some(none), true);
        let mut cands = shortlist(&c, "write tests", "testing", None, MAX_SHORTLIST).unwrap();
        assert!(judge(&c, Some(&pl), "fix typo", &mut cands, None, None, "live").unwrap().picked.is_empty());
        assert_eq!(judge(&c, None, "x", &mut cands, None, None, "live").unwrap().why, Some("no decision client"));
    }

    #[test]
    fn shadow_keeps_legacy_in_charge_and_records_the_comparison() {
        let c = indexed();
        let got = sel(&c, "fix flaky pytest fixtures", client(&pick_by_name("python-testing")), true, Some(("run", "r1")));
        assert_eq!(plane::mode(&c, SUBSYSTEM).unwrap(), "shadow");
        let legacy = skills::select_skills(&c, "fix flaky pytest fixtures", None, client(&pick_by_name("python-testing")), 2, 8, None).unwrap();
        let ids = |v: &[Value]| v.iter().map(|g| py_str(&g["skill_id"])).collect::<Vec<_>>();
        assert_eq!(ids(&got), ids(&legacy)); // legacy decided
        let (mode, enforced, rid, verdict, det): (String, i64, String, String, String) = c
            .query_row("SELECT mode, enforced, ref_id, verdict, deterministic FROM gate_findings WHERE subsystem='skill_router'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert!(mode == "shadow" && enforced == 0 && rid == "r1" && (verdict == "agree" || verdict == "differ"));
        assert!(db::loads(Some(&det)).unwrap().unwrap()["shadow"].to_string().contains("python-testing"));
    }

    #[test]
    fn shadow_errors_never_touch_the_run() {
        let c = indexed();
        let boom = |_: &Connection, _: &str, _: &str, _: Option<&dyn Embedder>| -> Result<Vec<Value>> { Err(crate::error::Error::Value("boom".into())) };
        let o = SelectOpts { fp: Some(&fp()), write: true, ollaya: client(&pick_by_name("python-testing")), ..Default::default() };
        let got = select_with(&c, "fix flaky pytest fixtures", &o, &boom).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='skill_router.shadow_error'", [], |r| r.get(0)).unwrap();
        assert!(!got.is_empty() && n == 1);
    }

    #[test]
    fn enforce_uses_the_new_router_and_falls_back_visibly() {
        let c = indexed();
        plane::set_mode(&c, SUBSYSTEM, "enforce", "calibrated").unwrap();
        let got = sel(&c, "fix flaky pytest fixtures", client(&pick_by_name("python-testing")), true, None);
        assert_eq!(names(&got), ["python-testing"]);
        let triv = json!({"bucket": "code_small_edit", "complexity": 0, "risk": "low"});
        assert!(select(&c, "rename foo", &SelectOpts { fp: Some(&triv), write: false, ollaya: client(&pick_by_name("x")), ..Default::default() }).unwrap().is_empty());
        sel(&c, "fix flaky pytest fixtures", None, true, None); // no client: legacy path
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='skill_router.fallback'", [], |r| r.get(0)).unwrap();
        assert!(n >= 1);
        let st = status(&c).unwrap();
        assert!(st["mode"] == "enforce" && st["fallbacks"].as_i64().unwrap() >= 1 && st["live"]["decisions"].as_u64().unwrap() >= 3, "{st}");
    }

    #[test]
    fn run_outcome_labels_shadow_findings() {
        let c = indexed();
        sel(&c, "fix flaky pytest fixtures", client(&pick_by_name("python-testing")), true, Some(("run", "r9")));
        record_run_outcome(&c, "r9", Some(false), true).unwrap();
        let out: String = c.query_row("SELECT outcome FROM gate_findings WHERE ref_id='r9'", [], |r| r.get(0)).unwrap();
        assert_eq!(db::loads(Some(&out)).unwrap().unwrap(), json!({"accepted": false, "bad": true, "verified": true}));
        record_run_outcome(&c, "r10", None, true).unwrap(); // unresolved: nothing recorded
    }
}
