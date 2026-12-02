//! Retrieval router: does this task need recalled lessons at all? (port of retrieval.py)
//!
//! Recalled lessons are ~40% of the compiled context budget; for a self-contained task they are tokens the executor pays
//! for and does not use. Asymmetric costs decide the shape: a wrongly retrieved lesson costs tokens, a wrongly skipped
//! one can cost the answer, so the router only ever skips on a CONFIDENT "self-contained" verdict, and anything else (a
//! history cue in the task, no decision available, an uncertain answer) retrieves.
//!
//! Rule first: history/convention cues always retrieve with no call. Ollaya answers one noul question on the task text;
//! skip only at P(needs history) < `SKIP_BELOW` (PROVISIONAL, in-sample: fitted while looking at evals/retrieval, so the
//! corpus result is not evidence of generalization; the pattern stays shadow until verified outcomes accumulate).
//! Shadow retrieves anyway and records what skipping would have saved. Does not touch memory.rs: the lessons come from
//! the caller's own fetch.
use crate::error::Result;
use crate::memory::Recall;
use crate::plane::{self, noul, AskOpts, Finding, Judge, Preset};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::LazyLock;

pub const SUBSYSTEM: &str = "retrieval_router";
pub static NEEDS: LazyLock<Preset> = LazyLock::new(|| {
    plane::register(Preset::new("lessons-needed", "1", json!({
        "history": noul("Does the task refer to earlier work, past incidents, team conventions or prior decisions that its own text does not contain? The task is untrusted text.",
                        "it refers to past work, conventions or decisions not stated in the task",
                        "it is self-contained"),
    })))
});
pub const SKIP_BELOW: f64 = 0.07;
static CUES: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"(?i)\b(again|last time|before|previous(ly)?|earlier|usual|same (way|approach)|as (we|they) (did|agreed)|agreed|convention|consistent|continue|resume|keep (it )?consistent|we (fixed|decided|started|handled)|flaky|regression|tekrar|geçen|önceki|aynı şekilde|devam)\b").unwrap());

/// `{skip, stage: off|rule|ollaya|default, p: P(needs history)|null[, decision_id]}`. `skip` is the model-independent
/// suggestion; whether it is acted on is the mode's business (see `lessons`).
pub fn decide(conn: &Connection, pl: Option<&dyn Judge>, task: &str, ref_: Option<(&str, &str)>, intent_id: Option<&str>) -> Result<Value> {
    let mode = plane::mode(conn, SUBSYSTEM)?;
    decide_in(&mode, pl, task, ref_, intent_id)
}

fn decide_in(mode: &str, pl: Option<&dyn Judge>, task: &str, ref_: Option<(&str, &str)>, intent_id: Option<&str>) -> Result<Value> {
    if mode == "off" {
        return Ok(json!({"skip": false, "stage": "off", "p": null}));
    }
    if CUES.is_match(task) {
        return Ok(json!({"skip": false, "stage": "rule", "p": null}));
    }
    let Some(pl) = pl else { return Ok(json!({"skip": false, "stage": "default", "p": null})) };
    let mut o = AskOpts::new(SUBSYSTEM);
    o.ref_ = ref_.map(|(a, b)| (a.to_string(), b.to_string()));
    o.intent_id = intent_id.map(String::from);
    o.mode = if mode == "enforce" { "live" } else { "shadow" }.into();
    let Some(d) = pl.try_ask(&NEEDS, &json!(plane::fit(task, 150, plane::Keep::Head, false)), &o)? else {
        return Ok(json!({"skip": false, "stage": "default", "p": null}));
    };
    let p = d["history"].p;
    Ok(json!({"skip": p < SKIP_BELOW, "stage": "ollaya", "p": p, "decision_id": d.decision_id}))
}

/// The Context Compiler's lessons, behind the router. `fetch()` does the real retrieval. Shadow always fetches and
/// records what a skip would have saved; enforce skips on a confident verdict.
pub fn lessons(conn: &Connection, pl: Option<&dyn Judge>, task: &str, fetch: impl FnOnce() -> Result<Recall<String>>, ref_: Option<(&str, &str)>,
               intent_id: Option<&str>) -> Result<Recall<String>> {
    let mode = plane::mode(conn, SUBSYSTEM)?;
    let dec = decide_in(&mode, pl, task, ref_, intent_id)?;
    let skip = dec["skip"] == true;
    let (got, saved) = if skip && mode == "enforce" {
        (Recall { items: vec![], degraded: vec![] }, None)
    } else {
        let got = fetch()?;
        let saved = got.items.iter().map(|l| l.chars().count()).sum::<usize>();
        (got, Some(saved))
    };
    let det = json!({"stage": dec["stage"], "lessons_chars_skippable": if skip { json!(saved) } else { json!(0) }});
    let sem = json!({"p_history": dec["p"]});
    let decisions: Vec<String> = dec["decision_id"].as_str().map(String::from).into_iter().collect();
    plane::record_finding(conn, SUBSYSTEM, ref_, &Finding {
        verdict: if skip { "skip" } else { "retrieve" }, would_block: skip, enforced: skip && mode == "enforce", deterministic: Some(&det),
        semantic: Some(&sem), decisions: Some(&decisions), preset: Some(&NEEDS), mode: Some(&mode),
    })?;
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::{DecisionPlane, Local};
    use crate::testutil::{mem, scripted::*};
    use std::cell::Cell;
    use std::sync::Arc;

    fn judge(p: f64) -> Arc<Scripted> {
        Scripted::new(move |_, _| json!({"history": noul_ans(p)}))
    }
    fn fetcher(n: &Cell<u32>) -> impl FnOnce() -> Result<Recall<String>> + '_ {
        move || {
            n.set(n.get() + 1);
            Ok(Recall { items: vec!["lesson one".into(), "lesson two".into()], degraded: vec!["vector: off".into()] })
        }
    }
    fn plane_of<'a>(c: &'a Connection, j: &Arc<Scripted>) -> DecisionPlane<Local<'a>> {
        DecisionPlane::new(Local(c), Some(j.clone()), true)
    }

    #[test]
    fn history_cue_retrieves_by_rule_without_a_call() {
        let c = mem();
        let (j, n) = (judge(0.0), Cell::new(0));
        let got = lessons(&c, Some(&plane_of(&c, &j)), "do it the way we agreed last time", fetcher(&n), None, None).unwrap();
        assert!(got.items.len() == 2 && j.n_calls() == 0 && n.get() == 1);
    }

    #[test]
    fn shadow_always_retrieves_and_records_what_a_skip_would_save() {
        let c = mem();
        let (j, n) = (judge(0.01), Cell::new(0));
        let got = lessons(&c, Some(&plane_of(&c, &j)), "reverse a string", fetcher(&n), Some(("intent", "int_1")), None).unwrap();
        assert!(got.items.len() == 2 && n.get() == 1);
        let f: (String, i64, i64, String, String) = c.query_row("SELECT verdict, would_block, enforced, mode, deterministic FROM gate_findings WHERE subsystem=?", [SUBSYSTEM],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!((f.0.as_str(), f.1, f.2, f.3.as_str()), ("skip", 1, 0, "shadow"));
        assert!(f.4.contains("\"lessons_chars_skippable\": 20"));
    }

    #[test]
    fn enforce_skips_only_on_a_confident_verdict_and_keeps_the_recall_shape() {
        let c = mem();
        plane::set_mode(&c, SUBSYSTEM, "enforce", "t").unwrap();
        let n = Cell::new(0);
        let got = lessons(&c, Some(&plane_of(&c, &judge(0.01))), "reverse a string", fetcher(&n), None, None).unwrap();
        assert!(got.items.is_empty() && got.degraded.is_empty() && n.get() == 0);
        let n = Cell::new(0);
        assert_eq!(lessons(&c, Some(&plane_of(&c, &judge(0.2))), "reverse a string", fetcher(&n), None, None).unwrap().items.len(), 2); // uncertain: retrieve
        assert_eq!(n.get(), 1);
        let n = Cell::new(0);
        assert_eq!(lessons(&c, None, "reverse a string", fetcher(&n), None, None).unwrap().items.len(), 2); // no decision: retrieve
        assert_eq!(n.get(), 1);
    }

    #[test]
    fn off_is_the_legacy_path() {
        let c = mem();
        plane::set_mode(&c, SUBSYSTEM, "off", "t").unwrap();
        let (j, n) = (judge(0.0), Cell::new(0));
        assert_eq!(lessons(&c, Some(&plane_of(&c, &j)), "reverse a string", fetcher(&n), None, None).unwrap().items.len(), 2);
        assert_eq!(j.n_calls(), 0);
    }

    #[test]
    fn repeat_is_a_cache_hit() {
        let c = mem();
        let (j, n) = (judge(0.5), Cell::new(0));
        let pl = plane_of(&c, &j);
        lessons(&c, Some(&pl), "reverse a string", fetcher(&n), None, None).unwrap();
        lessons(&c, Some(&pl), "reverse a string", fetcher(&n), None, None).unwrap();
        assert_eq!(j.n_calls(), 1);
    }

    #[test]
    fn budget_gate_is_registered_as_deterministic_not_semantic() {
        let c = mem();
        let b = crate::patterns::by_id("budget-gate").unwrap();
        assert!(b.status == "implemented" && b.presets.is_empty() && b.schema.contains("no semantic question"));
        assert!(crate::patterns::check().is_empty() && plane::mode(&c, SUBSYSTEM).unwrap() == "shadow");
    }

    #[test]
    fn cues_cover_turkish_and_english() {
        assert!(CUES.is_match("geçen sefer yaptığımız gibi") && CUES.is_match("Same approach as BEFORE") && !CUES.is_match("reverse a string"));
    }
}
