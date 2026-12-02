//! Ports of tests/test_plane.py, test_plane_window.py, test_laya_admission.py, test_laya_metrics.py (non-daemon/cli)
//! and test_validate_laya_load.py (non-daemon).
use super::*;
use crate::testutil::mem;
use crate::testutil::scripted::*;
use std::sync::atomic::AtomicBool;

type Pl = DecisionPlane<Shared>;

fn p_preset() -> Preset {
    Preset::new("t-preset", "1", json!({"a": noul("q?", "y", "n"), "b": choice("which?", json!({"x": "x", "y": "y"}))}))
}
fn w_preset() -> Preset {
    Preset::new("w-preset", "1", json!({"a": noul("q?", "y", "n"), "b": choice("which?", json!({"x": "x", "y": "y"}))}))
}
fn one_q(name: &str) -> Preset {
    Preset::new(name, "1", json!({"a": noul("ok?", "y", "n")}))
}
fn ans(_: &Value, _: &Value) -> Value {
    json!({"a": noul_ans(0.9), "b": choice_ans("x", json!({"x": 0.7, "y": 0.3}))})
}
fn one_ans() -> Value {
    json!({"a": noul_ans(0.9)})
}
fn s(x: &str) -> Value {
    json!(x)
}
fn big() -> Value {
    s(&"def f(x):\n    return {k: v for k, v in x.items() if v is not None}  # filter\n".repeat(60))
}
fn plane_of(c: &Arc<Scripted>) -> Pl {
    let cl: Arc<dyn PlaneClient> = c.clone();
    DecisionPlane::new(Shared::new(mem()), Some(cl), true)
}
fn plane_nocache(c: &Arc<Scripted>, inflight: i64, queue: i64, timeout: Option<f64>) -> Pl {
    let cl: Arc<dyn PlaneClient> = c.clone();
    DecisionPlane::new(Shared::new(mem()), Some(cl), false).with_limits(Some(inflight), Some(queue), timeout)
}
fn count(p: &Pl, sql: &str) -> i64 {
    p.db.with(|c| c.query_row(sql, [], |r| r.get(0)).unwrap())
}
fn ask(p: &Pl, preset: &Preset, state: &str, sub: &str) -> AskResult<Decision> {
    p.ask(preset, &s(state), &AskOpts::new(sub))
}
fn ask_p(p: &Pl, preset: &Preset, state: &str, sub: &str, pri: &str) -> AskResult<Decision> {
    let mut o = AskOpts::new(sub);
    o.priority = Some(pri.into());
    p.ask(preset, &s(state), &o)
}
fn set_cfg(p: &Pl, key: &str, v: Value) {
    p.db.with(|c| db::set_config(c, key, &v, "test", "active").unwrap());
}
fn kind<T: std::fmt::Debug>(r: AskResult<T>) -> Option<Kind> {
    r.unwrap_err().kind()
}

/// threading.Event
struct Event(Mutex<bool>, Condvar);
impl Event {
    fn new() -> Arc<Event> {
        Arc::new(Event(Mutex::new(false), Condvar::new()))
    }
    fn set(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
    fn wait(&self, secs: f64) -> bool {
        let g = self.0.lock().unwrap();
        *self.1.wait_timeout_while(g, Duration::from_secs_f64(secs), |s| !*s).unwrap().0
    }
}
fn until(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// --- test_plane.py ----------------------------------------------------------------------------------------------------
#[test]
fn ask_persists_everything_needed_for_calibration() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = p_preset();
    let mut o = AskOpts::new("t");
    o.ref_ = Some(("run".into(), "run_1".into()));
    let d = pl.ask(&p, &s("state one"), &o).unwrap();
    assert_eq!(d["a"].value, json!(true));
    assert_eq!(d["b"].value, json!("x"));
    assert_eq!(d["b"].p, 0.7);
    pl.db.with(|conn| {
        let r: (String, String, String, String, String, i64, String, String, i64, i64, i64) = conn
            .query_row(
                "SELECT contract, contract_version, subsystem, ref_type, ref_id, cached, input_digest, question_hash, latency_ms, state_truncated, \
                 length(input_digest) FROM ollaya_decisions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?)),
            )
            .unwrap();
        assert_eq!((r.0.as_str(), r.1.as_str(), r.2.as_str(), r.3.as_str(), r.4.as_str(), r.5), ("t-preset", "1", "t", "run", "run_1", 0));
        assert!(r.10 == 64 && r.7 == p.qhash() && r.8 == 5 && r.9 == 0);
        let answers: String = conn.query_row("SELECT answers FROM ollaya_decisions", [], |r| r.get(0)).unwrap();
        assert_eq!(db::loads(Some(&answers)).unwrap().unwrap()["b"]["probabilities"]["x"], json!(0.7));
        record_outcome(conn, ("run", "run_1"), &json!({"bad": false}), None).unwrap();
        let vo: Option<String> = conn.query_row("SELECT verified_outcome FROM ollaya_decisions", [], |r| r.get(0)).unwrap();
        assert!(vo.is_some());
    });
}

#[test]
fn identical_ask_is_cached_and_counts_no_call() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = p_preset();
    ask(&pl, &p, "same", "t").unwrap();
    let d = ask(&pl, &p, "same", "t").unwrap();
    assert!(d.cached && c.n_calls() == 1);
    ask(&pl, &p, "different", "t").unwrap();
    assert_eq!(c.n_calls(), 2);
    assert_eq!(pl.db.with(|conn| calls_last_hour(conn, "t").unwrap()), 2);
}

#[test]
fn preset_version_change_misses_cache() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = p_preset();
    ask(&pl, &p, "s", "t").unwrap();
    ask(&pl, &Preset::new("t-preset", "2", p.questions_value()), "s", "t").unwrap();
    assert_eq!(c.n_calls(), 2);
}

#[test]
fn budget_blocks_and_degrades_visibly() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = p_preset();
    set_cfg(&pl, "plane.budget", json!({"t": {"calls_per_hour": 2}}));
    ask(&pl, &p, "1", "t").unwrap();
    ask(&pl, &p, "2", "t").unwrap();
    assert_eq!(kind(ask(&pl, &p, "3", "t")), Some(Kind::BudgetExceeded));
    assert!(pl.try_ask(&p, &s("4"), &AskOpts::new("t")).unwrap().is_none());
    assert!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.budget_exceeded'") >= 1);
    assert!(ask(&pl, &p, "1", "t").unwrap().cached); // cached answers stay free past the budget
}

#[test]
fn unavailable_is_fail_safe() {
    let down = Scripted::full(|_, _| Err(Error::Unavailable("down".into())));
    let p = p_preset();
    assert!(plane_of(&down).try_ask(&p, &s("s"), &AskOpts::new("t")).unwrap().is_none());
    let none: Pl = DecisionPlane::new(Shared::new(mem()), None, true);
    assert!(none.try_ask(&p, &s("s"), &AskOpts::new("t")).unwrap().is_none());
}

#[test]
fn ask_many_batches_with_cache_and_budget() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = p_preset();
    ask(&pl, &p, "s0", "t").unwrap();
    let out = pl.ask_many(&p, &[s("s0"), s("s1"), s("s2")], &AskOpts::new("t"), 2).unwrap();
    assert_eq!(out.iter().map(|o| o.as_ref().unwrap().cached).collect::<Vec<_>>(), [true, false, false]);
    assert_eq!(c.n_calls(), 3);
    set_cfg(&pl, "plane.budget", json!({"t": {"calls_per_hour": 4}}));
    let out = pl.ask_many(&p, &[s("n1"), s("n2"), s("n3")], &AskOpts::new("t"), 4).unwrap();
    assert_eq!(out.iter().filter(|o| o.is_some()).count(), 1); // 4 - 3 already spent
}

#[test]
fn modes_are_versioned_and_reversible() {
    let conn = mem();
    assert_eq!(mode(&conn, "completion_gate").unwrap(), "shadow");
    assert_eq!(mode(&conn, "code_security").unwrap(), "enforce");
    set_mode(&conn, "completion_gate", "enforce", "calibrated").unwrap();
    assert_eq!(mode(&conn, "completion_gate").unwrap(), "enforce");
    set_mode(&conn, "completion_gate", "shadow", "regression").unwrap();
    assert_eq!(mode(&conn, "completion_gate").unwrap(), "shadow");
    let n: i64 = conn.query_row("SELECT count(*) FROM config_versions WHERE key='plane.mode.completion_gate'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 2);
    assert!(matches!(set_mode(&conn, "completion_gate", "yolo", "x"), Err(Error::Value(_))));
}

#[test]
fn findings_report_confusion_matrix() {
    let conn = mem();
    for (i, (blocked, bad)) in [(1, 1), (1, 0), (0, 1), (0, 0), (0, 0)].into_iter().enumerate() {
        let r = format!("r{i}");
        record_finding(&conn, "g", Some(("run", &r)), &Finding { verdict: "v", would_block: blocked == 1, ..Default::default() }).unwrap();
        record_outcome(&conn, ("run", &r), &json!({"bad": bad == 1}), None).unwrap();
    }
    let r = findings_report(&conn, "g").unwrap();
    assert_eq!((r["tp"].as_i64(), r["fp"].as_i64(), r["fn"].as_i64(), r["tn"].as_i64()), (Some(1), Some(1), Some(1), Some(2)));
    assert_eq!(r["precision"], json!(0.5));
    assert_eq!(r["recall"], json!(0.5));
    assert_eq!(r["false_positive_rate"], json!(round_to(1.0 / 3.0, 3)));
}

#[test]
fn hunch_like_api() {
    let c = Scripted::new(|_, _| json!({"q": noul_ans(0.8)}));
    let pl = plane_of(&c);
    assert_eq!(pl.chance("fraud", &json!({"x": 1}), "api").unwrap(), 0.8);
    assert!(pl.likely("fraud", &s("a")).unwrap() && pl.probably("fraud", &s("b")).unwrap() && !pl.almost_certainly("fraud", &s("c")).unwrap());
    let pl2 = plane_of(&Scripted::new(|_, _| json!({"q": choice_ans("spam", json!({"spam": 0.8, "ham": 0.2}))})));
    assert_eq!(pl2.pick(&[("spam", "junk"), ("ham", "fine")], &s("buy now"), DEFAULT_PICK_Q, "api").unwrap(), json!("spam"));
    let pl3 = plane_of(&Scripted::new(|_, _| json!({"q": score_ans(2, 3)})));
    let r = pl3.rate(&["calm", "frustrated", "livid"], &s("x"), DEFAULT_RATE_Q, "api").unwrap();
    assert!(r.level() == "livid" && r.at_least("livid", 0.8) && r.at_least("frustrated", 0.8));
}

#[test]
fn batch_decide_one_call_many_questions() {
    let c = Scripted::new(|_, _| json!({"urgent": noul_ans(0.92), "team": choice_ans("tech", json!({"tech": 0.85, "bill": 0.15})), "mood": score_ans(1, 3)}));
    let pl = plane_of(&c);
    let mut q = pl.decide(&s("mail"), "api");
    q.chance("urgent", "urgent?");
    q.pick("team", &[("tech", "bugs"), ("bill", "payments")], DEFAULT_PICK_Q);
    q.rate("mood", &["calm", "frustrated", "livid"], DEFAULT_RATE_Q);
    let q = q.run().unwrap();
    assert_eq!(c.n_calls(), 1);
    assert_eq!(q.chance("urgent"), Some(0.92));
    assert_eq!(q.pick("team"), Some(&json!("tech")));
    assert_eq!(q.rate("mood").unwrap().level(), "frustrated");
}

#[test]
fn status_reports_per_subsystem() {
    let pl = plane_of(&Scripted::new(ans));
    let p = p_preset();
    ask(&pl, &p, "a", "completion_gate").unwrap();
    ask(&pl, &p, "a", "completion_gate").unwrap();
    let st = pl.db.with(|c| status(c).unwrap());
    let s = st.iter().find(|x| x["subsystem"] == "completion_gate").unwrap();
    assert_eq!((s["mode"].as_str(), s["decisions"].as_i64(), s["cache_hits"].as_i64(), s["live_calls"].as_i64()), (Some("shadow"), Some(2), Some(1), Some(1)));
}

#[test]
fn truncated_state_is_recorded_never_cached_never_returned() {
    let c = Scripted::new(ans);
    c.patch.lock().unwrap().insert("state_truncated".into(), json!(true));
    let pl = plane_of(&c);
    let p = p_preset();
    assert_eq!(kind(ask(&pl, &p, "short state", "t")), Some(Kind::StateTruncated));
    assert_eq!(count(&pl, "SELECT state_truncated FROM ollaya_decisions"), 1);
    assert_eq!(count(&pl, "SELECT count(*) FROM decision_cache"), 0);
    assert!(pl.try_ask(&p, &s("short state"), &AskOpts::new("t")).unwrap().is_none());
    let mut o = AskOpts::new("t");
    o.allow_truncated = true;
    assert_eq!(pl.ask(&p, &s(&"x".repeat(100)), &o).unwrap().truncated, Some(true));
    assert_eq!(count(&pl, "SELECT count(*) FROM decision_cache"), 0); // even when the caller accepts it
    let out = pl.ask_many(&p, &[s(&"y".repeat(100))], &AskOpts::new("t"), 4).unwrap();
    assert!(out[0].is_none());
}

#[test]
fn fit_and_estimate() {
    assert!(est_tokens(&s("abc")) >= 3 && est_tokens(&json!({"a": "b".repeat(30)})) > 10);
    let long = "word ".repeat(3000);
    assert!(est_tokens(&s(&fit_default(&long))) <= STATE_TOKENS && fit_default(&long).ends_with('…'));
    assert!(fit(&long, 10, Keep::Tail, false).starts_with('…') && fit(&long, 10, Keep::Ends, false).contains("\n…\n"));
    assert_eq!(fit_default("short"), "short");
}

#[test]
fn promotion_requires_measured_evidence_and_is_reversible() {
    let conn = mem();
    assert!(matches!(promote(&conn, "g", "wishful", false), Err(Error::Permission(_))));
    assert_eq!(mode(&conn, "g").unwrap(), "shadow");
    for i in 0..40 {
        // 40 outcomes: 20 bad / 20 fine; the gate flags 18 bad, 2 fine
        let (bad, flagged) = (i < 20, i < 18 || (20..22).contains(&i));
        let r = format!("r{i}");
        record_finding(&conn, "g", Some(("run", &r)), &Finding { verdict: "v", would_block: flagged, ..Default::default() }).unwrap();
        record_outcome(&conn, ("run", &r), &json!({"bad": bad}), None).unwrap();
    }
    let r = promote(&conn, "g", "40 outcomes, precision 0.9", false).unwrap();
    assert!(r["ready"] == json!(true) && mode(&conn, "g").unwrap() == "enforce");
    set_mode(&conn, "g", "shadow", "regression observed").unwrap();
    assert_eq!(mode(&conn, "g").unwrap(), "shadow");
    promote(&conn, "completion_gate", "force it", true).unwrap();
    assert_eq!(mode(&conn, "completion_gate").unwrap(), "enforce");
    let reason: String = conn.query_row("SELECT reason FROM config_versions WHERE key='plane.mode.completion_gate'", [], |r| r.get(0)).unwrap();
    assert!(reason.contains("FORCED"));
}

#[test]
fn readiness_reasons_read_like_python() {
    let conn = mem();
    let r = readiness(&conn, "g", None).unwrap();
    assert_eq!(r["reasons"], json!(["0 verified outcomes < 30", "precision None < 0.7"]));
}

// --- test_plane_window.py ---------------------------------------------------------------------------------------------
#[test]
fn oversize_decision_fails_visibly_before_any_call() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = w_preset();
    let e = pl.ask(&p, &big(), &AskOpts::new("t")).unwrap_err();
    assert_eq!(e.kind(), Some(Kind::DecisionTooLarge));
    let i = e.info().unwrap().clone();
    assert!(i["estimated"].as_i64() > i["safe"].as_i64());
    assert_eq!((i["window"].as_i64(), i["preset"].as_str(), i["reduced"].as_bool()), (Some(window::FALLBACK), Some("w-preset"), Some(false)));
    assert!(e.to_string().starts_with("w-preset: needs ~") && e.to_string().contains("reduce the state, batch it, or pass reduce="));
    assert_eq!(c.n_calls(), 0); // never sent, so never silently cut by the server
    assert_eq!(count(&pl, "SELECT count(*) FROM decision_cache"), 0);
    let ev: String = pl.db.with(|c| c.query_row("SELECT payload FROM events WHERE kind='plane.too_large'", [], |r| r.get(0)).unwrap());
    assert_eq!(db::loads(Some(&ev)).unwrap().unwrap()["info"]["estimated"], i["estimated"]);
    assert!(pl.try_ask(&p, &big(), &AskOpts::new("t")).unwrap().is_none() && c.n_calls() == 0);
    assert_eq!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.unavailable'"), 0); // logged once, as too_large
}

#[test]
fn batch_with_one_oversize_state_calls_nothing() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let r = pl.ask_many(&w_preset(), &[s("small"), big(), s("small2")], &AskOpts::new("t"), 4);
    assert_eq!(r.unwrap_err().kind(), Some(Kind::DecisionTooLarge));
    assert_eq!(c.n_calls(), 0);
}

#[test]
fn only_an_explicit_caller_reduction_may_shrink_and_it_is_checked_and_recorded() {
    let c = Scripted::new(ans);
    let pl = plane_of(&c);
    let p = w_preset();
    let seen = Mutex::new(0i64);
    let reduce = |st: &Value, n: i64| {
        *seen.lock().unwrap() = n;
        s(&fit(st.as_str().unwrap(), n, Keep::Ends, false))
    };
    let mut o = AskOpts::new("t");
    o.reduce = Some(&reduce);
    let d = pl.ask(&p, &big(), &o).unwrap();
    assert!(d["a"].value == json!(true) && c.n_calls() == 1);
    assert!(window::estimate(c.calls.lock().unwrap()[0].0.as_str().unwrap()) <= *seen.lock().unwrap());
    let ev: String = pl.db.with(|c| c.query_row("SELECT payload FROM events WHERE kind='plane.reduced'", [], |r| r.get(0)).unwrap());
    let ev = db::loads(Some(&ev)).unwrap().unwrap();
    assert!(ev["before_tokens"].as_i64() > ev["after_tokens"].as_i64() && !ev["state_digest"].as_str().unwrap().is_empty());
    // a reduction that does not reduce enough still fails
    let ident = |st: &Value, _n: i64| st.clone();
    o.reduce = Some(&ident);
    let st = s(&format!("{}x", big().as_str().unwrap()));
    let e = pl.ask(&p, &st, &o).unwrap_err();
    assert!(e.kind() == Some(Kind::DecisionTooLarge) && e.info().unwrap()["reduced"] == json!(true) && c.n_calls() == 1);
}

#[test]
fn estimate_is_pessimistic_for_the_content_that_broke_the_old_chars_per_token_rule() {
    let json_like = r#"{"a": [1, 2, 3], "k": {"x": null, "y": "z"}}"#.repeat(20); // measured 1.7 chars/token on laya:en
    assert!(window::estimate(&json_like) as f64 >= json_like.chars().count() as f64 / 1.7);
    assert!(window::estimate("修复解析器中的错误") >= 18 && window::estimate(&" ".repeat(80)) >= 80);
}

#[test]
fn window_is_bound_to_model_and_runtime_version() {
    let models: Map<String, Value> = window::WINDOWS.iter().map(|(m, r)| (m.to_string(), json!(r.digest))).collect();
    let rt = json!({"server": "0.7.1", "models": models});
    assert_eq!(window::limit(Some("laya"), Some(&rt)), json!({"window": 512, "safe": 480, "proven": true, "candidates": ["laya:en", "laya:multilingual"]}));
    assert_eq!(window::window_for(Some("laya:multilingual"), Some(&rt)), (1024, true));
    let mut changed = rt.clone();
    changed["models"]["laya:multilingual"] = json!("new-digest");
    assert_eq!(window::window_for(Some("laya:multilingual"), Some(&changed)), (512, false)); // unproven: smallest measured window
    let mut other = rt.clone();
    other["server"] = json!("0.8.0");
    assert_eq!(window::window_for(Some("laya:en"), Some(&other)), (512, false));
    assert_eq!(window::limit(Some("some-new-model"), None)["window"], json!(window::FALLBACK));
}

#[test]
fn post_hoc_truncation_flag_is_still_a_backstop_and_never_cached() {
    let c = Scripted::new(ans);
    c.patch.lock().unwrap().insert("state_truncated".into(), json!(true));
    let pl = plane_of(&c);
    assert_eq!(kind(ask(&pl, &w_preset(), "short", "t")), Some(Kind::StateTruncated));
    assert_eq!(count(&pl, "SELECT count(*) FROM decision_cache"), 0);
    assert_eq!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.truncated'"), 1);
}

#[test]
fn exact_duplicate_costs_zero_additional_calls_and_normalization_is_applied() {
    let c = Scripted::versioned(ans);
    let pl = plane_of(&c);
    let p = w_preset();
    pl.ask(&p, &json!({"a": 1, "b": "x"}), &AskOpts::new("t")).unwrap();
    let d = pl.ask(&p, &json!({"b": "x", "a": 1}), &AskOpts::new("t")).unwrap(); // same state, other key order
    assert!(d.cached && c.n_calls() == 1);
    ask(&pl, &p, "line one  \r\nline two\n", "t").unwrap();
    assert!(ask(&pl, &p, "line one\nline two", "t").unwrap().cached && c.n_calls() == 2);
    let (src, eff, rt): (String, String, String) = pl.db.with(|c| {
        c.query_row("SELECT source, effective_model, runtime FROM ollaya_decisions ORDER BY created_at DESC", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    });
    assert!(src == "cache" && eff == "laya:en" && rt.contains("0.7.1"));
}

#[test]
fn every_input_that_changes_the_meaning_invalidates_the_cache() {
    for change in ["state", "question", "preset_version", "model", "runtime", "effective_routing_digest"] {
        let c = Scripted::versioned(ans);
        let pl = plane_of(&c);
        let mut preset = w_preset();
        pl.ask(&preset, &s("same state"), &AskOpts::new("t")).unwrap();
        let mut state = "same state";
        match change {
            "state" => state = "same state but different",
            "question" => {
                let mut q = preset.questions.clone();
                q.insert("a".into(), noul("a different question?", "y", "n"));
                preset = Preset::new("w-preset", "1", Value::Object(q));
            }
            "preset_version" => preset = Preset::new("w-preset", "2", preset.questions_value()),
            "model" => *c.model.lock().unwrap() = "laya:multilingual".into(),
            "runtime" => {
                let mut rt = Scripted::versioned_rt("d1");
                rt["server"] = json!("0.7.2");
                *c.rt.lock().unwrap() = Rt::Fixed(rt);
            }
            _ => *c.rt.lock().unwrap() = Rt::Fixed(Scripted::versioned_rt("retrained")),
        }
        let d = ask(&pl, &preset, state, "t").unwrap();
        assert!(!d.cached && c.n_calls() == 2, "{change}");
    }
}

#[test]
fn unreadable_runtime_means_no_cache_not_a_guess() {
    let c = Scripted::versioned(ans);
    *c.rt.lock().unwrap() = Rt::Unreadable;
    let pl = plane_of(&c);
    let p = w_preset();
    ask(&pl, &p, "s", "t").unwrap();
    ask(&pl, &p, "s", "t").unwrap();
    assert!(c.n_calls() == 2 && count(&pl, "SELECT count(*) FROM decision_cache") == 0);
    assert_eq!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.cache_bypass'"), 1);
}

#[test]
fn concurrent_identical_misses_make_exactly_one_request() {
    let gate = Event::new();
    let g2 = gate.clone();
    let c = Scripted::versioned(|_, _| json!(null));
    c.set_script({
        move |st, q| {
            g2.wait(5.0);
            ans(st, q)
        }
    });
    let pl = plane_of(&c);
    let p = w_preset();
    let out = Mutex::new(vec![]);
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| { let r = ask(&pl, &p, "shared state", "t"); out.lock().unwrap().push(r) });
        }
        std::thread::sleep(Duration::from_millis(300));
        gate.set();
    });
    let out: Vec<Decision> = out.into_inner().unwrap().into_iter().map(|r| r.unwrap()).collect();
    assert!(out.len() == 8 && c.n_calls() == 1);
    assert_eq!(out.iter().filter(|d| !d.cached).count(), 1);
    assert!(out.iter().all(|d| d["a"].value == json!(true)));
    assert_eq!(count(&pl, "SELECT count(*) FROM ollaya_decisions WHERE source='coalesced'"), 7);
    assert_eq!(pl.db.with(|c| calls_last_hour(c, "t").unwrap()), 1); // waiters cost no budget
}

#[test]
fn concurrent_waiters_share_the_failure_and_nothing_is_cached() {
    let gate = Event::new();
    let g2 = gate.clone();
    let c = Scripted::versioned(|_, _| json!(null));
    *c.script.lock().unwrap() = Arc::new(move |_, _| {
        g2.wait(5.0);
        Err(Error::Unavailable("model unloaded".into()))
    });
    let pl = plane_of(&c);
    let p = w_preset();
    let errs = Mutex::new(vec![]);
    std::thread::scope(|sc| {
        for _ in 0..5 {
            sc.spawn(|| { let r = ask(&pl, &p, "shared state", "t"); errs.lock().unwrap().push(r) });
        }
        std::thread::sleep(Duration::from_millis(300));
        gate.set();
    });
    let errs = errs.into_inner().unwrap();
    assert!(c.n_calls() == 1 && errs.len() == 5 && errs.iter().all(|e| matches!(e, Err(AskError::Unavailable(_)))));
    assert_eq!(count(&pl, "SELECT count(*) FROM decision_cache"), 0);
    c.set_script(ans); // recovered: the next ask really calls
    assert!(!ask(&pl, &p, "shared state", "t").unwrap().cached && c.n_calls() == 2);
}

#[test]
fn parallel_batch_cannot_overspend_a_budget_and_dedupes_identical_states() {
    let c = Scripted::versioned(ans);
    let pl = plane_of(&c);
    let p = w_preset();
    set_cfg(&pl, "plane.budget", json!({"t": {"calls_per_hour": 2}}));
    let out = pl.ask_many(&p, &[s("s1"), s("s2"), s("s3"), s("s4")], &AskOpts::new("t"), 4).unwrap();
    assert!(out.iter().filter(|o| o.is_some()).count() == 2 && c.n_calls() == 2);
    let c2 = Scripted::versioned(ans);
    let pl2 = plane_of(&c2);
    let out = pl2.ask_many(&p, &vec![s("same"); 6], &AskOpts::new("t"), 6).unwrap();
    assert!(out.iter().all(|o| o.is_some()) && c2.n_calls() == 1);
}

#[test]
fn failures_never_enter_the_decision_cache() {
    type Bad = fn(&Value, &Value) -> Result<(Value, i64, Value)>;
    let cases: [(Bad, &str); 3] = [
        (|_, _| Ok((json!({"a": noul_ans(0.9)}), 5, meta())), "plane.malformed"), // missing question
        (|_, _| Ok((json!({"a": {"type": "noul"}, "b": choice_ans("x", json!({"x": 0.9}))}), 5, meta())), "plane.malformed"), // unparseable
        (|_, _| Err(Error::Unavailable("model not available".into())), "plane.unavailable"),
    ];
    for (bad, kind) in cases {
        let c = Scripted::versioned(|_, _| json!(null));
        *c.script.lock().unwrap() = Arc::new(bad);
        let pl = plane_of(&c);
        let p = w_preset();
        assert!(matches!(ask(&pl, &p, "s", "t"), Err(AskError::Unavailable(_))));
        assert_eq!(count(&pl, "SELECT count(*) FROM decision_cache"), 0);
        assert_eq!(count(&pl, "SELECT count(*) FROM ollaya_decisions"), 0);
        assert_eq!(pl.db.with(|c| c.query_row("SELECT count(*) FROM events WHERE kind=?", [kind], |r| r.get::<_, i64>(0)).unwrap()), 1, "{kind}");
        c.set_script(ans); // the model recovers: the next ask really calls
        assert!(!ask(&pl, &p, "s", "t").unwrap().cached && c.n_calls() == 2);
    }
}

#[test]
fn underestimate_is_reported_when_the_server_counts_more_than_we_predicted() {
    let c = Scripted::versioned(ans);
    c.patch.lock().unwrap().insert("input_tokens".into(), json!(9999));
    let pl = plane_of(&c);
    ask(&pl, &w_preset(), "tiny", "t").unwrap();
    assert_eq!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.estimator_underestimate'"), 1);
}

#[test]
fn client_without_a_runtime_binds_by_model_alone() {
    let c = Scripted::new(ans);
    *c.rt.lock().unwrap() = Rt::Absent;
    let pl = plane_of(&c);
    let p = w_preset();
    ask(&pl, &p, "s", "t").unwrap();
    assert!(ask(&pl, &p, "s", "t").unwrap().cached);
    let rt: String = pl.db.with(|c| c.query_row("SELECT runtime FROM ollaya_decisions WHERE source='live'", [], |r| r.get(0)).unwrap());
    assert_eq!(rt, "");
}

#[test]
fn bad_priority_is_a_value_error() {
    let pl = plane_of(&Scripted::new(ans));
    let e = ask_p(&pl, &w_preset(), "s", "t", "urgent").unwrap_err();
    assert!(matches!(e, AskError::Other(Error::Value(m)) if m == "priority must be 'critical' or 'background', got 'urgent'"));
}

// --- test_laya_admission.py -------------------------------------------------------------------------------------------
fn blocker(occupied: &Arc<Event>, unblock: &Arc<Event>, only: Option<&'static str>) -> Arc<Scripted> {
    let (o, u) = (occupied.clone(), unblock.clone());
    Scripted::full(move |st, _| {
        if only.is_none_or(|n| st.as_str() == Some(n)) {
            o.set();
            u.wait(5.0);
        }
        Ok((one_ans(), 5, meta()))
    })
}

#[test]
fn critical_overtakes_queued_background() {
    let (occupied, unblock) = (Event::new(), Event::new());
    let order = Arc::new(Mutex::new(vec![]));
    let (o2, u2, ord) = (occupied.clone(), unblock.clone(), order.clone());
    let c = Scripted::full(move |st, _| {
        if st.as_str() == Some("occupier") {
            o2.set();
            u2.wait(5.0);
        } else {
            ord.lock().unwrap().push(st.as_str().unwrap().to_string());
        }
        Ok((one_ans(), 5, meta()))
    });
    let pl = plane_nocache(&c, 1, 4, None);
    let p = one_q("t-admission");
    std::thread::scope(|sc| {
        sc.spawn(|| ask_p(&pl, &p, "occupier", "t", "critical"));
        assert!(occupied.wait(5.0));
        sc.spawn(|| ask_p(&pl, &p, "bg_req", "t", "background"));
        until(|| pl.gate().state().queued_background() == 1);
        sc.spawn(|| ask_p(&pl, &p, "crit_req", "t", "critical"));
        until(|| pl.gate().state().queued_critical() == 1);
        {
            let g = pl.gate().state();
            assert!(g.queued_background() == 1 && g.queued_critical() == 1);
        }
        unblock.set();
    });
    assert_eq!(*order.lock().unwrap(), ["crit_req", "bg_req"]); // critical admitted before the earlier background
}

#[test]
fn slow_request_blocks_only_its_caller() {
    let (started, unblock) = (Event::new(), Event::new());
    let c = blocker(&started, &unblock, Some("slow"));
    let pl = plane_nocache(&c, 2, 4, None);
    let p = one_q("t-admission");
    let slow_done = Arc::new(AtomicBool::new(false));
    std::thread::scope(|sc| {
        sc.spawn(|| {
            ask(&pl, &p, "slow", "t").unwrap();
            slow_done.store(true, Ordering::SeqCst);
        });
        assert!(started.wait(5.0));
        // a fast request runs on the second slot while the slow one is still going
        assert_eq!(ask(&pl, &p, "fast", "t").unwrap()["a"].value, json!(true));
        assert!(!slow_done.load(Ordering::SeqCst));
        unblock.set();
    });
    assert!(slow_done.load(Ordering::SeqCst));
}

#[test]
fn queue_bound_refuses_background() {
    let (occupied, unblock) = (Event::new(), Event::new());
    let c = blocker(&occupied, &unblock, None);
    let pl = plane_nocache(&c, 1, 2, None);
    let p = one_q("t-admission");
    std::thread::scope(|sc| {
        sc.spawn(|| ask(&pl, &p, "occ", "t"));
        assert!(occupied.wait(5.0));
        for i in 0..2 {
            let (pl, p) = (&pl, &p);
            sc.spawn(move || ask_p(pl, p, &format!("bg_{i}"), "t", "background"));
        }
        until(|| pl.gate().state().queued_background() == 2);
        // the 3rd background request is refused with Backpressure, already recorded
        let e = ask_p(&pl, &p, "bg_overflow", "t", "background").unwrap_err();
        assert!(e.kind() == Some(Kind::Backpressure) && e.recorded());
        assert!(pl.try_ask(&p, &s("bg_overflow2"), &{
            let mut o = AskOpts::new("t");
            o.priority = Some("background".into());
            o
        }).unwrap().is_none());
        assert!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.backpressure'") >= 1);
        // critical may still queue up to 2x
        sc.spawn(|| ask_p(&pl, &p, "crit_1", "t", "critical"));
        until(|| pl.gate().state().queued_critical() == 1);
        {
            let g = pl.gate().state();
            assert_eq!(g.queued_critical() + g.queued_background(), 3);
        }
        sc.spawn(|| ask_p(&pl, &p, "crit_2", "t", "critical"));
        until(|| {
            let g = pl.gate().state();
            g.queued_critical() + g.queued_background() == 4
        });
        assert_eq!(kind(ask_p(&pl, &p, "crit_overflow", "t", "critical")), Some(Kind::Backpressure));
        unblock.set();
    });
}

#[test]
fn timeout_raises() {
    let (occupied, unblock) = (Event::new(), Event::new());
    let c = blocker(&occupied, &unblock, None);
    let pl = plane_nocache(&c, 1, 4, Some(0.1));
    let p = one_q("t-admission");
    std::thread::scope(|sc| {
        sc.spawn(|| ask(&pl, &p, "occ", "t"));
        assert!(occupied.wait(5.0));
        let t0 = Instant::now();
        let e = ask_p(&pl, &p, "waiting_req", "t", "background").unwrap_err();
        assert!(t0.elapsed().as_secs_f64() >= 0.08);
        assert!(e.kind() == Some(Kind::QueueTimeout) && e.recorded());
        assert_eq!(e.to_string(), "timed out after 0.1s waiting for admission slot (background)");
        let mut o = AskOpts::new("t");
        o.priority = Some("background".into());
        assert!(pl.try_ask(&p, &s("waiting_req2"), &o).unwrap().is_none());
        assert!(count(&pl, "SELECT count(*) FROM events WHERE kind='plane.queue_timeout'") >= 1);
        unblock.set();
    });
}

#[test]
fn cache_hit_and_coalesced_follower_take_no_slot() {
    let (started, unblock) = (Event::new(), Event::new());
    let (s2, u2) = (started.clone(), unblock.clone());
    let c = Scripted::full(move |st, _| {
        if st.as_str() == Some("blocking") {
            s2.set();
            u2.wait(5.0);
        }
        Ok((one_ans(), 5, meta()))
    });
    let cl: Arc<dyn PlaneClient> = c.clone();
    let pl: Pl = DecisionPlane::new(Shared::new(mem()), Some(cl), true).with_limits(Some(1), Some(4), None);
    let p = one_q("t-admission");
    assert!(!ask(&pl, &p, "state_cached", "t").unwrap().cached);
    std::thread::scope(|sc| {
        sc.spawn(|| ask(&pl, &p, "blocking", "t"));
        assert!(started.wait(5.0));
        assert_eq!(pl.gate().state().active, 1);
        // a cache hit returns immediately while the slots are 100% full
        let hit = ask(&pl, &p, "state_cached", "t").unwrap();
        assert!(hit.cached && hit["a"].value == json!(true));
        {
            let g = pl.gate().state();
            assert!(g.active == 1 && g.queued_critical() == 0 && g.queued_background() == 0);
        }
        unblock.set();
    });
    // a single-flight follower takes no slot
    let (inside, unblock_leader) = (Event::new(), Event::new());
    let c2 = blocker(&inside, &unblock_leader, None);
    let cl2: Arc<dyn PlaneClient> = c2.clone();
    let pl2: Pl = DecisionPlane::new(Shared::new(mem()), Some(cl2), true).with_limits(Some(1), Some(4), None);
    let follower = Mutex::new(None);
    std::thread::scope(|sc| {
        sc.spawn(|| ask(&pl2, &p, "shared_state", "t"));
        assert!(inside.wait(5.0));
        assert_eq!(pl2.gate().state().active, 1);
        sc.spawn(|| *follower.lock().unwrap() = Some(ask(&pl2, &p, "shared_state", "t")));
        std::thread::sleep(Duration::from_millis(50));
        {
            let g = pl2.gate().state();
            assert!(g.active == 1 && g.queued_critical() == 0 && g.queued_background() == 0);
        }
        unblock_leader.set();
    });
    assert_eq!(follower.into_inner().unwrap().unwrap().unwrap()["a"].value, json!(true));
}

#[test]
fn persistence_of_queue_wait_and_priority() {
    let pl = plane_of(&Scripted::new(|_, _| one_ans()));
    let p = one_q("t-admission");
    let row = |id: &str| -> (String, Option<i64>) {
        pl.db.with(|c| c.query_row("SELECT priority, queue_wait_ms FROM ollaya_decisions WHERE decision_id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap())
    };
    let d1 = ask(&pl, &p, "persisted_test1", "completion_gate").unwrap();
    let r1 = row(&d1.decision_id);
    assert!(r1.0 == "critical" && r1.1.is_some_and(|q| q >= 0));
    let r2 = row(&ask(&pl, &p, "persisted_test2", "night").unwrap().decision_id);
    assert!(r2.0 == "background" && r2.1.is_some_and(|q| q >= 0));
    assert_eq!(row(&ask(&pl, &p, "persisted_test3", "unknown_subsystem").unwrap().decision_id).0, "critical");
    // a queued request records its measured queue wait
    let (occ, unblock) = (Event::new(), Event::new());
    let c = blocker(&occ, &unblock, Some("blocker"));
    let pl_q = plane_nocache(&c, 1, 16, None);
    let waited = Mutex::new(None);
    std::thread::scope(|sc| {
        sc.spawn(|| ask(&pl_q, &p, "blocker", "t"));
        assert!(occ.wait(5.0));
        sc.spawn(|| *waited.lock().unwrap() = Some(ask(&pl_q, &p, "waited_state", "t").unwrap()));
        std::thread::sleep(Duration::from_millis(60));
        unblock.set();
    });
    let id = waited.into_inner().unwrap().unwrap().decision_id;
    let qw: i64 = pl_q.db.with(|c| c.query_row("SELECT queue_wait_ms FROM ollaya_decisions WHERE decision_id=?", [&id], |r| r.get(0)).unwrap());
    assert!(qw >= 40);
}

#[test]
fn priority_mapping_rules() {
    for (sub, want) in [("risk", "critical"), ("completion_gate", "critical"), ("spawn_controller", "critical"), ("agent_router", "critical"),
                        ("night", "background"), ("evaluation", "background"), ("replay", "background"), ("unknown_custom", "critical"),
                        ("nightly_sweep", "background"), ("", "critical")] {
        assert_eq!(priority_for_subsystem(Some(sub)), want, "{sub}");
    }
    assert_eq!(priority_for_subsystem(None), "critical");
}

#[test]
fn admission_gate_is_shared_by_planes_on_the_same_client() {
    let (a, b): (Arc<dyn PlaneClient>, Arc<dyn PlaneClient>) = (Scripted::new(ans), Scripted::new(ans));
    assert!(Arc::ptr_eq(&gate_for(Some(&a)), &gate_for(Some(&a))));
    assert!(!Arc::ptr_eq(&gate_for(Some(&a)), &gate_for(Some(&b))));
    assert!(!Arc::ptr_eq(&gate_for(None), &gate_for(None)));
    let p1: Pl = DecisionPlane::new(Shared::new(mem()), Some(a.clone()), true);
    let p2: Pl = DecisionPlane::new(Shared::new(mem()), Some(a.clone()), true);
    assert!(Arc::ptr_eq(p1.gate(), p2.gate()));
}

// --- test_laya_metrics.py ---------------------------------------------------------------------------------------------
fn sleepy(latency_ms: u64) -> Arc<Scripted> {
    Scripted::full(move |_, _| {
        std::thread::sleep(Duration::from_millis(latency_ms));
        Ok((one_ans(), latency_ms as i64, meta()))
    })
}

#[test]
fn metrics_empty_has_the_full_key_set() {
    let m = get_laya_metrics(&mem()).unwrap();
    assert_eq!(m["request_count"], json!(0));
    assert!(m["latency_p50"].is_null() && m["by_priority"]["background"]["response_time_p95"].is_null());
    assert_eq!(m.as_object().unwrap().len(), 26);
    assert_eq!(m["by_priority"]["critical"].as_object().unwrap().len(), 8);
}

#[test]
fn metrics_concurrent_requests() {
    let pl = plane_of(&sleepy(10));
    let p = one_q("t-metrics");
    let results = Mutex::new(vec![]);
    std::thread::scope(|sc| {
        for i in 0..10 {
            let (pl, p, results) = (&pl, &p, &results);
            sc.spawn(move || { let r = ask(pl, p, &format!("state_{i}"), &format!("subsys_{}", i % 3)); results.lock().unwrap().push(r) });
        }
    });
    let r = results.into_inner().unwrap();
    assert!(r.len() == 10 && r.iter().all(|x| x.is_ok()));
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    assert!(m["request_count"].as_i64() >= Some(10) && m["live_calls"].as_i64() >= Some(10));
}

#[test]
fn metrics_cache_hits() {
    let pl = plane_of(&Scripted::new(|_, _| one_ans()));
    let p = one_q("t-metrics");
    ask(&pl, &p, "same_state", "test_cache").unwrap();
    ask(&pl, &p, "same_state", "test_cache").unwrap();
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    assert!(m["request_count"].as_i64() >= Some(2) && m["cache_hits"].as_i64() >= Some(1));
}

#[test]
fn metrics_timeouts() {
    let c = Scripted::full(|_, _| {
        std::thread::sleep(Duration::from_millis(300));
        Ok((one_ans(), 1000, meta()))
    });
    let cl: Arc<dyn PlaneClient> = c.clone();
    let pl: Pl = DecisionPlane::new(Shared::new(mem()), Some(cl), true).with_limits(Some(1), Some(1), Some(0.05));
    let p = one_q("t-metrics");
    let n = Mutex::new((0, 0));
    std::thread::scope(|sc| {
        for i in 0..5 {
            let (pl, p, n) = (&pl, &p, &n);
            sc.spawn(move || {
                match ask(pl, p, &format!("slow_{i}"), "slow_test") {
                    Ok(_) => n.lock().unwrap().0 += 1,
                    Err(AskError::Unavailable(_)) => n.lock().unwrap().1 += 1,
                    Err(e) => panic!("{e}"),
                };
            });
        }
    });
    assert_eq!({ let n = n.lock().unwrap(); n.0 + n.1 }, 5);
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    assert!(m["timeouts"].as_i64().unwrap() + m["backpressures"].as_i64().unwrap() >= 1);
}

#[test]
fn metrics_latency_percentiles() {
    let pl = plane_of(&Scripted::new(|_, _| one_ans()));
    let p = one_q("t-metrics");
    for i in 0..20 {
        ask(&pl, &p, &format!("state_{i}"), "latency_test").unwrap();
    }
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    assert!(m["latency_p50"].as_i64().unwrap() <= m["latency_p95"].as_i64().unwrap());
    assert_eq!(pct(&[1, 2, 3, 4], 0.5), json!(3)); // int(q * len), as Python
    assert_eq!(pct(&[], 0.5), Value::Null);
}

// --- test_validate_laya_load.py (non-daemon) --------------------------------------------------------------------------
#[test]
fn critical_p95_bounded_under_background_flood() {
    let cl: Arc<dyn PlaneClient> = sleepy(10);
    let pl: Pl = DecisionPlane::new(Shared::new(mem()), Some(cl), false).with_limits(Some(2), Some(8), Some(3.0));
    let p = one_q("t-load");
    let (crit, bg) = (Mutex::new(vec![]), Mutex::new(vec![]));
    std::thread::scope(|sc| {
        for i in 0..10 {
            let (pl, p, bg) = (&pl, &p, &bg);
            sc.spawn(move || { let r = ask_p(pl, p, &format!("bg_{i}"), "night", "background"); bg.lock().unwrap().push(r) });
        }
        std::thread::sleep(Duration::from_millis(5));
        for i in 0..6 {
            let (pl, p, crit) = (&pl, &p, &crit);
            sc.spawn(move || { let r = ask_p(pl, p, &format!("crit_{i}"), "completion_gate", "critical"); crit.lock().unwrap().push(r) });
        }
    });
    let (crit, bg) = (crit.into_inner().unwrap(), bg.into_inner().unwrap());
    assert!(crit.len() == 6 && crit.iter().all(|r| r.is_ok()), "critical must all succeed");
    assert_eq!(bg.len(), 10);
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    assert!(m["request_count"].as_i64() >= Some(6));
    for k in ["critical_latency_p95", "critical_queue_wait_p95", "critical_response_time_p95"] {
        assert!(!m[k].is_null(), "{k}");
    }
    assert!(m["critical_queue_wait_p95"].as_i64() <= Some(200) && m["critical_response_time_p95"].as_i64() <= Some(250));
    if !m["background_queue_wait_p95"].is_null() {
        assert!(m["critical_queue_wait_p95"].as_i64() <= m["background_queue_wait_p95"].as_i64());
    }
}

#[test]
fn critical_response_time_percentiles() {
    let cl: Arc<dyn PlaneClient> = sleepy(8);
    let pl: Pl = DecisionPlane::new(Shared::new(mem()), Some(cl), false).with_limits(Some(3), Some(10), None);
    let p = one_q("t-load");
    std::thread::scope(|sc| {
        for i in 0..16 {
            let (pl, p) = (&pl, &p);
            sc.spawn(move || {
                let (pri, sub) = if i % 2 == 0 { ("critical", "risk") } else { ("background", "night") };
                let mut o = AskOpts::new(sub);
                o.priority = Some(pri.into());
                pl.try_ask(p, &s(&format!("req_{i}")), &o).unwrap();
            });
        }
    });
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    for base in ["critical_latency", "critical_queue_wait", "critical_response_time"] {
        let (a, b) = (m[format!("{base}_p50")].as_i64().unwrap(), m[format!("{base}_p95")].as_i64().unwrap());
        assert!(a <= b, "{base}");
    }
    assert!(m["critical_response_time_p95"].as_i64() <= Some(250));
    assert_eq!(m["by_priority"]["critical"]["response_time_p95"], m["critical_response_time_p95"]);
}

#[test]
fn metrics_reflect_load_conditions() {
    let (occ, unblock) = (Event::new(), Event::new());
    let (o2, u2) = (occ.clone(), unblock.clone());
    let slow = Arc::new(AtomicBool::new(true));
    let sl = slow.clone();
    let c = Scripted::full(move |_, _| {
        if sl.load(Ordering::SeqCst) {
            o2.set();
            u2.wait(2.0);
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok((one_ans(), 10, meta()))
    });
    let pl = plane_nocache(&c, 1, 2, None);
    let p = one_q("t-load");
    let bg_errors = Mutex::new(0);
    std::thread::scope(|sc| {
        sc.spawn(|| ask(&pl, &p, "occ", "test"));
        assert!(occ.wait(2.0));
        for i in 0..4 {
            let (pl, p, e) = (&pl, &p, &bg_errors);
            sc.spawn(move || {
                if let Err(x) = ask_p(pl, p, &format!("bg_flood_{i}"), "night", "background") {
                    if x.kind() == Some(Kind::Backpressure) {
                        *e.lock().unwrap() += 1;
                    }
                }
            });
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(*bg_errors.lock().unwrap() >= 1);
        slow.store(false, Ordering::SeqCst);
        unblock.set();
    });
    for i in 0..5 {
        ask_p(&pl, &p, &format!("crit_followup_{i}"), "risk", "critical").unwrap();
    }
    let m = pl.db.with(|c| get_laya_metrics(c).unwrap());
    assert!(m["request_count"].as_i64() > Some(0) && m["live_calls"].as_i64() > Some(0) && m["backpressures"].as_i64() >= Some(1));
    assert!(m["critical_queue_wait_p95"].as_i64() <= Some(150) && m["critical_response_time_p95"].as_i64() <= Some(200));
    assert!(m["in_flight_peak"].as_i64() >= Some(1));
}
