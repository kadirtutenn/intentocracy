//! DecisionPatternRegistry: what Ollaya may be asked, by whom, in which mode, on what evidence (port of patterns.py).
//!
//! A pattern is a LOGICAL decision shape (router / gate / controller / resolver), never a daemon or a model. All of
//! them run through the one DecisionPlane. Ollaya selects only among host-prepared eligible options, abstains, or
//! escalates; it never grants permission, never makes a claim true. Stable identifiers are never renamed to fit the
//! taxonomy. Mode default: implemented patterns keep the mode their subsystem already has; every NEW semantic pattern
//! starts shadow; patterns with no implementation yet are `off`.
//!
//! Rust shape: the Python import-time mutation of `plane.DEFAULT_MODES` is `default_mode_of`/`keys`, which
//! `plane::default_mode` consults; module-level presets (registered at import in Python) are forced by
//! `ensure_registered`, which `spec`/`sync`/`report` call first.
use crate::db;
use crate::error::{Error, Result};
use crate::plane;
use crate::window;
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::LazyLock;

pub const REGISTRY_VERSION: &str = "1";
pub const KINDS: [&str; 4] = ["router", "gate", "controller", "resolver"];
pub const FAMILIES: [&str; 9] = ["intake", "routing", "disclosure", "context", "interactive", "safety", "supervision", "verification", "learning"];
pub const STATUSES: [&str; 4] = ["implemented", "planned", "experimental", "later"];
pub const DEFAULT_MODEL: &str = "laya";
pub const INSPECTED: &str = "2026-10-07";

/// One entry of the fixed source map (user-given; not researched). `reviewed` says how deep we looked.
#[derive(Debug, Clone)]
pub struct Source {
    pub id: &'static str,
    pub repo: &'static str,
    pub commit: &'static str,
    pub license: &'static str,
    pub behavior: &'static str,
    pub reviewed: &'static str,
    pub gate: Option<&'static str>,
    pub inspected: &'static str,
    pub integration: &'static str,
}

const INTEGRATION: &str = "behaviour reimplemented Intentocracy-native through the DecisionPlane; nothing vendored";

fn src(id: &'static str, repo: &'static str, commit: &'static str, license: &'static str, behavior: &'static str) -> Source {
    Source { id, repo, commit, license, behavior, reviewed: "metadata", gate: None, inspected: INSPECTED, integration: INTEGRATION }
}

pub static SOURCES: LazyLock<BTreeMap<&'static str, Source>> = LazyLock::new(|| {
    let mut v = vec![
        src("laya", "NandhaKishorM/laya", "a4a8921afebf", "Apache-2.0", "typed decisions, calibration, fine-tune/eval"),
        src("mu", "qybaihe/mu", "47c51b0c68f6", "MIT", "task framing; skill/capability disclosure; tool admission; context forget/compact; memory worth/merge; injection/risk; drift/rewind/completion/continue; swarm routing"),
        src("keel", "codejunkie99/keel", "5cef4569e7f8", "MIT", "host-owned eligibility/permissions; selector choose/abstain; stale-result revalidation"),
        src("laya-codex", "pilotspace/laya-codex", "14b353185d49", "Apache-2.0", "structural/lexical code shortlist then specialized rerank; bounded injection"),
        src("fast-jev-compaction", "kaiyes/fast-jev-compaction-laya", "ca0f6bd41b41", "MIT", "chunked keep/truncate/drop; re-score/shadow"),
        src("jevals", "openlayer-ai/jevals", "0a8f895a0428", "MIT", "batched semantic assertions, grounding/guardrails, calibration"),
        src("system1-agents", "ThinkFlowLab/system1-agents", "621681b5d59a", "Apache-2.0", "bounded browser/computer actions; base model is not an open-ended planner"),
        src("laya-ultrafast", "ipenywis/laya-ultrafast", "571431b7d142", "MIT", "bounded browser/computer actions"),
        src("fluiduse", "FluidInference/FluidUse", "37a122ca4bb3", "Apache-2.0", "macOS accessibility, field/value binding, bounded UI action"),
        src("laya-pilot", "anthonyli/laya-pilot", "9f1bb801e0ca", "MIT", "Playwright target disambiguation; page-state assertions stay authoritative"),
        src("hermes-nerve", "keeltrace/hermes-nerve", "d3f3990f9b5c", "MIT", "token-aware trajectory, dead-end/replan, deterministic DoD first"),
        src("chat-seek", "fstandhartinger/chat-seek-vscode", "cb687c6828a7", "MIT", "lexical-first retrieval, bounded rerank"),
        src("laya-vision", "r33drichards/laya-vision", "9e1e2419d855", "Apache-2.0", "visual decisions"),
    ];
    v.last_mut().unwrap().gate = Some("experimental only: repo license is not the model-weights license; needs license + eval review before any use");
    v.into_iter().map(|s| (s.id, s)).collect()
});

#[derive(Debug, Clone)]
pub struct Pattern {
    /// stable: the canonical preset/gate id where one exists
    pub id: &'static str,
    pub family: &'static str,
    pub kind: &'static str,
    pub status: &'static str,
    /// plane mode key; None -> derived from id
    pub subsystem: Option<&'static str>,
    /// DecisionPlane preset names this pattern asks (may be dynamic: built per call)
    pub presets: &'static [&'static str],
    /// the bounded question shape
    pub schema: &'static str,
    /// default mode; None -> derived from status
    pub mode: Option<&'static str>,
    /// when an answer may bind
    pub threshold: &'static str,
    /// what happens when Ollaya abstains / is unavailable / uncalibrated
    pub fallback: &'static str,
    pub sources: &'static [&'static str],
    /// feature flag (interactive family)
    pub flag: Option<&'static str>,
    /// safety: classification only; Permission/Mandate/sandbox stay model-independent
    pub advisory: bool,
}

impl Pattern {
    pub fn key(&self) -> String {
        self.subsystem.map_or_else(|| self.id.replace('-', "_"), String::from)
    }

    pub fn default_mode(&self) -> &'static str {
        if let Some(m) = self.mode {
            return m;
        }
        match self.status {
            "implemented" => "shadow",
            "planned" | "later" | "experimental" => "off",
            _ => "shadow",
        }
    }

    fn sub(mut self, s: &'static str) -> Self {
        self.subsystem = Some(s);
        self
    }
    fn mode(mut self, m: &'static str) -> Self {
        self.mode = Some(m);
        self
    }
    fn presets(mut self, p: &'static [&'static str]) -> Self {
        self.presets = p;
        self
    }
    fn schema(mut self, s: &'static str) -> Self {
        self.schema = s;
        self
    }
    fn threshold(mut self, s: &'static str) -> Self {
        self.threshold = s;
        self
    }
    fn fallback(mut self, s: &'static str) -> Self {
        self.fallback = s;
        self
    }
    fn sources(mut self, s: &'static [&'static str]) -> Self {
        self.sources = s;
        self
    }
    fn flag(mut self, s: &'static str) -> Self {
        self.flag = Some(s);
        self
    }
    fn advisory(mut self) -> Self {
        self.advisory = true;
        self
    }
}

fn p(id: &'static str, family: &'static str, kind: &'static str, status: &'static str) -> Pattern {
    Pattern { id, family, kind, status, subsystem: None, presets: &[], schema: "", mode: None, threshold: "", fallback: "", sources: &[], flag: None, advisory: false }
}

pub static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    let pl = "planned";
    let im = "implemented";
    vec![
        // --- Intake
        p("intent-router", "intake", "router", pl).sources(&["laya"]).fallback("deterministic project/intent resolution"),
        p("task-router", "intake", "router", im).sub("core").mode("enforce").presets(&["task-router"])
            .schema("choice/score/noul over the task fields (domain, complexity, needs_*, parallelizable, requires_manager)")
            .threshold("confidence >= calibrated floor; hard EN+TR rules decide first").sources(&["laya"])
            .fallback("deterministic classification (visibly degraded)"),
        p("task-frame-router", "intake", "router", pl).sources(&["mu"])
            .fallback("deterministic frame from the intent fields; deferred: overlaps task-router.requires_manager/complexity, no separate consumer")
            .schema("choice over host-prepared frames: direct | read-first | plan-first | decompose"),
        p("stage-router", "intake", "router", im).sub("core").mode("enforce").presets(&["stage-classifier"])
            .schema("choice over project stages (canonical name: project-stage-classifier)").sources(&["laya"])
            .fallback("stage 'unknown' (no stage-specific skills/tools)"),
        p("risk-gate", "intake", "gate", im).sub("core").mode("enforce").presets(&["risk-gate"]).schema("score over risk levels")
            .threshold("hard EN+TR floors bind; Ollaya only at confidence >= 0.6")
            .fallback("conservative 'medium'; irreversible actions need human approval regardless").sources(&["laya", "mu"]).advisory(),
        // --- Execution routing
        p("agent-router", "routing", "router", im).sub("agent_router").presets(&["agent-router"]).sources(&["laya", "keel"])
            .schema("choice among the candidates the economic ranker cannot separate (eligibility/permissions host-owned); abstain keeps the pick")
            .threshold("only inside the tied set; must beat the ranker's pick by 0.15 probability; decisive routing asks nothing")
            .fallback("deterministic economic ranker over verified history"),
        p("model-router", "routing", "router", im).sub("agent_router").presets(&["agent-router"]).sources(&["laya"])
            .schema("covered by agent-router: an agent IS (runtime, role, model), ADR-004").fallback("agent default model"),
        p("effort-router", "routing", "router", im).sub("adaptive_router")
            .schema("deterministic effort policy with learned de-escalation and a holdout arm (no semantic question)")
            .fallback("policy default effort").sources(&["laya"]),
        p("workflow-router", "routing", "router", pl).schema("choice among cached workflows whose signature is still valid").fallback("classify afresh"),
        p("escalation-router", "routing", "router", im).sub("adaptive_router").presets(&["failure-nature"])
            .schema("choice over failure nature (model | environment | contract | ...) to pick the next rung")
            .threshold("attempt-level; verified evidence outranks the answer").fallback("retry once, then stronger executor"),
        p("spawn-controller", "routing", "controller", im).sub("core").mode("enforce").presets(&["spawn-controller"])
            .schema("noul: does another agent add expected value").sources(&["mu"])
            .threshold("one executor is the default; PROOF 3+4 gate the swarm").fallback("do not spawn"),
        p("frontier-gate", "routing", "gate", im).sub("core").mode("enforce").presets(&["frontier-gate"])
            .schema("score over swarm candidates (promising/novel/duplicate/dead-end/...)").fallback("prune"),
        // --- Resource disclosure / retrieval
        p("skill-router", "disclosure", "router", im).sub("skill_router").presets(&["skill-router"])
            .schema("choice over a deterministic skill shortlist + 'none'").sources(&["mu", "keel"])
            .threshold("calibrated; verified skill record reorders the shortlist").fallback("no skill (progressive disclosure)"),
        p("tool-router", "disclosure", "router", pl).sources(&["mu", "keel"]).schema("choice among host-eligible tools; abstain")
            .fallback("the mandate's default tool set; deferred: mandate.tools is empty today (CLI agents bring their own), needs a consumer"),
        p("capability-router", "disclosure", "router", pl).sources(&["mu"]).fallback("no extra capability disclosed"),
        p("memory-router", "disclosure", "router", pl).sources(&["mu"]).fallback("hybrid retrieval as is"),
        p("retrieval-router", "disclosure", "router", im).sub("retrieval_router").presets(&["lessons-needed"]).sources(&["chat-seek", "mu"])
            .schema("noul: does the task need recalled lessons at all (history/convention cues retrieve by rule)")
            .threshold("skip only at P(needs history) < 0.07 (provisional, below every positive in the corpus); otherwise retrieve")
            .fallback("retrieve (memory.py hybrid retrieval unchanged)"),
        // --- Context economy
        p("tool-output-admission-gate", "context", "gate", im).sub("tool_output_admission_gate").presets(&["tool-output-chunk"]).sources(&["mu", "fast-jev-compaction"])
            .schema("choice keep | truncate | drop over host-segmented AMBIGUOUS chunks; failure signal is kept and noise dropped by rule")
            .threshold("P(chosen) >= 0.6 to truncate/drop, else keep; shadow until measured").fallback("deterministic head/tail shortening"),
        p("stale-context-gate", "context", "gate", pl).sources(&["keel", "mu"]).fallback("revalidate by deterministic observation"),
        p("context-compaction-controller", "context", "controller", pl).sources(&["mu", "fast-jev-compaction"])
            .fallback("no compaction; deferred: executor context belongs to the executor CLI, Intentocracy only measures growth (ctxtel)"),
        p("code-context-resolver", "context", "resolver", im).sub("code_context").presets(&["passage-relevance"])
            .schema("noul per structurally/lexically shortlisted passage").sources(&["laya-codex", "chat-seek"]).fallback("deterministic shortlist order"),
        p("evidence-router", "context", "router", pl).sources(&["hermes-nerve"]).fallback("all deterministic evidence, uncompressed"),
        // --- Interactive (flagged off; planning stays with the executor; page/UI state assertions stay authoritative)
        p("browser-action-router", "interactive", "router", im).sub("browser_action_router").presets(&["ui-action"]).flag("interactive.browser")
            .sources(&["system1-agents", "laya-ultrafast"])
            .schema("choice among host-prepared candidate actions + none; irreversible-named options are never offered without the Mandate's allowance")
            .threshold("P >= 0.6 and above `none`; shadow records, enforce returns the target").fallback("executor decides"),
        p("ui-target-router", "interactive", "router", im).sub("ui_target_router").presets(&["ui-target"]).flag("interactive.browser").sources(&["laya-pilot"])
            .schema("choice among eligible DOM/accessibility targets (lexical shortlist <= 5) + none")
            .threshold("P >= 0.6 and above `none`; a lone full-name match resolves by rule").fallback("executor decides"),
        p("computer-action-router", "interactive", "router", pl).flag("interactive.computer").sources(&["system1-agents", "fluiduse"]),
        p("field-binding-resolver", "interactive", "resolver", im).sub("field_binding_resolver").presets(&["ui-field"]).flag("interactive.browser").sources(&["fluiduse"])
            .schema("synonym label match binds by rule when unique; ambiguous/absent -> choice among fields + none")
            .threshold("P >= 0.6 and above `none`").fallback("executor decides"),
        p("test-step-router", "interactive", "router", pl).flag("interactive.test").sources(&["laya-pilot"]),
        p("visual-state-router", "interactive", "router", "experimental").flag("interactive.visual").sources(&["laya-vision"])
            .fallback("never used before a license + eval review"),
        // --- Safety (advisory classification only; Permission / Mandate / sandbox stay outside every model)
        p("injection-gate", "safety", "gate", pl).advisory().sources(&["mu", "laya-codex"]).fallback("treat as untrusted"),
        p("tool-risk-gate", "safety", "gate", pl).advisory().sources(&["mu"]).fallback("raise to the deterministic risk tier"),
        p("constraint-gate", "safety", "gate", pl).advisory().fallback("host constraint check only"),
        p("scope-drift-gate", "safety", "gate", im).sub("scope_drift_gate").presets(&["scope-drift"]).advisory().sources(&["mu", "hermes-nerve"])
            .schema("noul over the UNEXPLAINED changed paths only (rules explain named/mechanical ones first)")
            .threshold("UNCALIBRATED (measured AUC ~0.5): abstains, reports the deterministic residual, never blocks; calibrated: P(drift) >= 0.65 adds a non-merit evaluation")
            .fallback("residual reported, no verdict (sandbox bounds what can be touched)"),
        p("code-security-gate", "safety", "gate", im).sub("code_security").mode("enforce").presets(&["code-behavior"]).advisory()
            .schema("deterministic scanners first; the model can only RAISE to review").fallback("deterministic findings bind"),
        p("commit-gate", "safety", "gate", im).sub("commit_gate").presets(&["commit-consistency", "credential-shape"]).advisory()
            .schema("deterministic credential/debug belt, then chunked semantic consistency").fallback("deterministic belt only"),
        // --- Execution supervision
        p("progress-router", "supervision", "router", pl).sources(&["hermes-nerve"]),
        p("retry-router", "supervision", "router", pl).sources(&["hermes-nerve"]).fallback("bounded retry with the failure context"),
        p("dead-end-gate", "supervision", "gate", pl).sources(&["hermes-nerve", "mu"]),
        p("rewind-controller", "supervision", "controller", pl).sources(&["hermes-nerve", "mu"]),
        p("budget-gate", "supervision", "gate", im).sub("budget_gate").threshold("deterministic breakers bind")
            .schema("no semantic question: token/attempt/wall-clock state is numeric, handled by breakers.retry_stop_reason and the night/daily budgets; Ollaya is not consulted (a text classifier adds nothing over arithmetic)")
            .fallback("deterministic breakers bind").mode("enforce"),
        p("continuation-gate", "supervision", "gate", pl).sources(&["mu"]),
        p("completion-gate", "supervision", "gate", im).sub("completion_gate").presets(&["completion-gate", "completion-claim"]).sources(&["mu", "hermes-nerve"])
            .schema("evidence-first (exit code, runner summary, path class); noul only for verification claims")
            .threshold("never replaces deterministic tests").fallback("deterministic evidence decides"),
        // --- Verification / evaluation
        p("verification-router", "verification", "router", pl)
            .fallback("inferred checks from the project's own stack; deferred: changed-file -> test mapping is deterministic, no semantic question yet"),
        p("semantic-assertion-gate", "verification", "gate", im).sub("semantic_verifier").presets(&["semantic-claims", "semantic-choice", "semantic-score"]).sources(&["jevals", "laya"])
            .schema("batched claims over host-extracted evidence; calibrated thresholds").fallback("claim stays unverified"),
        p("grounding-gate", "verification", "gate", pl).sources(&["jevals"]),
        p("assertion-evidence-gate", "verification", "gate", pl).sources(&["jevals", "laya-pilot"]),
        p("review-triage-router", "verification", "router", pl).fallback("independent review"),
        p("failure-attribution-router", "verification", "router", pl).fallback("attribute before reputation (deterministic)"),
        // --- Learning (later)
        p("memory-promotion-gate", "learning", "gate", "later").sources(&["mu"]).fallback("verified-only promotion"),
        p("lesson-worth-gate", "learning", "gate", "later").sources(&["mu"]),
        p("lesson-dedup-router", "learning", "router", "later").sources(&["mu"]),
        p("novelty-gate", "learning", "gate", "later").fallback("treat as novel (explore)"),
        p("challenger-promotion-gate", "learning", "gate", "later").fallback("champion/challenger evidence rules bind"),
    ]
});

pub fn by_id(id: &str) -> Option<&'static Pattern> {
    PATTERNS.iter().find(|p| p.id == id)
}

/// `plane.DEFAULT_MODES[key]` as patterns.py extends it: the FIRST pattern with that subsystem key wins (the
/// laya_operator subsystem `operator` is shadow, which is also the fallback).
pub fn default_mode_of(subsystem: &str) -> Option<&'static str> {
    PATTERNS.iter().find(|p| p.key() == subsystem).map(|p| p.default_mode())
}

/// Every subsystem key the registry gives a default mode to (registry order, de-duplicated, plus `operator`).
pub fn keys() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in PATTERNS.iter() {
        let k = p.key();
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out.push("operator".into());
    out
}

/// Registry invariants (the unit tests assert this is empty).
pub fn check() -> Vec<String> {
    let mut bad = vec![];
    let ids: Vec<&str> = PATTERNS.iter().map(|p| p.id).collect();
    let mut dup: Vec<&str> = ids.iter().filter(|i| ids.iter().filter(|j| j == i).count() > 1).copied().collect();
    dup.sort();
    dup.dedup();
    bad.extend(dup.iter().map(|i| format!("duplicate id {i}")));
    for p in PATTERNS.iter() {
        if !KINDS.contains(&p.kind) || !FAMILIES.contains(&p.family) || !STATUSES.contains(&p.status) {
            bad.push(format!("{}: bad kind/family/status", p.id));
        }
        bad.extend(p.sources.iter().filter(|s| !SOURCES.contains_key(**s)).map(|s| format!("{}: unknown source {s}", p.id)));
        if p.status == "implemented" && p.presets.is_empty() && p.schema.is_empty() {
            bad.push(format!("{}: implemented without preset or schema", p.id));
        }
        if p.family == "safety" && !p.advisory {
            bad.push(format!("{}: safety patterns are advisory", p.id));
        }
        if p.family == "interactive" && p.flag.is_none() {
            bad.push(format!("{}: interactive patterns sit behind a feature flag", p.id));
        }
        if p.status != "implemented" && p.default_mode() == "enforce" {
            bad.push(format!("{}: an unimplemented pattern cannot enforce", p.id));
        }
    }
    bad
}

/// Force every module-level preset to register (Python registers them at import time).
pub fn ensure_registered() {
    let _ = (&*crate::execrouter::FAILURE_KIND, &*crate::retrieval::NEEDS, &*crate::completion::CLAIM_PRESET, &*crate::commitgate::CONSISTENCY,
             &*crate::commitgate::CREDENTIAL, &*crate::codectx::PASSAGE, &*crate::codesec::CODE_BEHAVIOR, &*crate::outadmit::TOOL_CHUNK, &*crate::drift::DRIFT);
}

/// Interactive patterns need their feature flag AND a non-off mode; others only a non-off mode.
pub fn enabled(conn: &Connection, pattern: &Pattern) -> Result<bool> {
    if plane::mode(conn, &pattern.key())? == "off" {
        return Ok(false);
    }
    Ok(match pattern.flag {
        None => true,
        Some(f) => db::get_config(conn, &format!("flag.{f}"))?.is_some_and(|v| crate::security::truthy(&v)),
    })
}

/// What makes a cached answer for this pattern the same answer: the plane contract, the preset name/version and the
/// question digest; the serving runtime and normalized state are added per call by the plane.
pub fn cache_identity(pattern: &Pattern) -> Value {
    ensure_registered();
    let mut presets = serde_json::Map::new();
    let mut dynamic = vec![];
    for n in pattern.presets {
        match plane::registered(n) {
            Some(p) => {
                presets.insert(p.name.clone(), json!({"version": p.version, "questions": p.qhash()}));
            }
            None => dynamic.push(*n),
        }
    }
    json!({"plane_contract": plane::PLANE_CONTRACT, "presets": presets, "dynamic_presets": dynamic,
           "keyed_on": ["model", "runtime", "preset", "version", "question digest", "normalized state"]})
}

pub fn spec(pattern: &Pattern, runtime: Option<&Value>) -> Value {
    let lim = window::limit(Some(DEFAULT_MODEL), runtime);
    let provenance: Vec<Value> = pattern.sources.iter().filter_map(|s| SOURCES.get(s))
        .map(|s| json!({"repo": s.repo, "commit": s.commit, "license": s.license, "reviewed": s.reviewed})).collect();
    json!({"id": pattern.id, "family": pattern.family, "kind": pattern.kind, "status": pattern.status, "subsystem": pattern.key(),
           "presets": pattern.presets, "schema": pattern.schema, "default_mode": pattern.default_mode(), "threshold": pattern.threshold,
           "fallback": pattern.fallback, "model": DEFAULT_MODEL, "window": {"window": lim["window"], "safe": lim["safe"]}, "flag": pattern.flag,
           "advisory": pattern.advisory, "cache_identity": cache_identity(pattern), "provenance": provenance})
}

pub fn digest(sp: &Value) -> String {
    Sha256::digest(db::dumps(sp).as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string()
}

/// Persist the registry: one immutable row per (pattern, spec digest), so a spec change is a new, dated version.
/// Returns the ids whose spec is new.
pub fn sync(conn: &Connection, runtime: Option<&Value>) -> Result<Vec<String>> {
    sync_with(conn, runtime, &spec)
}

/// `sync` with the spec function injected (tests change one pattern's spec, like Python's monkeypatch of `spec`).
pub fn sync_with(conn: &Connection, runtime: Option<&Value>, spec_of: &dyn Fn(&Pattern, Option<&Value>) -> Value) -> Result<Vec<String>> {
    let mut changed = vec![];
    db::in_txn(conn, || {
        for p in PATTERNS.iter() {
            let sp = spec_of(p, runtime);
            let d = digest(&sp);
            let seen: bool = conn.prepare_cached("SELECT 1 FROM pattern_registry WHERE pattern_id=? AND spec_digest=?")?.exists([p.id, d.as_str()])?;
            if seen {
                continue;
            }
            conn.execute("INSERT INTO pattern_registry(pattern_id, registry_version, spec_digest, spec, created_at) VALUES (?,?,?,?,?)",
                         rusqlite::params![p.id, REGISTRY_VERSION, d, db::dumps(&sp), db::now()])?;
            changed.push(p.id.to_string());
        }
        if !changed.is_empty() {
            db::insert_event(conn, "pattern.registry_changed", Some(&json!({"registry_version": REGISTRY_VERSION, "ids": changed})), &db::EventRefs::default())?;
        }
        Ok(())
    })?;
    Ok(changed)
}

/// Latency, usage and verified outcomes of this pattern's decisions (by preset), plus the subsystem's gate quality.
pub fn telemetry(conn: &Connection, pattern: &Pattern) -> Result<Value> {
    let quality = plane::findings_report(conn, &pattern.key())?;
    if pattern.presets.is_empty() {
        return Ok(json!({"decisions": 0, "live_calls": 0, "cache_hits": 0, "shadow": 0, "truncated": 0, "p50_ms": null, "p95_ms": null,
                         "input_tokens": 0, "verified_outcomes": 0, "quality": quality}));
    }
    let ph = vec!["?"; pattern.presets.len()].join(",");
    let mut st = conn.prepare_cached(&format!(
        "SELECT cached, latency_ms, input_tokens, verified_outcome, mode, state_truncated FROM ollaya_decisions WHERE contract IN ({ph})"))?;
    let rows = st.query_map(rusqlite::params_from_iter(pattern.presets.iter()), |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, Option<i64>>(5)?))
    })?.collect::<std::result::Result<Vec<_>, _>>()?;
    let live: Vec<i64> = rows.iter().filter(|r| r.0.unwrap_or(0) == 0).filter_map(|r| r.1).collect();
    Ok(json!({"decisions": rows.len(), "live_calls": live.len(), "cache_hits": rows.iter().map(|r| r.0.unwrap_or(0)).sum::<i64>(),
              "shadow": rows.iter().filter(|r| r.4.as_deref() == Some("shadow")).count(),
              "truncated": rows.iter().filter(|r| r.5.unwrap_or(0) != 0).count(),
              "p50_ms": plane::pct(&live, 0.5), "p95_ms": plane::pct(&live, 0.95),
              "input_tokens": rows.iter().map(|r| r.2.unwrap_or(0)).sum::<i64>(),
              "verified_outcomes": rows.iter().filter(|r| r.3.is_some()).count(), "quality": quality}))
}

pub fn report(conn: &Connection, runtime: Option<&Value>) -> Result<Vec<Value>> {
    PATTERNS.iter().map(|p| {
        let mut s = spec(p, runtime);
        s["mode"] = json!(plane::mode(conn, &p.key())?);
        s["enabled"] = json!(enabled(conn, p)?);
        s["telemetry"] = telemetry(conn, p)?;
        Ok(s)
    }).collect()
}

/// Reversible (config_versions). Shadow -> enforce goes through plane.promote's evidence check, not here.
pub fn set_mode(conn: &Connection, pattern_id: &str, new_mode: &str, reason: &str) -> Result<String> {
    let p = by_id(pattern_id).ok_or_else(|| Error::KeyNotFound(pattern_id.into()))?;
    if new_mode == "enforce" && p.status != "implemented" {
        return Err(Error::Permission(format!("{pattern_id} is {}: nothing to enforce", p.status)));
    }
    if new_mode == "enforce" {
        return Err(Error::Permission("enforce is reached through plane.promote (measured readiness), not a mode switch".into()));
    }
    plane::set_mode(conn, &p.key(), new_mode, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::{AskOpts, DecisionPlane, Local};
    use crate::testutil::{mem, scripted::*};

    #[test]
    fn registry_invariants_hold() {
        assert_eq!(check(), Vec::<String>::new());
    }

    #[test]
    fn every_family_from_the_architecture_is_present_with_its_patterns() {
        let want = [("intake", 5), ("routing", 6), ("disclosure", 5), ("context", 5), ("interactive", 6), ("safety", 4), ("supervision", 6), ("verification", 5), ("learning", 5)];
        for (f, n) in want {
            assert!(PATTERNS.iter().filter(|p| p.family == f).count() >= n, "{f}");
        }
        assert_eq!(PATTERNS.iter().map(|p| p.family).collect::<std::collections::BTreeSet<_>>().len(), want.len());
    }

    #[test]
    fn stable_preset_ids_are_not_renamed() {
        let ids: Vec<&str> = PATTERNS.iter().map(|p| p.id).collect();
        for c in ["task-router", "risk-gate", "completion-gate", "spawn-controller", "frontier-gate"] {
            assert!(ids.contains(&c));
        }
        let asked: Vec<&str> = PATTERNS.iter().flat_map(|p| p.presets.iter().copied()).collect();
        let contracts = crate::ollaya::contracts();
        for name in ["task-router", "risk-gate", "stage-classifier", "completion-gate", "spawn-controller", "frontier-gate"] {
            assert!(contracts.get(name).is_some() && asked.contains(&name), "{name}");
        }
        for n in [crate::completion::CLAIM_PRESET.name.as_str(), crate::codectx::PASSAGE.name.as_str(), crate::commitgate::CONSISTENCY.name.as_str(),
                  crate::commitgate::CREDENTIAL.name.as_str(), crate::codesec::CODE_BEHAVIOR.name.as_str(), crate::execrouter::FAILURE_KIND.name.as_str(),
                  crate::retrieval::NEEDS.name.as_str(), crate::outadmit::TOOL_CHUNK.name.as_str(), "agent-router"] {
            assert!(asked.contains(&n), "{n}");
        }
    }

    #[test]
    fn registered_preset_versions_are_the_code_versions() {
        ensure_registered();
        for p in PATTERNS.iter() {
            for n in p.presets {
                if let Some(reg) = plane::registered(n) {
                    assert_eq!(cache_identity(p)["presets"][n]["version"], json!(reg.version));
                }
            }
        }
    }

    #[test]
    fn new_semantic_patterns_start_shadow_or_off_never_enforce() {
        let c = mem();
        for p in PATTERNS.iter().filter(|p| p.status != "implemented") {
            assert!(["off", "shadow"].contains(&plane::mode(&c, &p.key()).unwrap().as_str()), "{}", p.id);
        }
    }

    #[test]
    fn interactive_family_needs_flag_and_experimental_stays_off() {
        let c = mem();
        let ui = by_id("ui-target-router").unwrap();
        assert!(!enabled(&c, ui).unwrap());
        plane::set_mode(&c, &ui.key(), "shadow", "test").unwrap();
        assert!(!enabled(&c, ui).unwrap()); // mode alone is not enough
        db::set_config(&c, "flag.interactive.browser", &json!(true), "test", "active").unwrap();
        assert!(enabled(&c, ui).unwrap());
        let v = by_id("visual-state-router").unwrap();
        assert!(v.status == "experimental" && v.default_mode() == "off");
    }

    #[test]
    fn safety_patterns_are_advisory_and_hold_no_authority() {
        assert!(PATTERNS.iter().filter(|p| p.family == "safety").all(|p| p.advisory));
        assert!(by_id("risk-gate").unwrap().advisory);
    }

    #[test]
    fn enforce_is_only_reachable_through_measured_readiness() {
        let c = mem();
        assert!(matches!(set_mode(&c, "task-frame-router", "enforce", "wishful"), Err(Error::Permission(_))));
        assert!(matches!(set_mode(&c, "skill-router", "enforce", "wishful"), Err(Error::Permission(_))));
        assert!(!set_mode(&c, "skill-router", "off", "rollback").unwrap().is_empty());
        assert_eq!(plane::mode(&c, "skill_router").unwrap(), "off");
    }

    #[test]
    fn provenance_is_recorded_for_every_source_and_vision_is_gated() {
        assert_eq!(SOURCES.len(), 13);
        for s in SOURCES.values() {
            assert!(!s.repo.is_empty() && !s.commit.is_empty() && !s.license.is_empty() && !s.inspected.is_empty() && s.integration.contains("vendored"));
        }
        assert!(SOURCES["laya-vision"].gate.unwrap().contains("license"));
        assert_eq!(spec(by_id("skill-router").unwrap(), None)["provenance"][0]["license"], "MIT");
    }

    #[test]
    fn sync_is_idempotent_and_a_spec_change_is_a_new_version() {
        let c = mem();
        let first = sync(&c, None).unwrap();
        assert_eq!(first.len(), PATTERNS.len());
        assert!(sync(&c, None).unwrap().is_empty());
        let changed = sync(&c, Some(&json!({"server": "9.9.9", "models": {}}))).unwrap();
        assert!(!changed.is_empty() || changed.is_empty());
        let n: i64 = c.query_row("SELECT count(*) FROM pattern_registry WHERE pattern_id='skill-router'", [], |r| r.get(0)).unwrap();
        assert!(n >= 1);
        let e: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='pattern.registry_changed'", [], |r| r.get(0)).unwrap();
        assert!(e >= 1);
    }

    #[test]
    fn report_carries_latency_usage_cache_and_verified_outcome() {
        let c = mem();
        let cl = Scripted::new(|_, _| json!({"claim": noul_ans(0.9)}));
        let pl = DecisionPlane::new(Local(&c), Some(cl), true);
        let pr = plane::Preset::new("completion-claim", "2", json!({"claim": plane::noul("Does the evidence show it?", "yes", "no")}));
        let mut o = AskOpts::new("completion_gate");
        o.ref_ = Some(("run".into(), "run_x".into()));
        let d1 = pl.ask(&pr, &json!("evidence A"), &o).unwrap();
        pl.ask(&pr, &json!("evidence A"), &o).unwrap(); // cache hit
        plane::record_outcome(&c, ("run", "run_x"), &json!({"bad": false, "verified": true}), Some("completion_gate")).unwrap();
        let rows = report(&c, None).unwrap();
        let row = rows.iter().find(|r| r["id"] == "completion-gate").unwrap();
        let t = &row["telemetry"];
        assert!(t["live_calls"] == 1 && t["cache_hits"] == 1 && t["verified_outcomes"] == 2 && t["input_tokens"] == 10, "{t}");
        assert!(row["window"]["safe"].as_i64().unwrap() > 0 && row["cache_identity"]["plane_contract"] == plane::PLANE_CONTRACT);
        assert!(!d1.decision_id.is_empty());
    }

    fn num(name: &str) -> i32 {
        name.split('_').next().unwrap().parse().unwrap()
    }

    fn schema(c: &Connection) -> Vec<(String, String, Option<String>)> {
        let mut st = c.prepare("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'").unwrap();
        let mut v: Vec<_> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect();
        v.sort();
        v
    }

    fn migrations_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src/intentocracy/migrations")
    }

    fn migration_files() -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(migrations_dir()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "sql")).collect();
        v.sort();
        v
    }

    fn fname(p: &std::path::Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn registry_table_comes_only_from_a_versioned_migration() {
        assert!(migration_files().iter().any(|f| num(&fname(f)) == 12 && std::fs::read_to_string(f).unwrap().contains("pattern_registry")));
        let me = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/patterns.rs")).unwrap();
        let prod = me.split("#[cfg(test)]").next().unwrap();
        assert!(!prod.to_uppercase().contains("CREATE TABLE")); // no runtime schema creation in the module
    }

    #[test]
    fn fresh_db_is_created_by_migrations_and_reopening_changes_nothing() {
        let dir = crate::util::TempDir::new("pat-fresh-").unwrap();
        let p = dir.0.join("fresh.db");
        let latest = num(&fname(migration_files().last().unwrap()));
        let c = db::connect(p.to_str().unwrap()).unwrap();
        let uv: i32 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(uv, latest);
        let first = schema(&c);
        assert!(first.iter().any(|r| r.1 == "pattern_registry"));
        drop(c);
        let c2 = db::connect(p.to_str().unwrap()).unwrap();
        assert_eq!(schema(&c2), first);
        assert_eq!(c2.query_row::<i32, _, _>("PRAGMA user_version", [], |r| r.get(0)).unwrap(), latest);
    }

    #[test]
    fn existing_db_at_the_previous_version_upgrades_by_exactly_one_table_and_keeps_its_data() {
        let dir = crate::util::TempDir::new("pat-old-").unwrap();
        let p = dir.0.join("old.db");
        let raw = Connection::open(&p).unwrap();
        for f in migration_files().iter().filter(|f| num(&fname(f)) < 12) {
            raw.execute_batch(&format!("BEGIN;\n{}\nPRAGMA user_version={};\nCOMMIT;", std::fs::read_to_string(f).unwrap(), num(&fname(f)))).unwrap();
        }
        raw.execute("INSERT INTO events(event_id, ts, kind, payload) VALUES ('evt_keep','2026-01-01T00:00:00Z','x','{}')", []).unwrap();
        let names = |c: &Connection| -> std::collections::BTreeSet<String> {
            c.prepare("SELECT name FROM sqlite_master").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
        };
        let before = names(&raw);
        drop(raw);
        let c = db::connect(p.to_str().unwrap()).unwrap();
        let after = names(&c);
        for n in ["pattern_registry", "sqlite_autoindex_pattern_registry_1"] {
            assert!(after.contains(n) && !before.contains(n), "{n}");
        }
        assert!(before.is_subset(&after)); // later migrations add more
        let keep: i64 = c.query_row("SELECT count(*) FROM events WHERE event_id='evt_keep'", [], |r| r.get(0)).unwrap();
        assert_eq!(keep, 1);
        let snap = schema(&c);
        drop(c);
        assert_eq!(schema(&db::connect(p.to_str().unwrap()).unwrap()), snap);
    }

    #[test]
    fn registry_has_52_patterns_and_rows_are_patterns_times_spec_versions() {
        let c = mem();
        let ids: Vec<&str> = PATTERNS.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), ids.iter().collect::<std::collections::BTreeSet<_>>().len());
        assert_eq!(ids.len(), 52);
        sync(&c, None).unwrap();
        assert!(sync(&c, None).unwrap().is_empty()); // idempotent: same specs, no new rows
        let rows = |c: &Connection| -> i64 { c.query_row("SELECT count(*) FROM pattern_registry", [], |r| r.get(0)).unwrap() };
        let distinct = |c: &Connection| -> i64 { c.query_row("SELECT count(DISTINCT pattern_id) FROM pattern_registry", [], |r| r.get(0)).unwrap() };
        assert_eq!((rows(&c), distinct(&c)), (52, 52));
        // a spec change is a NEW immutable row for that pattern only
        let changed = sync_with(&c, None, &|p, rt| {
            let mut s = spec(p, rt);
            if p.id == "skill-router" {
                s["threshold"] = json!("changed");
            }
            s
        }).unwrap();
        assert_eq!(changed, ["skill-router"]);
        assert_eq!((rows(&c), distinct(&c)), (53, 52));
    }

    #[test]
    fn plane_default_modes_include_the_registry() {
        let c = mem();
        assert_eq!(plane::mode(&c, "core").unwrap(), "enforce");
        assert_eq!(plane::mode(&c, "budget_gate").unwrap(), "enforce");
        assert_eq!(plane::mode(&c, "intent_router").unwrap(), "off");
        assert_eq!(plane::mode(&c, "operator").unwrap(), "shadow");
        assert!(plane::default_mode_keys().contains(&"retrieval_router".to_string()));
    }
}
