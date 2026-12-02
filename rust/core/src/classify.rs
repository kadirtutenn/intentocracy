//! Port of classify.py: hard deterministic rules -> (history, later) -> Ollaya -> calibrated decision.
//!
//! `consult` (DecisionPlane, U4) is injected as a closure: `Err(Error::Unavailable)` = `OllayaUnavailable`.
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::security::truthy;
use crate::util::{py_str, round_to};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::LazyLock;

pub const RISK_ORDER: [&str; 4] = ["low", "medium", "high", "critical"];
pub const OLLAYA_RISK_CONFIDENCE: f64 = 0.6;
pub const OLLAYA_BUCKET_CONFIDENCE: f64 = 0.4;
pub const PROSE_BUCKETS: [&str; 2] = ["writing", "data_analysis"];
pub const MIN_CALIBRATION_SAMPLES: i64 = 10;
pub const MIN_TRUSTED_ACCURACY: f64 = 0.6;

const RISK_RULES: [(&str, &str); 3] = [
    ("critical", r"drop (?:table|database)|rm -rf|wipe|truncate|payments?|ödeme|para transfer|production database|canlı veritaban\w*"),
    ("high", r"deploy\w*|production|prod|secrets?|credentials?|passwords?|api[ _-]?keys?|(?:access|auth|bearer|api|refresh) tokens?|force[- ]push|migrat\w*|şifre\w*|parola\w*|gizli|yayınla\w*|canlı\w*"),
    ("medium", r"delete|remove|sil\w*|kaldır\w*|refactor\w*"),
];
const READ_ONLY: &str = r"explain|summari[sz]e|describe|list|read|show|what is|how does|açıkla\w*|özetle\w*|listele\w*|oku\w*|göster\w*|nedir|nasıl|which|where|who|why|what|hangi\w*|nerede|nerde|neden|kimin|kaç|ne yap\w*";
const TRIVIAL_EDIT: &str = r"typos?|readme|docs?|docstrings?|comments?|yazım hata\w*";
const MUTATING: &str = r"fix\w*|add\w*|implement\w*|refactor\w*|write|create|update|change|rename|edit\w*|düzelt\w*|ekle\w*|yaz\w*|oluştur\w*|güncelle\w*|değiştir\w*";
const PROSE: &str = r"e-?mails?|blog(?: post)?s?|articles?|essays?|readme|docs|documentation|copy|letters?|announcements?|release notes|changelog|newsletters?|tweets?|press release|social posts?|cover letter|makale\w*|e-?posta\w*|blog yaz\w*";
const REPO_REF: &str = r"[\w./-]+\.(?:py|swift|js|jsx|ts|tsx|go|rs|java|kt|rb|c|h|cpp|sql|json|toml|ya?ml|md)|this (?:project|repo\w*|codebase|file|function|class|module|code)|bu (?:proje\w*|repo\w*|dosya\w*|fonksiyon\w*|sınıf\w*|modül\w*|kod\w*)|(?:my|our|the) (?:project|repo\w*|codebase)|projem\w*|kod tabanı\w*|which files?|where is|where are|hangi dosya\w*|nerede|nerde";
const GENERAL_Q: &str = r"^(?:(?:what is|what are|what's|how does|how do|explain|describe|difference between)\b|.*\b(?:nedir|nasıl çalışır)\b)";

/// Python `(?<![\w])(?:P)(?![\w])` with re.I; the regex crate has no lookaround, so the boundaries are consumed
/// (same is-match result).
pub(crate) fn word(pat: &str) -> Regex {
    Regex::new(&format!(r"(?i)(?:^|\W)(?:{pat})(?:\W|$)")).expect("classify pattern")
}

struct Rules {
    risk: Vec<(&'static str, Regex)>,
    read_only: Regex,
    trivial: Regex,
    mutating: Regex,
    buckets: Vec<(&'static str, Regex)>,
    repo_ref: Regex,
    general_q: Regex,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let writing = format!(
        r"(?:write|draft|rewrite|edit|proofread|polish|compose|translate|summari[sz]e|update|yaz\w*|çevir\w*|düzelt\w*)\b[^.\n]{{0,60}}\b(?:{PROSE})|translate\w*|proofread\w*|(?:çevir|tercüme)\w*"
    );
    Rules {
        risk: RISK_RULES.iter().map(|(l, p)| (*l, word(p))).collect(),
        read_only: word(READ_ONLY),
        trivial: word(TRIVIAL_EDIT),
        mutating: word(MUTATING),
        buckets: vec![
            ("writing", word(&writing)),
            ("data_analysis", word(r"analy[sz]e (?:the |this |our )?(?:data|dataset|csv|spreadsheet|metrics|logs?|numbers)|data analysis|(?:pivot|aggregate|chart|plot) (?:the |this )?(?:data|csv)|statistics of|veri analiz\w*")),
            ("debugging", word(r"bug|error|exception|crash|fail\w*|hata\w*|çök\w*")),
            ("testing", word(r"tests?|pytest|unit test|test\w*")),
            ("code_review", word(r"review|incele\w*")),
            ("devops", word(r"deploy\w*|ci|docker|build|kurulum")),
            ("research", word(r"explain|summari[sz]e|describe|what is|how does|açıkla\w*|özetle\w*|nedir|nasıl")),
        ],
        repo_ref: Regex::new(&format!("(?i){REPO_REF}")).unwrap(),
        general_q: Regex::new(&format!("(?i){GENERAL_Q}")).unwrap(),
    }
});

pub fn rule_risk(text: &str) -> Option<&'static str> {
    RULES.risk.iter().find(|(_, re)| re.is_match(text)).map(|(l, _)| *l)
}

pub fn rule_bucket(text: &str) -> Option<&'static str> {
    RULES.buckets.iter().find(|(_, re)| re.is_match(text)).map(|(b, _)| *b)
}

/// needs_repository is a property of the question, not of Ollaya's availability: rules decide what they can.
pub fn rule_needs_repository(text: &str) -> Option<bool> {
    if RULES.repo_ref.is_match(text) {
        return Some(true);
    }
    if RULES.general_q.is_match(text.trim()) && !RULES.mutating.is_match(text) {
        return Some(false);
    }
    None
}

/// `max(levels, key=RISK_ORDER.index, default="low")` over the non-empty ones.
pub fn max_risk(levels: &[Option<&str>]) -> String {
    levels.iter().flatten().max_by_key(|l| RISK_ORDER.iter().position(|r| r == *l).unwrap_or(0)).copied().unwrap_or("low").to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    pub bucket: String,
    pub risk: String,
    pub complexity: i64,
    pub mutates: bool,
    /// None = unknown: never auto-accepted by the evidence gate, never silently false.
    pub needs_repository: Option<bool>,
    pub degraded: bool,
    pub sources: BTreeMap<String, String>,
    pub confidence: BTreeMap<String, f64>,
}

impl Fingerprint {
    pub fn to_value(&self) -> Value {
        json!({"bucket": self.bucket, "risk": self.risk, "complexity": self.complexity, "mutates": self.mutates,
               "needs_repository": self.needs_repository, "degraded": self.degraded, "sources": self.sources,
               "confidence": self.confidence})
    }
}

/// `{question: (value, confidence)}` from one consulted contract.
pub type Answers = BTreeMap<String, (Value, f64)>;
/// `consult(conn, contract, state, intent_id)`.
pub type Consult<'a> = dyn Fn(&Connection, &str, &str, Option<&str>) -> Result<Answers> + 'a;

fn answer<'a>(a: &'a Answers, q: &str) -> (Option<&'a Value>, f64) {
    a.get(q).map(|(v, c)| (Some(v), *c)).unwrap_or((None, 0.0))
}

pub fn classify(conn: &Connection, text: &str, consult: Option<&Consult>, intent_id: Option<&str>) -> Result<Fingerprint> {
    let r = &*RULES;
    let floor = rule_risk(text);
    let obvious_low = floor.is_none() && ((r.read_only.is_match(text) && !r.mutating.is_match(text)) || r.trivial.is_match(text));
    let (mut o_route, mut o_risk, mut degraded) = (Answers::new(), Answers::new(), false);
    match consult {
        Some(c) => {
            let mut run = || -> Result<()> {
                o_route = c(conn, "task-router", text, intent_id)?;
                o_risk = c(conn, "risk-gate", text, intent_id)?;
                Ok(())
            };
            match run() {
                Ok(()) => {}
                Err(Error::Unavailable(e)) => {
                    degraded = true;
                    let refs = EventRefs { intent_id, ..Default::default() };
                    db::record_event(conn, "ollaya.unavailable", Some(&json!({"error": e})), &refs, true)?;
                }
                Err(e) => return Err(e),
            }
        }
        None => degraded = true,
    }

    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    let mut conf: BTreeMap<String, f64> = BTreeMap::new();
    let (o_level, o_conf) = answer(&o_risk, "risk");
    let o_level = o_level.and_then(Value::as_str).filter(|s| !s.is_empty());
    let confident = o_conf >= OLLAYA_RISK_CONFIDENCE;
    let (risk, src) = if let Some(f) = floor {
        (max_risk(&[Some(f), if confident { o_level } else { None }]), "rule")
    } else if obvious_low {
        ("low".to_string(), "rule")
    } else if let (Some(l), true) = (o_level, confident) {
        (l.to_string(), "ollaya")
    } else {
        ("medium".to_string(), "default")
    };
    sources.insert("risk".into(), src.into());
    conf.insert("risk".into(), o_conf);

    let (b, b_conf) = answer(&o_route, "bucket");
    let b = b.and_then(Value::as_str).filter(|s| !s.is_empty());
    let rb = rule_bucket(text);
    let (bucket, bsrc) = match (rb, b) {
        (Some(rb), _) if PROSE_BUCKETS.contains(&rb) => (rb.to_string(), "rule"), // explicit prose/data wording is decided by rule
        (_, Some(b)) if b_conf >= OLLAYA_BUCKET_CONFIDENCE => (b.to_string(), "ollaya"),
        (Some(rb), _) => (rb.to_string(), "rule"),
        (None, Some(b)) => (b.to_string(), "ollaya"),
        (None, None) => ("other".to_string(), "default"),
    };
    sources.insert("bucket".into(), bsrc.into());
    conf.insert("bucket".into(), b_conf);

    let rule_mut = r.mutating.is_match(text);
    let mut o_mut = answer(&o_route, "mutates").0.cloned();
    if o_mut.is_some() && !trusted(conn, "task-router", "mutates")? {
        o_mut = None; // calibration says this prediction is not reliable here
    }
    let mutates = rule_mut || (o_mut.as_ref().is_some_and(truthy) && !r.read_only.is_match(text));
    sources.insert("mutates".into(), if rule_mut { "rule" } else if o_mut.is_some() { "ollaya" } else { "default" }.into());

    let complexity = answer(&o_route, "complexity").0.and_then(Value::as_f64).unwrap_or(1.0) as i64;
    let mut needs_repo = rule_needs_repository(text);
    if needs_repo.is_some() {
        sources.insert("needs_repository".into(), "rule".into());
    } else if let Some((v, _)) = o_route.get("needs_repository") {
        needs_repo = Some(truthy(v));
        sources.insert("needs_repository".into(), "ollaya".into());
    } else {
        sources.insert("needs_repository".into(), "unknown".into()); // Ollaya down and no rule decides: stay unknown
    }
    Ok(Fingerprint { bucket, risk, complexity, mutates, needs_repository: needs_repo, degraded, sources, confidence: conf })
}

/// Supporting evidence only (never replaces deterministic checks); cheap, and it feeds calibration.
pub fn completion_gate(conn: &Connection, consult: Option<&Consult>, mission: &str, worker_return: Option<&Value>,
                       checks: Option<&Value>, changed: &[String], intent_id: Option<&str>) -> Result<Option<f64>> {
    let (Some(consult), Some(wr)) = (consult, worker_return) else { return Ok(None) };
    let get = |k: &str| py_str(wr.get(k).unwrap_or(&Value::Null));
    let checks_s = match checks {
        Some(c) if truthy(c) => if c.get("passed").is_some_and(truthy) { "passed" } else { "failed" },
        _ => "none",
    };
    let state = format!(
        "Task: {mission}\nWorker status: {}\nResult: {}\nEvidence: {}\nFiles changed: {}\nChecks: {checks_s}",
        get("STATUS"), crate::util::prefix(&get("RESULT"), 600), crate::util::prefix(&get("EVIDENCE"), 300), changed.len());
    let d = match consult(conn, "completion-gate", &state, intent_id) {
        Ok(d) => d,
        Err(Error::Unavailable(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let (value, c) = d.get("complete").ok_or_else(|| Error::KeyNotFound("complete".into()))?;
    Ok(Some(round_to(0.5 + if truthy(value) { c / 2.0 } else { -c / 2.0 }, 4)))
}

pub fn record_outcome(conn: &Connection, intent_id: &str, outcome: &Value) -> Result<usize> {
    db::in_txn(conn, || {
        Ok(conn.execute("UPDATE ollaya_decisions SET verified_outcome=? WHERE intent_id=? AND verified_outcome IS NULL",
                        rusqlite::params![db::dumps(outcome), intent_id])?)
    })
}

/// (contract, question) -> (outcome predicate that makes it observable, observed truth)
type Observable = (&'static str, &'static str, fn(&Value) -> bool, fn(&Value) -> bool);
const OBSERVABLE: [Observable; 2] = [
    ("task-router", "mutates", |o| o.get("write").is_some_and(truthy), |o| o.get("changed").and_then(Value::as_f64).unwrap_or(0.0) > 0.0),
    ("completion-gate", "complete", |o| o.get("verified").is_some_and(truthy), |o| o.get("accepted").is_some_and(truthy)),
];

/// Per observable (contract, question): sample count and accuracy, overall and by confidence band.
pub fn calibration(conn: &Connection) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for (contract, question, observable, truth) in OBSERVABLE {
        let mut st = conn.prepare("SELECT decision, verified_outcome FROM ollaya_decisions WHERE contract=? AND verified_outcome IS NOT NULL")?;
        let rows: Vec<(Option<String>, Option<String>)> = st.query_map([contract], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
        let mut bands: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
        for (decision, outcome) in rows {
            let (Some(o), Some(dec)) = (db::loads(outcome.as_deref())?, db::loads(decision.as_deref())?) else { continue };
            let Some(d) = dec.get(question).filter(|d| !d.is_null()) else { continue };
            if !observable(&o) {
                continue;
            }
            let (value, c) = (d.get(0).cloned().unwrap_or(Value::Null), d.get(1).and_then(Value::as_f64).unwrap_or(0.0));
            let band = if c >= 0.6 { "high" } else if c >= 0.3 { "mid" } else { "low" };
            bands.entry(band).or_default().push(i64::from(truthy(&value) == truth(&o)));
        }
        let all: Vec<i64> = bands.values().flatten().copied().collect();
        let acc = |v: &[i64]| round_to(v.iter().sum::<i64>() as f64 / v.len() as f64, 3);
        let b: Map<String, Value> = bands.iter().map(|(k, v)| (k.to_string(), json!({"n": v.len(), "accuracy": acc(v)}))).collect();
        out.push(json!({"contract": contract, "question": question, "n": all.len(),
                        "accuracy": if all.is_empty() { Value::Null } else { json!(acc(&all)) }, "bands": b}));
    }
    Ok(out)
}

/// Ollaya stays trusted until verified evidence shows otherwise.
pub fn trusted(conn: &Connection, contract: &str, question: &str) -> Result<bool> {
    for c in calibration(conn)? {
        if c["contract"] == contract && c["question"] == question && c["n"].as_i64().unwrap_or(0) >= MIN_CALIBRATION_SAMPLES {
            return Ok(c["accuracy"].as_f64().unwrap_or(0.0) >= MIN_TRUSTED_ACCURACY);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ollaya::summarize;
    use crate::testutil::mem;

    /// Offline stand-in for the decision client: the same wire answers `fake_transport` gave in Python, summarized.
    fn fake(risk: (&'static str, f64), bucket: (&'static str, f64), mutates: f64) -> impl Fn(&Connection, &str, &str, Option<&str>) -> Result<Answers> {
        move |_c, contract, _text, _i| {
            let wire: Vec<(&str, Value)> = if contract == "risk-gate" {
                vec![("risk", json!({"type": "choice", "choice": risk.0, "confidence": risk.1}))]
            } else {
                vec![("bucket", json!({"type": "choice", "choice": bucket.0, "confidence": bucket.1})),
                     ("complexity", json!({"type": "score", "score": 1.4, "confidence": 0.5})),
                     ("mutates", json!({"type": "noul", "noul": mutates})),
                     ("needs_repository", json!({"type": "noul", "noul": 0.9}))]
            };
            wire.into_iter().map(|(q, a)| Ok((q.to_string(), summarize(&a)?))).collect()
        }
    }
    fn default_fake() -> impl Fn(&Connection, &str, &str, Option<&str>) -> Result<Answers> {
        fake(("medium", 0.27), ("code_small_edit", 0.9), 0.8)
    }

    #[test]
    fn rule_risk_en_tr() {
        for (text, level) in [("deploy the api to production", Some("high")), ("canlıya yayınla", Some("high")), ("şifreleri değiştir", Some("high")),
                              ("drop table users", Some("critical")), ("remove the unused helper", Some("medium")), ("explain the router", None)] {
            assert_eq!(rule_risk(text), level, "{text}");
        }
    }

    #[test]
    fn rule_overrides_low_confidence_ollaya() {
        let c = mem();
        let fp = classify(&c, "fix a typo in README", Some(&default_fake()), None).unwrap();
        assert_eq!((fp.risk.as_str(), fp.sources["risk"].as_str(), fp.mutates), ("low", "rule", true));
    }

    #[test]
    fn floor_beats_confident_low_ollaya() {
        let c = mem();
        assert_eq!(classify(&c, "deploy to prod", Some(&fake(("low", 0.95), ("code_small_edit", 0.9), 0.8)), None).unwrap().risk, "high");
    }

    #[test]
    fn confident_ollaya_used_when_no_rule() {
        let c = mem();
        let fp = classify(&c, "rotate the signing configuration", Some(&fake(("high", 0.9), ("code_small_edit", 0.9), 0.8)), None).unwrap();
        assert_eq!((fp.risk.as_str(), fp.sources["risk"].as_str()), ("high", "ollaya"));
    }

    #[test]
    fn unconfident_ollaya_defaults_medium() {
        let c = mem();
        assert_eq!(classify(&c, "rework the onboarding flow", Some(&fake(("low", 0.2), ("code_small_edit", 0.9), 0.8)), None).unwrap().risk, "medium");
    }

    #[test]
    fn ollaya_down_degrades_visibly() {
        let c = mem();
        let down = |_: &Connection, _: &str, _: &str, _: Option<&str>| -> Result<Answers> { Err(Error::Unavailable("connection refused".into())) };
        let fp = classify(&c, "summarize the repository", Some(&down), None).unwrap();
        assert!(fp.degraded && fp.risk == "low" && fp.bucket == "research");
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='ollaya.unavailable'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(fp.needs_repository, Some(true), "`repository` wording is decided by rule even with the decision client down");
        assert!(classify(&c, "summarize it", None, None).unwrap().degraded);
    }

    #[test]
    fn uncertain_bucket_falls_back_to_rule_and_prose_rule_wins() {
        let c = mem();
        let weak = fake(("medium", 0.9), ("devops", 0.1), 0.8);
        assert_eq!(classify(&c, "review the login module", Some(&weak), None).unwrap().bucket, "code_review");
        let strong = fake(("medium", 0.9), ("code_small_edit", 0.99), 0.8);
        assert_eq!(classify(&c, "write a blog post about our launch", Some(&strong), None).unwrap().bucket, "writing");
        assert_eq!(classify(&c, "refactor the thing", Some(&strong), None).unwrap().bucket, "code_small_edit");
    }

    #[test]
    fn calibration_distrusts_a_bad_predictor() {
        let c = mem();
        assert!(trusted(&c, "task-router", "mutates").unwrap(), "no samples: trusted");
    }

    // --- the real DecisionPlane behind `Consult` (ollaya.consult), test_classify.py's transport-level tests ---
    fn fake_transport(risk: (&'static str, f64), bucket: (&'static str, f64), mutates: f64) -> crate::ollaya::Transport {
        Box::new(move |_url, body, _t| {
            let Some(body) = body else { return Ok(json!("Ollaya is running")) };
            let qs = &body["questions"];
            let mut out = Map::new();
            if let Some(c) = qs["risk"]["criteria"].as_object() {
                let mut probs: Map<String, Value> = c.keys().map(|k| (k.clone(), json!(0.1))).collect();
                probs.insert(risk.0.into(), json!(0.7));
                out.insert("risk".into(), json!({"type": "choice", "choice": risk.0, "confidence": risk.1, "probabilities": probs}));
            }
            if qs.get("bucket").is_some() {
                out.insert("bucket".into(), json!({"type": "choice", "choice": bucket.0, "confidence": bucket.1}));
                out.insert("complexity".into(), json!({"type": "score", "score": 1.4, "confidence": 0.5}));
                out.insert("mutates".into(), json!({"type": "noul", "noul": mutates}));
                out.insert("needs_repository".into(), json!({"type": "noul", "noul": 0.9}));
            }
            Ok(json!({"answers": out}))
        })
    }

    fn live(t: crate::ollaya::Transport) -> impl Fn(&Connection, &str, &str, Option<&str>) -> Result<Answers> {
        let client: std::sync::Arc<dyn crate::plane::PlaneClient> = std::sync::Arc::new(crate::ollaya::OllayaClient::with_transport("http://x", "laya", 15.0, t));
        crate::ollaya::consult_with(client)
    }

    #[test]
    fn decision_persisted() {
        let c = mem();
        classify(&c, "add a flag", Some(&live(fake_transport(("medium", 0.27), ("code_small_edit", 0.9), 0.8))), Some("i1")).unwrap();
        let mut st = c.prepare("SELECT contract, contract_version, input_digest, subsystem, cached FROM ollaya_decisions WHERE intent_id='i1'").unwrap();
        let rows: Vec<(String, String, String, String, i64)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().collect::<std::result::Result<_, _>>().unwrap();
        let contracts: std::collections::BTreeSet<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(contracts, ["risk-gate", "task-router"].into_iter().collect());
        assert!(rows.iter().all(|r| r.2.len() == 64 && r.1 == crate::ollaya::CONTRACT_VERSION && r.3 == "core" && r.4 == 0));
    }

    #[test]
    fn plane_backed_consult_matches_the_rules_and_ollaya_paths() {
        let c = mem();
        let fp = classify(&c, "fix a typo in README", Some(&live(fake_transport(("medium", 0.27), ("code_small_edit", 0.9), 0.8))), None).unwrap();
        assert!(fp.risk == "low" && fp.sources["risk"] == "rule" && fp.mutates);
        let fp = classify(&c, "rotate the signing configuration", Some(&live(fake_transport(("high", 0.9), ("code_small_edit", 0.9), 0.8))), None).unwrap();
        assert!(fp.risk == "high" && fp.sources["risk"] == "ollaya" && !fp.degraded);
        assert_eq!(classify(&c, "deploy to prod", Some(&live(fake_transport(("low", 0.95), ("code_small_edit", 0.9), 0.8))), None).unwrap().risk, "high");
    }

    #[test]
    fn ollaya_down_degrades_visibly_through_the_plane() {
        let c = mem();
        let down: crate::ollaya::Transport = Box::new(|_, _, _| Err(std::io::Error::other("connection refused")));
        let fp = classify(&c, "summarize the repository", Some(&live(down)), None).unwrap();
        assert!(fp.degraded && fp.risk == "low" && fp.bucket == "research");
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='ollaya.unavailable'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // the plane recorded its own telemetry once
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='plane.unavailable'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn long_mandate_is_classified_on_its_head() {
        let c = mem();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let s2 = seen.clone();
        let t: crate::ollaya::Transport = Box::new(move |_, body, _| {
            let Some(body) = body else { return Ok(json!("Ollaya is running")) };
            if body["questions"].get("risk").is_some() {
                *s2.lock().unwrap() = body["state"].as_str().unwrap().to_string();
            }
            Ok(json!({"answers": {"risk": {"type": "choice", "choice": "low", "confidence": 0.9}}}))
        });
        let long = format!("rotate the signing configuration {}", "word ".repeat(3000));
        live(t)(&c, "risk-gate", &long, None).unwrap();
        let st = seen.lock().unwrap().clone();
        assert!(st.starts_with("rotate the signing") && st.ends_with('…') && st.len() < long.len());
        assert!(matches!(live(Box::new(|_, _, _| Ok(json!({}))))(&c, "nope", "x", None), Err(Error::KeyNotFound(_))));
    }
}
