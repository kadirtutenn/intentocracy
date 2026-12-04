//! Port of manager.py: temporary manager. Decompose a complex intent into a small DAG of atomic tasks, run independent
//! ones in parallel. The planner is judged only on the plan it produced (structure), never on executors' failures.
//! Model-proposed acceptance commands run on the host, so only single invocations of known test runners are accepted.
//! Plan tasks stay JSON objects (they travel into events and mission payloads unchanged).
use crate::classify::{max_risk, rule_risk};
use crate::error::Result;
use crate::mandate;
use crate::router::PriorTable;
use crate::security::truthy;
use crate::util::{char_slice, prefix, py_repr_list, py_repr_str, py_str};
use crate::verify::{self, EvalOpts};
use crate::{db, ollaya, workflows};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

pub const MAX_TASKS: usize = 8;
pub const MAX_DEPTH: i64 = 1;
/// AA intelligence, min-max normalised over known models; config `orchestrator.min_intelligence`
pub const MIN_INTELLIGENCE: f64 = 0.85;
pub const LONG_INTENT: usize = 900;
const PLAN_FIELDS: [&str; 1] = ["TASKS"];
const DESCRIPTION_KEYS: [&str; 5] = ["description", "objective", "task", "title", "summary"];
const CHECK_KEYS: [&str; 5] = ["check", "acceptance_check", "acceptance", "verify", "test"];
const INSTRUCTIONS_KEYS: [&str; 4] = ["instructions", "instruction", "steps", "details"];
const ROLES: [&str; 3] = ["helper", "wiring", "behavior"];

static SAFE_CHECK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:python3? -m pytest|uv run pytest|pytest|npm test|npm run test|swift build|swift test|cargo test|go test|grep -q|test -[fde])(?:\s+[\w./:=@,+-]+)*$").unwrap()
});
static BUILD_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:swift build|cargo build|go build|npm run build|tsc)\b").unwrap());
static UNSAFE_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[;&|`$<>(){}\\\n]").unwrap());
static MULTI_PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*(?:\d+[.)]|[-*•]|\(\d+\))\s+\S|\(\d+\)\s*\S").unwrap());

/// The Sovereign's own check commands split on `&&`: commands it authored are trusted as subtask checks verbatim.
pub fn atoms(cmds: &[String]) -> HashSet<String> {
    cmds.iter().flat_map(|c| c.split(" && ")).map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect()
}

/// A `&&` chain whose every step is a plain known test-runner invocation or verbatim one of the Sovereign's own
/// check steps (`atoms`). Anything else a model wrote never runs on the host.
/// ponytail: Python's extra `shlex.split` is dropped: SAFE_CHECK already rejects every quote and backslash.
pub fn safe_check(cmd: &Value, trusted: &HashSet<String>) -> Option<String> {
    let cmd = cmd.as_str()?.trim();
    if cmd.is_empty() {
        return None;
    }
    for a in cmd.split(" && ").map(str::trim) {
        if trusted.contains(a) {
            continue;
        }
        if a.is_empty() || UNSAFE_CHARS.is_match(a) || !SAFE_CHECK.is_match(a) {
            return None;
        }
    }
    Some(cmd.to_string())
}

pub fn build_only(cmd: Option<&str>) -> bool {
    match cmd {
        None | Some("") => true,
        Some(c) => c.split(" && ").all(|a| BUILD_ONLY.is_match(a.trim())),
    }
}

fn truthy_get<'a>(t: &'a Value, k: &str) -> Option<&'a Value> {
    t.get(k).filter(|v| truthy(v))
}

/// `next((str(t[k]) for k in keys if str(t.get(k) or "").strip()), "")`
fn first_text(t: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| truthy_get(t, k).map(py_str).filter(|s| !s.trim().is_empty())).unwrap_or_default()
}

/// Tasks keyed and dependency-ordered (a DAG); the legacy {description, check} shape is a DAG without edges.
/// Unknown or cyclic dependencies make the plan unusable (the planner is judged on its structure).
pub fn parse_plan(worker_return: Option<&Value>, trusted: &HashSet<String>) -> Option<Vec<Value>> {
    let tasks = worker_return?.get("TASKS")?.as_array().filter(|t| !t.is_empty())?;
    let mut out: Vec<Value> = vec![];
    for (i, t) in tasks.iter().take(MAX_TASKS).enumerate() {
        let t = match t {
            Value::String(s) => json!({"description": s}),
            Value::Object(_) => t.clone(),
            _ => return None,
        };
        // models vary the key names (measured: objective/deliverable/acceptance_check); accept the common ones
        let mut desc = first_text(&t, &DESCRIPTION_KEYS);
        if let Some(d) = truthy_get(&t, "deliverable") {
            let d = py_str(d);
            if !desc.contains(&d) {
                desc = if desc.is_empty() { d } else { format!("{desc} (deliverable: {d})") };
            }
        }
        if desc.trim().is_empty() {
            return None;
        }
        let check = CHECK_KEYS.iter().find_map(|k| truthy_get(&t, k)).cloned();
        let mut lists: Vec<&Vec<Value>> = vec![];
        let empty = vec![];
        for k in ["deps", "files", "symbols", "uses"] {
            match truthy_get(&t, k) {
                None => lists.push(&empty),
                Some(Value::Array(a)) => lists.push(a),
                Some(_) => return None,
            }
        }
        let (deps, files, symbols, uses) = (lists[0], lists[1], lists[2], lists[3]);
        let instructions = first_text(&t, &INSTRUCTIONS_KEYS);
        let uniq = |xs: &Vec<Value>, strip_dot: bool| -> Vec<String> {
            xs.iter().filter(|f| truthy(f)).map(|f| {
                let s = py_str(f);
                let s = s.trim();
                if strip_dot { s.strip_prefix("./").unwrap_or(s).to_string() } else { s.to_string() }
            }).collect::<BTreeSet<_>>().into_iter().collect()
        };
        let key = truthy_get(&t, "key").or_else(|| truthy_get(&t, "id")).map(py_str).unwrap_or_else(|| format!("t{}", i + 1));
        let bucket = t.get("bucket").and_then(Value::as_str).filter(|b| ollaya::BUCKETS.iter().any(|(k, _)| k == b));
        let size = t.get("size").and_then(Value::as_str).filter(|s| ["S", "M"].contains(s)).unwrap_or("M");
        let role = t.get("role").and_then(Value::as_str).filter(|r| ROLES.contains(r)).unwrap_or("behavior");
        out.push(json!({
            "key": key, "description": char_slice(desc.trim(), 0, 600), "instructions": char_slice(instructions.trim(), 0, 2000),
            "deps": deps.iter().map(py_str).collect::<Vec<_>>(), "files": uniq(files, true),
            "bucket": bucket, "size": size, "symbols": uniq(symbols, false), "uses": uniq(uses, false), "role": role,
            "check": check.as_ref().and_then(|c| safe_check(c, trusted)), "proposed_check": check,
        }));
    }
    let keys: Vec<&str> = out.iter().map(|t| t["key"].as_str().unwrap()).collect();
    let uniq_keys: HashSet<&str> = keys.iter().copied().collect();
    if uniq_keys.len() != keys.len()
        || out.iter().any(|t| str_list(t, "deps").iter().any(|d| !uniq_keys.contains(d.as_str()) || d == t["key"].as_str().unwrap()))
    {
        return None;
    }
    topological(&out)
}

pub(crate) fn str_list(t: &Value, k: &str) -> Vec<String> {
    t.get(k).and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default()
}

fn key_of(t: &Value) -> String {
    py_str(&t["key"])
}

/// Plan order kept where the edges allow it; None on a cycle.
pub fn topological(plan: &[Value]) -> Option<Vec<Value>> {
    let (mut done, mut out, mut left): (HashSet<String>, Vec<Value>, Vec<Value>) = (HashSet::new(), vec![], plan.to_vec());
    while !left.is_empty() {
        let i = left.iter().position(|t| str_list(t, "deps").iter().all(|d| done.contains(d)))?;
        let t = left.remove(i);
        done.insert(key_of(&t));
        out.push(t);
    }
    Some(out)
}

/// topological order: every dependency's ancestors are already known
pub(crate) fn ancestors(plan: &[Value]) -> HashMap<String, HashSet<String>> {
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    for t in plan {
        let mut set: HashSet<String> = HashSet::new();
        for d in str_list(t, "deps") {
            if let Some(a) = out.get(&d) {
                set.extend(a.iter().cloned());
            }
            set.insert(d);
        }
        out.insert(key_of(t), set);
    }
    out
}

fn sorted_inter(a: &[String], b: &[String]) -> Vec<String> {
    let bs: HashSet<&String> = b.iter().collect();
    a.iter().filter(|x| bs.contains(x)).cloned().collect::<BTreeSet<_>>().into_iter().collect()
}

/// Deterministic plan rules (ADR-020): a split that can collide is a planning error, rejected before anything runs.
/// Two tasks may run at the same time only if neither depends on the other; such tasks must own disjoint files and
/// disjoint symbols, a task using another task's symbol must depend on it, and every task is small and checkable.
pub fn validate(plan: &[Value], min_tasks: usize) -> Vec<String> {
    let (mut errs, anc) = (vec![], ancestors(plan));
    if plan.len() < min_tasks {
        // a resumed plan may legitimately have one task left
        errs.push("a single-task plan is not a decomposition: split the work into at least two small tasks".to_string());
    }
    let mut owner: HashMap<String, Vec<String>> = HashMap::new();
    for t in plan {
        let k = key_of(t);
        let files_ok = t.get("files").and_then(Value::as_array).is_some_and(|f| !f.is_empty());
        if !files_ok {
            errs.push(format!("task {k}: missing files"));
            errs.push(format!("{k} declares no files: list every path it creates or modifies"));
        }
        if t["size"] != "S" {
            errs.push(format!("{k} is size M: split it into S tasks (one small change, one check each)"));
        }
        if !t.get("instructions").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
            errs.push(format!("task {k}: missing instructions"));
        }
        let check = t.get("check").and_then(Value::as_str).filter(|c| !c.is_empty());
        if truthy_get(t, "proposed_check").is_some() && check.is_none() {
            errs.push(format!("{k}: check {} is not allowed; use a plain test-runner command or verbatim one of the \
                               Sovereign's check steps (joined with ' && ')", py_repr_str(&prefix(&py_str(&t["proposed_check"]), 120))));
        } else if t["role"] == "behavior" && build_only(check) {
            errs.push(format!("{k} changes behaviour but its check only builds: give it a check that exercises that behaviour"));
        }
        for sym in str_list(t, "symbols") {
            owner.entry(sym).or_default().push(k.clone());
        }
    }
    let related = |a: &str, b: &str| anc.get(b).is_some_and(|s| s.contains(a)) || anc.get(a).is_some_and(|s| s.contains(b));
    for (i, a) in plan.iter().enumerate() {
        for b in &plan[i + 1..] {
            let (ka, kb) = (key_of(a), key_of(b));
            if related(&ka, &kb) {
                continue;
            }
            let both = sorted_inter(&str_list(a, "files"), &str_list(b, "files"));
            if !both.is_empty() {
                errs.push(format!("{ka} and {kb} can run at the same time but both touch {}: give each file one owner, put shared \
                                   code in its own task and make the others depend on it", py_repr_list(&both)));
            }
            let both = sorted_inter(&str_list(a, "symbols"), &str_list(b, "symbols"));
            if !both.is_empty() {
                errs.push(format!("{ka} and {kb} both define {}: every symbol has exactly one owner", py_repr_list(&both)));
            }
        }
    }
    for t in plan {
        let k = key_of(t);
        for sym in str_list(t, "uses") {
            for o in owner.get(&sym).into_iter().flatten() {
                if *o != k && !anc.get(&k).is_some_and(|s| s.contains(o)) {
                    errs.push(format!("{k} uses {sym} defined by {o} but does not depend on it"));
                }
            }
        }
    }
    errs
}

/// The subtask's instruction with the files it owns: sibling tasks run at the same time on other branches.
pub fn scoped_text(t: &Value) -> String {
    let mut parts: Vec<String> = vec![];
    for k in ["description", "instructions"] {
        if let Some(v) = truthy_get(t, k) {
            parts.push(py_str(v));
        }
    }
    let files = str_list(t, "files");
    if !files.is_empty() {
        parts.push(format!("Create or modify ONLY these files: {}. Other tasks are changing other files of this project at the same \
                            time; touching any other file makes this task fail.", files.join(", ")));
    }
    parts.join("\n\n")
}

/// Paths a subtask changed beyond the files its plan task owns (checked after it ran: agents do not always obey).
pub fn scope_violation(changed: &[String], files: &[String]) -> Vec<String> {
    let owned: HashSet<&String> = files.iter().collect();
    changed.iter().filter(|c| !owned.contains(c)).cloned().collect::<BTreeSet<_>>().into_iter().collect()
}

/// Not started, every dependency integrated, and no file shared with a running task (or one picked this round).
/// A task that declares no files may touch anything: it runs alone (the legacy plan shape therefore runs in order).
pub fn ready(plan: &[Value], merged: &HashSet<String>, running: &[Value], started: &HashSet<String>) -> Vec<Value> {
    if running.iter().any(|t| str_list(t, "files").is_empty()) {
        return vec![];
    }
    let mut busy: HashSet<String> = running.iter().flat_map(|t| str_list(t, "files")).collect();
    let mut out: Vec<Value> = vec![];
    for t in plan {
        if started.contains(&key_of(t)) || !str_list(t, "deps").iter().all(|d| merged.contains(d)) {
            continue;
        }
        let files = str_list(t, "files");
        if files.is_empty() {
            if running.is_empty() && out.is_empty() {
                return vec![t.clone()];
            }
            continue;
        }
        if files.iter().any(|f| busy.contains(f)) {
            continue;
        }
        busy.extend(files);
        out.push(t.clone());
    }
    out
}

/// The planner's bucket/size replace classification for a subtask. Risk never drops below the parent intent's (a
/// part of a medium-risk change is not low-risk work that may self-accept) or the deterministic risk rules.
pub fn fingerprint(t: &Value, text: &str, write: bool, parent_risk: &str) -> Option<Value> {
    let bucket = truthy_get(t, "bucket")?;
    Some(json!({"bucket": bucket, "risk": max_risk(&[rule_risk(text), Some(parent_risk)]),
                "complexity": if t["size"] == "S" { 1 } else { 3 }, "mutates": write, "needs_repository": true, "degraded": false,
                "sources": {"all": "planner"}, "confidence": {}}))
}

/// Plan up front when the request names 3+ deliverables or is long: weak executors do narrow, specific subtasks
/// better than one sprawling brief. Text shape only; the classifier's complexity is not a size signal (ADR-013).
pub fn multi_part(text: &str) -> Option<String> {
    if MULTI_PART.find_iter(text).count() >= 3 {
        return Some("request lists 3+ separate deliverables".into());
    }
    let n = text.chars().count();
    (n > LONG_INTENT).then(|| format!("request is long ({n} chars)"))
}

/// Decompose up front instead of paying a whole timeout first: a similar intent in this project already ran out
/// of our time budget (`retry.decompose`). The classifier's complexity is not a size signal (ADR-013, AUC 0.485).
pub fn too_big(conn: &Connection, text: &str, project_id: Option<&str>) -> Result<Option<String>> {
    let mut st = conn.prepare_cached(
        "SELECT i.raw_request, json_extract(e.payload,'$.from_run') FROM events e
         JOIN intents i ON i.intent_id=e.intent_id WHERE e.kind='retry.decompose'
         AND i.project_id=? ORDER BY e.ts DESC LIMIT 50")?;
    let rows: Vec<(Option<String>, Option<String>)> = st.query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    for (prev, rid) in rows {
        if workflows::similarity(text, &prev.unwrap_or_default(), None) >= workflows::MIN_SIMILARITY {
            return Ok(Some(format!("a similar intent timed out ({})", rid.unwrap_or_else(|| "None".into()))));
        }
    }
    Ok(None)
}

/// The planner decides every subtask's shape, so it is held to an intelligence floor and is NOT subject to the
/// Sovereign's operator exclusions (a free-only policy steers executors, never the orchestrator; ADR-018).
/// Agents without an AA score are dropped while any scored agent clears the floor; none clears it -> all planners.
pub fn orchestrators(conn: &Connection, pt: &PriorTable, planners: &[Value]) -> Result<(Vec<Value>, String)> {
    let floor_v = db::get_config(conn, "orchestrator.min_intelligence")?.unwrap_or_else(|| json!(MIN_INTELLIGENCE));
    let floor = floor_v.as_f64().unwrap_or(MIN_INTELLIGENCE);
    let smart: Vec<Value> = planners.iter().filter(|a| pt.score(a["agent_id"].as_str().unwrap_or(""), "planning").unwrap_or(0.0) >= floor).cloned().collect();
    Ok(if smart.is_empty() { (planners.to_vec(), format!("no planner clears intelligence {}", py_str(&floor_v))) }
       else { (smart, format!("intelligence >= {}", py_str(&floor_v))) })
}

pub fn planner_mandate(base: &Value, trusted: &HashSet<String>, rejected: Option<&[String]>) -> Value {
    let mut m = base.clone();
    let mut sorted_trusted: Vec<&String> = trusted.iter().collect();
    sorted_trusted.sort();
    let mut buckets: Vec<&str> = ollaya::BUCKETS.iter().map(|(k, _)| *k).collect();
    buckets.sort();
    let mut c: Vec<Value> = base["constraints"].as_array().cloned().unwrap_or_default();
    let mut add = |s: String| c.push(Value::String(s));
    add("Do not modify any files: only plan".into());
    add(format!("Decompose into 2..{MAX_TASKS} small tasks; each is size S (one small change a cheap agent finishes in a few \
                 minutes), with one objective, one deliverable and one acceptance check"));
    add("Tasks without a dependency between them run AT THE SAME TIME on separate branches that are merged afterwards, so \
         they must never collide: every file and every symbol (function, type) has exactly one owner task. Put shared \
         code (helpers, types) in its own task first; tasks using it list it in `deps` and the symbols in `uses`".into());
    add("Prefer one file per task: where the language allows several files per module (Swift, Go, Python packages), split \
         a large new file into a helper file plus one file per feature instead of giving one task the whole file".into());
    add("Files every change tends to touch (package manifests, lock files, registries, __init__/index files, one-line \
         wiring into an existing runner) belong to ONE task, normally the last one, depending on the tasks it wires in".into());
    add("`role`: helper (shared code only), wiring (connects finished parts), or behavior (anything users or tests can \
         observe). A behavior task's check must exercise that behaviour, not only build".into());
    add(format!("A check is a plain test-runner command (`python3 -m pytest -q tests/test_x.py`, `swift test --filter X`) or \
                 verbatim one or more of these Sovereign check steps joined with ' && ': {}",
                if sorted_trusted.is_empty() { "(none)".to_string() } else { sorted_trusted.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" | ") }));
    add("Never add a verification-only or review-only task: every task changes files; the integrated result is verified \
         with the Sovereign's checks automatically".into());
    add(format!("`bucket` is one of {}", py_repr_list(&buckets)));
    add("Every task must set `files`: a non-empty list of repo-relative paths it creates or modifies".into());
    add("Every task must set `instructions`: 3-8 sentences describing exactly what to do in those files".into());
    add("Every task's `check` must be a plain test-runner command allowed by SAFE_CHECK and must not be build-only for a behavior task".into());
    add(r#"TASKS must be a JSON list of objects exactly like {"key": "t1", "description": "...", "deps": [], "bucket": "code_small_edit", "size": "S", "role": "helper", "files": ["path/a.py"], "instructions": "3-8 sentences describing the exact change", "symbols": ["helper_fn"], "uses": [], "check": "..."}"#.into());
    if let Some(r) = rejected.filter(|r| !r.is_empty()) {
        add(format!("Your previous plan was rejected by deterministic plan rules; fix every point: {}", r.iter().take(12).cloned().collect::<Vec<_>>().join("; ")));
    }
    m["constraints"] = Value::Array(c);
    let mut rc = base["return_contract"].as_object().cloned().unwrap_or_default();
    let fields: Vec<&str> = mandate::RETURN_FIELDS.iter().chain(PLAN_FIELDS.iter()).copied().collect();
    rc.insert("fields".into(), json!(fields));
    m["return_contract"] = Value::Object(rc);
    m
}

pub fn judge_plan(conn: &Connection, run_id: &str, plan: Option<&[Value]>, errors: &[String]) -> Result<()> {
    let ok = plan.is_some() && errors.is_empty();
    let n = plan.map_or(0, <[Value]>::len);
    let dropped = plan.map_or(0, |p| p.iter().filter(|t| truthy(&t["proposed_check"]) && !truthy(&t["check"])).count());
    let mut ev = Map::new();
    ev.insert("tasks".into(), json!(n));
    ev.insert("unsafe_checks_dropped".into(), json!(dropped));
    if !errors.is_empty() {
        ev.insert("rule_violations".into(), json!(errors));
    }
    verify::record_evaluation(conn, run_id, "deterministic", ok, &EvalOpts {
        evidence: Some(&Value::Object(ev)), failure_type: if ok { None } else { Some("DECOMPOSITION") }, counts_for_merit: true,
        evaluator_id: Some("plan-structure"), score: None })?;
    conn.execute("UPDATE runs SET accepted=?, verified=1, failure_type=?, acceptance_source='plan_structure' WHERE run_id=?",
                 rusqlite::params![ok as i64, if ok { None } else { Some("DECOMPOSITION") }, run_id])?;
    Ok(())
}
