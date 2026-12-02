//! Port of window.py: the decision window: how much state + question one Ollaya decision can safely hold.
//! Measured, never assumed. Nothing here truncates anything: the DecisionPlane compares and fails visibly.
use crate::error::{Error, Result};
use crate::ollaya::Decider;
use crate::util::round_to;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

pub struct Row {
    pub window: i64,
    pub server: &'static str,
    pub digest: &'static str,
}

/// measured 2026-10-07 against Ollaya 0.7.1: smallest input where state_truncated flips to true, per effective model
pub const WINDOWS: [(&str, Row); 2] = [
    ("laya:en", Row { window: 512, server: "0.7.1", digest: "9e5247e3c4f50122c3f8decd0bb1369dae719538582ae882436852e36e700c80" }),
    ("laya:multilingual", Row { window: 1024, server: "0.7.1", digest: "d4bbd188073b7b47a2e58d18eb2132354fa8a14feb1030a01e91494f7cacc8c7" }),
];
/// requested name -> the effective models the server may route it to (measured: `routing` in the response)
pub const ROUTERS: [(&str, [&str; 2]); 2] = [("laya", ["laya:en", "laya:multilingual"]), ("laya:latest", ["laya:en", "laya:multilingual"])];
/// tokens kept free of the window: estimator error, server-side framing, a longer question next time
pub const HEADROOM: i64 = 32;
/// measured fixed framing per decision (31 for an empty state with a one-line question)
pub const SCAFFOLD: i64 = 32;
/// an unproven / unknown model is held to the smallest known window
pub const FALLBACK: i64 = 512;

static RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z]+\d[A-Za-z0-9]*|\d[A-Za-z0-9]*[A-Za-z][A-Za-z0-9]*|[A-Za-z]+|\d|\n|[ \t]+|[^\sA-Za-z\d]|\s").unwrap()
});

/// Pessimistic token count: prose words ~3 letters/token, mixed alphanumerics, digits, punctuation, newlines and
/// indentation 1/char, non-ASCII 2/char; then +10% and +4. Never below the server's count on the calibration corpus.
pub fn estimate(text: &str) -> i64 {
    let mut n: i64 = 0;
    for m in RUN.find_iter(text) {
        let s = m.as_str();
        let first = s.chars().next().unwrap();
        if s.is_ascii() && s.chars().all(|c| c.is_ascii_alphabetic()) {
            n += (s.len() as i64 + 2) / 3;
        } else if s.is_ascii() && first.is_ascii_alphanumeric() {
            n += s.len() as i64;
        } else if first == ' ' || first == '\t' {
            n += if s.chars().count() == 1 { 0 } else { s.chars().count() as i64 };
        } else if !s.is_ascii() {
            n += 2;
        } else {
            n += 1;
        }
    }
    (n as f64 * 1.1) as i64 + 4
}

/// `estimate` of anything: strings as they are, everything else through `db.dumps`.
pub fn estimate_value(v: &Value) -> i64 {
    match v {
        Value::String(s) => estimate(s),
        other => estimate(&crate::db::dumps(other)),
    }
}

/// Effective models a requested model can be answered by.
pub fn candidates(model: Option<&str>) -> Vec<String> {
    match model.filter(|m| !m.is_empty()) {
        None => vec![],
        Some(m) => match ROUTERS.iter().find(|(k, _)| *k == m) {
            Some((_, c)) => c.iter().map(|s| s.to_string()).collect(),
            None => vec![m.to_string()],
        },
    }
}

fn row(effective: &str) -> Option<&'static Row> {
    WINDOWS.iter().find(|(k, _)| *k == effective).map(|(_, r)| r)
}

/// Is the table row for this model measured on the model/server the runtime reports now?
/// `runtime`: `{"server": ..., "models": {effective: digest}}`.
pub fn proven(effective: &str, runtime: Option<&Value>) -> bool {
    let (Some(r), Some(rt)) = (row(effective), runtime.filter(|r| crate::security::truthy(r))) else { return false };
    rt.get("server").and_then(|s| s.as_str()) == Some(r.server) && rt.get("models").and_then(|m| m.get(effective)).and_then(|d| d.as_str()) == Some(r.digest)
}

/// (hard window tokens, proven). Unproven or unknown -> the smallest measured window, never a guess upward.
pub fn window_for(effective: Option<&str>, runtime: Option<&Value>) -> (i64, bool) {
    if let Some(r) = effective.and_then(row) {
        if runtime.is_none() || proven(effective.unwrap(), runtime) {
            return (r.window, runtime.is_some());
        }
    }
    (FALLBACK, false)
}

/// Safe budget for ONE decision (state + one question + framing) before the call, when the route is not yet known:
/// the smallest window among everything `model` may route to.
pub fn limit(model: Option<&str>, runtime: Option<&Value>) -> Value {
    let cands = candidates(model);
    let wins: Vec<(i64, bool)> = if cands.is_empty() { vec![window_for(None, runtime)] } else { cands.iter().map(|c| window_for(Some(c), runtime)).collect() };
    let window = wins.iter().map(|w| w.0).min().unwrap();
    let cand_json: Vec<Value> = if cands.is_empty() { vec![Value::Null] } else { cands.iter().map(|c| json!(c)).collect() };
    json!({"window": window, "safe": window - HEADROOM, "proven": wins.iter().all(|w| w.1) && runtime.is_some(), "candidates": cand_json})
}

/// Estimated tokens for the state and for the largest single question (every question re-reads the state).
pub fn cost(state: &Value, questions: &Map<String, Value>) -> Value {
    let q = questions.values().map(estimate_value).max().unwrap_or(0);
    let s = estimate_value(state);
    json!({"state": s, "question": q, "total": s + q + SCAFFOLD})
}

// --- live calibration: the proof that WINDOWS and estimate() still hold ------------------------------------------------
pub fn probe_q() -> Value {
    json!({"type": "noul", "instructions": "Is this about code?", "criteria": {"yes": "code", "no": "not code"}})
}
pub const PROBES: [(&str, &str); 8] = [
    ("prose", "The quick brown fox jumps over the lazy dog while the committee reviews budget items. "),
    ("code", "def f(x):\n    return {k: v for k, v in x.items() if v is not None}  # filter\n"),
    ("json", "{\"a\": [1, 2, 3], \"k\": {\"x\": null, \"y\": \"z\"}}"),
    ("turkish", "Bu hatayı düzeltmek için önce günlük kayıtlarını inceleyip sonra testleri çalıştırın. "),
    ("hex", "9e5247e3c4f50122c3f8decd0bb1369dae719538582ae882436852e36e700c80"),
    ("digits", "1234567890"),
    ("indent", "        x\n"),
    ("cjk", "修复解析器中的错误并运行测试"),
];

/// Re-measure every effective model against the live server. `client_for(model)` returns a client pinned to that
/// model. Per model: the largest repeat count of each probe that is NOT truncated, the estimator's worst ratio
/// estimated/actual over probes and `corpus`, and whether the table row still matches the runtime. A report, no side effects.
pub fn calibrate(client_for: &dyn Fn(&str) -> Box<dyn Decider>, runtime: &Value, corpus: &[String]) -> Result<Value> {
    let mut models = Map::new();
    let mut all_ok = true;
    for (model, rowd) in &WINDOWS {
        let c = client_for(model);
        let run = |state: &str| -> Result<Value> {
            let (_, _, meta) = c.decide_full(&json!(state), &json!({"q": probe_q()}))?;
            Ok(meta)
        };
        let tokens = |m: &Value| m["input_tokens"].as_i64().ok_or_else(|| Error::Value("server reported no input_tokens".into()));
        let truncated = |m: &Value| m.get("state_truncated").is_some_and(crate::security::truthy);
        let base = tokens(&run("")?)?;
        let (mut edge, mut worst) = (Map::new(), 99.0f64);
        for (name, unit) in PROBES {
            let (mut lo, mut hi) = (1usize, 2usize);
            while !truncated(&run(&unit.repeat(hi))?) && hi < 4096 {
                hi *= 2;
            }
            while lo < hi {
                let mid = (lo + hi) / 2;
                if truncated(&run(&unit.repeat(mid))?) {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            let ok = if lo > 1 { run(&unit.repeat(lo - 1))? } else { run("")? };
            edge.insert(name.to_string(), json!({"ok_chars": unit.chars().count() * (lo - 1), "ok_tokens": ok["input_tokens"]}));
        }
        let texts: Vec<String> = PROBES.iter().map(|(_, u)| u.to_string()).chain(PROBES.iter().map(|(_, u)| u.repeat(5))).chain(corpus.iter().cloned()).collect();
        for text in texts {
            let meta = run(&text)?;
            if !truncated(&meta) {
                worst = worst.min(estimate(&text) as f64 / ((tokens(&meta)? - base).max(1)) as f64);
            }
        }
        let measured = edge.values().filter_map(|e| e["ok_tokens"].as_i64()).max().unwrap_or(0);
        let window_ok = measured <= rowd.window && measured >= rowd.window - HEADROOM;
        let worst_r = round_to(worst, 2);
        let binding = proven(model, Some(runtime));
        let estimator_safe = worst >= 1.0;
        models.insert(model.to_string(), json!({
            "window_ok": window_ok, "measured_max_ok_tokens": measured, "table_window": rowd.window, "edge": edge,
            "estimator_worst_ratio": worst_r, "estimator_safe": estimator_safe, "empty_state_tokens": base, "binding_current": binding
        }));
        all_ok &= window_ok && estimator_safe && binding;
    }
    Ok(json!({"runtime": runtime, "models": models, "ok": all_ok}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> Value {
        json!({"server": "0.7.1", "models": {"laya:en": WINDOWS[0].1.digest, "laya:multilingual": WINDOWS[1].1.digest}})
    }

    #[test]
    fn estimate_is_pessimistic_for_the_content_that_broke_the_old_chars_per_token_rule() {
        let json_like = r#"{"a": [1, 2, 3], "k": {"x": null, "y": "z"}}"#.repeat(20); // measured 1.7 chars/token on laya:en
        assert!(estimate(&json_like) as f64 >= json_like.len() as f64 / 1.7);
        assert!(estimate("修复解析器中的错误") >= 18 && estimate(&" ".repeat(80)) >= 80);
    }

    #[test]
    fn estimate_pins_against_python() {
        // values computed with window.estimate in Python
        assert_eq!(estimate(""), 4);
        assert_eq!(estimate("The quick brown fox jumps over the lazy dog"), 19);
        assert_eq!(estimate("def f(x):\n    return x"), 19);
        assert_eq!(estimate(PROBES[3].1), 67);
        assert_eq!(estimate(PROBES[0].1), 34);
        assert_eq!(estimate(PROBES[7].1), 34);
        assert_eq!(estimate(&crate::db::dumps(&json!({"b": [1, 2], "a": "x"}))), 24);
    }

    #[test]
    fn window_is_bound_to_model_and_runtime_version() {
        let r = rt();
        assert_eq!(limit(Some("laya"), Some(&r)), json!({"window": 512, "safe": 480, "proven": true, "candidates": ["laya:en", "laya:multilingual"]}));
        assert_eq!(window_for(Some("laya:multilingual"), Some(&r)), (1024, true));
        let mut changed = r.clone();
        changed["models"]["laya:multilingual"] = json!("new-digest");
        assert_eq!(window_for(Some("laya:multilingual"), Some(&changed)), (512, false)); // unproven: held to the smallest measured window
        let mut newer = r.clone();
        newer["server"] = json!("0.8.0");
        assert_eq!(window_for(Some("laya:en"), Some(&newer)), (512, false));
        assert_eq!(limit(Some("some-new-model"), None)["window"], FALLBACK);
        assert_eq!(limit(None, None), json!({"window": 512, "safe": 480, "proven": false, "candidates": [null]}));
        assert_eq!(window_for(Some("laya:multilingual"), None), (1024, false));
    }

    #[test]
    fn cost_counts_state_and_the_largest_question() {
        let qs = json!({"a": {"type": "noul"}, "b": "short"});
        let c = cost(&json!("hello"), qs.as_object().unwrap());
        assert_eq!(c["total"].as_i64().unwrap(), c["state"].as_i64().unwrap() + c["question"].as_i64().unwrap() + SCAFFOLD);
        assert_eq!(c["question"], estimate_value(&qs["a"]));
    }

    /// A fake server whose window is `win` tokens: counts estimate-free "tokens" as chars/3 and truncates beyond it.
    struct Fake {
        win: i64,
    }
    impl Decider for Fake {
        fn decide_full(&self, state: &Value, _q: &Value) -> Result<(Value, i64, Value)> {
            let t = state.as_str().unwrap_or("").chars().count() as i64 / 3 + 20;
            Ok((json!({}), 1, json!({"state_truncated": t > self.win, "input_tokens": t.min(self.win)})))
        }
    }

    #[test]
    fn calibrate_reports_per_model() {
        let r = rt();
        let rep = calibrate(&|m| Box::new(Fake { win: if m == "laya:en" { 512 } else { 1024 } }), &r, &[]).unwrap();
        for m in ["laya:en", "laya:multilingual"] {
            let e = &rep["models"][m];
            assert_eq!(e["binding_current"], true);
            assert_eq!(e["table_window"], if m == "laya:en" { 512 } else { 1024 });
            let (m, w) = (e["measured_max_ok_tokens"].as_i64().unwrap(), e["table_window"].as_i64().unwrap());
            assert!(m <= w && m >= w - HEADROOM);
            assert_eq!(e["window_ok"], true);
        }
        assert!(rep["models"]["laya:en"]["edge"]["prose"]["ok_chars"].as_u64().unwrap() > 0);
    }
}
