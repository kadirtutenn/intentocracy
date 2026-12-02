//! Port of plane.py: DecisionPlane, the one typed-decision service every gate and router shares.
//!
//! Ollaya answers bounded questions (noul / choice / score) with calibrated probabilities; it never generates and never
//! decides authority. Versioned presets, a result cache, a per-subsystem call budget, off/shadow/enforce modes
//! (versioned in config_versions), admission control (slots + critical/background queues) and persistence.
//!
//! Rust shape of the Python duck-typing: the client is `Arc<dyn PlaneClient>` (a `Decider` that also reports its
//! model and runtime) and the SQLite connection is reached through `Db` (`Local` borrows one `&Connection`
//! single-threaded, `Shared` is `Arc<Mutex<Connection>>` for the multi-threaded daemon, like Python's RLock).
//! Python exceptions: `OllayaUnavailable` and its subclasses are `AskError::Unavailable(Unavail{kind, ..})`.
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::ollaya::Decider;
use crate::security::truthy;
use crate::db::py_float_repr;
use crate::util::{iso_in, or_value, py_str, round_int, round_to};
use crate::window;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

pub const LEVELS: [(&str, f64); 4] = [("possibly", 0.25), ("likely", 0.5), ("probably", 0.75), ("almost_certainly", 0.93)];
pub const MODES: [&str; 3] = ["off", "shadow", "enforce"];
/// every advanced mechanism starts observing only; enforcement is a deliberate, versioned, evidence-backed change
pub const DEFAULT_MODES: [(&str, &str); 8] = [
    ("adaptive_router", "shadow"), ("completion_gate", "shadow"), ("semantic_verifier", "shadow"), ("code_context", "shadow"),
    ("skill_router", "shadow"), ("research_gate", "shadow"), ("code_security", "enforce"), ("commit_gate", "shadow"),
];
pub const DEFAULT_CALLS_PER_HOUR: i64 = 1200;
pub const DEFAULT_MAX_INFLIGHT: i64 = 4;
pub const DEFAULT_MAX_QUEUE: i64 = 16;
pub const DEFAULT_QUEUE_TIMEOUT_S: f64 = 10.0;
/// bump when anything that changes what a cached answer MEANS changes (key layout, framing)
pub const PLANE_CONTRACT: &str = "plane/2";
/// what callers size for when no client is at hand: the smallest window it can route to
pub const DEFAULT_MODEL: &str = "laya";
/// a reasonable state budget for a one-question preset on the smallest window
pub const STATE_TOKENS: i64 = 380;
pub const DEFAULT_PICK_Q: &str = "Which option fits best?";
pub const DEFAULT_RATE_Q: &str = "Where does this fall on the scale?";

const BACKGROUND_SUBSYSTEMS: [&str; 4] = ["evaluation", "eval", "replay", "night"];
const CRITICAL_SUBSYSTEMS: [&str; 12] = [
    "risk", "risk_gate", "routing", "agent_router", "model_router", "adaptive_router", "skill_router", "spawn", "spawn_controller",
    "completion", "completion_gate", "core",
];

pub fn priority_for_subsystem(subsystem: Option<&str>) -> &'static str {
    let Some(sub) = subsystem.filter(|s| !s.is_empty()) else { return "critical" };
    if BACKGROUND_SUBSYSTEMS.contains(&sub) {
        return "background";
    }
    if CRITICAL_SUBSYSTEMS.contains(&sub) {
        return "critical";
    }
    let low = sub.to_lowercase();
    if BACKGROUND_SUBSYSTEMS.iter().any(|b| low.contains(b)) {
        return "background";
    }
    "critical"
}

// --- errors ------------------------------------------------------------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// plain `OllayaUnavailable`
    Unavailable,
    BudgetExceeded,
    Backpressure,
    QueueTimeout,
    /// the server cut the state to its window: telemetry only, never cached, never returned
    StateTruncated,
    /// state + question do not fit the safe window and the caller gave no (sufficient) reduction; `info` is set
    DecisionTooLarge,
    /// the server answered, but not with every question in a parseable typed shape
    MalformedResponse,
}

/// An `OllayaUnavailable` (or subclass). `recorded` stops `try_ask` from logging the same failure twice.
#[derive(Debug, Clone)]
pub struct Unavail {
    pub kind: Kind,
    pub msg: String,
    pub info: Option<Value>,
    pub recorded: bool,
}

#[derive(Debug)]
pub enum AskError {
    Unavailable(Unavail),
    Other(Error),
}

pub type AskResult<T> = std::result::Result<T, AskError>;

impl AskError {
    pub fn unavailable(msg: impl Into<String>) -> AskError {
        AskError::Unavailable(Unavail { kind: Kind::Unavailable, msg: msg.into(), info: None, recorded: false })
    }
    pub fn kind(&self) -> Option<Kind> {
        match self {
            AskError::Unavailable(u) => Some(u.kind),
            AskError::Other(_) => None,
        }
    }
    pub fn recorded(&self) -> bool {
        matches!(self, AskError::Unavailable(u) if u.recorded)
    }
    pub fn info(&self) -> Option<&Value> {
        match self {
            AskError::Unavailable(u) => u.info.as_ref(),
            AskError::Other(_) => None,
        }
    }
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AskError::Unavailable(u) => write!(f, "{}", u.msg),
            AskError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AskError {}

impl From<Error> for AskError {
    fn from(e: Error) -> Self {
        match e {
            Error::Unavailable(m) => AskError::unavailable(m),
            other => AskError::Other(other),
        }
    }
}
impl From<rusqlite::Error> for AskError {
    fn from(e: rusqlite::Error) -> Self {
        AskError::Other(e.into())
    }
}
/// Callers that only know `Error` (classify's `Consult`): every unavailable flavour degrades as `Unavailable`.
impl From<AskError> for Error {
    fn from(e: AskError) -> Self {
        match e {
            AskError::Unavailable(u) => Error::Unavailable(u.msg),
            AskError::Other(e) => e,
        }
    }
}

// --- helpers -----------------------------------------------------------------------------------------------------------
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn sha_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn est_tokens(v: &Value) -> i64 {
    window::estimate_value(v)
}

/// Estimated tokens left for STATE under the safe window once the preset's longest question and framing are paid.
pub fn room(preset: &Preset, model: Option<&str>, runtime: Option<&Value>) -> i64 {
    let longest = preset.questions.values().map(window::estimate_value).max().unwrap_or(0);
    let safe = window::limit(model.or(Some(DEFAULT_MODEL)), runtime)["safe"].as_i64().unwrap_or(0);
    (safe - window::SCAFFOLD - longest).max(40)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keep {
    Head,
    Tail,
    Ends,
}

/// Caller-side reduction helper: trim text until its (pessimistic) token estimate fits; head, tail or both ends.
/// `json` measures the text as it will travel inside a JSON state (newlines and quotes escaped).
pub fn fit(text: &str, tokens: i64, keep: Keep, json: bool) -> String {
    let cost = |t: &str| -> i64 { if json { window::estimate(&db::dumps(&Value::String(t.to_string()))) } else { window::estimate(t) } };
    if cost(text) <= tokens {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let cut = |n: usize| -> String {
        match keep {
            Keep::Tail => {
                if n > 0 { format!("…{}", chars[len - n.min(len)..].iter().collect::<String>()) } else { "…".into() }
            }
            Keep::Ends => {
                let h = n / 2;
                if h > 0 {
                    format!("{}\n…\n{}", chars[..h].iter().collect::<String>(), chars[len - h..].iter().collect::<String>())
                } else {
                    "…".into()
                }
            }
            Keep::Head => format!("{}…", chars[..n.min(len)].iter().collect::<String>()),
        }
    };
    let (mut lo, mut hi) = (0usize, len);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if cost(&cut(mid)) <= tokens {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    cut(lo)
}

/// `fit(text)` with the default state budget, head kept.
pub fn fit_default(text: &str) -> String {
    fit(text, STATE_TOKENS, Keep::Head, false)
}

// --- presets -----------------------------------------------------------------------------------------------------------
#[derive(Clone, Debug)]
pub struct Preset {
    pub name: String,
    pub version: String,
    /// question name -> {"type": noul|choice|score, "criteria": ..., "instructions": ...}
    pub questions: Map<String, Value>,
}

impl Preset {
    pub fn new(name: &str, version: &str, questions: Value) -> Preset {
        let questions = match questions {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        Preset { name: name.to_string(), version: version.to_string(), questions }
    }

    pub fn questions_value(&self) -> Value {
        Value::Object(self.questions.clone())
    }

    pub fn qhash(&self) -> String {
        sha_hex(&db::dumps(&self.questions_value()))[..12].to_string()
    }
}

static PRESETS: Mutex<BTreeMap<String, Preset>> = Mutex::new(BTreeMap::new());

pub fn register(preset: Preset) -> Preset {
    lock(&PRESETS).insert(preset.name.clone(), preset.clone());
    preset
}

pub fn registered(name: &str) -> Option<Preset> {
    lock(&PRESETS).get(name).cloned()
}

pub fn noul(question: &str, yes: &str, no: &str) -> Value {
    json!({"type": "noul", "instructions": question, "criteria": {"yes": yes, "no": no}})
}

/// `options`: label -> description (a JSON object).
pub fn choice(question: &str, options: Value) -> Value {
    json!({"type": "choice", "instructions": question, "criteria": options})
}

pub fn score(question: &str, levels: &[&str]) -> Value {
    json!({"type": "score", "instructions": question, "criteria": levels})
}

fn options_value(options: &[(&str, &str)]) -> Value {
    Value::Object(options.iter().map(|(k, v)| (k.to_string(), json!(v))).collect())
}

// --- answers -----------------------------------------------------------------------------------------------------------
#[derive(Clone, Debug)]
pub struct Answer {
    pub kind: String,
    /// noul: bool, choice: label, score: nearest level index
    pub value: Value,
    pub confidence: f64,
    /// noul: P(yes); choice: P(chosen); score: P(chosen level)
    pub p: f64,
    pub probabilities: Map<String, Value>,
    pub raw: Value,
}

impl Answer {
    /// Score only: probability mass on `level` or above (never interpolate between levels).
    pub fn p_at_least(&self, level: i64) -> f64 {
        self.probabilities.iter().filter(|(k, _)| k.parse::<i64>().is_ok_and(|k| k >= level)).filter_map(|(_, v)| v.as_f64()).sum()
    }
}

fn flt(v: &Value) -> std::result::Result<f64, String> {
    match v {
        Value::Number(n) => n.as_f64().ok_or_else(|| "number out of range".to_string()),
        Value::Bool(b) => Ok(*b as i64 as f64),
        Value::String(s) => s.trim().parse::<f64>().map_err(|e| format!("{e}")),
        other => Err(format!("float() argument must be a number, not {}", py_str(other))),
    }
}

/// Python `parse_answer`; the error text stands for the ValueError/KeyError/TypeError that makes a response malformed.
pub fn parse_answer(raw: &Value) -> std::result::Result<Answer, String> {
    let need = |k: &str| raw.get(k).ok_or_else(|| format!("KeyError('{k}')"));
    let conf = || -> std::result::Result<f64, String> { raw.get("confidence").map_or(Ok(0.0), flt) };
    let probs_of = |v: Option<&Value>| -> Map<String, Value> {
        match v {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        }
    };
    match raw.get("type").and_then(|t| t.as_str()) {
        Some("noul") => {
            let p = flt(need("noul")?)?;
            Ok(Answer { kind: "noul".into(), value: json!(p >= 0.5), confidence: (p - 0.5).abs() * 2.0, p, probabilities: Map::new(), raw: raw.clone() })
        }
        Some("choice") => {
            let ch = need("choice")?;
            let probs = probs_of(raw.get("probabilities"));
            let c = conf()?;
            let p = match ch.as_str().and_then(|k| probs.get(k)) {
                Some(v) => flt(v)?,
                None => c,
            };
            Ok(Answer { kind: "choice".into(), value: ch.clone(), confidence: c, p, probabilities: probs, raw: raw.clone() })
        }
        Some("score") => {
            let probs = probs_of(raw.get("probabilities"));
            let lvl = round_int(flt(need("score")?)?);
            let c = conf()?;
            let p = match probs.get(&lvl.to_string()) {
                Some(v) => flt(v)?,
                None => 0.0,
            };
            Ok(Answer { kind: "score".into(), value: json!(lvl), confidence: c, p, probabilities: probs, raw: raw.clone() })
        }
        other => Err(format!("unknown answer type: {}", other.map_or("None".to_string(), |s| format!("'{s}'")))),
    }
}

#[derive(Clone, Debug)]
pub struct Decision {
    pub decision_id: String,
    pub preset: String,
    pub version: String,
    pub answers: BTreeMap<String, Answer>,
    pub latency_ms: i64,
    pub cached: bool,
    pub truncated: Option<bool>,
    pub mode: String,
}

impl std::ops::Index<&str> for Decision {
    type Output = Answer;
    fn index(&self, name: &str) -> &Answer {
        &self.answers[name]
    }
}

/// Canonical text of a state for identity: CRLF/trailing-space/edge-blank noise and dict key order do not make a new case.
pub fn normalize(state: &Value) -> String {
    match state {
        Value::String(s) => s.replace("\r\n", "\n").trim().split('\n').map(|l| l.trim_end()).collect::<Vec<_>>().join("\n"),
        other => db::dumps(other),
    }
}

fn digest(state: &Value) -> String {
    sha_hex(&normalize(state))
}

/// Everything that changes what an answer means: plane contract, requested model + the serving runtime (server
/// version and digests of every routed model), preset name/version, the full question digest and the normalized state.
fn cache_key(model: Option<&str>, runtime_fp: &str, preset: &Preset, state: &Value) -> String {
    let qd = sha_hex(&db::dumps(&preset.questions_value()));
    sha_hex(&[PLANE_CONTRACT, model.unwrap_or("None"), runtime_fp, &preset.name, &preset.version, &qd, &digest(state)].join("\0"))
}

// --- modes, budget -----------------------------------------------------------------------------------------------------
pub fn mode(conn: &Connection, subsystem: &str) -> Result<String> {
    if let Some(Value::String(s)) = db::get_config(conn, &format!("plane.mode.{subsystem}"))?.filter(truthy) {
        return Ok(s);
    }
    Ok(default_mode(subsystem).to_string())
}

/// `DEFAULT_MODES.get(subsystem, "shadow")` after `patterns` has registered every pattern's default (Python mutates the
/// dict at import time; here the registry is consulted directly).
pub fn default_mode(subsystem: &str) -> &'static str {
    DEFAULT_MODES.iter().find(|(k, _)| *k == subsystem).map(|(_, v)| *v).or_else(|| crate::patterns::default_mode_of(subsystem)).unwrap_or("shadow")
}

/// Every subsystem key that has a default mode (the base table plus the pattern registry), base order first.
pub fn default_mode_keys() -> Vec<String> {
    let mut out: Vec<String> = DEFAULT_MODES.iter().map(|(k, _)| k.to_string()).collect();
    for k in crate::patterns::keys() {
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

/// Reversible: the previous value stays in config_versions and the change is an event.
pub fn set_mode(conn: &Connection, subsystem: &str, new_mode: &str, reason: &str) -> Result<String> {
    if !MODES.contains(&new_mode) {
        return Err(Error::Value("mode must be one of ('off', 'shadow', 'enforce')".into()));
    }
    db::set_config(conn, &format!("plane.mode.{subsystem}"), &json!(new_mode), reason, "active")
}

pub fn budget(conn: &Connection, subsystem: &str) -> Result<Map<String, Value>> {
    let cfg = db::get_config(conn, "plane.budget")?.filter(truthy).unwrap_or_else(|| json!({}));
    let mut out = Map::new();
    out.insert("calls_per_hour".into(), json!(DEFAULT_CALLS_PER_HOUR));
    for k in ["default", subsystem] {
        if let Some(Value::Object(m)) = cfg.get(k) {
            out.extend(m.clone());
        }
    }
    Ok(out)
}

pub fn calls_last_hour(conn: &Connection, subsystem: &str) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM ollaya_decisions WHERE subsystem=? AND cached=0 AND created_at>=?",
        rusqlite::params![subsystem, iso_in(-60.0)],
        |r| r.get(0),
    )?)
}

// --- connection access -------------------------------------------------------------------------------------------------
/// Serialized access to the one SQLite connection. Never call `with` from inside `with` (Shared would deadlock).
pub trait Db {
    fn with<R>(&self, f: impl FnOnce(&Connection) -> R) -> R;
}

/// A borrowed connection, single-threaded (what `consult` uses).
pub struct Local<'a>(pub &'a Connection);

impl Db for Local<'_> {
    fn with<R>(&self, f: impl FnOnce(&Connection) -> R) -> R {
        f(self.0)
    }
}

/// One connection shared by many threads: DB work is serialized, network is not.
#[derive(Clone)]
pub struct Shared(pub Arc<Mutex<Connection>>);

impl Shared {
    pub fn new(conn: Connection) -> Shared {
        Shared(Arc::new(Mutex::new(conn)))
    }
}

impl Db for Shared {
    fn with<R>(&self, f: impl FnOnce(&Connection) -> R) -> R {
        f(&lock(&self.0))
    }
}

// --- client ------------------------------------------------------------------------------------------------------------
/// What the plane needs from a decision client. `runtime`: outer None = the client has no version concept (its model
/// name alone binds); `Some(None)` = a live client whose runtime cannot be read (decisions are not cached).
pub trait PlaneClient: Decider + Send + Sync {
    fn model(&self) -> Option<String>;
    fn runtime(&self) -> Option<Option<Value>>;
}

impl PlaneClient for crate::ollaya::OllayaClient {
    fn model(&self) -> Option<String> {
        Some(self.model.clone())
    }
    fn runtime(&self) -> Option<Option<Value>> {
        Some(crate::ollaya::OllayaClient::runtime(self, Duration::from_secs(300)))
    }
}

// --- admission ---------------------------------------------------------------------------------------------------------
struct WaitItem {
    event: (Mutex<bool>, Condvar),
    enqueued_at: Instant,
    granted: AtomicBool,
    cancelled: AtomicBool,
}

impl WaitItem {
    fn set(&self) {
        *lock(&self.event.0) = true;
        self.event.1.notify_all();
    }
    fn wait(&self, timeout: Duration) {
        let g = lock(&self.event.0);
        let _ = self.event.1.wait_timeout_while(g, timeout, |set| !*set);
    }
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
pub struct GateState {
    pub active: i64,
    pub peak_active: i64,
    critical: VecDeque<Arc<WaitItem>>,
    background: VecDeque<Arc<WaitItem>>,
}

impl GateState {
    pub fn queued_critical(&self) -> usize {
        self.critical.len()
    }
    pub fn queued_background(&self) -> usize {
        self.background.len()
    }
}

/// Admission state (slots + priority queues) for one decision client, shared across DecisionPlane instances.
#[derive(Default)]
pub struct Gate {
    pub st: Mutex<GateState>,
}

impl Gate {
    pub fn state(&self) -> MutexGuard<'_, GateState> {
        lock(&self.st)
    }
}

static GATES: Mutex<Vec<(Weak<dyn PlaneClient>, Arc<Gate>)>> = Mutex::new(Vec::new());

pub fn gate_for(client: Option<&Arc<dyn PlaneClient>>) -> Arc<Gate> {
    let Some(c) = client else { return Arc::new(Gate::default()) };
    let mut gates = lock(&GATES);
    gates.retain(|(w, _)| w.strong_count() > 0);
    let ptr = Arc::as_ptr(c) as *const ();
    if let Some((_, g)) = gates.iter().find(|(w, _)| w.as_ptr() as *const () == ptr) {
        return g.clone();
    }
    let g = Arc::new(Gate::default());
    gates.push((Arc::downgrade(c), g.clone()));
    g
}

/// One in-flight Ollaya request that identical concurrent asks wait on instead of repeating.
enum FlightErr {
    U(Unavail),
    O(String),
}

type FlightOutcome = std::result::Result<(Value, Value), FlightErr>;

struct Flight {
    m: Mutex<Option<FlightOutcome>>,
    cv: Condvar,
}

impl Flight {
    fn new() -> Flight {
        Flight { m: Mutex::new(None), cv: Condvar::new() }
    }
    fn finish(&self, r: FlightOutcome) {
        *lock(&self.m) = Some(r);
        self.cv.notify_all();
    }
    fn wait(&self) -> FlightOutcome {
        let mut g = lock(&self.m);
        while g.is_none() {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        match g.as_ref().unwrap() {
            Ok((a, b)) => Ok((a.clone(), b.clone())),
            Err(FlightErr::U(u)) => Err(FlightErr::U(u.clone())),
            Err(FlightErr::O(s)) => Err(FlightErr::O(s.clone())),
        }
    }
}

#[derive(Default)]
struct PlaneState {
    inflight: HashMap<String, Arc<Flight>>,
    noted: HashSet<(String, Option<String>)>,
    /// calls admitted but not yet recorded, so parallel asks cannot overspend a budget
    pending: HashMap<String, i64>,
}

// --- DecisionPlane -----------------------------------------------------------------------------------------------------
#[derive(Clone)]
pub struct AskOpts<'a> {
    pub subsystem: String,
    pub ref_: Option<(String, String)>,
    pub mode: String,
    pub intent_id: Option<String>,
    pub task_id: Option<String>,
    pub cache: bool,
    pub allow_truncated: bool,
    /// `reduce(state, budget_tokens) -> state`: the caller's explicit reduction; the plane never truncates by itself
    pub reduce: Option<&'a (dyn Fn(&Value, i64) -> Value + Sync)>,
    pub priority: Option<String>,
}

impl AskOpts<'_> {
    pub fn new(subsystem: &str) -> AskOpts<'static> {
        AskOpts {
            subsystem: subsystem.to_string(), ref_: None, mode: "live".into(), intent_id: None, task_id: None, cache: true,
            allow_truncated: false, reduce: None, priority: None,
        }
    }
}

struct Rec<'a> {
    o: &'a AskOpts<'a>,
    priority: &'a str,
    source: &'a str,
    est: Option<&'a Value>,
    key: Option<&'a str>,
    store: bool,
    queue_wait_ms: i64,
}

pub struct DecisionPlane<D: Db> {
    pub db: D,
    pub client: Option<Arc<dyn PlaneClient>>,
    pub cache: bool,
    st: Mutex<PlaneState>,
    max_inflight: Option<i64>,
    max_queue: Option<i64>,
    queue_timeout_s: Mutex<Option<f64>>,
    gate: Arc<Gate>,
}

fn cfg_i64(conn: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(db::get_config(conn, key)?.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))))
}

impl<D: Db> DecisionPlane<D> {
    pub fn new(db: D, client: Option<Arc<dyn PlaneClient>>, cache: bool) -> Self {
        let gate = gate_for(client.as_ref());
        DecisionPlane { db, client, cache, st: Mutex::new(PlaneState::default()), max_inflight: None, max_queue: None, queue_timeout_s: Mutex::new(None), gate }
    }

    /// `max_inflight=`, `max_queue=`, `queue_timeout_s=` constructor keywords.
    pub fn with_limits(mut self, max_inflight: Option<i64>, max_queue: Option<i64>, queue_timeout_s: Option<f64>) -> Self {
        self.max_inflight = max_inflight;
        self.max_queue = max_queue;
        *lock(&self.queue_timeout_s) = queue_timeout_s;
        self
    }

    pub fn set_queue_timeout_s(&self, v: Option<f64>) {
        *lock(&self.queue_timeout_s) = v;
    }

    pub fn available(&self) -> bool {
        self.client.is_some()
    }

    pub fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    pub fn priority_for(&self, subsystem: Option<&str>) -> &'static str {
        priority_for_subsystem(subsystem)
    }

    fn get_max_inflight(&self) -> Result<i64> {
        match self.max_inflight {
            Some(n) => Ok(n),
            None => Ok(self.db.with(|c| cfg_i64(c, "plane.max_inflight"))?.unwrap_or(DEFAULT_MAX_INFLIGHT)),
        }
    }

    fn get_max_queue(&self) -> Result<i64> {
        match self.max_queue {
            Some(n) => Ok(n),
            None => Ok(self.db.with(|c| cfg_i64(c, "plane.max_queue"))?.unwrap_or(DEFAULT_MAX_QUEUE)),
        }
    }

    pub fn queue_timeout_s(&self) -> Result<f64> {
        if let Some(t) = *lock(&self.queue_timeout_s) {
            return Ok(t);
        }
        self.db.with(|c| crate::util::cfg_f64(c, "plane.queue_timeout_s", DEFAULT_QUEUE_TIMEOUT_S))
    }

    // --- identity ---------------------------------------------------------------------------------------------
    /// (runtime | None, fingerprint | None). A client without a runtime has no version concept: its model name alone
    /// binds. A live client whose runtime cannot be read gives fp None: that decision cannot be bound to a version.
    fn runtime(&self) -> (Option<Value>, Option<String>) {
        let Some(client) = &self.client else { return (None, Some(String::new())) };
        match client.runtime() {
            None => (None, Some(String::new())),
            Some(None) => (None, None),
            Some(Some(rt)) => {
                let fp = truthy(&rt).then(|| db::dumps(&rt));
                (Some(rt), fp)
            }
        }
    }

    fn model(&self) -> Option<String> {
        self.client.as_ref().and_then(|c| c.model())
    }

    fn key(&self, preset: &Preset, state: &Value) -> Option<String> {
        let (_, fp) = self.runtime();
        fp.map(|fp| cache_key(self.model().as_deref(), &fp, preset, state))
    }

    fn lookup(conn: &Connection, key: &str) -> Result<Option<(Value, Option<String>)>> {
        match conn.query_row("SELECT answers, effective_model FROM decision_cache WHERE cache_key=?", [key], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))
        }) {
            Ok((a, eff)) => Ok(Some((db::loads(a.as_deref())?.unwrap_or_else(|| json!({})), eff))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn note(&self, conn: &Connection, kind: &str, payload: Value, once: Option<&str>) -> Result<()> {
        {
            let mut st = lock(&self.st);
            let k = (kind.to_string(), once.map(str::to_string));
            if once.is_some_and(|o| !o.is_empty()) && st.noted.contains(&k) {
                return Ok(());
            }
            st.noted.insert(k);
        }
        db::record_event(conn, kind, Some(&payload), &EventRefs::default(), true)?;
        Ok(())
    }

    /// Failures are telemetry, never cache entries. `recorded` stops try_ask from logging the same failure twice.
    fn fail(&self, mut u: Unavail, event: &str, subsystem: &str, preset: &Preset, extra: Option<Value>) -> AskError {
        let mut payload = json!({"subsystem": subsystem, "preset": preset.name, "error": crate::util::prefix(&u.msg, 300)});
        if let Some(Value::Object(m)) = extra {
            payload.as_object_mut().unwrap().extend(m);
        }
        if let Err(e) = self.db.with(|c| db::record_event(c, event, Some(&payload), &EventRefs::default(), true)) {
            return AskError::Other(e);
        }
        u.recorded = true;
        AskError::Unavailable(u)
    }

    fn unavail(kind: Kind, msg: String) -> Unavail {
        Unavail { kind, msg, info: None, recorded: false }
    }

    // --- the window -------------------------------------------------------------------------------------------
    /// Fit, apply the caller's explicit reduction, or fail with DecisionTooLarge. Returns (state, estimate).
    /// The plane never truncates, summarizes or invents a reduction.
    fn size(&self, preset: &Preset, state: &Value, subsystem: &str, reduce: Option<&(dyn Fn(&Value, i64) -> Value + Sync)>) -> AskResult<(Value, Value)> {
        let model = self.model();
        let (rt, _) = self.runtime();
        let lim = window::limit(model.as_deref(), rt.as_ref());
        let mut c = window::cost(state, &preset.questions);
        let mut info = json!({"preset": preset.name, "subsystem": subsystem, "model": model, "window": lim["window"], "safe": lim["safe"],
                              "estimated": c["total"], "state_tokens": c["state"], "question_tokens": c["question"], "reduced": false,
                              "window_proven": lim["proven"]});
        let safe = lim["safe"].as_i64().unwrap_or(0);
        if c["total"].as_i64().unwrap_or(0) <= safe {
            return Ok((state.clone(), c));
        }
        let too_large = |info: &Value| -> Unavail {
            let g = |k: &str| py_str(&info[k]);
            Unavail {
                kind: Kind::DecisionTooLarge,
                msg: format!("{}: needs ~{} tokens, safe limit {} (window {}, {}); reduce the state, batch it, or pass reduce=",
                             g("preset"), g("estimated"), g("safe"), g("window"), g("model")),
                info: Some(info.clone()),
                recorded: false,
            }
        };
        let Some(reduce) = reduce else {
            return Err(self.fail(too_large(&info), "plane.too_large", subsystem, preset, Some(json!({"info": info}))));
        };
        let before = c.clone();
        let budget_tokens = safe - window::SCAFFOLD - c["question"].as_i64().unwrap_or(0);
        let state = reduce(state, budget_tokens);
        c = window::cost(&state, &preset.questions);
        {
            let m = info.as_object_mut().unwrap();
            m.insert("reduced".into(), json!(true));
            m.insert("estimated".into(), c["total"].clone());
            m.insert("state_tokens".into(), c["state"].clone());
            m.insert("before_tokens".into(), before["total"].clone());
        }
        if c["total"].as_i64().unwrap_or(0) > safe {
            return Err(self.fail(too_large(&info), "plane.too_large", subsystem, preset, Some(json!({"info": info}))));
        }
        let payload = json!({"subsystem": subsystem, "preset": preset.name, "before_tokens": before["total"], "after_tokens": c["total"],
                             "state_digest": digest(&state)});
        self.db.with(|conn| db::record_event(conn, "plane.reduced", Some(&payload), &EventRefs::default(), true))?;
        Ok((state, c))
    }

    /// Budget check + pending count, atomically under the connection lock.
    fn guard(&self, conn: &Connection, subsystem: &str) -> AskResult<()> {
        let cap = budget(conn, subsystem)?.get("calls_per_hour").filter(|v| !v.is_null()).cloned();
        let mut st = lock(&self.st);
        if let Some(cap) = cap {
            let spent = calls_last_hour(conn, subsystem)? + st.pending.get(subsystem).copied().unwrap_or(0);
            if spent as f64 >= cap.as_f64().unwrap_or(f64::INFINITY) {
                db::record_event(conn, "plane.budget_exceeded", Some(&json!({"subsystem": subsystem, "calls_per_hour": cap})), &EventRefs::default(), true)?;
                return Err(AskError::Unavailable(Unavail {
                    kind: Kind::BudgetExceeded,
                    msg: format!("{subsystem}: {} decision calls/hour exhausted", py_str(&cap)),
                    info: None,
                    recorded: true,
                }));
            }
        }
        *st.pending.entry(subsystem.to_string()).or_insert(0) += 1;
        Ok(())
    }

    // --- admission --------------------------------------------------------------------------------------------
    fn acquire_slot(&self, subsystem: &str, preset: &Preset, priority: &str) -> AskResult<i64> {
        let timeout_s = self.queue_timeout_s()?;
        let (max_q, max_inf) = (self.get_max_queue()?, self.get_max_inflight()?);
        let item;
        {
            let mut g = self.gate.state();
            g.critical.retain(|w| !w.cancelled());
            g.background.retain(|w| !w.cancelled());
            let total = (g.critical.len() + g.background.len()) as i64;
            let (limit, label) = if priority == "background" { (max_q, "background") } else { (2 * max_q, "critical") };
            if total >= limit {
                drop(g);
                return Err(self.fail(
                    Self::unavail(Kind::Backpressure, format!("admission queue full for {label} ({total}/{limit})")),
                    "plane.backpressure", subsystem, preset, Some(json!({"priority": priority, "queued": total, "max_queue": limit})),
                ));
            }
            if g.active < max_inf && total == 0 {
                g.active += 1;
                g.peak_active = g.peak_active.max(g.active);
                return Ok(0);
            }
            item = Arc::new(WaitItem { event: (Mutex::new(false), Condvar::new()), enqueued_at: Instant::now(), granted: AtomicBool::new(false), cancelled: AtomicBool::new(false) });
            if priority == "critical" {
                g.critical.push_back(item.clone());
            } else {
                g.background.push_back(item.clone());
            }
        }
        item.wait(Duration::from_secs_f64(timeout_s.clamp(0.0, 1e9)));
        {
            let mut g = self.gate.state();
            if item.granted.load(Ordering::SeqCst) {
                return Ok(item.enqueued_at.elapsed().as_millis() as i64);
            }
            item.cancelled.store(true, Ordering::SeqCst);
            g.critical.retain(|w| !Arc::ptr_eq(w, &item));
            g.background.retain(|w| !Arc::ptr_eq(w, &item));
        }
        Err(self.fail(
            Self::unavail(Kind::QueueTimeout, format!("timed out after {}s waiting for admission slot ({priority})", py_float_repr(timeout_s))),
            "plane.queue_timeout", subsystem, preset, Some(json!({"priority": priority, "queue_timeout_s": timeout_s})),
        ))
    }

    fn release_slot(&self) {
        let mut g = self.gate.state();
        let mut next = None;
        while let Some(c) = g.critical.pop_front() {
            if !c.cancelled() {
                next = Some(c);
                break;
            }
        }
        if next.is_none() {
            while let Some(c) = g.background.pop_front() {
                if !c.cancelled() {
                    next = Some(c);
                    break;
                }
            }
        }
        match next {
            Some(item) => {
                item.granted.store(true, Ordering::SeqCst);
                item.set();
            }
            None => g.active = (g.active - 1).max(0),
        }
    }

    // --- persistence ------------------------------------------------------------------------------------------
    /// Persist one decision (always) and, only when `store`, make it reusable. Malformed answers raise before either.
    fn record(&self, conn: &Connection, preset: &Preset, state: &Value, raw_answers: &Value, latency: i64, meta: &Value, r: &Rec) -> AskResult<Decision> {
        let malformed = |m: String| AskError::Unavailable(Self::unavail(Kind::MalformedResponse, format!("unparseable answer: {m}")));
        let mut answers = BTreeMap::new();
        for (q, a) in raw_answers.as_object().ok_or_else(|| malformed("answers is not an object".into()))? {
            answers.insert(q.clone(), parse_answer(a).map_err(malformed)?);
        }
        let missing: Vec<&String> = preset.questions.keys().filter(|q| !answers.contains_key(*q)).collect();
        if !missing.is_empty() {
            return Err(AskError::Unavailable(Self::unavail(
                Kind::MalformedResponse,
                format!("missing answers for [{}]", missing.iter().map(|q| format!("'{q}'")).collect::<Vec<_>>().join(", ")),
            )));
        }
        let cached = r.source != "live";
        let model = self.model();
        let eff = or_value(meta.get("effective_model"), Some(&json!(model))).as_str().map(str::to_string);
        let (rt, fp) = self.runtime();
        let summary: Map<String, Value> = answers.iter().map(|(q, a)| (q.clone(), json!([a.value, a.confidence]))).collect();
        let did = db::new_id("oll");
        let (ref_type, ref_id) = r.o.ref_.clone().map_or((None, None), |(a, b)| (Some(a), Some(b)));
        let trunc: Option<i64> = meta.get("state_truncated").filter(|v| !v.is_null()).map(|v| truthy(v) as i64);
        let est_total = r.est.and_then(|e| e.get("total")).and_then(|t| t.as_i64());
        db::in_txn(conn, || {
            conn.execute(
                "INSERT INTO ollaya_decisions(decision_id, contract, contract_version, model, input_digest, answers, decision,
                   latency_ms, intent_id, task_id, created_at, subsystem, question_hash, mode, cached, ref_type, ref_id,
                   state_truncated, input_tokens, effective_model, runtime, est_tokens, source,
                   queue_wait_ms, priority)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    did, preset.name, preset.version, model, digest(state), db::dumps(raw_answers), db::dumps(&Value::Object(summary)), latency,
                    r.o.intent_id, r.o.task_id, db::now(), r.o.subsystem, preset.qhash(), r.o.mode, cached as i64, ref_type, ref_id, trunc,
                    meta.get("input_tokens").and_then(|v| v.as_i64()), eff, fp, est_total, r.source, r.queue_wait_ms, r.priority
                ],
            )?;
            if let (true, Some(key), true) = (r.store, r.key, trunc.unwrap_or(0) == 0) {
                conn.execute(
                    "INSERT OR REPLACE INTO decision_cache(cache_key, preset, preset_version, model, answers, created_at,
                                                            effective_model, runtime, contract) VALUES (?,?,?,?,?,?,?,?,?)",
                    rusqlite::params![key, preset.name, preset.version, model, db::dumps(raw_answers), db::now(), eff, fp, PLANE_CONTRACT],
                )?;
            }
            Ok(())
        })?;
        if !cached {
            self.after_call(conn, preset, meta, r.est, eff.as_deref(), rt.as_ref())?;
        }
        Ok(Decision {
            decision_id: did, preset: preset.name.clone(), version: preset.version.clone(), answers, latency_ms: latency, cached,
            truncated: meta.get("state_truncated").filter(|v| !v.is_null()).map(truthy), mode: r.o.mode.clone(),
        })
    }

    /// Evidence about the window itself: an estimate below what the server counted means the estimator is unsafe.
    fn after_call(&self, conn: &Connection, preset: &Preset, meta: &Value, est: Option<&Value>, eff: Option<&str>, rt: Option<&Value>) -> Result<()> {
        let actual = meta.get("input_tokens").filter(|v| !v.is_null());
        let effs = eff.unwrap_or("None");
        if let (Some(a), Some(e)) = (actual, est) {
            if e["total"].as_f64().unwrap_or(0.0) < a.as_f64().unwrap_or(0.0) {
                self.note(conn, "plane.estimator_underestimate", json!({"preset": preset.name, "estimated": e["total"], "actual": a, "effective_model": eff}),
                          Some(&format!("{}:{effs}", preset.name)))?;
            }
        }
        let (win, proven) = window::window_for(eff, rt);
        if rt.is_some() && !proven {
            self.note(conn, "plane.window_unproven", json!({"effective_model": eff, "assumed_window": win}), Some(effs))?;
        } else if let Some(a) = actual.and_then(|a| a.as_i64()).filter(|a| *a > win - window::HEADROOM) {
            self.note(conn, "plane.window_tight", json!({"preset": preset.name, "actual": a, "window": win, "effective_model": eff}),
                      Some(&format!("{}:{effs}", preset.name)))?;
        }
        Ok(())
    }

    // --- core -------------------------------------------------------------------------------------------------
    /// The one place an Ollaya request is made. Truncated / malformed / unavailable results are telemetry only.
    fn live(&self, preset: &Preset, state: &Value, est: &Value, o: &AskOpts, priority: &str, key: Option<&str>) -> AskResult<(Decision, Value, Value)> {
        let client = self.client.as_ref().expect("live without client");
        self.db.with(|c| self.guard(c, &o.subsystem))?;
        let outcome = (|| -> AskResult<(Decision, Value, i64, Value, bool)> {
            let queue_wait_ms = self.acquire_slot(&o.subsystem, preset, priority)?;
            let r = (|| {
                let (raw, latency, meta) = match client.decide_full(state, &preset.questions_value()) {
                    Ok(t) => t,
                    Err(Error::Unavailable(m)) => {
                        return Err(self.fail(Self::unavail(Kind::Unavailable, m), "plane.unavailable", &o.subsystem, preset, None));
                    }
                    Err(e) => return Err(AskError::Other(e)),
                };
                let truncated = meta.get("state_truncated").is_some_and(truthy);
                let rec = Rec { o, priority, source: "live", est: Some(est), key, store: !truncated, queue_wait_ms };
                match self.db.with(|c| self.record(c, preset, state, &raw, latency, &meta, &rec)) {
                    Ok(d) => Ok((d, raw, latency, meta, truncated)),
                    Err(AskError::Unavailable(u)) if u.kind == Kind::MalformedResponse => {
                        Err(self.fail(u, "plane.malformed", &o.subsystem, preset, None))
                    }
                    Err(e) => Err(e),
                }
            })();
            self.release_slot();
            r
        })();
        self.db.with(|_| {
            if let Some(n) = lock(&self.st).pending.get_mut(&o.subsystem) {
                *n -= 1;
            }
        });
        let (d, raw, _latency, meta, truncated) = outcome?;
        if truncated && !o.allow_truncated {
            return Err(self.fail(
                Self::unavail(Kind::StateTruncated, format!("{}: state exceeded the decision window", preset.name)),
                "plane.truncated", &o.subsystem, preset,
                Some(json!({"input_tokens": meta.get("input_tokens"), "est": est.get("total"), "effective_model": meta.get("effective_model")})),
            ));
        }
        Ok((d, raw, meta))
    }

    /// One decision. Fits the window, or applies the caller's `reduce`, or fails with DecisionTooLarge. Identical
    /// successful asks are answered once; identical CONCURRENT asks share one request. Fails with
    /// `AskError::Unavailable` (any flavour): the caller owns the fail-safe path.
    pub fn ask(&self, preset: &Preset, state: &Value, o: &AskOpts) -> AskResult<Decision> {
        if self.client.is_none() {
            return Err(AskError::unavailable("no decision client configured"));
        }
        let priority = match o.priority.as_deref() {
            None => priority_for_subsystem(Some(&o.subsystem)).to_string(),
            Some(p @ ("critical" | "background")) => p.to_string(),
            Some(p) => return Err(AskError::Other(Error::Value(format!("priority must be 'critical' or 'background', got '{p}'")))),
        };
        let priority = priority.as_str();
        let (state, est) = self.size(preset, state, &o.subsystem, o.reduce)?;
        let key = if o.cache && self.cache { self.key(preset, &state) } else { None };
        let Some(key) = key else {
            if o.cache && self.cache {
                self.db.with(|c| self.note(c, "plane.cache_bypass", json!({"reason": "runtime unreadable: decision cannot be bound to a version"}), Some("runtime")))?;
            }
            return Ok(self.live(preset, &state, &est, o, priority, None)?.0);
        };
        enum Step {
            Hit(Decision),
            Wait(Arc<Flight>),
            Lead(Arc<Flight>),
        }
        let step = self.db.with(|c| -> AskResult<Step> {
            if let Some((answers, eff)) = Self::lookup(c, &key)? {
                c.execute("UPDATE decision_cache SET hits=hits+1, last_hit_at=? WHERE cache_key=?", rusqlite::params![db::now(), key])?;
                let rec = Rec { o, priority, source: "cache", est: None, key: None, store: false, queue_wait_ms: 0 };
                return Ok(Step::Hit(self.record(c, preset, &state, &answers, 0, &json!({"effective_model": eff}), &rec)?));
            }
            let mut st = lock(&self.st);
            Ok(match st.inflight.get(&key) {
                Some(f) => Step::Wait(f.clone()),
                None => {
                    let f = Arc::new(Flight::new());
                    st.inflight.insert(key.clone(), f.clone());
                    Step::Lead(f)
                }
            })
        })?;
        match step {
            Step::Hit(d) => Ok(d),
            Step::Wait(fl) => match fl.wait() {
                Err(FlightErr::U(u)) => Err(AskError::Unavailable(u)),
                Err(FlightErr::O(m)) => Err(AskError::Other(Error::Value(m))),
                Ok((raw, meta)) => {
                    let rec = Rec { o, priority, source: "coalesced", est: None, key: None, store: false, queue_wait_ms: 0 };
                    self.db.with(|c| self.record(c, preset, &state, &raw, 0, &json!({"effective_model": meta.get("effective_model")}), &rec))
                }
            },
            Step::Lead(fl) => {
                let res = self.live(preset, &state, &est, o, priority, Some(&key));
                let outcome = match &res {
                    Ok((_, raw, meta)) => Ok((raw.clone(), meta.clone())),
                    Err(AskError::Unavailable(u)) => Err(FlightErr::U(u.clone())),
                    Err(AskError::Other(e)) => Err(FlightErr::O(e.to_string())),
                };
                self.db.with(|_| lock(&self.st).inflight.remove(&key));
                fl.finish(outcome);
                res.map(|(d, _, _)| d)
            }
        }
    }

    /// Fail-safe flavour: None (and a visible event) when the plane cannot answer.
    pub fn try_ask(&self, preset: &Preset, state: &Value, o: &AskOpts) -> Result<Option<Decision>> {
        match self.ask(preset, state, o) {
            Ok(d) => Ok(Some(d)),
            Err(AskError::Unavailable(u)) => {
                if !u.recorded {
                    let payload = json!({"subsystem": o.subsystem, "preset": preset.name, "error": crate::util::prefix(&u.msg, 200)});
                    self.db.with(|c| db::record_event(c, "plane.unavailable", Some(&payload), &EventRefs::default(), true))?;
                }
                Ok(None)
            }
            Err(AskError::Other(e)) => Err(e),
        }
    }

    // --- Hunch-like control-flow ergonomics -------------------------------------------------------------------
    pub fn chance(&self, question: &str, given: &Value, subsystem: &str) -> AskResult<f64> {
        let d = self.ask(&adhoc("chance", json!({"q": noul(question, "true", "false")})), given, &AskOpts::new(subsystem))?;
        Ok(d["q"].p)
    }

    fn is(&self, level: &str, question: &str, given: &Value) -> AskResult<bool> {
        let t = LEVELS.iter().find(|(k, _)| *k == level).map_or(0.0, |(_, v)| *v);
        Ok(self.chance(question, given, "api")? >= t)
    }

    pub fn possibly(&self, question: &str, given: &Value) -> AskResult<bool> {
        self.is("possibly", question, given)
    }
    pub fn likely(&self, question: &str, given: &Value) -> AskResult<bool> {
        self.is("likely", question, given)
    }
    pub fn probably(&self, question: &str, given: &Value) -> AskResult<bool> {
        self.is("probably", question, given)
    }
    pub fn almost_certainly(&self, question: &str, given: &Value) -> AskResult<bool> {
        self.is("almost_certainly", question, given)
    }

    /// `options`: (label, description) pairs; a plain list is `(o, o)`.
    pub fn pick(&self, options: &[(&str, &str)], given: &Value, question: &str, subsystem: &str) -> AskResult<Value> {
        let d = self.ask(&adhoc("pick", json!({"q": choice(question, options_value(options))})), given, &AskOpts::new(subsystem))?;
        Ok(d["q"].value.clone())
    }

    pub fn rate(&self, levels: &[&str], given: &Value, question: &str, subsystem: &str) -> AskResult<Rating> {
        let d = self.ask(&adhoc("rate", json!({"q": score(question, levels)})), given, &AskOpts::new(subsystem))?;
        Ok(Rating::new(levels, &d["q"]))
    }

    /// `with plane.decide(given) as q: q.chance(..)` — one call, many questions: build the batch, then `run()`.
    pub fn decide(&self, given: &Value, subsystem: &str) -> Batch<'_, D> {
        Batch { plane: self, given: given.clone(), subsystem: subsystem.to_string(), qs: Map::new(), kinds: BTreeMap::new() }
    }
}

impl<D: Db> DecisionPlane<D> {
    /// Sequential `ask_many` for any connection flavour (a `Local` plane cannot fan out across threads): every state is
    /// sized BEFORE any call (one that cannot fit fails the batch with DecisionTooLarge); None where one failed.
    pub fn ask_each(&self, preset: &Preset, states: &[Value], o: &AskOpts) -> AskResult<Vec<Option<Decision>>> {
        if self.client.is_none() {
            return Ok(vec![None; states.len()]);
        }
        let mut sized = Vec::with_capacity(states.len());
        for s in states {
            sized.push(self.size(preset, s, &o.subsystem, o.reduce)?.0);
        }
        let mut out = Vec::with_capacity(sized.len());
        for s in &sized {
            out.push(match self.ask(preset, s, o) {
                Ok(d) => Some(d),
                Err(AskError::Unavailable(_)) => None,
                Err(AskError::Other(e)) => return Err(AskError::Other(e)),
            });
        }
        Ok(out)
    }
}

/// What gates and routers need from a plane, independent of its connection flavour (`Option<&dyn Judge>` is the Rust
/// shape of Python's `pl: DecisionPlane | None`).
pub trait Judge {
    fn try_ask(&self, preset: &Preset, state: &Value, o: &AskOpts) -> Result<Option<Decision>>;
    fn ask(&self, preset: &Preset, state: &Value, o: &AskOpts) -> AskResult<Decision>;
    fn ask_many(&self, preset: &Preset, states: &[Value], o: &AskOpts) -> AskResult<Vec<Option<Decision>>>;
    fn available(&self) -> bool;
}

impl<D: Db> Judge for DecisionPlane<D> {
    fn try_ask(&self, preset: &Preset, state: &Value, o: &AskOpts) -> Result<Option<Decision>> {
        DecisionPlane::try_ask(self, preset, state, o)
    }
    fn ask(&self, preset: &Preset, state: &Value, o: &AskOpts) -> AskResult<Decision> {
        DecisionPlane::ask(self, preset, state, o)
    }
    fn ask_many(&self, preset: &Preset, states: &[Value], o: &AskOpts) -> AskResult<Vec<Option<Decision>>> {
        self.ask_each(preset, states, o)
    }
    fn available(&self) -> bool {
        DecisionPlane::available(self)
    }
}

impl<D: Db + Sync> DecisionPlane<D> {
    /// Batched decisions over many states, bounded-parallel; None where one failed (visibly: each failure is a plane.*
    /// event). Every state is sized BEFORE any call: one that cannot fit fails the batch with DecisionTooLarge.
    pub fn ask_many(&self, preset: &Preset, states: &[Value], o: &AskOpts, workers: usize) -> AskResult<Vec<Option<Decision>>> {
        if self.client.is_none() {
            return Ok(vec![None; states.len()]);
        }
        let mut sized = Vec::with_capacity(states.len());
        for s in states {
            sized.push(self.size(preset, s, &o.subsystem, o.reduce)?.0);
        }
        let next = AtomicUsize::new(0);
        let results: Vec<Mutex<Option<Result<Option<Decision>>>>> = sized.iter().map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers.max(1).min(sized.len()) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(s) = sized.get(i) else { break };
                    let r = match self.ask(preset, s, o) {
                        Ok(d) => Ok(Some(d)),
                        Err(AskError::Unavailable(_)) => Ok(None),
                        Err(AskError::Other(e)) => Err(e),
                    };
                    *lock(&results[i]) = Some(r);
                });
            }
        });
        let mut out = Vec::with_capacity(results.len());
        for r in results {
            out.push(r.into_inner().unwrap_or_else(|e| e.into_inner()).expect("ask_many slot")?);
        }
        Ok(out)
    }
}

#[derive(Clone, Debug)]
pub struct Rating {
    pub names: Vec<String>,
    pub index: i64,
    pub position: Value,
    pub answer: Answer,
}

impl Rating {
    fn new(names: &[&str], a: &Answer) -> Rating {
        Rating { names: names.iter().map(|s| s.to_string()).collect(), index: a.value.as_i64().unwrap_or(0), position: or_value(a.raw.get("score"), Some(&a.value)), answer: a.clone() }
    }

    pub fn level(&self) -> &str {
        let n = self.names.len() as i64;
        let i = if self.index < 0 { self.index + n } else { self.index };
        self.names.get(i as usize).map_or("", |s| s.as_str())
    }

    pub fn at_least(&self, name: &str, threshold: f64) -> bool {
        self.names.iter().position(|n| n == name).is_some_and(|i| self.answer.p_at_least(i as i64) >= threshold)
    }
}

enum BKind {
    Noul,
    Choice,
    Score(Vec<String>),
}

pub struct Batch<'p, D: Db> {
    plane: &'p DecisionPlane<D>,
    given: Value,
    subsystem: String,
    qs: Map<String, Value>,
    kinds: BTreeMap<String, BKind>,
}

impl<D: Db> Batch<'_, D> {
    pub fn chance(&mut self, name: &str, question: &str) {
        self.qs.insert(name.into(), noul(question, "true", "false"));
        self.kinds.insert(name.into(), BKind::Noul);
    }
    pub fn pick(&mut self, name: &str, options: &[(&str, &str)], question: &str) {
        self.qs.insert(name.into(), choice(question, options_value(options)));
        self.kinds.insert(name.into(), BKind::Choice);
    }
    pub fn rate(&mut self, name: &str, levels: &[&str], question: &str) {
        self.qs.insert(name.into(), score(question, levels));
        self.kinds.insert(name.into(), BKind::Score(levels.iter().map(|s| s.to_string()).collect()));
    }
    pub fn run(self) -> AskResult<BatchResult> {
        let d = self.plane.ask(&adhoc("decide", Value::Object(self.qs)), &self.given, &AskOpts::new(&self.subsystem))?;
        Ok(BatchResult { decision: d, kinds: self.kinds })
    }
}

pub struct BatchResult {
    pub decision: Decision,
    kinds: BTreeMap<String, BKind>,
}

impl BatchResult {
    /// A chance question's P(yes).
    pub fn chance(&self, name: &str) -> Option<f64> {
        self.decision.answers.get(name).filter(|a| a.kind == "noul").map(|a| a.p)
    }
    /// A pick question's chosen label.
    pub fn pick(&self, name: &str) -> Option<&Value> {
        self.decision.answers.get(name).filter(|a| a.kind == "choice").map(|a| &a.value)
    }
    pub fn rate(&self, name: &str) -> Option<Rating> {
        let a = self.decision.answers.get(name)?;
        match self.kinds.get(name)? {
            BKind::Score(levels) => Some(Rating::new(&levels.iter().map(String::as_str).collect::<Vec<_>>(), a)),
            _ => None,
        }
    }
}

fn adhoc(kind: &str, questions: Value) -> Preset {
    let p = Preset::new(&format!("adhoc:{kind}"), "1", questions.clone());
    register(Preset::new(&format!("adhoc:{kind}:{}", p.qhash()), "1", questions))
}

// --- gate findings: what the gate said vs what verified evidence later said --------------------------------------------
#[derive(Default)]
pub struct Finding<'a> {
    pub verdict: &'a str,
    pub would_block: bool,
    pub enforced: bool,
    pub deterministic: Option<&'a Value>,
    pub semantic: Option<&'a Value>,
    pub preset: Option<&'a Preset>,
    pub decisions: Option<&'a [String]>,
    pub mode: Option<&'a str>,
}

pub fn record_finding(conn: &Connection, subsystem: &str, ref_: Option<(&str, &str)>, f: &Finding) -> Result<String> {
    let fid = db::new_id("gat");
    let m = match f.mode.filter(|m| !m.is_empty()) {
        Some(m) => m.to_string(),
        None => mode(conn, subsystem)?,
    };
    let (rt, ri) = ref_.map_or((None, None), |(a, b)| (Some(a), Some(b)));
    let empty = json!({});
    let none: [String; 0] = [];
    db::in_txn(conn, || {
        conn.prepare_cached(
            "INSERT INTO gate_findings(finding_id, subsystem, ref_type, ref_id, mode, verdict, would_block, enforced,
               deterministic, semantic, preset, preset_version, decision_ids, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?.execute(
            rusqlite::params![
                fid, subsystem, rt, ri, m, f.verdict, f.would_block as i64, f.enforced as i64,
                db::dumps(f.deterministic.unwrap_or(&empty)), db::dumps(f.semantic.unwrap_or(&empty)),
                f.preset.map(|p| p.name.clone()), f.preset.map(|p| p.version.clone()), db::dumps(&json!(f.decisions.unwrap_or(&none))), db::now()
            ],
        )?;
        Ok(())
    })?;
    Ok(fid)
}

/// Attach verified truth to findings and decisions about `ref_`. `outcome["bad"]` = the thing the gate guards against
/// actually happened (for a completion gate: the run was later rejected by deterministic evidence).
pub fn record_outcome(conn: &Connection, ref_: (&str, &str), outcome: &Value, subsystem: Option<&str>) -> Result<usize> {
    db::in_txn(conn, || {
        let n = conn.execute(
            "UPDATE gate_findings SET outcome=?, outcome_at=? WHERE ref_type=? AND ref_id=? AND outcome IS NULL
             AND (? IS NULL OR subsystem=?)",
            rusqlite::params![db::dumps(outcome), db::now(), ref_.0, ref_.1, subsystem, subsystem],
        )?;
        conn.execute(
            "UPDATE ollaya_decisions SET verified_outcome=? WHERE ref_type=? AND ref_id=? AND verified_outcome IS NULL",
            rusqlite::params![db::dumps(outcome), ref_.0, ref_.1],
        )?;
        Ok(n)
    })
}

fn rate3(n: i64, d: i64) -> Value {
    if d == 0 { Value::Null } else { json!(round_to(n as f64 / d as f64, 3)) }
}

/// Confusion matrix of would_block vs verified `bad`, over findings whose outcome is known.
pub fn findings_report(conn: &Connection, subsystem: &str) -> Result<Value> {
    let mut st = conn.prepare("SELECT would_block, outcome FROM gate_findings WHERE subsystem=?")?;
    let rows: Vec<(Option<i64>, Option<String>)> = st.query_map([subsystem], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    let (mut tp, mut fp, mut fneg, mut tn, mut known) = (0i64, 0i64, 0i64, 0i64, 0i64);
    for (wb, outcome) in &rows {
        let Some(bad) = db::loads(outcome.as_deref())?.and_then(|o| o.get("bad").map(truthy)) else { continue };
        known += 1;
        let flagged = wb.unwrap_or(0) != 0;
        tp += (bad && flagged) as i64;
        fp += (!bad && flagged) as i64;
        fneg += (bad && !flagged) as i64;
        tn += (!bad && !flagged) as i64;
    }
    Ok(json!({"findings": rows.len(), "with_outcome": known, "tp": tp, "fp": fp, "fn": fneg, "tn": tn,
              "precision": rate3(tp, tp + fp), "recall": rate3(tp, tp + fneg), "false_positive_rate": rate3(fp, fp + tn)}))
}

pub(crate) fn pct(vals: &[i64], q: f64) -> Value {
    if vals.is_empty() {
        return Value::Null;
    }
    let mut v = vals.to_vec();
    v.sort_unstable();
    json!(v[(v.len() - 1).min((q * v.len() as f64) as usize)])
}

/// Observability: per subsystem mode, decision volume, cache, latency, budget and measured gate quality.
pub fn status(conn: &Connection) -> Result<Vec<Value>> {
    let col = |sql: &str| -> Result<Vec<String>> {
        let mut st = conn.prepare(sql)?;
        let v = st.query_map([], |r| r.get::<_, Option<String>>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(v.into_iter().flatten().collect())
    };
    let mut subs: BTreeSet<String> = col("SELECT DISTINCT subsystem FROM ollaya_decisions WHERE subsystem IS NOT NULL")?.into_iter().collect();
    subs.extend(default_mode_keys());
    subs.extend(col("SELECT DISTINCT subsystem FROM gate_findings")?);
    let mut out = vec![];
    for s in subs {
        let mut st = conn.prepare("SELECT cached, latency_ms, state_truncated FROM ollaya_decisions WHERE subsystem=?")?;
        let rows: Vec<(Option<i64>, Option<i64>, Option<i64>)> =
            st.query_map([&s], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
        let live: Vec<i64> = rows.iter().filter(|r| r.0.unwrap_or(0) == 0).filter_map(|r| r.1).collect();
        out.push(json!({
            "subsystem": s, "mode": mode(conn, &s)?, "decisions": rows.len(), "live_calls": live.len(),
            "cache_hits": rows.iter().map(|r| r.0.unwrap_or(0)).sum::<i64>(), "truncated": rows.iter().filter(|r| r.2.unwrap_or(0) != 0).count(),
            "p50_ms": pct(&live, 0.5), "p95_ms": pct(&live, 0.95), "calls_last_hour": calls_last_hour(conn, &s)?,
            "budget": budget(conn, &s)?, "quality": findings_report(conn, &s)?,
        }));
    }
    Ok(out)
}

// --- promotion: shadow -> enforce is a measured, reversible decision, not a belief -------------------------------------
/// Is there enough verified evidence to let this gate act? Needs outcomes (not just findings), and precision/FPR
/// inside bounds. Subsystems whose findings cannot be labelled by outcomes stay in shadow until the Sovereign decides.
pub fn readiness(conn: &Connection, subsystem: &str, over: Option<&Map<String, Value>>) -> Result<Value> {
    let mut need = Map::new();
    need.insert("min_outcomes".into(), json!(30));
    need.insert("min_precision".into(), json!(0.7));
    need.insert("max_false_positive_rate".into(), json!(0.15));
    if let Some(Value::Object(m)) = db::get_config(conn, "plane.readiness")?.filter(truthy) {
        need.extend(m);
    }
    if let Some(m) = over {
        need.extend(m.clone());
    }
    let q = findings_report(conn, subsystem)?;
    let mut reasons: Vec<String> = vec![];
    let f = |k: &str| need.get(k).and_then(|v| v.as_f64());
    let with_outcome = q["with_outcome"].as_i64().unwrap_or(0);
    if (with_outcome as f64) < f("min_outcomes").unwrap_or(0.0) {
        reasons.push(format!("{with_outcome} verified outcomes < {}", py_str(&need["min_outcomes"])));
    }
    match q["precision"].as_f64() {
        Some(p) if p >= f("min_precision").unwrap_or(0.0) => {}
        _ => reasons.push(format!("precision {} < {}", py_str(&q["precision"]), py_str(&need["min_precision"]))),
    }
    if let Some(fpr) = q["false_positive_rate"].as_f64() {
        if fpr > f("max_false_positive_rate").unwrap_or(f64::INFINITY) {
            reasons.push(format!("false-positive rate {} > {}", py_str(&q["false_positive_rate"]), py_str(&need["max_false_positive_rate"])));
        }
    }
    Ok(json!({"ready": reasons.is_empty(), "reasons": reasons, "quality": q, "requirements": need}))
}

/// shadow -> enforce, only when readiness holds (or the Sovereign forces it, recorded). Returns the readiness report.
pub fn promote(conn: &Connection, subsystem: &str, reason: &str, force: bool) -> Result<Value> {
    let r = readiness(conn, subsystem, None)?;
    let ready = r["ready"].as_bool().unwrap_or(false);
    if !ready && !force {
        let reasons: Vec<String> = r["reasons"].as_array().unwrap().iter().map(py_str).collect();
        return Err(Error::Permission(format!("{subsystem} is not ready for enforcement: {}", reasons.join("; "))));
    }
    let prefix = if force && !ready { "FORCED by the Sovereign: " } else { "calibrated: " };
    set_mode(conn, subsystem, "enforce", &format!("{prefix}{reason}"))?;
    Ok(r)
}

/// Laya telemetry: aggregated DecisionPlane metrics across all subsystems.
pub fn get_laya_metrics(conn: &Connection) -> Result<Value> {
    type Row = (Option<i64>, Option<String>, Option<i64>, Option<i64>, Option<i64>, Option<String>);
    let mut st = conn.prepare("SELECT cached, source, latency_ms, queue_wait_ms, state_truncated, priority FROM ollaya_decisions")?;
    let all: Vec<Row> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<std::result::Result<_, _>>()?;
    let count = |kind: &str| -> Result<i64> { Ok(conn.query_row("SELECT COUNT(*) FROM events WHERE kind=?", [kind], |r| r.get(0))?) };
    let (timeouts, backpressures) = (count("plane.queue_timeout")?, count("plane.backpressure")?);
    let peak = lock(&GATES).iter().map(|(_, g)| g.state().peak_active).max().unwrap_or(0);

    #[derive(Default)]
    struct Acc {
        rows: i64,
        lat: Vec<i64>,
        qw: Vec<i64>,
        resp: Vec<i64>,
    }
    let (mut crit, mut bg) = (Acc::default(), Acc::default());
    let (mut live, mut qws): (Vec<i64>, Vec<i64>) = (vec![], vec![]);
    let (mut cache_hits, mut coalesced, mut truncated, mut abstentions) = (0i64, 0i64, 0i64, 0i64);
    for (cached, source, latency, qw, trunc, priority) in &all {
        let cached = cached.unwrap_or(0) != 0;
        cache_hits += cached as i64;
        coalesced += (source.as_deref() == Some("coalesced")) as i64;
        truncated += (trunc.unwrap_or(0) != 0) as i64;
        abstentions += (cached && source.as_deref() != Some("cache")) as i64;
        let acc = if priority.as_deref().filter(|p| !p.is_empty()).unwrap_or("critical") == "critical" { &mut crit } else { &mut bg };
        acc.rows += 1;
        let is_live = !cached && latency.is_some();
        if is_live {
            live.push(latency.unwrap());
            acc.lat.push(latency.unwrap());
        }
        if let Some(q) = qw {
            qws.push(*q);
            acc.qw.push(*q);
        }
        if is_live || qw.is_some() {
            acc.resp.push(latency.unwrap_or(0) + qw.unwrap_or(0));
        }
    }
    let by = |a: &Acc| json!({"request_count": a.rows, "live_calls": a.lat.len(), "latency_p50": pct(&a.lat, 0.5), "latency_p95": pct(&a.lat, 0.95),
                              "queue_wait_p50": pct(&a.qw, 0.5), "queue_wait_p95": pct(&a.qw, 0.95),
                              "response_time_p50": pct(&a.resp, 0.5), "response_time_p95": pct(&a.resp, 0.95)});
    let mut m = json!({
        "request_count": all.len(), "live_calls": live.len(), "cache_hits": cache_hits,
        "latency_p50": pct(&live, 0.5), "latency_p95": pct(&live, 0.95), "queue_wait_p50": pct(&qws, 0.5), "queue_wait_p95": pct(&qws, 0.95),
        "by_priority": {"critical": by(&crit), "background": by(&bg)},
        "in_flight_peak": peak, "timeouts": timeouts, "backpressures": backpressures, "single_flight_dedup": coalesced,
        "abstentions": abstentions, "state_truncated": truncated,
    });
    let flat = m.as_object_mut().unwrap();
    for (name, a) in [("critical", &crit), ("background", &bg)] {
        for (k, v) in [("latency", &a.lat), ("queue_wait", &a.qw), ("response_time", &a.resp)] {
            flat.insert(format!("{name}_{k}_p50"), pct(v, 0.5));
            flat.insert(format!("{name}_{k}_p95"), pct(v, 0.95));
        }
    }
    Ok(m)
}

#[cfg(test)]
mod tests;
