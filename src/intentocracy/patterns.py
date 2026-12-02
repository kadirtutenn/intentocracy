"""DecisionPatternRegistry: what Ollaya may be asked, by whom, in which mode, on what evidence.

A pattern is a LOGICAL decision shape (router / gate / controller / resolver), never a daemon or a model. All of them run
through the one DecisionPlane (window guard, cache, single-flight, budget, telemetry, shadow/enforce). Ollaya selects only
among host-prepared eligible options, abstains, or escalates; it never grants permission, never makes a claim true.

Kind: router = picks among already eligible alternatives; gate = accept / reject / abstain / escalate; resolver = reduces
a large candidate or evidence set to the relevant subset; controller = changes execution state over time.

Stable identifiers are never renamed to fit the taxonomy: the canonical preset ids stay, kind/family are metadata. New ids
exist only where no canonical identifier did. Provenance records behaviour borrowed from a fixed source map; nothing is
vendored and no upstream is a dependency.

Mode default: implemented patterns keep the mode their subsystem already has; every NEW semantic pattern starts shadow;
patterns with no implementation yet are `off` (nothing to observe) and the interactive family stays off behind a flag.
"""
import hashlib
from dataclasses import dataclass, field

from . import db, plane, window

REGISTRY_VERSION = "1"
KINDS = ("router", "gate", "controller", "resolver")
FAMILIES = ("intake", "routing", "disclosure", "context", "interactive", "safety", "supervision", "verification", "learning")
STATUSES = ("implemented", "planned", "experimental", "later")
DEFAULT_MODEL = "laya"

# Fixed source map (user-given; not researched). `commit`/`license` read from the public repo metadata on 2026-10-07.
# `reviewed` says how deep we looked: "metadata" until a slice reads the named behaviour, then what was read.
INSPECTED = "2026-10-07"
SOURCES: dict[str, dict] = {s["id"]: s for s in (
    {"id": "laya", "repo": "NandhaKishorM/laya", "commit": "a4a8921afebf", "license": "Apache-2.0",
     "behavior": "typed decisions, calibration, fine-tune/eval", "reviewed": "metadata"},
    {"id": "mu", "repo": "qybaihe/mu", "commit": "47c51b0c68f6", "license": "MIT",
     "behavior": "task framing; skill/capability disclosure; tool admission; context forget/compact; memory worth/merge; "
                 "injection/risk; drift/rewind/completion/continue; swarm routing", "reviewed": "metadata"},
    {"id": "keel", "repo": "codejunkie99/keel", "commit": "5cef4569e7f8", "license": "MIT",
     "behavior": "host-owned eligibility/permissions; selector choose/abstain; stale-result revalidation", "reviewed": "metadata"},
    {"id": "laya-codex", "repo": "pilotspace/laya-codex", "commit": "14b353185d49", "license": "Apache-2.0",
     "behavior": "structural/lexical code shortlist then specialized rerank; bounded injection", "reviewed": "metadata"},
    {"id": "fast-jev-compaction", "repo": "kaiyes/fast-jev-compaction-laya", "commit": "ca0f6bd41b41", "license": "MIT",
     "behavior": "chunked keep/truncate/drop; re-score/shadow", "reviewed": "metadata"},
    {"id": "jevals", "repo": "openlayer-ai/jevals", "commit": "0a8f895a0428", "license": "MIT",
     "behavior": "batched semantic assertions, grounding/guardrails, calibration", "reviewed": "metadata"},
    {"id": "system1-agents", "repo": "ThinkFlowLab/system1-agents", "commit": "621681b5d59a", "license": "Apache-2.0",
     "behavior": "bounded browser/computer actions; base model is not an open-ended planner", "reviewed": "metadata"},
    {"id": "laya-ultrafast", "repo": "ipenywis/laya-ultrafast", "commit": "571431b7d142", "license": "MIT",
     "behavior": "bounded browser/computer actions", "reviewed": "metadata"},
    {"id": "fluiduse", "repo": "FluidInference/FluidUse", "commit": "37a122ca4bb3", "license": "Apache-2.0",
     "behavior": "macOS accessibility, field/value binding, bounded UI action", "reviewed": "metadata"},
    {"id": "laya-pilot", "repo": "anthonyli/laya-pilot", "commit": "9f1bb801e0ca", "license": "MIT",
     "behavior": "Playwright target disambiguation; page-state assertions stay authoritative", "reviewed": "metadata"},
    {"id": "hermes-nerve", "repo": "keeltrace/hermes-nerve", "commit": "d3f3990f9b5c", "license": "MIT",
     "behavior": "token-aware trajectory, dead-end/replan, deterministic DoD first", "reviewed": "metadata"},
    {"id": "chat-seek", "repo": "fstandhartinger/chat-seek-vscode", "commit": "cb687c6828a7", "license": "MIT",
     "behavior": "lexical-first retrieval, bounded rerank", "reviewed": "metadata"},
    {"id": "laya-vision", "repo": "r33drichards/laya-vision", "commit": "9e1e2419d855", "license": "Apache-2.0",
     "behavior": "visual decisions", "reviewed": "metadata",
     "gate": "experimental only: repo license is not the model-weights license; needs license + eval review before any use"},
)}
for _s in SOURCES.values():
    _s.setdefault("inspected", INSPECTED)
    _s.setdefault("integration", "behaviour reimplemented Intentocracy-native through the DecisionPlane; nothing vendored")


@dataclass(frozen=True)
class Pattern:
    id: str                      # stable: the canonical preset/gate id where one exists
    family: str
    kind: str
    status: str = "planned"
    subsystem: str | None = None  # plane mode key; None -> derived from id
    presets: tuple = ()           # DecisionPlane preset names this pattern asks (may be dynamic: built per call)
    schema: str = ""              # the bounded question shape: choice/score/noul over WHICH host-prepared options
    mode: str | None = None       # default mode; None -> derived from status
    threshold: str = ""           # when an answer may bind
    fallback: str = ""            # what happens when Ollaya abstains / is unavailable / uncalibrated
    sources: tuple = ()
    flag: str | None = None       # feature flag (interactive family)
    advisory: bool = False        # safety: classification only; Permission/Mandate/sandbox stay model-independent

    @property
    def key(self) -> str:
        return self.subsystem or self.id.replace("-", "_")

    @property
    def default_mode(self) -> str:
        if self.mode:
            return self.mode
        if self.status == "implemented":
            return "shadow"
        return "off" if self.status in ("planned", "later", "experimental") else "shadow"


def _p(id, family, kind, status="planned", **kw):
    return Pattern(id, family, kind, status, **kw)


S = "shadow"
PATTERNS: tuple[Pattern, ...] = (
    # --- Intake -----------------------------------------------------------------------------------------------------
    _p("intent-router", "intake", "router", sources=("laya",), fallback="deterministic project/intent resolution"),
    _p("task-router", "intake", "router", "implemented", subsystem="core", mode="enforce", presets=("task-router",),
       schema="choice/score/noul over the task fields (domain, complexity, needs_*, parallelizable, requires_manager)",
       threshold="confidence >= calibrated floor; hard EN+TR rules decide first", sources=("laya",),
       fallback="deterministic classification (visibly degraded)"),
    _p("task-frame-router", "intake", "router", sources=("mu",),
       fallback="deterministic frame from the intent fields; deferred: overlaps task-router.requires_manager/complexity, no separate consumer",
       schema="choice over host-prepared frames: direct | read-first | plan-first | decompose"),
    _p("stage-router", "intake", "router", "implemented", subsystem="core", mode="enforce", presets=("stage-classifier",),
       schema="choice over project stages (canonical name: project-stage-classifier)", sources=("laya",),
       fallback="stage 'unknown' (no stage-specific skills/tools)"),
    _p("risk-gate", "intake", "gate", "implemented", subsystem="core", mode="enforce", presets=("risk-gate",),
       schema="score over risk levels", threshold="hard EN+TR floors bind; Ollaya only at confidence >= 0.6",
       fallback="conservative 'medium'; irreversible actions need human approval regardless", sources=("laya", "mu"),
       advisory=True),
    # --- Execution routing -----------------------------------------------------------------------------------------
    _p("agent-router", "routing", "router", "implemented", subsystem="agent_router", presets=("agent-router",),
       sources=("laya", "keel"),
       schema="choice among the candidates the economic ranker cannot separate (eligibility/permissions host-owned); abstain keeps the pick",
       threshold="only inside the tied set; must beat the ranker's pick by 0.15 probability; decisive routing asks nothing",
       fallback="deterministic economic ranker over verified history"),
    _p("model-router", "routing", "router", "implemented", subsystem="agent_router", presets=("agent-router",),
       sources=("laya",), schema="covered by agent-router: an agent IS (runtime, role, model), ADR-004",
       fallback="agent default model"),
    _p("effort-router", "routing", "router", "implemented", subsystem="adaptive_router",
       schema="deterministic effort policy with learned de-escalation and a holdout arm (no semantic question)",
       fallback="policy default effort", sources=("laya",)),
    _p("workflow-router", "routing", "router", schema="choice among cached workflows whose signature is still valid",
       fallback="classify afresh"),
    _p("escalation-router", "routing", "router", "implemented", subsystem="adaptive_router", presets=("failure-nature",),
       schema="choice over failure nature (model | environment | contract | ...) to pick the next rung",
       threshold="attempt-level; verified evidence outranks the answer", fallback="retry once, then stronger executor"),
    _p("spawn-controller", "routing", "controller", "implemented", subsystem="core", mode="enforce",
       presets=("spawn-controller",), schema="noul: does another agent add expected value", sources=("mu",),
       threshold="one executor is the default; PROOF 3+4 gate the swarm", fallback="do not spawn"),
    _p("frontier-gate", "routing", "gate", "implemented", subsystem="core", mode="enforce", presets=("frontier-gate",),
       schema="score over swarm candidates (promising/novel/duplicate/dead-end/...)", fallback="prune"),
    # --- Resource disclosure / retrieval ---------------------------------------------------------------------------
    _p("skill-router", "disclosure", "router", "implemented", subsystem="skill_router", presets=("skill-router",),
       schema="choice over a deterministic skill shortlist + 'none'", sources=("mu", "keel"),
       threshold="calibrated; verified skill record reorders the shortlist", fallback="no skill (progressive disclosure)"),
    _p("tool-router", "disclosure", "router", sources=("mu", "keel"), schema="choice among host-eligible tools; abstain",
       fallback="the mandate's default tool set; deferred: mandate.tools is empty today (CLI agents bring their own), needs a consumer"),
    _p("capability-router", "disclosure", "router", sources=("mu",), fallback="no extra capability disclosed"),
    _p("memory-router", "disclosure", "router", sources=("mu",), fallback="hybrid retrieval as is"),
    _p("retrieval-router", "disclosure", "router", "implemented", subsystem="retrieval_router", presets=("lessons-needed",),
       sources=("chat-seek", "mu"), schema="noul: does the task need recalled lessons at all (history/convention cues retrieve by rule)",
       threshold="skip only at P(needs history) < 0.07 (provisional, below every positive in the corpus); otherwise retrieve",
       fallback="retrieve (memory.py hybrid retrieval unchanged)"),
    # --- Context economy -------------------------------------------------------------------------------------------
    _p("tool-output-admission-gate", "context", "gate", "implemented", subsystem="tool_output_admission_gate",
       presets=("tool-output-chunk",), sources=("mu", "fast-jev-compaction"),
       schema="choice keep | truncate | drop over host-segmented AMBIGUOUS chunks; failure signal is kept and noise dropped by rule",
       threshold="P(chosen) >= 0.6 to truncate/drop, else keep; shadow until measured", fallback="deterministic head/tail shortening"),
    _p("stale-context-gate", "context", "gate", sources=("keel", "mu"), fallback="revalidate by deterministic observation"),
    _p("context-compaction-controller", "context", "controller", sources=("mu", "fast-jev-compaction"),
       fallback="no compaction; deferred: executor context belongs to the executor CLI, Intentocracy only measures growth (ctxtel)"),
    _p("code-context-resolver", "context", "resolver", "implemented", subsystem="code_context", presets=("passage-relevance",),
       schema="noul per structurally/lexically shortlisted passage", sources=("laya-codex", "chat-seek"),
       fallback="deterministic shortlist order"),
    _p("evidence-router", "context", "router", sources=("hermes-nerve",), fallback="all deterministic evidence, uncompressed"),
    # --- Interactive (flagged off; planning stays with the executor; page/UI state assertions stay authoritative) ----
    _p("browser-action-router", "interactive", "router", "implemented", subsystem="browser_action_router", presets=("ui-action",),
       flag="interactive.browser", sources=("system1-agents", "laya-ultrafast"),
       schema="choice among host-prepared candidate actions + none; irreversible-named options are never offered without the Mandate's allowance",
       threshold="P >= 0.6 and above `none`; shadow records, enforce returns the target", fallback="executor decides"),
    _p("ui-target-router", "interactive", "router", "implemented", subsystem="ui_target_router", presets=("ui-target",),
       flag="interactive.browser", sources=("laya-pilot",),
       schema="choice among eligible DOM/accessibility targets (lexical shortlist <= 5) + none",
       threshold="P >= 0.6 and above `none`; a lone full-name match resolves by rule", fallback="executor decides"),
    _p("computer-action-router", "interactive", "router", flag="interactive.computer", sources=("system1-agents", "fluiduse")),
    _p("field-binding-resolver", "interactive", "resolver", "implemented", subsystem="field_binding_resolver", presets=("ui-field",),
       flag="interactive.browser", sources=("fluiduse",),
       schema="synonym label match binds by rule when unique; ambiguous/absent -> choice among fields + none",
       threshold="P >= 0.6 and above `none`", fallback="executor decides"),
    _p("test-step-router", "interactive", "router", flag="interactive.test", sources=("laya-pilot",)),
    _p("visual-state-router", "interactive", "router", "experimental", flag="interactive.visual", sources=("laya-vision",),
       fallback="never used before a license + eval review"),
    # --- Safety (advisory classification only; Permission / Mandate / sandbox stay outside every model) -------------
    _p("injection-gate", "safety", "gate", advisory=True, sources=("mu", "laya-codex"), fallback="treat as untrusted"),
    _p("tool-risk-gate", "safety", "gate", advisory=True, sources=("mu",), fallback="raise to the deterministic risk tier"),
    _p("constraint-gate", "safety", "gate", advisory=True, fallback="host constraint check only"),
    _p("scope-drift-gate", "safety", "gate", "implemented", subsystem="scope_drift_gate", presets=("scope-drift",), advisory=True,
       sources=("mu", "hermes-nerve"), schema="noul over the UNEXPLAINED changed paths only (rules explain named/mechanical ones first)",
       threshold="UNCALIBRATED (measured AUC ~0.5): abstains, reports the deterministic residual, never blocks; calibrated: P(drift) >= 0.65 adds a non-merit evaluation", fallback="residual reported, no verdict (sandbox bounds what can be touched)"),
    _p("code-security-gate", "safety", "gate", "implemented", subsystem="code_security", mode="enforce",
       presets=("code-behavior",), advisory=True, schema="deterministic scanners first; the model can only RAISE to review",
       fallback="deterministic findings bind"),
    _p("commit-gate", "safety", "gate", "implemented", subsystem="commit_gate", presets=("commit-consistency", "credential-shape"),
       advisory=True, schema="deterministic credential/debug belt, then chunked semantic consistency",
       fallback="deterministic belt only"),
    # --- Execution supervision --------------------------------------------------------------------------------------
    _p("progress-router", "supervision", "router", sources=("hermes-nerve",)),
    _p("retry-router", "supervision", "router", sources=("hermes-nerve",), fallback="bounded retry with the failure context"),
    _p("dead-end-gate", "supervision", "gate", sources=("hermes-nerve", "mu")),
    _p("rewind-controller", "supervision", "controller", sources=("hermes-nerve", "mu")),
    _p("budget-gate", "supervision", "gate", "implemented", subsystem="budget_gate", threshold="deterministic breakers bind",
       schema="no semantic question: token/attempt/wall-clock state is numeric, handled by breakers.retry_stop_reason and the "
              "night/daily budgets; Ollaya is not consulted (a text classifier adds nothing over arithmetic)",
       fallback="deterministic breakers bind", mode="enforce"),
    _p("continuation-gate", "supervision", "gate", sources=("mu",)),
    _p("completion-gate", "supervision", "gate", "implemented", subsystem="completion_gate",
       presets=("completion-gate", "completion-claim"), sources=("mu", "hermes-nerve"),
       schema="evidence-first (exit code, runner summary, path class); noul only for verification claims",
       threshold="never replaces deterministic tests", fallback="deterministic evidence decides"),
    # --- Verification / evaluation ---------------------------------------------------------------------------------
    _p("verification-router", "verification", "router",
       fallback="inferred checks from the project's own stack; deferred: changed-file -> test mapping is deterministic, no semantic question yet"),
    _p("semantic-assertion-gate", "verification", "gate", "implemented", subsystem="semantic_verifier",
       presets=("semantic-claims", "semantic-choice", "semantic-score"), sources=("jevals", "laya"),
       schema="batched claims over host-extracted evidence; calibrated thresholds", fallback="claim stays unverified"),
    _p("grounding-gate", "verification", "gate", sources=("jevals",)),
    _p("assertion-evidence-gate", "verification", "gate", sources=("jevals", "laya-pilot")),
    _p("review-triage-router", "verification", "router", fallback="independent review"),
    _p("failure-attribution-router", "verification", "router", fallback="attribute before reputation (deterministic)"),
    # --- Learning (later) ------------------------------------------------------------------------------------------
    _p("memory-promotion-gate", "learning", "gate", "later", sources=("mu",), fallback="verified-only promotion"),
    _p("lesson-worth-gate", "learning", "gate", "later", sources=("mu",)),
    _p("lesson-dedup-router", "learning", "router", "later", sources=("mu",)),
    _p("novelty-gate", "learning", "gate", "later", fallback="treat as novel (explore)"),
    _p("challenger-promotion-gate", "learning", "gate", "later", fallback="champion/challenger evidence rules bind"),
)
BY_ID = {p.id: p for p in PATTERNS}

# every pattern's subsystem gets its default mode in the plane, so plane.mode() is the single source at call sites
for _p_ in PATTERNS:
    if _p_.key not in plane.DEFAULT_MODES:
        plane.DEFAULT_MODES[_p_.key] = _p_.default_mode


def check() -> list[str]:
    """Registry invariants (the unit tests assert this is empty)."""
    bad = []
    ids = [p.id for p in PATTERNS]
    bad += [f"duplicate id {i}" for i in set(ids) if ids.count(i) > 1]
    for p in PATTERNS:
        if p.kind not in KINDS or p.family not in FAMILIES or p.status not in STATUSES:
            bad.append(f"{p.id}: bad kind/family/status")
        bad += [f"{p.id}: unknown source {s}" for s in p.sources if s not in SOURCES]
        if p.status == "implemented" and not (p.presets or p.schema):
            bad.append(f"{p.id}: implemented without preset or schema")
        if p.family == "safety" and not p.advisory:
            bad.append(f"{p.id}: safety patterns are advisory")
        if p.family == "interactive" and not p.flag:
            bad.append(f"{p.id}: interactive patterns sit behind a feature flag")
        if p.status != "implemented" and p.default_mode == "enforce":
            bad.append(f"{p.id}: an unimplemented pattern cannot enforce")
    return bad


def enabled(conn, pattern: Pattern) -> bool:
    """Interactive patterns need their feature flag AND a non-off mode; others only a non-off mode."""
    if plane.mode(conn, pattern.key) == "off":
        return False
    return not pattern.flag or bool(db.get_config(conn, f"flag.{pattern.flag}"))


def cache_identity(pattern: Pattern) -> dict:
    """What makes a cached answer for this pattern the same answer: the plane contract, the preset name/version and the
    question digest (preset-bound); the serving runtime and normalized state are added per call by the plane."""
    reg = [plane.PRESETS[n] for n in pattern.presets if n in plane.PRESETS]
    return {"plane_contract": plane.PLANE_CONTRACT,
            "presets": {p.name: {"version": p.version, "questions": p.qhash} for p in reg},
            "dynamic_presets": [n for n in pattern.presets if n not in plane.PRESETS],
            "keyed_on": ["model", "runtime", "preset", "version", "question digest", "normalized state"]}


def spec(pattern: Pattern, runtime: dict | None = None) -> dict:
    lim = window.limit(DEFAULT_MODEL, runtime)
    return {"id": pattern.id, "family": pattern.family, "kind": pattern.kind, "status": pattern.status,
            "subsystem": pattern.key, "presets": list(pattern.presets), "schema": pattern.schema,
            "default_mode": pattern.default_mode, "threshold": pattern.threshold, "fallback": pattern.fallback,
            "model": DEFAULT_MODEL, "window": {"window": lim["window"], "safe": lim["safe"]}, "flag": pattern.flag,
            "advisory": pattern.advisory, "cache_identity": cache_identity(pattern),
            "provenance": [{k: SOURCES[s][k] for k in ("repo", "commit", "license", "reviewed")} for s in pattern.sources]}


def digest(sp: dict) -> str:
    return hashlib.sha256(db.dumps(sp).encode()).hexdigest()[:16]


def sync(conn, runtime: dict | None = None) -> list[str]:
    """Persist the registry: one immutable row per (pattern, spec digest), so a spec change is a new, dated version.
    Returns the ids whose spec is new."""
    changed = []
    for p in PATTERNS:
        sp = spec(p, runtime)
        d = digest(sp)
        if conn.execute("SELECT 1 FROM pattern_registry WHERE pattern_id=? AND spec_digest=?", (p.id, d)).fetchone():
            continue
        conn.execute("INSERT INTO pattern_registry(pattern_id, registry_version, spec_digest, spec, created_at) VALUES (?,?,?,?,?)",
                     (p.id, REGISTRY_VERSION, d, db.dumps(sp), db.now()))
        changed.append(p.id)
    if changed:
        db.record_event(conn, "pattern.registry_changed", {"registry_version": REGISTRY_VERSION, "ids": changed})
    conn.commit()
    return changed


def telemetry(conn, pattern: Pattern) -> dict:
    """Latency, usage and verified outcomes of this pattern's decisions (by preset), plus the subsystem's gate quality."""
    if not pattern.presets:
        return {"decisions": 0, "live_calls": 0, "cache_hits": 0, "shadow": 0, "truncated": 0, "p50_ms": None, "p95_ms": None,
                "input_tokens": 0, "verified_outcomes": 0, "quality": plane.findings_report(conn, pattern.key)}
    ph = ",".join("?" * len(pattern.presets))
    rows = conn.execute(f"""SELECT cached, latency_ms, input_tokens, verified_outcome, mode, state_truncated
                            FROM ollaya_decisions WHERE contract IN ({ph})""", pattern.presets).fetchall()
    live = [r["latency_ms"] for r in rows if not r["cached"] and r["latency_ms"] is not None]
    return {"decisions": len(rows), "live_calls": len(live), "cache_hits": sum(r["cached"] for r in rows),
            "shadow": sum(1 for r in rows if r["mode"] == "shadow"), "truncated": sum(1 for r in rows if r["state_truncated"]),
            "p50_ms": plane._pct(live, 0.5), "p95_ms": plane._pct(live, 0.95),
            "input_tokens": sum(r["input_tokens"] or 0 for r in rows),
            "verified_outcomes": sum(1 for r in rows if r["verified_outcome"] is not None),
            "quality": plane.findings_report(conn, pattern.key)}


def report(conn, runtime: dict | None = None) -> list[dict]:
    return [{**spec(p, runtime), "mode": plane.mode(conn, p.key), "enabled": enabled(conn, p), "telemetry": telemetry(conn, p)}
            for p in PATTERNS]


def set_mode(conn, pattern_id: str, new_mode: str, reason: str) -> str:
    """Reversible (config_versions). Shadow -> enforce goes through plane.promote's evidence check, not here."""
    p = BY_ID[pattern_id]
    if new_mode == "enforce" and p.status != "implemented":
        raise PermissionError(f"{pattern_id} is {p.status}: nothing to enforce")
    if new_mode == "enforce":
        raise PermissionError("enforce is reached through plane.promote (measured readiness), not a mode switch")
    return plane.set_mode(conn, p.key, new_mode, reason)
