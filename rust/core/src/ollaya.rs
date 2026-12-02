//! Port of ollaya.py: the mandatory typed decision plane client (choice / score / noul). Never a generator.
//!
//! `consult()` runs the legacy contracts through the DecisionPlane (plane.rs); `consult_with` binds a client for classify.
//! Request bodies are serialized with serde_json's sorted object keys; Python sent insertion order.
use crate::error::{Error, Result};
use serde_json::{json, Value};
use crate::plane::{self, AskOpts, DecisionPlane, Keep, Local, PlaneClient, Preset};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CONTRACT_VERSION: &str = "2026-10-05.1";

/// Bucket name -> description, in Python's dict order.
pub const BUCKETS: [(&str, &str); 14] = [
    ("planning", "plan, design or break down work"),
    ("research", "find, read, explain or summarize information without changing anything"),
    ("extraction", "pull structured data out of text or files"),
    ("code_small_edit", "a small local code or text edit in one place"),
    ("code_repo_change", "a code change spanning several files of a repository"),
    ("debugging", "find the cause of a bug, error or failure"),
    ("testing", "write or run tests"),
    ("code_review", "review existing code or a diff"),
    ("architecture", "system or architecture decisions"),
    ("devops", "build, deploy, infrastructure, CI or environment setup"),
    ("authorized_reverse_engineering", "analyze an owned binary or format for interoperability"),
    ("writing", "draft, edit, translate or summarize prose (docs, README, blog, email copy)"),
    ("data_analysis", "analyze a dataset, logs or metrics to produce findings"),
    ("other", "anything else"),
];

/// The legacy typed contracts (`CONTRACTS` in Python): contract name -> {question: spec}.
pub fn contracts() -> Value {
    let buckets: serde_json::Map<String, Value> = BUCKETS.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
    json!({
        "task-router": {
            "bucket": {"type": "choice", "criteria": buckets},
            "complexity": {"type": "score", "criteria": [
                "trivial: a lookup or one-liner", "easy: a few steps", "moderate: several steps",
                "hard: long multi-step work or specialist knowledge"]},
            "mutates": {"type": "noul", "criteria": {"yes": "completing this requires creating or changing files",
                                                     "no": "this only reads, analyzes or answers"}},
            "needs_repository": {"type": "noul", "criteria": {"yes": "needs access to a code repository", "no": "no repository needed"}},
        },
        "risk-gate": {
            "risk": {"type": "choice", "criteria": {
                "low": "read-only or trivially reversible, no side effects outside a scratch copy",
                "medium": "changes code or files that tests can check; reversible with version control",
                "high": "touches production, data, security, credentials, deployment or external systems",
                "critical": "irreversible loss of data, money or access is possible"}},
        },
        "stage-classifier": {
            "stage": {"type": "choice", "criteria": {
                "greenfield": "new project, little or no code yet", "prototype": "early experimental code",
                "active_development": "growing codebase under active development",
                "production": "deployed and used, stability matters", "maintenance": "mostly fixes and upkeep"}},
        },
        "completion-gate": {
            "complete": {"type": "noul", "criteria": {"yes": "the evidence shows the acceptance criteria are met",
                                                      "no": "the evidence does not show completion"}},
        },
        "spawn-controller": {
            "spawn": {"type": "noul", "criteria": {"yes": "another agent clearly adds value worth its coordination cost",
                                                   "no": "one executor is enough"}},
        },
        "frontier-gate": {
            "branch": {"type": "choice", "criteria": {
                "promising": "new evidence-supported progress", "novel": "a genuinely new direction",
                "duplicate": "repeats another branch", "dead_end": "no viable path",
                "needs_more_compute": "plausible but unresolved", "contradicts_existing": "conflicts with established findings"}},
        },
    })
}

/// `transport(url, body, timeout_s)`: GET when `body` is None, else POST JSON. Returns the parsed JSON (or the raw text
/// when it is not JSON). An `Err` stands for OSError / URLError.
pub type Transport = Box<dyn Fn(&str, Option<&Value>, f64) -> std::io::Result<Value> + Send + Sync>;

fn io_err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// The default transport (Python `_http`): plain HTTP via ureq with a global timeout; non-2xx is an error.
pub fn http(url: &str, body: Option<&Value>, timeout: f64) -> std::io::Result<Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs_f64(timeout))).build().into();
    let mut resp = match body {
        None => agent.get(url).call(),
        Some(b) => agent.post(url).header("Content-Type", "application/json").send(serde_json::to_string(b).map_err(io_err)?),
    }
    .map_err(io_err)?;
    let raw = resp.body_mut().read_to_string().map_err(io_err)?;
    Ok(serde_json::from_str(&raw).unwrap_or(Value::String(raw)))
}

/// Anything that can answer typed questions (the live client, or a scripted stand-in in tests).
pub trait Decider {
    /// `(answers, latency_ms, meta)`; meta carries what the server reported about the call, never invented.
    fn decide_full(&self, state: &Value, questions: &Value) -> Result<(Value, i64, Value)>;
}

pub struct OllayaClient {
    pub base_url: String,
    pub model: String,
    pub timeout: f64,
    transport: Transport,
    runtime: Mutex<Option<(Instant, Value)>>,
}

impl OllayaClient {
    pub fn new(base_url: &str, model: &str) -> Self {
        Self::with_transport(base_url, model, 15.0, Box::new(http))
    }

    pub fn with_transport(base_url: &str, model: &str, timeout: f64, transport: Transport) -> Self {
        Self { base_url: base_url.trim_end_matches('/').to_string(), model: model.to_string(), timeout, transport, runtime: Mutex::new(None) }
    }

    /// What is serving us right now: server version + digests of this model family. None when it cannot be read
    /// (callers then cannot bind a decision to a version, so they must not cache it).
    pub fn runtime(&self, ttl: Duration) -> Option<Value> {
        if let Some((t, fp)) = &*self.runtime.lock().unwrap() {
            if t.elapsed() < ttl {
                return Some(fp.clone());
            }
        }
        let fetch = || -> Option<Value> {
            let ver = (self.transport)(&format!("{}/api/version", self.base_url), None, 3.0).ok()?;
            let tags = (self.transport)(&format!("{}/api/tags", self.base_url), None, 3.0).ok()?;
            let family = self.model.split(':').next().unwrap_or_default();
            let mut models = serde_json::Map::new();
            for m in tags.get("models")?.as_array()? {
                let name = m.get("name")?.as_str()?;
                if name.split(':').next() == Some(family) {
                    models.insert(name.to_string(), m.get("digest")?.clone());
                }
            }
            Some(json!({"server": ver.get("version")?.clone(), "models": models}))
        };
        let fp = fetch()?;
        *self.runtime.lock().unwrap() = Some((Instant::now(), fp.clone()));
        Some(fp)
    }

    pub fn health(&self) -> bool {
        match (self.transport)(&format!("{}/", self.base_url), None, 3.0) {
            Ok(Value::String(s)) => s.contains("running"),
            Ok(other) => other.to_string().contains("running"),
            Err(_) => false,
        }
    }

    pub fn decide(&self, state: &Value, questions: &Value) -> Result<(Value, i64)> {
        let (a, l, _) = self.decide_full(state, questions)?;
        Ok((a, l))
    }
}

impl Decider for OllayaClient {
    fn decide_full(&self, state: &Value, questions: &Value) -> Result<(Value, i64, Value)> {
        let t0 = Instant::now();
        let body = json!({"model": self.model, "state": state, "questions": questions});
        let resp = (self.transport)(&format!("{}/api/decide", self.base_url), Some(&body), self.timeout).map_err(|e| Error::Unavailable(e.to_string()))?;
        let Some(answers) = resp.get("answers").filter(|_| resp.is_object()) else {
            let shown = match &resp {
                Value::String(s) => s.clone(),
                other => crate::util::py_str(other),
            };
            return Err(Error::Unavailable(format!("bad response: {}", crate::util::prefix(&shown, 200))));
        };
        let empty = json!({});
        let usage = Some(&resp["usage"]).filter(|u| crate::security::truthy(u)).unwrap_or(&empty);
        let g = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
        let meta = json!({"state_truncated": g(&resp, "state_truncated"), "input_tokens": g(usage, "input_tokens"),
                          "output_tokens": g(usage, "output_tokens"), "effective_model": g(&resp, "model"), "routing": g(&resp, "routing")});
        Ok((answers.clone(), t0.elapsed().as_millis() as i64, meta))
    }
}

/// Ask one legacy contract through the DecisionPlane (persisted, budgeted, uncached). Any unavailable flavour
/// (budget, too large, queue, ...) surfaces as `Error::Unavailable`, which `classify` degrades on.
pub fn consult(conn: &rusqlite::Connection, client: &Arc<dyn PlaneClient>, contract: &str, state: &str, intent_id: Option<&str>,
               task_id: Option<&str>) -> Result<crate::classify::Answers> {
    let spec = contracts().get(contract).cloned().ok_or_else(|| Error::KeyNotFound(contract.to_string()))?;
    let preset = Preset::new(contract, CONTRACT_VERSION, spec);
    // a long mandate is classified on its head (the objective comes first), an explicit reduction owned by this caller
    let reduce = |st: &Value, n: i64| match st {
        Value::String(s) => Value::String(plane::fit(s, n, Keep::Head, false)),
        other => other.clone(),
    };
    let mut o = AskOpts::new("core");
    o.intent_id = intent_id.map(str::to_string);
    o.task_id = task_id.map(str::to_string);
    o.cache = false;
    o.reduce = Some(&reduce);
    let pl = DecisionPlane::new(Local(conn), Some(client.clone()), false);
    let d = pl.ask(&preset, &Value::String(state.to_string()), &o)?;
    Ok(d.answers.into_iter().map(|(q, a)| (q, (a.value, a.confidence))).collect())
}

/// The `classify::Consult` for a live client: `classify(conn, text, Some(&consult_with(client)), intent_id)`.
pub fn consult_with(client: Arc<dyn PlaneClient>) -> impl Fn(&rusqlite::Connection, &str, &str, Option<&str>) -> Result<crate::classify::Answers> {
    move |conn, contract, state, intent_id| consult(conn, &client, contract, state, intent_id, None)
}

/// `(value, confidence)` for one typed answer.
pub fn summarize(answer: &Value) -> Result<(Value, f64)> {
    let conf = |d: f64| answer.get("confidence").and_then(|c| c.as_f64()).unwrap_or(d);
    let need = |k: &str| answer.get(k).cloned().ok_or_else(|| Error::KeyNotFound(k.to_string()));
    Ok(match answer.get("type").and_then(|t| t.as_str()) {
        Some("choice") => (need("choice")?, conf(0.0)),
        Some("score") => {
            let s = need("score")?.as_f64().ok_or_else(|| Error::Value("score is not a number".into()))?;
            (json!(crate::util::round_int(s)), conf(0.0))
        }
        Some("noul") => {
            let p = need("noul")?.as_f64().ok_or_else(|| Error::Value("noul is not a number".into()))?;
            (json!(p >= 0.5), (p - 0.5).abs() * 2.0)
        }
        _ => (Value::Null, 0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    type Calls = Arc<Mutex<Vec<(String, Option<Value>)>>>;

    fn client(model: &str, handler: impl Fn(&str, Option<&Value>) -> std::io::Result<Value> + Send + Sync + 'static) -> (OllayaClient, Calls) {
        let calls: Calls = Arc::default();
        let c2 = calls.clone();
        let t: Transport = Box::new(move |url, body, _| {
            c2.lock().unwrap().push((url.to_string(), body.cloned()));
            handler(url, body)
        });
        (OllayaClient::with_transport("http://x:1/", model, 15.0, t), calls)
    }

    #[test]
    fn decide_full_reports_what_the_server_said() {
        let (c, calls) = client("laya", |_, _| {
            Ok(json!({"answers": {"q": {"type": "noul", "noul": 0.9}}, "state_truncated": false, "usage": {"input_tokens": 12, "output_tokens": 3},
                      "model": "laya:en", "routing": {"a": 1}}))
        });
        let (a, _lat, meta) = c.decide_full(&json!("s"), &json!({"q": {}})).unwrap();
        assert_eq!(a["q"]["noul"], 0.9);
        assert_eq!(meta, json!({"state_truncated": false, "input_tokens": 12, "output_tokens": 3, "effective_model": "laya:en", "routing": {"a": 1}}));
        let (url, body) = calls.lock().unwrap()[0].clone();
        assert_eq!(url, "http://x:1/api/decide");
        assert_eq!(body.unwrap(), json!({"model": "laya", "state": "s", "questions": {"q": {}}}));
    }

    #[test]
    fn unavailable_on_transport_failure_or_bad_response() {
        let (down, _) = client("laya", |_, _| Err(std::io::Error::other("refused")));
        assert!(matches!(down.decide_full(&json!("s"), &json!({})), Err(Error::Unavailable(m)) if m == "refused"));
        let (bad, _) = client("laya", |_, _| Ok(json!({"nope": 1})));
        assert!(matches!(bad.decide_full(&json!("s"), &json!({})), Err(Error::Unavailable(m)) if m.starts_with("bad response:")));
        let (text, _) = client("laya", |_, _| Ok(json!("<html>")));
        assert!(matches!(text.decide(&json!("s"), &json!({})), Err(Error::Unavailable(m)) if m == "bad response: <html>"));
    }

    #[test]
    fn runtime_fingerprint_is_cached_and_only_this_models_family() {
        let (c, calls) = client("laya:latest", |url, _| {
            Ok(if url.ends_with("/api/version") { json!({"version": "0.7.1"}) } else {
                json!({"models": [{"name": "laya:en", "digest": "d1"}, {"name": "laya:multilingual", "digest": "d2"}, {"name": "other:x", "digest": "d3"}]})
            })
        });
        let fp = c.runtime(Duration::from_secs(300)).unwrap();
        assert_eq!(fp, json!({"server": "0.7.1", "models": {"laya:en": "d1", "laya:multilingual": "d2"}}));
        c.runtime(Duration::from_secs(300)).unwrap();
        assert_eq!(calls.lock().unwrap().len(), 2); // second call served from the cache
        let (broken, _) = client("laya", |_, _| Ok(json!({"unexpected": true})));
        assert!(broken.runtime(Duration::from_secs(300)).is_none());
    }

    #[test]
    fn health_looks_for_running() {
        let (up, _) = client("laya", |_, _| Ok(json!("Ollaya is running")));
        assert!(up.health());
        let (down, _) = client("laya", |_, _| Err(std::io::Error::other("x")));
        assert!(!down.health());
    }

    #[test]
    fn summarize_matches_python_semantics() {
        assert_eq!(summarize(&json!({"type": "choice", "choice": "low", "confidence": 0.8})).unwrap(), (json!("low"), 0.8));
        assert_eq!(summarize(&json!({"type": "choice", "choice": "low"})).unwrap(), (json!("low"), 0.0));
        assert_eq!(summarize(&json!({"type": "score", "score": 2.5, "confidence": 0.5})).unwrap(), (json!(2), 0.5)); // banker's rounding
        assert_eq!(summarize(&json!({"type": "score", "score": 3.5})).unwrap().0, json!(4));
        assert_eq!(summarize(&json!({"type": "noul", "noul": 0.9})).unwrap(), (json!(true), 0.8));
        assert_eq!(summarize(&json!({"type": "noul", "noul": 0.25})).unwrap(), (json!(false), 0.5));
        assert_eq!(summarize(&json!({"type": "weird"})).unwrap(), (Value::Null, 0.0));
        assert!(matches!(summarize(&json!({"type": "choice"})), Err(Error::KeyNotFound(_))));
    }

    #[test]
    fn contracts_cover_every_bucket_and_all_legacy_gates() {
        let c = contracts();
        assert_eq!(c["task-router"]["bucket"]["criteria"].as_object().unwrap().len(), BUCKETS.len());
        for k in ["task-router", "risk-gate", "stage-classifier", "completion-gate", "spawn-controller", "frontier-gate"] {
            assert!(c[k].is_object(), "{k}");
        }
        assert_eq!(c["task-router"]["complexity"]["criteria"].as_array().unwrap().len(), 4);
    }
}
