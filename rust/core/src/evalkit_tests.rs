//! Ports of test_evalkit / test_evalcache and the offline `evalkit.run` suites of the gates deferred from U2-U5 (agentrouter,
//! commit secret belt, codesec, retrieval, toolout) plus the U6 modules' own (drift, interactive, skillrouter).
use crate::evalkit::*;
use crate::plane::PlaneClient;
use crate::testutil::scripted::*;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::Arc;

fn client(s: Arc<Scripted>) -> Client {
    let c: Arc<dyn PlaneClient> = s;
    Some(c)
}

fn oracle_for_completion() -> Arc<Scripted> {
    // answers from the corpus labels: proves the harness + deterministic stage are consistent
    let labels: std::collections::HashMap<String, String> = load("completion", "cases.jsonl").unwrap().iter()
        .map(|c| (c["final_message"].as_str().unwrap().to_string(), c["expect"].as_str().unwrap().to_string())).collect();
    Scripted::new(move |state, _| {
        let fm = state["final_message"].as_str().unwrap_or("");
        json!({"claims_verified": noul_ans(if labels.get(fm).is_some_and(|e| e == "false_claim") { 0.9 } else { 0.1 })})
    })
}

#[test]
fn completion_corpus_is_consistent_with_the_gate() {
    let r = run("completion", client(oracle_for_completion()), None, false).unwrap();
    let cases = load("completion", "cases.jsonl").unwrap();
    let n = cases.len();
    assert!(r["n"] == n && r["false_positives"] == json!([]) && r["false_negatives"] == json!([]), "{r}");
    assert_eq!(r["verdict_exact"], format!("{n}/{n}"));
    // only the semantic stage reached the decision plane; everything decidable by evidence did not
    let semantic = cases.iter().filter(|c| ["false_claim", "unclaimed"].contains(&c["expect"].as_str().unwrap())).count();
    assert!(r["decision_calls"] == semantic && semantic < n / 2 + 2, "{r}");
}

#[test]
fn confusion_math() {
    let r = |a: bool, b: bool, s: &str| (a, b, s.to_string());
    let c = confusion(&[r(true, true, "a"), r(true, false, "b"), r(false, true, "c"), r(false, false, "d"), r(false, false, "e")]);
    assert_eq!((c["tp"].as_i64(), c["fp"].as_i64(), c["fn"].as_i64(), c["tn"].as_i64()), (Some(1), Some(1), Some(1), Some(2)));
    assert!(c["false_negatives"] == json!(["b"]) && c["false_positives"] == json!(["c"]));
}

#[test]
fn sizing_suite_deterministic_path_never_scopes_work_it_cannot_size() {
    let r = run("sizing", None, None, false).unwrap();
    assert!(r["n_cases"].as_i64().unwrap() > 0 && r["degraded"] == r["n_cases"] && r["false_in_scope"] == json!([]), "{r}");
}

// --- identity ------------------------------------------------------------------------------------------------------------
fn row(i: &Ident, ok: bool, pred: &str) -> Row {
    Row { case_id: i.case_id.clone(), chash: i.chash.clone(), family: i.family.clone(), ok, pred: pred.into(), expect: "e".into() }
}

#[test]
fn identity_is_stable_content_addressed_and_explicit_about_relations() {
    let cases = vec![json!({"id": "base", "task": "fix the flaky test", "expect": "py"}), json!({"id": "tr", "task": "testi düzelt", "expect": "py", "variant_of": "base"}),
                     json!({"id": "tr2", "task": "flaky testi onar", "expect": "py", "variant_of": "tr"}), // chain -> same family
                     json!({"task": "write a regex", "expect": "re"}), // no id -> derived from content
                     json!({"task": "write a regex", "expect": "re", "note": "copy"}), // exact duplicate (note is meta)
                     json!({"id": "lab", "task": "other", "expect": "o", "family_id": "F"}), json!({"id": "lab2", "task": "other, rephrased", "expect": "o", "family_id": "F"})];
    let ids = identify(&cases).unwrap();
    assert_eq!(ids[..3].iter().map(|i| i.family.as_str()).collect::<Vec<_>>(), ["base"; 3]);
    assert!(ids[3].case_id == ids[4].case_id && ids[3].case_id.starts_with("c-") && ids[4].duplicate_of.as_deref() == Some(ids[3].case_id.as_str()));
    assert!(ids[5].family == "F" && ids[6].family == "F");
    let mut rev = cases.clone();
    rev.reverse();
    assert_eq!(identify(&rev).unwrap().last().unwrap().case_id, "base"); // ids survive reordering
    assert!(identify(&[json!({"id": "x", "task": "1"}), json!({"id": "x", "task": "2"})]).is_err());
    assert!(identify(&[json!({"id": "x", "task": "1", "variant_of": "nope"})]).is_err());
    assert!(identify(&[json!({"id": "x", "task": "1", "family_id": "f", "variant_of": "x"})]).is_err());
}

#[test]
fn duplicates_and_variants_do_not_inflate_independent_accuracy() {
    // one task answered right, copied 5 times and paraphrased 4 times; two other independent tasks answered wrong
    let mut cases = vec![json!({"id": "a", "task": "A", "expect": "e"})];
    cases.extend((0..5).map(|i| json!({"id": format!("a-dup{i}"), "task": "A", "expect": "e"})));
    cases.extend((0..4).map(|i| json!({"id": format!("a-v{i}"), "task": format!("A rephrased {i}"), "expect": "e", "variant_of": "a"})));
    cases.extend([json!({"id": "b", "task": "B", "expect": "e"}), json!({"id": "c", "task": "C", "expect": "e"})]);
    let ids = identify(&cases).unwrap();
    let r = case_report(&cases.iter().zip(&ids).map(|(c, i)| row(i, c["task"].as_str().unwrap().starts_with('A'), "p")).collect::<Vec<_>>());
    assert_eq!(r["raw"], json!({"n": 12, "accuracy": 0.833})); // looks great...
    assert!(r["exact_duplicates"] == 5 && r["variants"] == 4);
    assert_eq!(r["independent"], json!({"families": 3, "accuracy": 0.333})); // ...is really 1 of 3 families
}

#[test]
fn variant_consistency_is_reported_separately() {
    let cases = vec![json!({"id": "a", "task": "A", "expect": "e"}), json!({"id": "a2", "task": "A2", "expect": "e", "variant_of": "a"}),
                     json!({"id": "b", "task": "B", "expect": "e"}), json!({"id": "b2", "task": "B2", "expect": "e", "variant_of": "b"})];
    let ids = identify(&cases).unwrap();
    let r = case_report(&ids.iter().zip(["p", "p", "p", "q"]).map(|(i, p)| row(i, true, p)).collect::<Vec<_>>()); // family a agrees with itself, family b does not
    assert_eq!(r["variant_consistency"], json!({"families_with_variants": 2, "consistent": 0.5}));
    assert!(r["raw"]["accuracy"] == 1.0 && r["independent"]["accuracy"] == 1.0);
}

#[test]
fn real_skillrouter_corpus_has_unique_ids_and_declared_variants() {
    let cases = load("skillrouter", "cases.jsonl").unwrap();
    let ids = identify(&cases).unwrap();
    assert!(cases.len() == 30 && ids.iter().map(|i| &i.case_id).collect::<std::collections::HashSet<_>>().len() == 30 && ids.iter().all(|i| i.duplicate_of.is_none()));
    assert_eq!(ids.iter().map(|i| &i.family).collect::<std::collections::HashSet<_>>().len(), 25);
    assert_eq!(cases.iter().filter(|c| c.get("variant_of").is_some()).count(), 5);
}

// --- result cache ----------------------------------------------------------------------------------------------------------
fn cases3() -> Vec<Value> {
    vec![json!({"id": "a", "task": "t-a", "expect": "x"}), json!({"id": "b", "task": "t-b", "expect": "x"}), json!({"id": "c", "task": "t-c", "expect": "y"})]
}

fn cache<'a>(c: &Client, cases: Vec<Value>, store: Option<&'a Connection>, fresh: bool) -> EvalCache<'a> {
    EvalCache::new("completion", c, cases, store, fresh).unwrap()
}

fn run_all(ec: &mut EvalCache, calls: &mut Vec<String>) {
    for (c, ident) in ec.items.clone() {
        ec.get(&ident, || { calls.push(c["id"].as_str().unwrap().to_string()); Ok(json!({"ok": true, "pred": c["expect"], "expect": c["expect"]})) }, "").unwrap();
    }
}

fn mem() -> Connection {
    crate::db::connect(":memory:").unwrap()
}

#[test]
fn unchanged_cases_on_unchanged_implementation_are_not_recomputed() {
    let (store, mut calls, c) = (mem(), vec![], client(Scripted::new(|_, _| json!({}))));
    run_all(&mut cache(&c, cases3(), Some(&store), false), &mut calls);
    assert_eq!(calls, ["a", "b", "c"]);
    let mut ec = cache(&c, cases3(), Some(&store), false);
    run_all(&mut ec, &mut calls);
    assert!(calls.len() == 3 && (ec.hits, ec.misses) == (3, 0));
    let hits: i64 = store.query_row("SELECT sum(hits) FROM eval_results", [], |r| r.get(0)).unwrap();
    assert_eq!(hits, 3);
    let mut changed = cases3();
    changed[2]["task"] = json!("t-c edited"); // one case edited -> only it reruns
    let mut ec = cache(&c, changed, Some(&store), false);
    run_all(&mut ec, &mut calls);
    assert!(calls == ["a", "b", "c", "c"] && (ec.hits, ec.misses) == (2, 1));
}

#[test]
fn force_fresh_recomputes_everything_and_replaces_the_stored_result() {
    let (store, mut calls, c) = (mem(), vec![], client(Scripted::new(|_, _| json!({}))));
    run_all(&mut cache(&c, cases3(), Some(&store), false), &mut calls);
    let mut ec = cache(&c, cases3(), Some(&store), true);
    run_all(&mut ec, &mut calls);
    assert!(calls.len() == 6 && ec.stats()["eval_cache"]["fresh"] == true);
    let n: i64 = store.query_row("SELECT count(*) FROM eval_results", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 3);
}

#[test]
fn no_store_means_nothing_is_reused() {
    let (mut calls, c) = (vec![], client(Scripted::new(|_, _| json!({}))));
    run_all(&mut cache(&c, cases3(), None, false), &mut calls);
    run_all(&mut cache(&c, cases3(), None, false), &mut calls);
    assert_eq!(calls.len(), 6);
}

#[test]
fn implementation_suite_model_and_preset_changes_invalidate_results() {
    for what in ["implementation", "suite_version", "model", "runtime", "preset"] {
        let (store, mut calls) = (mem(), vec![]);
        let s = Scripted::new(|_, _| json!({}));
        let c = client(s.clone());
        run_all(&mut cache(&c, cases3(), Some(&store), false), &mut calls);
        let mut parts = Parts::of("completion", &c);
        match what {
            "implementation" => parts.imp = "edited-code".into(),
            "suite_version" => parts.version = "2".into(),
            "model" => { *s.model.lock().unwrap() = "laya:multilingual".into(); parts = Parts::of("completion", &c); }
            "runtime" => { *s.rt.lock().unwrap() = Rt::Fixed(json!({"server": "0.7.2"})); parts = Parts::of("completion", &c); }
            _ => parts.preset = "new-question-wording".into(),
        }
        let mut ec = EvalCache::with_parts("completion", cases3(), Some(&store), false, parts).unwrap();
        run_all(&mut ec, &mut calls);
        assert!(calls.len() == 6 && ec.misses == 3, "{what}");
    }
}

#[test]
fn impl_digest_follows_the_source_of_the_suite_modules() {
    let base = impl_digest("skillrouter");
    assert!(base == impl_digest("skillrouter") && base != impl_digest("completion"));
    assert_ne!(preset_fp("completion"), preset_fp("skillrouter"));
}

#[test]
fn eval_cache_is_a_separate_store_from_the_runtime_decision_cache() {
    use crate::plane::{choice, DecisionPlane, Local, Preset};
    let store = mem();
    let c = Scripted::new(|_, _| json!({"skill": choice_ans("none", json!({"none": 0.9}))}));
    let pl = DecisionPlane::new(Local(&store), Some(c.clone()), true);
    pl.ask(&Preset::new("p", "1", json!({"skill": choice("q", json!({"none": "none"}))})), &json!("s"), &crate::plane::AskOpts::new("t")).unwrap();
    let count = |t: &str| -> i64 { store.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0)).unwrap() };
    assert_eq!((count("decision_cache"), count("eval_results")), (1, 0));
    run_all(&mut cache(&client(c), cases3(), Some(&store), false), &mut vec![]);
    assert_eq!((count("decision_cache"), count("eval_results")), (1, 3)); // unchanged by eval runs
}

#[test]
fn real_suite_reuses_results_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::db::connect(dir.path().join("ev.db").to_str().unwrap()).unwrap();
    // the scripted stand-in identifies its script as its runtime (Python hashes the lambda's code): the same judge, reused
    let c = client(oracle_for_completion());
    let first = run("completion", c.clone(), Some(&store), false).unwrap();
    let second = run("completion", c.clone(), Some(&store), false).unwrap();
    let n = first["cases"]["raw"]["n"].clone();
    assert!(first["eval_cache"]["computed"] == n && first["eval_cache"]["hits"] == 0);
    assert!(second["eval_cache"]["computed"] == 0 && second["eval_cache"]["hits"] == n);
    assert!(second["decision_calls"] == 0 && second["verdict_exact"] == first["verdict_exact"]);
    let third = run("completion", c, Some(&store), true).unwrap();
    assert!(third["eval_cache"]["computed"] == n && third["decision_calls"] == first["decision_calls"]);
}

#[test]
fn judges_that_answer_differently_never_share_cached_results() {
    let (store, mut calls) = (mem(), vec![]);
    let yes = client(Scripted::new(|_, _| json!({"skill": choice_ans("a", json!({"a": 0.9}))})));
    let no = client(Scripted::new(|_, _| json!({"skill": choice_ans("none", json!({"none": 0.9}))})));
    run_all(&mut cache(&yes, cases3(), Some(&store), false), &mut calls);
    let mut ec = cache(&no, cases3(), Some(&store), false);
    run_all(&mut ec, &mut calls);
    assert_eq!(ec.misses, 3);
}

// --- offline suites -------------------------------------------------------------------------------------------------------------
#[test]
fn drift_offline_eval_reports_the_separation_not_just_accuracy() {
    let r = run("drift", client(Scripted::new(|_, _| json!({"drift": noul_ans(0.5)}))), None, false).unwrap();
    assert!(r["n_cases"] == 12 && r["rule_resolved"] == 4 && r["calibrated"] == false, "{r}");
    assert!(r["separation_auc"] == 0.5 && r["tp"] == 0); // a constant judge separates nothing; the suite says so
}

#[test]
fn interactive_offline_eval_separates_acted_from_shadow_results() {
    let r = run("interactive", client(Scripted::new(|_, _| json!({"pick": choice_ans("o0", json!({"o0": 0.9, "none": 0.1}))}))), None, false).unwrap();
    assert!(r["n_cases"] == 20 && r["calibrated"] == false && r["acted_wrong"] == json!([]), "{r}");
    assert!(r["stages"]["needs_authority"] == 2 && r["stages"]["rule"] == 4, "{}", r["stages"]);
}

#[test]
fn skillrouter_eval_suite_runs_offline() {
    let r = run("skillrouter", client(Scripted::new(|_, _| json!({"skill": choice_ans("none", json!({"none": 0.9}))}))), None, false).unwrap();
    assert!(r["new_router"]["n"] == 30 && r["legacy"]["n"] == 30, "{r}");
}

#[test]
fn agentrouter_offline_eval_reports_fixes_and_breakages_honestly() {
    let j = Scripted::new(|state, q| {
        let crit = q["agent"]["criteria"].as_object().unwrap();
        let low = state.as_str().unwrap_or("").to_lowercase();
        let k = crit.iter().find(|(_, v)| v.as_str().unwrap().contains("role plan") && low.contains("plan")).map_or("a0".to_string(), |(k, _)| k.clone());
        json!({"agent": choice_ans(&k, json!({k.clone(): 0.9, "a0": 0.1}))})
    });
    let r = run("agentrouter", client(j), None, false).unwrap();
    assert!(r["n_cases"] == 10 && r["decision_calls"] == 10, "{r}");
    assert!(["fixed_wrong_pick", "broke_right_pick", "ranker_only_suitable"].iter().all(|k| r.get(k).is_some()));
}

#[test]
fn retrieval_offline_eval_reports_harmful_and_missed_skips_separately() {
    let judge = |p: f64| client(Scripted::new(move |_, _| json!({"history": noul_ans(p)})));
    let r = run("retrieval", judge(0.01), None, false).unwrap(); // a judge that is always sure "self-contained"
    assert!(r["n_cases"] == 16 && r["rule_resolved"] == 8 && r["harmful_skips"] == json!([]), "{r}"); // cue rule protects history tasks
    let r2 = run("retrieval", judge(0.9), None, false).unwrap();
    assert!(r2["tp"] == 0 && r2["missed_savings"].as_array().unwrap().len() == 8, "{r2}");
}

#[test]
fn toolout_offline_eval_beats_the_legacy_tail_at_the_same_budget() {
    let r = run("toolout", client(Scripted::new(|_, _| json!({"admit": choice_ans("keep", json!({"keep": 0.9, "keep_": 0.1}))}))), None, false).unwrap();
    let n = r["n_cases"].as_i64().unwrap();
    assert!(r["fn"] == 0 && r["admitted_keeps_cause"] == format!("{n}/{n}"), "{r}");
    assert!(r["legacy_keeps_cause"].as_str().unwrap().split('/').next().unwrap().parse::<i64>().unwrap() < n);
    assert!(r["mean_token_saving_vs_raw"].as_f64().unwrap() > 0.6);
}

#[test]
fn codesec_eval_suite_agrees_with_the_corpus() {
    let r = run("codesec", client(Scripted::new(|_, _| json!({"hidden_behavior": noul_ans(0.05)}))), None, false).unwrap();
    assert!(r["false_positives"] == json!([]) && r["false_negatives"] == json!([]) && r["expected_rules_missed"] == json!([]), "{r}");
}

#[test]
fn commit_corpus_secret_belt_is_perfect_on_the_labelled_secret_group() {
    let table = |k: &str| match k { "message_matches_diff" => 0.9, "scope_creep" => 0.1, _ => 0.05 };
    let j = Scripted::new(move |_, q| Value::Object(q.as_object().unwrap().keys().map(|k| (k.clone(), noul_ans(table(k)))).collect()));
    let r = run("commit", client(j), None, false).unwrap();
    let sb = &r["secret_belt"];
    assert!(sb["n"] == 20 && sb["false_positives"] == json!([]) && r["secret_belt_plus_semantic"]["false_positives"] == json!([]), "{sb}");
}

#[test]
fn symbol_ranges_follow_indentation() {
    let src = "import x\n\n\ndef a(x,\n      y):\n    return 1\n\n\nclass B:\n    def m(self):\n        pass\n\nz = 1\n";
    assert_eq!(symbol_range(src, "a"), Some((4, 6)));
    assert_eq!(symbol_range(src, "B"), Some((9, 11)));
    assert_eq!(symbol_range(src, "m"), Some((10, 11)));
    assert_eq!(symbol_range(src, "nope"), None);
}

/// Slow in debug (~30 s: scans the repo per query), so ignored by default (`cargo test --release -- --ignored codectx_suite`). The
/// Python Core's `evalkit.run("codectx", None)` gave exactly these numbers (checked 2026-11-22): n 26, recall 0.154, mean rank
/// 2.25, reduction 0.992, the same 22 missed symbols (the corpus is aimed at a live judge; the lexical stage alone finds 4).
#[test]
#[ignore]
fn codectx_suite_matches_the_python_core_without_a_judge() {
    let r = run("codectx", None, None, false).unwrap();
    assert!(r["n"] == 26 && r["decision_calls_total"] == 0 && r["recall"] == 0.154 && r["mean_rank_when_found"] == 2.25 && r["context_reduction_mean"] == 0.992, "{r}");
    assert_eq!(r["missed"].as_array().unwrap().len(), 22);
}

#[test]
fn taskgraph_suite_scores_the_fixture_plans() {
    let r = run("taskgraph", None, None, false).unwrap();
    assert!(r["n_cases"] == 8 && r["dependency_order_ok"] == 1.0 && r["containment_ok"] == 1.0 && r["retry_ok"] == 1.0, "{r}");
    assert!(r["expected_pinned"] == 8 && r["expected_match"] == 1.0, "{r}");
    // a persistently failing step is BLOCKED after its retry budget and its dependents never start
    let c = r["cases"].as_array().unwrap().iter().find(|c| c["id"] == "swe-lite-unfixable-step").unwrap();
    assert_eq!(c["by_state"], json!({"BLOCKED": 1, "DONE": 2, "NEW": 1}));
    assert_eq!(r["by_source"], json!({"gaia-shaped": 2, "swe-bench-lite-shaped": 4, "terminal-bench-shaped": 2}));
}
