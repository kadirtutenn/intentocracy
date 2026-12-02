"""DecisionPlane: the one typed-decision service every Intentocracy gate and router shares.

Ollaya answers bounded questions (noul / choice / score) with calibrated probabilities; it never generates and never
decides authority. This module is the only place that talks to it for gates: versioned presets, a result cache, a
per-subsystem call budget, off/shadow/enforce modes (versioned in config_versions, so reversible), and persistence of
preset/version, state digest, probabilities, confidence, decision, latency and — later — the verified outcome.

The ergonomics (chance / likely / pick / rate / decide) follow the idea of Hunch (carldaws/hunch, MIT): control flow
asks a probabilistic question and receives a typed Python value. Nothing is imported from it; no hosted service is used.
"""
import hashlib
import threading
import weakref
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from typing import Any

from . import db, window
from .ollaya import OllayaClient, OllayaUnavailable

LEVELS = {"possibly": 0.25, "likely": 0.5, "probably": 0.75, "almost_certainly": 0.93}
MODES = ("off", "shadow", "enforce")
# every advanced mechanism starts observing only; enforcement is a deliberate, versioned, evidence-backed change
DEFAULT_MODES = {"adaptive_router": "shadow", "completion_gate": "shadow", "semantic_verifier": "shadow",
                 "code_context": "shadow", "skill_router": "shadow", "research_gate": "shadow",
                 "code_security": "enforce", "commit_gate": "shadow"}   # security: deterministic findings always bind
DEFAULT_BUDGET = {"calls_per_hour": 1200}
DEFAULT_MAX_INFLIGHT = 4
DEFAULT_MAX_QUEUE = 16
DEFAULT_QUEUE_TIMEOUT_S = 10.0
max_inflight = 4
max_queue = 16
queue_timeout_s = 10.0

SUBSYSTEM_PRIORITIES = {
    # background
    "evaluation": "background",
    "eval": "background",
    "replay": "background",
    "night": "background",
    # critical
    "risk": "critical",
    "risk_gate": "critical",
    "routing": "critical",
    "agent_router": "critical",
    "model_router": "critical",
    "adaptive_router": "critical",
    "skill_router": "critical",
    "spawn": "critical",
    "spawn_controller": "critical",
    "completion": "critical",
    "completion_gate": "critical",
    "core": "critical",
}


def priority_for_subsystem(subsystem: str | None) -> str:
    if not subsystem:
        return "critical"
    if subsystem in SUBSYSTEM_PRIORITIES:
        return SUBSYSTEM_PRIORITIES[subsystem]
    sub = subsystem.lower()
    for bg in ("evaluation", "eval", "replay", "night"):
        if bg in sub:
            return "background"
    for cr in ("risk", "routing", "spawn", "completion", "core"):
        if cr in sub:
            return "critical"
    return "critical"


PLANE_CONTRACT = "plane/2"   # bump when anything that changes what a cached answer MEANS changes (key layout, framing)


class BudgetExceeded(OllayaUnavailable):
    """Subclass of Unavailable on purpose: every caller already treats 'no decision' as a visible degraded path."""


class Backpressure(OllayaUnavailable):
    """Admission queue is full for this priority class."""


class QueueTimeout(OllayaUnavailable):
    """Waited at most queue_timeout_s for an admission slot without being admitted."""


class StateTruncated(OllayaUnavailable):
    """The server cut the state to its window (it reports `state_truncated`). An answer about a partial state is not an
    answer about the case, so it is recorded as telemetry, never cached, and never returned."""


class DecisionTooLarge(OllayaUnavailable):
    """state + question do not fit the safe window and the caller gave no (sufficient) reduction. Structured: `.info`
    carries preset, model, window, safe limit, estimated tokens and whether a caller reduction was tried."""

    def __init__(self, info: dict):
        self.info = info
        super().__init__(f"{info['preset']}: needs ~{info['estimated']} tokens, safe limit {info['safe']} "
                         f"(window {info['window']}, {info['model']}); reduce the state, batch it, or pass reduce=")


class MalformedResponse(OllayaUnavailable):
    """The server answered, but not with every question in a parseable typed shape. Never cached."""


# Callers size their own reductions with these; the plane itself never truncates (it only checks and fails visibly).
DEFAULT_MODEL = "laya"   # what callers size for when no client is at hand: the smallest window it can route to


def est_tokens(text) -> int:
    return window.estimate(text)


def room(preset: "Preset", model: str = DEFAULT_MODEL, runtime: dict | None = None) -> int:
    """Estimated tokens left for STATE under the safe window once the preset's longest question and framing are paid."""
    longest = max((window.estimate(spec) for spec in preset.questions.values()), default=0)
    return max(40, window.limit(model, runtime)["safe"] - window.SCAFFOLD - longest)


STATE_TOKENS = 380   # a reasonable state budget for a one-question preset on the smallest window


def fit(text: str, tokens: int = STATE_TOKENS, *, keep: str = "head", json: bool = False) -> str:
    """Caller-side reduction helper: trim text until its (pessimistic) token estimate fits; head, tail or both ends.
    json=True measures the text as it will travel inside a JSON state (newlines and quotes escaped)."""
    cost = (lambda t: window.estimate(db.dumps(t))) if json else window.estimate
    if cost(text) <= tokens:
        return text

    def cut(n):
        if keep == "tail":
            return "…" + text[-n:] if n else "…"
        if keep == "ends":
            h = n // 2
            return text[:h] + "\n…\n" + text[len(text) - h:] if h else "…"
        return text[:n] + "…"
    lo, hi = 0, len(text)
    while lo < hi:
        mid = (lo + hi + 1) // 2
        lo, hi = (mid, hi) if cost(cut(mid)) <= tokens else (lo, mid - 1)
    return cut(lo)


@dataclass(frozen=True)
class Preset:
    name: str
    version: str
    questions: dict   # question name -> {"type": noul|choice|score, "criteria": ..., "instructions": ...}

    @property
    def qhash(self) -> str:
        return hashlib.sha256(db.dumps(self.questions).encode()).hexdigest()[:12]


PRESETS: dict[str, Preset] = {}


def register(preset: Preset) -> Preset:
    PRESETS[preset.name] = preset
    return preset


def noul(question: str, yes: str, no: str) -> dict:
    return {"type": "noul", "instructions": question, "criteria": {"yes": yes, "no": no}}


def choice(question: str, options: dict) -> dict:
    return {"type": "choice", "instructions": question, "criteria": dict(options)}


def score(question: str, levels: list[str]) -> dict:
    return {"type": "score", "instructions": question, "criteria": list(levels)}


@dataclass
class Answer:
    kind: str
    value: Any                      # noul: bool, choice: label, score: nearest level index
    confidence: float
    p: float                        # noul: P(yes); choice: P(chosen); score: P(chosen level)
    probabilities: dict = field(default_factory=dict)
    raw: dict = field(default_factory=dict)

    def p_at_least(self, level: int) -> float:
        """Score only: probability mass on `level` or above (never interpolate between levels)."""
        return sum(v for k, v in self.probabilities.items() if int(k) >= level)


def parse_answer(raw: dict) -> Answer:
    kind = raw.get("type")
    if kind == "noul":
        p = float(raw["noul"])
        return Answer("noul", p >= 0.5, abs(p - 0.5) * 2, p, {}, raw)
    if kind == "choice":
        probs = raw.get("probabilities") or {}
        return Answer("choice", raw["choice"], float(raw.get("confidence", 0.0)),
                      float(probs.get(raw["choice"], raw.get("confidence", 0.0))), probs, raw)
    if kind == "score":
        probs = {str(k): v for k, v in (raw.get("probabilities") or {}).items()}
        lvl = round(raw["score"])
        return Answer("score", lvl, float(raw.get("confidence", 0.0)), float(probs.get(str(lvl), 0.0)), probs, raw)
    raise ValueError(f"unknown answer type: {kind!r}")


@dataclass
class Decision:
    decision_id: str
    preset: str
    version: str
    answers: dict[str, Answer]
    latency_ms: int
    cached: bool = False
    truncated: bool | None = None
    mode: str = "live"

    def __getitem__(self, name: str) -> Answer:
        return self.answers[name]


def normalize(state) -> str:
    """Canonical text of a state for identity: CRLF/trailing-space/edge-blank noise and dict key order do not make a new case."""
    if isinstance(state, str):
        return "\n".join(l.rstrip() for l in state.replace("\r\n", "\n").strip().split("\n"))
    return db.dumps(state)


def _digest(state) -> str:
    return hashlib.sha256(normalize(state).encode()).hexdigest()


def _cache_key(model, runtime_fp: str, preset: Preset, state) -> str:
    """Everything that changes what an answer means: plane contract, requested model + the serving runtime (server
    version and digests of every routed model), preset name/version, the full question digest and the normalized state."""
    qd = hashlib.sha256(db.dumps(preset.questions).encode()).hexdigest()
    return hashlib.sha256("\0".join([PLANE_CONTRACT, str(model), runtime_fp, preset.name, preset.version, qd,
                                      _digest(state)]).encode()).hexdigest()


def mode(conn, subsystem: str) -> str:
    return db.get_config(conn, f"plane.mode.{subsystem}") or DEFAULT_MODES.get(subsystem, "shadow")


def set_mode(conn, subsystem: str, new_mode: str, reason: str) -> str:
    """Reversible: the previous value stays in config_versions and the change is an event."""
    if new_mode not in MODES:
        raise ValueError(f"mode must be one of {MODES}")
    return db.set_config(conn, f"plane.mode.{subsystem}", new_mode, reason)


def budget(conn, subsystem: str) -> dict:
    cfg = db.get_config(conn, "plane.budget") or {}
    return {**DEFAULT_BUDGET, **cfg.get("default", {}), **cfg.get(subsystem, {})}


def calls_last_hour(conn, subsystem: str) -> int:
    since = (datetime.now(timezone.utc) - timedelta(hours=1)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
    return conn.execute("SELECT count(*) FROM ollaya_decisions WHERE subsystem=? AND cached=0 AND created_at>=?",
                        (subsystem, since)).fetchone()[0]


class _Flight:
    """One in-flight Ollaya request that identical concurrent asks wait on instead of repeating."""
    def __init__(self):
        self.done, self.result, self.error = threading.Event(), None, None


@dataclass
class _WaitItem:
    priority: str
    event: threading.Event
    enqueued_at: float
    granted: bool = False
    cancelled: bool = False


class _Gate:
    """Admission state (slots + priority queues) for one decision client, shared across DecisionPlane instances."""
    def __init__(self):
        self.lock = threading.Lock()
        self.active = 0
        self.peak_active = 0
        self.critical: list = []
        self.background: list = []


_GATES: "weakref.WeakKeyDictionary" = weakref.WeakKeyDictionary()
_GATES_LOCK = threading.Lock()


def _gate_for(client) -> _Gate:
    if client is None:
        return _Gate()
    with _GATES_LOCK:
        g = _GATES.get(client)
        if g is None:
            g = _GATES[client] = _Gate()
        return g


class DecisionPlane:
    def __init__(self, conn, client: OllayaClient | None, *, cache: bool = True,
                 max_inflight: int | None = None, max_queue: int | None = None,
                 queue_timeout_s: float | None = None):
        self.conn, self.client, self.cache = conn, client, cache
        self._lock = threading.RLock()          # one SQLite connection, many threads: DB work is serialized, network is not
        self._inflight: dict[str, _Flight] = {}
        self._noted: set = set()
        self._pending: dict[str, int] = {}      # calls admitted but not yet recorded, so parallel asks cannot overspend a budget
        self.max_inflight = max_inflight
        self.max_queue = max_queue
        self._queue_timeout_s = queue_timeout_s
        self._gate = _gate_for(client)          # admission is shared by every plane on the same client: one global bound

    def _priority_for(self, subsystem: str | None) -> str:
        return priority_for_subsystem(subsystem)

    def _get_max_inflight(self) -> int:
        if self.max_inflight is not None:
            return int(self.max_inflight)
        with self._lock:                        # one SQLite connection shared by threads
            cfg = db.get_config(self.conn, "plane.max_inflight")
        return int(cfg) if cfg is not None else DEFAULT_MAX_INFLIGHT

    def _get_max_queue(self) -> int:
        if self.max_queue is not None:
            return int(self.max_queue)
        with self._lock:                        # one SQLite connection shared by threads
            cfg = db.get_config(self.conn, "plane.max_queue")
        return int(cfg) if cfg is not None else DEFAULT_MAX_QUEUE

    @property
    def queue_timeout_s(self) -> float:
        if self._queue_timeout_s is not None:
            return float(self._queue_timeout_s)
        with self._lock:                        # one SQLite connection shared by threads
            cfg = db.get_config(self.conn, "plane.queue_timeout_s")
        return float(cfg) if cfg is not None else DEFAULT_QUEUE_TIMEOUT_S

    @queue_timeout_s.setter
    def queue_timeout_s(self, val: float | None):
        self._queue_timeout_s = val

    def _acquire_slot(self, subsystem: str, preset: Preset, priority: str) -> int:
        timeout_s, max_q, max_inf = self.queue_timeout_s, self._get_max_queue(), self._get_max_inflight()
        with self._gate.lock:
            self._gate.critical = [w for w in self._gate.critical if not w.cancelled]
            self._gate.background = [w for w in self._gate.background if not w.cancelled]
            total_queued = len(self._gate.critical) + len(self._gate.background)

            if priority == "background":
                if total_queued >= max_q:
                    raise self._fail(
                        Backpressure(f"admission queue full for background ({total_queued}/{max_q})"),
                        "plane.backpressure", subsystem, preset,
                        {"priority": priority, "queued": total_queued, "max_queue": max_q})
            else:
                if total_queued >= 2 * max_q:
                    raise self._fail(
                        Backpressure(f"admission queue full for critical ({total_queued}/{2 * max_q})"),
                        "plane.backpressure", subsystem, preset,
                        {"priority": priority, "queued": total_queued, "max_queue": 2 * max_q})

            if self._gate.active < max_inf and total_queued == 0:
                self._gate.active += 1
                if self._gate.active > getattr(self._gate, "peak_active", 0):
                    self._gate.peak_active = self._gate.active
                return 0

            t0 = time.monotonic()
            item = _WaitItem(priority=priority, event=threading.Event(), enqueued_at=t0)
            if priority == "critical":
                self._gate.critical.append(item)
            else:
                self._gate.background.append(item)

        item.event.wait(timeout=timeout_s)

        with self._gate.lock:
            if item.granted:
                return max(0, int((time.monotonic() - item.enqueued_at) * 1000))
            item.cancelled = True
            if item in self._gate.critical:
                self._gate.critical.remove(item)
            if item in self._gate.background:
                self._gate.background.remove(item)
            raise self._fail(
                QueueTimeout(f"timed out after {timeout_s}s waiting for admission slot ({priority})"),
                "plane.queue_timeout", subsystem, preset,
                {"priority": priority, "queue_timeout_s": timeout_s})

    def _release_slot(self):
        with self._gate.lock:
            next_item = None
            while self._gate.critical:
                candidate = self._gate.critical.pop(0)
                if not candidate.cancelled:
                    next_item = candidate
                    break
            if next_item is None:
                while self._gate.background:
                    candidate = self._gate.background.pop(0)
                    if not candidate.cancelled:
                        next_item = candidate
                        break

            if next_item is not None:
                next_item.granted = True
                next_item.event.set()
            else:
                self._gate.active = max(0, self._gate.active - 1)

    @property
    def available(self) -> bool:
        return self.client is not None

    # --- identity -------------------------------------------------------------------------------
    def _runtime(self):
        """(runtime dict | None, fingerprint str | None). A client without a `runtime()` has no version concept (tests,
        other backends): its model name alone binds. A live client whose runtime cannot be read gives (None, None):
        that decision cannot be bound to a version, so it is not cached."""
        fn = getattr(self.client, "runtime", None)
        if fn is None:
            return None, ""
        rt = fn()
        return rt, (db.dumps(rt) if rt else None)

    def _key(self, preset: Preset, state):
        _, fp = self._runtime()
        return None if fp is None else _cache_key(getattr(self.client, "model", None), fp, preset, state)

    def _lookup(self, key):
        row = self.conn.execute("SELECT answers, effective_model FROM decision_cache WHERE cache_key=?", (key,)).fetchone()
        return (db.loads(row[0]), row[1]) if row else None

    def _note(self, kind: str, payload: dict, once: str | None = None):
        if once and (kind, once) in self._noted:
            return
        self._noted.add((kind, once))
        db.record_event(self.conn, kind, payload)

    def _fail(self, exc: OllayaUnavailable, kind: str, subsystem: str, preset: Preset, extra: dict | None = None):
        """Failures are telemetry, never cache entries. `recorded` stops try_ask from logging the same failure twice."""
        with self._lock:
            db.record_event(self.conn, kind, {"subsystem": subsystem, "preset": preset.name, "error": str(exc)[:300],
                                              **(extra or {})})
        exc.recorded = True
        return exc

    # --- the window -----------------------------------------------------------------------------
    def _size(self, preset: Preset, state, subsystem: str, reduce=None):
        """Fit, apply the caller's explicit reduction, or fail with DecisionTooLarge. Returns (state, estimate dict).
        The plane never truncates, summarizes or invents a reduction."""
        model = getattr(self.client, "model", None)
        rt, _ = self._runtime()
        lim = window.limit(model, rt)
        c = window.cost(state, preset.questions)
        info = {"preset": preset.name, "subsystem": subsystem, "model": model, "window": lim["window"], "safe": lim["safe"],
                "estimated": c["total"], "state_tokens": c["state"], "question_tokens": c["question"], "reduced": False,
                "window_proven": lim["proven"]}
        if c["total"] <= lim["safe"]:
            return state, c
        if reduce is None:
            raise self._fail(DecisionTooLarge(info), "plane.too_large", subsystem, preset, {"info": info})
        before = c
        budget_tokens = lim["safe"] - window.SCAFFOLD - c["question"]
        state = reduce(state, budget_tokens)
        c = window.cost(state, preset.questions)
        info = {**info, "reduced": True, "estimated": c["total"], "state_tokens": c["state"], "before_tokens": before["total"]}
        if c["total"] > lim["safe"]:
            raise self._fail(DecisionTooLarge(info), "plane.too_large", subsystem, preset, {"info": info})
        with self._lock:
            db.record_event(self.conn, "plane.reduced", {"subsystem": subsystem, "preset": preset.name,
                                                         "before_tokens": before["total"], "after_tokens": c["total"],
                                                         "state_digest": _digest(state)})
        return state, c

    def _guard(self, subsystem: str):
        if self.client is None:
            raise OllayaUnavailable("no decision client configured")
        cap = budget(self.conn, subsystem).get("calls_per_hour")
        if cap is not None and calls_last_hour(self.conn, subsystem) + self._pending.get(subsystem, 0) >= cap:
            db.record_event(self.conn, "plane.budget_exceeded", {"subsystem": subsystem, "calls_per_hour": cap})
            e = BudgetExceeded(f"{subsystem}: {cap} decision calls/hour exhausted")
            e.recorded = True
            raise e
        self._pending[subsystem] = self._pending.get(subsystem, 0) + 1

    # --- persistence ----------------------------------------------------------------------------
    def _record(self, preset: Preset, state, raw_answers: dict, latency: int, meta: dict, *, subsystem, mode_, source,
                ref, intent_id, task_id, est=None, key=None, store=False, queue_wait_ms: int = 0,
                priority: str = "critical") -> Decision:
        """Persist one decision (always) and, only when `store`, make it reusable. Malformed answers raise before either."""
        try:
            answers = {q: parse_answer(a) for q, a in raw_answers.items()}
        except (ValueError, KeyError, TypeError) as e:
            raise MalformedResponse(f"unparseable answer: {e!r}") from e
        missing = [q for q in preset.questions if q not in answers]
        if missing:
            raise MalformedResponse(f"missing answers for {missing}")
        cached = source != "live"
        model = getattr(self.client, "model", None)
        eff = meta.get("effective_model") or model
        rt, fp = self._runtime()
        summary = {q: [a.value, a.confidence] for q, a in answers.items()}
        did = db.new_id("oll")
        ref_type, ref_id = ref or (None, None)
        trunc = None if meta.get("state_truncated") is None else int(bool(meta["state_truncated"]))
        self.conn.execute(
            """INSERT INTO ollaya_decisions(decision_id, contract, contract_version, model, input_digest, answers, decision,
                 latency_ms, intent_id, task_id, created_at, subsystem, question_hash, mode, cached, ref_type, ref_id,
                 state_truncated, input_tokens, effective_model, runtime, est_tokens, source,
                 queue_wait_ms, priority)
               VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
            (did, preset.name, preset.version, model, _digest(state), db.dumps(raw_answers), db.dumps(summary), latency,
             intent_id, task_id, db.now(), subsystem, preset.qhash, mode_, int(cached), ref_type, ref_id, trunc,
             meta.get("input_tokens"), eff, fp, (est or {}).get("total"), source,
             queue_wait_ms, priority))
        if store and key and not trunc:
            self.conn.execute(
                """INSERT OR REPLACE INTO decision_cache(cache_key, preset, preset_version, model, answers, created_at,
                                                          effective_model, runtime, contract) VALUES (?,?,?,?,?,?,?,?,?)""",
                (key, preset.name, preset.version, model, db.dumps(raw_answers), db.now(), eff, fp, PLANE_CONTRACT))
        self.conn.commit()
        if not cached:
            self._after_call(preset, subsystem, meta, est, eff, rt)
        return Decision(did, preset.name, preset.version, answers, latency, cached, meta.get("state_truncated"), mode_)

    def _after_call(self, preset, subsystem, meta, est, eff, rt):
        """Evidence about the window itself: an estimate below what the server counted means the estimator is unsafe."""
        actual = meta.get("input_tokens")
        if actual is not None and est and est["total"] < actual:
            self._note("plane.estimator_underestimate", {"preset": preset.name, "estimated": est["total"], "actual": actual,
                                                         "effective_model": eff}, once=f"{preset.name}:{eff}")
        win, proven = window.window_for(eff, rt)
        if rt is not None and not proven:
            self._note("plane.window_unproven", {"effective_model": eff, "assumed_window": win}, once=eff)
        elif actual is not None and actual > win - window.HEADROOM:
            self._note("plane.window_tight", {"preset": preset.name, "actual": actual, "window": win, "effective_model": eff},
                       once=f"{preset.name}:{eff}")

    # --- core -----------------------------------------------------------------------------------
    def _call(self, preset: Preset, state):
        decide_full = getattr(self.client, "decide_full", None)
        if decide_full is None:   # minimal clients (tests, other backends) only need decide()
            raw, latency = self.client.decide(state, preset.questions)
            return raw, latency, {}
        return decide_full(state, preset.questions)

    def _live(self, preset, state, est, *, subsystem, mode_, ref, intent_id, task_id, key, allow_truncated,
              priority: str = "critical"):
        """The one place an Ollaya request is made. Truncated / malformed / unavailable results are telemetry only."""
        with self._lock:
            self._guard(subsystem)
        try:
            queue_wait_ms = self._acquire_slot(subsystem, preset, priority)
            try:
                try:
                    raw, latency, meta = self._call(preset, state)
                except OllayaUnavailable as e:
                    raise self._fail(e, "plane.unavailable", subsystem, preset)
                truncated = bool(meta.get("state_truncated"))
                try:
                    with self._lock:
                        d = self._record(preset, state, raw, latency, meta, subsystem=subsystem, mode_=mode_, source="live",
                                         ref=ref, intent_id=intent_id, task_id=task_id, est=est, key=key, store=not truncated,
                                         queue_wait_ms=queue_wait_ms, priority=priority)
                except MalformedResponse as e:
                    raise self._fail(e, "plane.malformed", subsystem, preset)
            finally:
                self._release_slot()
        finally:
            with self._lock:
                self._pending[subsystem] -= 1
        if truncated and not allow_truncated:
            raise self._fail(StateTruncated(f"{preset.name}: state exceeded the decision window"), "plane.truncated",
                             subsystem, preset, {"input_tokens": meta.get("input_tokens"), "est": est and est["total"],
                                                 "effective_model": meta.get("effective_model")})
        return d, (raw, latency, meta)

    def ask(self, preset: Preset, state, *, subsystem: str, ref: tuple[str, str] | None = None, mode: str = "live",
            intent_id=None, task_id=None, cache: bool = True, allow_truncated: bool = False, reduce=None,
            priority: str | None = None) -> Decision:
        """One decision. Fits the window, or applies the caller's `reduce(state, budget_tokens) -> state`, or raises
        DecisionTooLarge. Identical successful asks are answered once; identical CONCURRENT asks share one request.
        Raises OllayaUnavailable (incl. BudgetExceeded / StateTruncated / DecisionTooLarge / MalformedResponse /
        Backpressure / QueueTimeout): the caller owns the fail-safe path."""
        if self.client is None:
            raise OllayaUnavailable("no decision client configured")
        if priority is None:
            priority = self._priority_for(subsystem)
        elif priority not in ("critical", "background"):
            raise ValueError(f"priority must be 'critical' or 'background', got {priority!r}")
        state, est = self._size(preset, state, subsystem, reduce)
        kw = dict(subsystem=subsystem, ref=ref, intent_id=intent_id, task_id=task_id, priority=priority)
        key = self._key(preset, state) if (cache and self.cache) else None
        if key is None:
            if cache and self.cache:
                with self._lock:
                    self._note("plane.cache_bypass", {"reason": "runtime unreadable: decision cannot be bound to a version"},
                               once="runtime")
            return self._live(preset, state, est, mode_=mode, key=None, allow_truncated=allow_truncated, **kw)[0]
        with self._lock:
            hit = self._lookup(key)
            if hit is not None:
                self.conn.execute("UPDATE decision_cache SET hits=hits+1, last_hit_at=? WHERE cache_key=?", (db.now(), key))
                return self._record(preset, state, hit[0], 0, {"effective_model": hit[1]}, mode_=mode, source="cache",
                                    queue_wait_ms=0, **kw)
            fl = self._inflight.get(key)
            leader = fl is None
            if leader:
                fl = self._inflight[key] = _Flight()
        if not leader:
            fl.done.wait()
            if fl.error is not None:
                raise fl.error
            raw, meta = fl.result
            with self._lock:
                return self._record(preset, state, raw, 0, {"effective_model": meta.get("effective_model")}, mode_=mode,
                                    source="coalesced", queue_wait_ms=0, **kw)
        try:
            d, (raw, _, meta) = self._live(preset, state, est, mode_=mode, key=key, allow_truncated=allow_truncated, **kw)
            fl.result = (raw, meta)
            return d
        except BaseException as e:
            fl.error = e
            raise
        finally:
            with self._lock:
                self._inflight.pop(key, None)
            fl.done.set()

    def try_ask(self, preset: Preset, state, **kw) -> Decision | None:
        """Fail-safe flavour: None (and a visible event) when the plane cannot answer."""
        try:
            return self.ask(preset, state, **kw)
        except OllayaUnavailable as e:
            if not getattr(e, "recorded", False):
                db.record_event(self.conn, "plane.unavailable", {"subsystem": kw.get("subsystem"), "preset": preset.name,
                                                                 "error": str(e)[:200]})
            return None

    def ask_many(self, preset: Preset, states: list, *, subsystem: str, workers: int = 4, mode: str = "live",
                 ref: tuple[str, str] | None = None, intent_id=None, reduce=None,
                 priority: str | None = None) -> list[Decision | None]:
        """Batched decisions over many states, bounded-parallel; None where one failed (visibly: each failure is a
        plane.* event). Every state is sized BEFORE any call: one that cannot fit raises DecisionTooLarge for the batch."""
        if self.client is None:
            return [None] * len(states)
        sized = [self._size(preset, s, subsystem, reduce)[0] for s in states]

        def one(s):
            try:
                return self.ask(preset, s, subsystem=subsystem, mode=mode, ref=ref, intent_id=intent_id, reduce=reduce,
                                priority=priority)
            except OllayaUnavailable:
                return None
        with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
            return list(pool.map(one, sized))

    # --- Hunch-like control-flow ergonomics ---------------------------------------------------------
    def chance(self, question: str, *, given, subsystem: str = "api") -> float:
        d = self.ask(_adhoc("chance", {"q": noul(question, "true", "false")}), given, subsystem=subsystem)
        return d["q"].p

    def _is(self, level: str, question: str, given, subsystem: str = "api") -> bool:
        return self.chance(question, given=given, subsystem=subsystem) >= LEVELS[level]

    def possibly(self, question, *, given): return self._is("possibly", question, given)
    def likely(self, question, *, given): return self._is("likely", question, given)
    def probably(self, question, *, given): return self._is("probably", question, given)
    def almost_certainly(self, question, *, given): return self._is("almost_certainly", question, given)

    def pick(self, options: dict | list, *, given, question: str = "Which option fits best?", subsystem="api"):
        crit = options if isinstance(options, dict) else {o: str(o) for o in options}
        d = self.ask(_adhoc("pick", {"q": choice(question, crit)}), given, subsystem=subsystem)
        return d["q"].value

    def rate(self, levels: list[str] | dict, *, given, question: str = "Where does this fall on the scale?", subsystem="api"):
        names = list(levels)
        d = self.ask(_adhoc("rate", {"q": score(question, [levels[n] if isinstance(levels, dict) else n for n in names])}),
                     given, subsystem=subsystem)
        a = d["q"]
        return Rating(names, a.value, a.raw.get("score", a.value), a)

    def decide(self, given, *, subsystem: str = "api") -> "Batch":
        """`with plane.decide(given) as q: q.chance("urgent", "does this convey urgency?")` — one call, many questions."""
        return Batch(self, given, subsystem)


@dataclass
class Rating:
    names: list
    index: int
    position: float
    answer: Answer

    @property
    def level(self):
        return self.names[self.index]

    def at_least(self, name, threshold: float = 0.8) -> bool:
        return self.answer.p_at_least(self.names.index(name)) >= threshold


class Batch:
    def __init__(self, plane: DecisionPlane, given, subsystem: str):
        self.plane, self.given, self.subsystem, self.qs, self.kinds, self.result = plane, given, subsystem, {}, {}, None

    def chance(self, name, question): self.qs[name] = noul(question, "true", "false"); self.kinds[name] = "noul"
    def pick(self, name, options, question="Which option fits best?"):
        self.qs[name] = choice(question, options if isinstance(options, dict) else {o: str(o) for o in options})
        self.kinds[name] = "choice"
    def rate(self, name, levels, question="Where does this fall on the scale?"):
        self.qs[name] = score(question, list(levels)); self.kinds[name] = ("score", list(levels))

    def __enter__(self): return self

    def __exit__(self, exc_type, *_):
        if exc_type is None:
            self.result = self.plane.ask(_adhoc("decide", self.qs), self.given, subsystem=self.subsystem)

    def __getattr__(self, name):
        if self.result is None or name not in self.result.answers:
            raise AttributeError(name)
        a = self.result.answers[name]
        k = self.kinds[name]
        return Rating(k[1], a.value, a.raw.get("score", a.value), a) if isinstance(k, tuple) else (a.p if a.kind == "noul" else a.value)


def _adhoc(kind: str, questions: dict) -> Preset:
    p = Preset(f"adhoc:{kind}", "1", questions)
    return register(Preset(f"adhoc:{kind}:{p.qhash}", "1", questions))


# --- gate findings: what the gate said vs what verified evidence later said ---------------------------------------
def record_finding(conn, subsystem: str, ref: tuple[str, str] | None, *, verdict: str, would_block: bool, enforced: bool,
                   deterministic: dict | None = None, semantic: dict | None = None, preset: Preset | None = None,
                   decisions: list[str] | None = None, mode_: str | None = None) -> str:
    fid = db.new_id("gat")
    conn.execute(
        """INSERT INTO gate_findings(finding_id, subsystem, ref_type, ref_id, mode, verdict, would_block, enforced,
             deterministic, semantic, preset, preset_version, decision_ids, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        (fid, subsystem, *(ref or (None, None)), mode_ or mode(conn, subsystem), verdict, int(would_block), int(enforced),
         db.dumps(deterministic or {}), db.dumps(semantic or {}), preset.name if preset else None,
         preset.version if preset else None, db.dumps(decisions or []), db.now()))
    conn.commit()
    return fid


def record_outcome(conn, ref: tuple[str, str], outcome: dict, subsystem: str | None = None) -> int:
    """Attach verified truth to findings and decisions about `ref`. `outcome["bad"]` = the thing the gate guards
    against actually happened (for a completion gate: the run was later rejected by deterministic evidence)."""
    n = conn.execute("""UPDATE gate_findings SET outcome=?, outcome_at=? WHERE ref_type=? AND ref_id=? AND outcome IS NULL
                        AND (? IS NULL OR subsystem=?)""",
                     (db.dumps(outcome), db.now(), ref[0], ref[1], subsystem, subsystem)).rowcount
    conn.execute("UPDATE ollaya_decisions SET verified_outcome=? WHERE ref_type=? AND ref_id=? AND verified_outcome IS NULL",
                 (db.dumps(outcome), ref[0], ref[1]))
    conn.commit()
    return n


def findings_report(conn, subsystem: str) -> dict:
    """Confusion matrix of would_block vs verified `bad`, over findings whose outcome is known."""
    rows = conn.execute("SELECT would_block, outcome FROM gate_findings WHERE subsystem=?", (subsystem,)).fetchall()
    tp = fp = fn = tn = known = 0
    for r in rows:
        o = db.loads(r["outcome"])
        if o is None or "bad" not in o:
            continue
        known += 1
        bad, flagged = bool(o["bad"]), bool(r["would_block"])
        tp += bad and flagged
        fp += (not bad) and flagged
        fn += bad and not flagged
        tn += (not bad) and not flagged
    return {"findings": len(rows), "with_outcome": known, "tp": tp, "fp": fp, "fn": fn, "tn": tn,
            "precision": round(tp / (tp + fp), 3) if tp + fp else None,
            "recall": round(tp / (tp + fn), 3) if tp + fn else None,
            "false_positive_rate": round(fp / (fp + tn), 3) if fp + tn else None}


def _pct(vals: list[int], q: float):
    if not vals:
        return None
    vals = sorted(vals)
    return vals[min(len(vals) - 1, int(q * len(vals)))]


def status(conn) -> list[dict]:
    """Observability: per subsystem mode, decision volume, cache, latency, budget and measured gate quality."""
    subs = [r[0] for r in conn.execute("SELECT DISTINCT subsystem FROM ollaya_decisions WHERE subsystem IS NOT NULL")]
    subs = sorted(set(subs) | set(DEFAULT_MODES) | {r[0] for r in conn.execute("SELECT DISTINCT subsystem FROM gate_findings")})
    out = []
    for s in subs:
        rows = conn.execute("SELECT cached, latency_ms, state_truncated FROM ollaya_decisions WHERE subsystem=?", (s,)).fetchall()
        live = [r["latency_ms"] for r in rows if not r["cached"] and r["latency_ms"] is not None]
        out.append({"subsystem": s, "mode": mode(conn, s), "decisions": len(rows), "live_calls": len(live),
                    "cache_hits": sum(r["cached"] for r in rows), "truncated": sum(1 for r in rows if r["state_truncated"]),
                    "p50_ms": _pct(live, 0.5), "p95_ms": _pct(live, 0.95), "calls_last_hour": calls_last_hour(conn, s),
                    "budget": budget(conn, s), "quality": findings_report(conn, s)})
    return out


# --- promotion: shadow -> enforce is a measured, reversible decision, not a belief -----------------------------------
READINESS = {"min_outcomes": 30, "min_precision": 0.7, "max_false_positive_rate": 0.15}


def readiness(conn, subsystem: str, **override) -> dict:
    """Is there enough verified evidence to let this gate act? Needs outcomes (not just findings), and precision/FPR
    inside bounds. Subsystems whose findings cannot be labelled by outcomes stay in shadow until the Sovereign decides."""
    need = {**READINESS, **(db.get_config(conn, "plane.readiness") or {}), **override}
    q = findings_report(conn, subsystem)
    reasons = []
    if q["with_outcome"] < need["min_outcomes"]:
        reasons.append(f"{q['with_outcome']} verified outcomes < {need['min_outcomes']}")
    if q["precision"] is None or q["precision"] < need["min_precision"]:
        reasons.append(f"precision {q['precision']} < {need['min_precision']}")
    if q["false_positive_rate"] is not None and q["false_positive_rate"] > need["max_false_positive_rate"]:
        reasons.append(f"false-positive rate {q['false_positive_rate']} > {need['max_false_positive_rate']}")
    return {"ready": not reasons, "reasons": reasons, "quality": q, "requirements": need}


def promote(conn, subsystem: str, reason: str, *, force: bool = False) -> dict:
    """shadow -> enforce, only when readiness holds (or the Sovereign forces it, recorded). Returns the readiness report."""
    r = readiness(conn, subsystem)
    if not r["ready"] and not force:
        raise PermissionError(f"{subsystem} is not ready for enforcement: " + "; ".join(r["reasons"]))
    set_mode(conn, subsystem, "enforce", ("FORCED by the Sovereign: " if force and not r["ready"] else "calibrated: ") + reason)
    return r


def get_laya_metrics(conn) -> dict:
    """Laya telemetry: aggregated DecisionPlane metrics across all subsystems."""
    all_rows = conn.execute("""SELECT cached, source, latency_ms, queue_wait_ms, state_truncated, priority
                          FROM ollaya_decisions""").fetchall()

    timeout_count = conn.execute("SELECT COUNT(*) FROM events WHERE kind='plane.queue_timeout'").fetchone()[0]
    backpressure_count = conn.execute("SELECT COUNT(*) FROM events WHERE kind='plane.backpressure'").fetchone()[0]

    with _GATES_LOCK:
        peak_inflight = max((getattr(g, "peak_active", 0) for g in _GATES.values()), default=0)

    if not all_rows:
        return {
            "request_count": 0,
            "live_calls": 0,
            "cache_hits": 0,
            "latency_p50": None,
            "latency_p95": None,
            "queue_wait_p50": None,
            "queue_wait_p95": None,
            "critical_latency_p50": None,
            "critical_latency_p95": None,
            "critical_queue_wait_p50": None,
            "critical_queue_wait_p95": None,
            "critical_response_time_p50": None,
            "critical_response_time_p95": None,
            "background_latency_p50": None,
            "background_latency_p95": None,
            "background_queue_wait_p50": None,
            "background_queue_wait_p95": None,
            "background_response_time_p50": None,
            "background_response_time_p95": None,
            "by_priority": {
                "critical": {
                    "request_count": 0,
                    "live_calls": 0,
                    "latency_p50": None,
                    "latency_p95": None,
                    "queue_wait_p50": None,
                    "queue_wait_p95": None,
                    "response_time_p50": None,
                    "response_time_p95": None,
                },
                "background": {
                    "request_count": 0,
                    "live_calls": 0,
                    "latency_p50": None,
                    "latency_p95": None,
                    "queue_wait_p50": None,
                    "queue_wait_p95": None,
                    "response_time_p50": None,
                    "response_time_p95": None,
                },
            },
            "in_flight_peak": peak_inflight,
            "timeouts": timeout_count,
            "backpressures": backpressure_count,
            "single_flight_dedup": 0,
            "abstentions": 0,
            "state_truncated": 0,
        }

    live_latencies = []
    queue_waits = []
    critical_latencies = []
    critical_queue_waits = []
    critical_response_times = []
    background_latencies = []
    background_queue_waits = []
    background_response_times = []
    cache_hits = 0
    coalesced_count = 0
    state_truncated = 0
    critical_rows_count = 0
    background_rows_count = 0

    for r in all_rows:
        if r["cached"]:
            cache_hits += 1
        if r["source"] == "coalesced":
            coalesced_count += 1
        if r["state_truncated"]:
            state_truncated += 1

        pri = r["priority"] or "critical"
        if pri == "critical":
            critical_rows_count += 1
        else:
            background_rows_count += 1

        is_live = not r["cached"] and r["latency_ms"] is not None
        if is_live:
            lat = r["latency_ms"]
            live_latencies.append(lat)
            if pri == "critical":
                critical_latencies.append(lat)
            else:
                background_latencies.append(lat)

        qw = r["queue_wait_ms"]
        if qw is not None:
            queue_waits.append(qw)
            if pri == "critical":
                critical_queue_waits.append(qw)
            else:
                background_queue_waits.append(qw)

        if is_live or qw is not None:
            resp_time = (r["latency_ms"] or 0) + (qw or 0)
            if pri == "critical":
                critical_response_times.append(resp_time)
            else:
                background_response_times.append(resp_time)

    return {
        "request_count": len(all_rows),
        "live_calls": len(live_latencies),
        "cache_hits": cache_hits,
        "latency_p50": _pct(live_latencies, 0.5),
        "latency_p95": _pct(live_latencies, 0.95),
        "queue_wait_p50": _pct(queue_waits, 0.5),
        "queue_wait_p95": _pct(queue_waits, 0.95),
        "critical_latency_p50": _pct(critical_latencies, 0.5),
        "critical_latency_p95": _pct(critical_latencies, 0.95),
        "critical_queue_wait_p50": _pct(critical_queue_waits, 0.5),
        "critical_queue_wait_p95": _pct(critical_queue_waits, 0.95),
        "critical_response_time_p50": _pct(critical_response_times, 0.5),
        "critical_response_time_p95": _pct(critical_response_times, 0.95),
        "background_latency_p50": _pct(background_latencies, 0.5),
        "background_latency_p95": _pct(background_latencies, 0.95),
        "background_queue_wait_p50": _pct(background_queue_waits, 0.5),
        "background_queue_wait_p95": _pct(background_queue_waits, 0.95),
        "background_response_time_p50": _pct(background_response_times, 0.5),
        "background_response_time_p95": _pct(background_response_times, 0.95),
        "by_priority": {
            "critical": {
                "request_count": critical_rows_count,
                "live_calls": len(critical_latencies),
                "latency_p50": _pct(critical_latencies, 0.5),
                "latency_p95": _pct(critical_latencies, 0.95),
                "queue_wait_p50": _pct(critical_queue_waits, 0.5),
                "queue_wait_p95": _pct(critical_queue_waits, 0.95),
                "response_time_p50": _pct(critical_response_times, 0.5),
                "response_time_p95": _pct(critical_response_times, 0.95),
            },
            "background": {
                "request_count": background_rows_count,
                "live_calls": len(background_latencies),
                "latency_p50": _pct(background_latencies, 0.5),
                "latency_p95": _pct(background_latencies, 0.95),
                "queue_wait_p50": _pct(background_queue_waits, 0.5),
                "queue_wait_p95": _pct(background_queue_waits, 0.95),
                "response_time_p50": _pct(background_response_times, 0.5),
                "response_time_p95": _pct(background_response_times, 0.95),
            },
        },
        "in_flight_peak": peak_inflight,
        "timeouts": timeout_count,
        "backpressures": backpressure_count,
        "single_flight_dedup": coalesced_count,
        "abstentions": sum(1 for r in all_rows if r["cached"] and r["source"] != "cache"),
        "state_truncated": state_truncated,
    }
