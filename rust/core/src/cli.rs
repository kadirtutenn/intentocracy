//! The human surface (Python `cli.py`). Mutations go through the control plane (daemon); `--offline` is explicit
//! recovery mode. Read-only commands read the authoritative SQLite state directly. Hand-rolled argparse look-alike
//! (no dependency): options anywhere, `--opt=value`, `-k 5`, choices, required positionals, exit 2 on usage errors.
use crate::config::{expanduser, realpath, Settings};
use crate::daemon::{read_token, TOKEN_HEADER};
use crate::db;
use crate::error::Error;
use crate::memory::{self, Embedder};
use crate::ollaya::OllayaClient;
use crate::orchestrator::{self, Env, Opts};
use crate::plane::PlaneClient;
use crate::router::PriorTable;
use crate::util::{py_repr, py_str};
use crate::{registry, router, taskgraph, verify};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

pub const VERSION: &str = "0.1.0";

// ---------------------------------------------------------------- errors / io

pub enum CliErr {
    /// Python `NoPlane`: exit 2.
    NoPlane(String),
    /// Python `RuntimeError` (and anything else that would be a traceback there): exit 1.
    Run(String),
    /// argparse: usage error, exit 2 (`who` = `intentocracy` or `intentocracy <sub>`).
    Usage(String, String),
}
type R<T> = std::result::Result<T, CliErr>;

impl From<Error> for CliErr {
    fn from(e: Error) -> Self {
        CliErr::Run(e.to_string())
    }
}
impl From<rusqlite::Error> for CliErr {
    fn from(e: rusqlite::Error) -> Self {
        CliErr::Run(e.to_string())
    }
}
impl From<std::io::Error> for CliErr {
    fn from(e: std::io::Error) -> Self {
        CliErr::Run(e.to_string())
    }
}

pub struct Cx<'a> {
    pub s: &'a Settings,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

macro_rules! p {
    ($cx:expr, $($t:tt)*) => {{ let _ = writeln!($cx.out, $($t)*); }};
}

// ---------------------------------------------------------------- formatting helpers (Python behaviour)

fn pad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n >= w { s.to_string() } else { format!("{s}{}", " ".repeat(w - n)) }
}
fn rpad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n >= w { s.to_string() } else { format!("{}{s}", " ".repeat(w - n)) }
}
fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn jstr(s: &str, ascii: bool, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ascii && !c.is_ascii() => {
                let mut b = [0u16; 2];
                for u in c.encode_utf16(&mut b) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn pretty_into(v: &Value, indent: usize, ascii: bool, depth: usize, out: &mut String) {
    let nl = |out: &mut String, d: usize| {
        out.push('\n');
        out.push_str(&" ".repeat(indent * d));
    };
    match v {
        Value::Array(a) if !a.is_empty() => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                pretty_into(x, indent, ascii, depth + 1, out);
            }
            nl(out, depth);
            out.push(']');
        }
        Value::Object(m) if !m.is_empty() => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                jstr(k, ascii, out);
                out.push_str(": ");
                pretty_into(x, indent, ascii, depth + 1, out);
            }
            nl(out, depth);
            out.push('}');
        }
        Value::String(s) => jstr(s, ascii, out),
        Value::Number(n) if n.as_i64().is_none() && n.as_u64().is_none() => out.push_str(&db::py_float_repr(n.as_f64().unwrap_or(f64::NAN))),
        other => out.push_str(&serde_json::to_string(other).unwrap_or_default()), // scalars and empty containers
    }
}

/// Python `json.dumps(v, indent=indent, ensure_ascii=ascii)` (key order: serde_json's sorted map).
pub fn dumps_indent(v: &Value, indent: usize, ascii: bool) -> String {
    let mut s = String::new();
    pretty_into(v, indent, ascii, 0, &mut s);
    s
}

/// Python `_print`.
fn print_obj(cx: &mut Cx, obj: &Value, as_json: bool) {
    match obj {
        Value::Object(m) if !as_json => {
            for (k, v) in m {
                let empty = match v {
                    Value::Null => true,
                    Value::String(s) => s.is_empty(),
                    Value::Array(a) => a.is_empty(),
                    Value::Object(o) => o.is_empty(),
                    _ => false,
                };
                if !empty && k != "fingerprint" {
                    p!(cx, "{}: {}", rpad(k, 12), py_repr_or_str(v));
                }
            }
        }
        _ => p!(cx, "{}", dumps_indent(obj, 2, false)),
    }
}

fn py_repr_or_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

fn warn_weak(cx: &mut Cx, checks: &[String]) {
    for c in verify::weak_checks(checks) {
        let _ = writeln!(cx.err, "warning: check cannot fail and proves nothing: {c}");
    }
}

// ---------------------------------------------------------------- control-plane client (Python daemon.Client)

pub struct Client {
    base: String,
    token: String,
}

impl Client {
    pub fn new(s: &Settings) -> Client {
        Client { base: format!("http://{}:{}", s.host, s.port), token: read_token(s).unwrap_or_default() }
    }

    fn req(&self, path: &str, body: Option<&Value>, timeout: f64) -> R<Value> {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs_f64(timeout))).http_status_as_error(false).build().into();
        let url = format!("{}{path}", self.base);
        let resp = match body {
            None => agent.get(&url).header("Content-Type", "application/json").header(TOKEN_HEADER, &self.token).call(),
            Some(b) => agent.post(&url).header("Content-Type", "application/json").header(TOKEN_HEADER, &self.token).send(b.to_string()),
        };
        let mut resp = resp.map_err(|e| CliErr::Run(e.to_string()))?;
        let code = resp.status().as_u16();
        let raw = resp.body_mut().read_to_string().map_err(|e| CliErr::Run(e.to_string()))?;
        if code >= 400 {
            let msg = serde_json::from_str::<Value>(if raw.is_empty() { "{}" } else { &raw }).ok().and_then(|v| v.get("error").map(py_str));
            return Err(CliErr::Run(msg.unwrap_or_else(|| format!("HTTP Error {code}"))));
        }
        serde_json::from_str(if raw.trim().is_empty() { "null" } else { &raw }).map_err(|e| CliErr::Run(e.to_string()))
    }

    pub fn available(&self) -> bool {
        self.req("/health", None, 1.0).map(|v| crate::security::truthy(&v["ok"])).unwrap_or(false)
    }
    pub fn get(&self, path: &str) -> R<Value> {
        self.req(path, None, 10.0)
    }
    pub fn post(&self, path: &str, body: Value, timeout: f64) -> R<Value> {
        self.req(path, Some(&body), timeout)
    }
    fn post0(&self, path: &str) -> R<Value> {
        self.post(path, json!({}), 30.0)
    }
}

/// A client, or None when the caller explicitly chose `--offline`; NoPlane when the daemon is down.
fn plane(a: &Args, cx: &Cx) -> R<Option<Client>> {
    if a.flag("offline") {
        return Ok(None);
    }
    let c = Client::new(cx.s);
    if c.available() {
        return Ok(Some(c));
    }
    Err(CliErr::NoPlane("control plane not running: start it with `intentocracy daemon run` (or `daemon install`), or pass --offline for direct recovery-mode access".into()))
}

/// Commands that have no offline mode (Python would crash on `None.post`).
fn need(c: Option<Client>) -> R<Client> {
    c.ok_or_else(|| CliErr::Run("this command needs the control plane (no --offline mode)".into()))
}

fn conn(cx: &Cx) -> R<Connection> {
    Ok(db::connect(&cx.s.db_path().to_string_lossy())?)
}

fn project_path(p: &str) -> String {
    realpath(&expanduser(p)).to_string_lossy().into_owned()
}

fn ollaya(s: &Settings) -> Arc<OllayaClient> {
    Arc::new(OllayaClient::new(&s.ollaya_url, &s.ollaya_model))
}

// ---------------------------------------------------------------- argparse look-alike

#[derive(Clone, Copy, PartialEq)]
enum T {
    S,
    I,
    F,
}
#[derive(Clone, Copy, PartialEq)]
enum K {
    Flag,
    Val(T),
    App,
    Star,
}
struct O {
    long: &'static str,
    short: &'static str,
    k: K,
    default: Option<&'static str>,
    choices: &'static [&'static str],
    req: bool,
}
fn o(long: &'static str, k: K) -> O {
    O { long, short: "", k, default: None, choices: &[], req: false }
}
fn od(long: &'static str, t: T, d: &'static str) -> O {
    O { default: Some(d), ..o(long, K::Val(t)) }
}
fn fl(long: &'static str) -> O {
    o(long, K::Flag)
}
fn vs(long: &'static str) -> O {
    o(long, K::Val(T::S))
}
fn ap(long: &'static str) -> O {
    o(long, K::App)
}
struct P {
    name: &'static str,
    choices: &'static [&'static str],
    optional: bool,
    default: Option<&'static str>,
    ty: T,
}
fn pos(name: &'static str) -> P {
    P { name, choices: &[], optional: false, default: None, ty: T::S }
}
fn pch(name: &'static str, choices: &'static [&'static str]) -> P {
    P { choices, ..pos(name) }
}
fn popt(name: &'static str) -> P {
    P { optional: true, ..pos(name) }
}
struct Sub {
    name: &'static str,
    help: &'static str,
    pos: Vec<P>,
    opts: Vec<O>,
}
fn sub(name: &'static str, help: &'static str, pos: Vec<P>, opts: Vec<O>) -> Sub {
    Sub { name, help, pos, opts }
}
/// Python `mutating(...)`: adds `--offline`.
fn mutating(name: &'static str, help: &'static str, pos: Vec<P>, mut opts: Vec<O>) -> Sub {
    opts.push(fl("offline"));
    sub(name, help, pos, opts)
}

fn specs() -> Vec<Sub> {
    let verbs = || vec![fl("approve"), fl("allow-write"), fl("read-only"), ap("verify")];
    let mut run_opts = vec![od("project", T::S, "."), fl("allow-write"), fl("read-only"), fl("approve"), ap("verify"), fl("json"), fl("frontier"), fl("decompose"),
                            vs("title"), vs("summary"), vs("re-target"), vs("re-basis"), vs("re-purpose")];
    run_opts.shrink_to_fit();
    vec![
        sub("init", "create/migrate the state database", vec![], vec![]),
        sub("backup", "online backup of the state database", vec![pos("dest")], vec![]),
        mutating("discover", "reconcile the agent registry with this machine", vec![], vec![fl("probe"), vs("only")]),
        mutating("run", "express an intent", vec![pos("intent")], run_opts),
        mutating("accept", "accept a run as the Sovereign", vec![pos("run_id")], vec![vs("reason")]),
        mutating("reject", "reject a run as the Sovereign", vec![pos("run_id")], vec![vs("reason"), od("failure-type", T::S, "MODEL")]),
        mutating("grant", "grant a blocked mission what it lacked", vec![pos("mission_id")], verbs()),
        mutating("cancel", "stop a mission or job", vec![pos("ref")], vec![]),
        mutating("pause", "pause non-critical work", vec![], vec![]),
        mutating("resume", "resume work", vec![], vec![]),
        sub("why", "why was this agent chosen", vec![pos("ref")], vec![]),
        sub("status", "", vec![], vec![od("limit", T::I, "5")]),
        sub("leaderboard", "task-specific agent standings", vec![], vec![vs("bucket"), fl("json")]),
        mutating("memory", "organizational memory", vec![pch("action", &["search", "reindex", "health"]), popt("query")], vec![O { short: "-k", ..od("k", T::I, "5") }]),
        mutating("skills", "Skill Commons", vec![pch("action", &["list", "discover", "select"]), popt("query")], vec![]),
        sub("calibration", "Ollaya predictions vs verified outcomes", vec![], vec![]),
        sub("session", "session start: constitution, discovery, health, compact project state", vec![], vec![od("project", T::S, ".")]),
        sub("patterns", "DecisionPatternRegistry: kind, mode and measured telemetry per Ollaya pattern", vec![], vec![vs("family"), fl("json")]),
        sub("ledger", "cost per accepted outcome, reconciled with the underlying runs", vec![], vec![vs("since"), fl("json"), fl("table")]),
        sub("ctxecon", "context economics: cache hit, calls, latency, waste per accepted outcome", vec![], vec![vs("since"), fl("baseline"), fl("diagnose")]),
        sub("champions", "champion / challenger per task bucket", vec![], vec![]),
        sub("priors", "external benchmark priors (refreshed daily by the daemon)", vec![P { optional: true, default: Some("show"), ..pch("action", &["show", "refresh"]) }], vec![]),
        sub("workflows", "compiled workflow cache", vec![], vec![]),
        sub("laya", "Laya telemetry: request count, latency, cache, queue", vec![], vec![fl("json")]),
        mutating("permit", "grant a privileged capability (scoped, expiring)", vec![pos("subject"), pos("capability")], vec![od("scope", T::S, "*"), od("ttl-hours", T::F, "24")]),
        mutating("revoke", "revoke a grant", vec![pos("permission_id")], vec![]),
        sub("audit", "who acted, under which mandate, with which permissions", vec![pos("run_id")], vec![]),
        mutating("agent", "agent lanes", vec![pos("agent_id")], vec![O { choices: &["on", "off"], req: true, ..vs("unfiltered") }]),
        mutating("replay", "shadow / coverage replays (evidence only, never applied)", vec![], vec![od("enqueue", T::I, "0"), od("run", T::I, "0")]),
        mutating("night", "Night Ministry: bounded background evaluation", vec![pch("action", &["status", "tick", "enable", "disable"])], vec![]),
        mutating("improvements", "self-improvement ledger (tunings and proposals)", vec![], vec![vs("rollback"), vs("approve"), vs("reject")]),
        sub("graph", "development task graph: next / show / mark / add / step",
            vec![P { optional: true, default: Some("summary"), ..pch("action", &["summary", "next", "show", "mark", "step", "add"]) }, popt("key"), popt("state")],
            vec![vs("blocker"), vs("by"), od("project", T::S, "."), fl("offline"), O { short: "-n", ..od("n", T::I, "5") }, vs("desc"), ap("deps"), ap("acceptance"), ap("verify"),
                 od("value", T::I, "5"), od("risk", T::S, "low"), od("scope", T::S, "M"), od("executor-class", T::S, "any"), fl("json")]),
        mutating("system", "system router: open problems / scan / fix KEY [--agent ID | --router]",
                 vec![P { optional: true, default: Some("list"), ..pch("action", &["list", "scan", "fix"]) }, popt("key")],
                 vec![vs("agent"), fl("router"), od("project", T::S, "."), fl("json")]),
        mutating("router", "routing policy: `router policy show|set`", vec![pch("kind", &["policy"]), pch("action", &["show", "set"])],
                 vec![ap("pin"), ap("unpin"), o("exclude", K::Star), o("exploration-rate", K::Val(T::F)), o("cost-weight", K::Val(T::F))]),
        mutating("plane", "control plane: `plane concurrency show|set N` (parallel missions, 1..10)",
                 vec![pch("kind", &["concurrency"]), pch("action", &["show", "set"]), P { ty: T::I, ..popt("n") }], vec![]),
        sub("titles", "human titles for intents", vec![pch("action", &["backfill"])], vec![od("limit", T::I, "20"), fl("heuristic-only")]),
        sub("daemon", "the persistent control plane", vec![pch("action", &["run", "install", "uninstall"])], vec![]),
    ]
}

#[derive(Default)]
pub struct Args {
    pub cmd: String,
    flags: HashSet<String>,
    vals: HashMap<String, Vec<String>>,
}

impl Args {
    pub fn flag(&self, k: &str) -> bool {
        self.flags.contains(k)
    }
    fn s(&self, k: &str) -> Option<String> {
        self.vals.get(k).and_then(|v| v.last().cloned())
    }
    fn list(&self, k: &str) -> Vec<String> {
        self.vals.get(k).cloned().unwrap_or_default()
    }
    fn has(&self, k: &str) -> bool {
        self.vals.contains_key(k)
    }
    fn i(&self, k: &str) -> i64 {
        self.s(k).and_then(|v| v.parse().ok()).unwrap_or(0)
    }
    fn f(&self, k: &str) -> Option<f64> {
        self.s(k).and_then(|v| v.parse().ok())
    }
    fn req(&self, k: &str) -> String {
        self.s(k).unwrap_or_default()
    }
    /// For tests: set a flag as if it had been passed.
    pub fn with_flag(mut self, k: &str) -> Self {
        self.flags.insert(k.into());
        self
    }
}

fn is_number(t: &str) -> bool {
    t.parse::<f64>().is_ok()
}
fn looks_like_option(t: &str) -> bool {
    t.starts_with('-') && t.len() > 1 && !is_number(t)
}

/// A usage error; `parse` fills in who raised it.
fn usage(msg: String) -> CliErr {
    CliErr::Usage(String::new(), msg)
}

fn check_type(name: &str, t: T, v: &str) -> R<()> {
    let ok = match t {
        T::S => true,
        T::I => v.parse::<i64>().is_ok(),
        T::F => v.parse::<f64>().is_ok(),
    };
    if ok { Ok(()) } else { Err(usage(format!("argument {name}: invalid {} value: {}", if t == T::I { "int" } else { "float" }, crate::util::py_repr_str(v)))) }
}

fn choose(name: &str, choices: &[&str], v: &str) -> R<()> {
    if choices.is_empty() || choices.contains(&v) {
        return Ok(());
    }
    let list = choices.iter().map(|c| crate::util::py_repr_str(c)).collect::<Vec<_>>().join(", ");
    Err(usage(format!("argument {name}: invalid choice: {} (choose from {list})", crate::util::py_repr_str(v))))
}

fn parse_sub(sp: &Sub, argv: &[String]) -> R<Args> {
    let mut a = Args { cmd: sp.name.into(), ..Default::default() };
    let (mut i, mut npos, mut only_pos) = (0, 0, false);
    let mut extra: Vec<String> = vec![];
    while i < argv.len() {
        let t = &argv[i];
        i += 1;
        if !only_pos && t == "--" {
            only_pos = true;
            continue;
        }
        if !only_pos && (t == "-h" || t == "--help") {
            return Err(usage(format!("help:{}", sub_help(sp))));
        }
        if !only_pos && looks_like_option(t) {
            let (name, inline) = match t.split_once('=') {
                Some((n, v)) if t.starts_with("--") => (n.to_string(), Some(v.to_string())),
                _ => (t.clone(), None),
            };
            let opt = sp.opts.iter().find(|o| format!("--{}", o.long) == name || (!o.short.is_empty() && o.short == name))
                .or_else(|| { // argparse accepts unique prefixes of long options
                    let m: Vec<&O> = sp.opts.iter().filter(|o| name.starts_with("--") && format!("--{}", o.long).starts_with(&name)).collect();
                    if m.len() == 1 { Some(m[0]) } else { None }
                });
            let Some(opt) = opt else { extra.push(t.clone()); continue };
            let key = opt.long.to_string();
            match opt.k {
                K::Flag => {
                    a.flags.insert(key);
                }
                K::Val(ty) => {
                    let v = match inline.or_else(|| { let v = argv.get(i).cloned(); if v.is_some() { i += 1; } v }) {
                        Some(v) => v,
                        None => return Err(usage(format!("argument --{}: expected one argument", opt.long))),
                    };
                    check_type(&format!("--{}", opt.long), ty, &v)?;
                    choose(&format!("--{}", opt.long), opt.choices, &v)?;
                    a.vals.insert(key, vec![v]);
                }
                K::App => {
                    let v = match inline.or_else(|| { let v = argv.get(i).cloned(); if v.is_some() { i += 1; } v }) {
                        Some(v) => v,
                        None => return Err(usage(format!("argument --{}: expected one argument", opt.long))),
                    };
                    a.vals.entry(key).or_default().push(v);
                }
                K::Star => {
                    let mut vs = vec![];
                    while i < argv.len() && !looks_like_option(&argv[i]) {
                        vs.push(argv[i].clone());
                        i += 1;
                    }
                    a.vals.insert(key, vs);
                }
            }
            continue;
        }
        match sp.pos.get(npos) {
            Some(pp) => {
                choose(pp.name, pp.choices, t)?;
                check_type(pp.name, pp.ty, t)?;
                a.vals.insert(pp.name.into(), vec![t.clone()]);
                npos += 1;
            }
            None => extra.push(t.clone()),
        }
    }
    let missing: Vec<&str> = sp.pos.iter().skip(npos).filter(|p| !p.optional).map(|p| p.name).chain(sp.opts.iter().filter(|o| o.req && !a.has(o.long)).map(|o| o.long)).collect();
    if !missing.is_empty() {
        return Err(usage(format!("the following arguments are required: {}", missing.iter().map(|m| if sp.opts.iter().any(|o| o.long == *m) { format!("--{m}") } else { m.to_string() }).collect::<Vec<_>>().join(", "))));
    }
    if !extra.is_empty() {
        return Err(usage(format!("unrecognized arguments: {}", extra.join(" "))));
    }
    for pp in &sp.pos {
        if let (false, Some(d)) = (a.has(pp.name), pp.default) {
            a.vals.insert(pp.name.into(), vec![d.into()]);
        }
    }
    for op in &sp.opts {
        if let (false, Some(d)) = (a.has(op.long), op.default) {
            a.vals.insert(op.long.into(), vec![d.into()]);
        }
    }
    Ok(a)
}

fn sub_help(sp: &Sub) -> String {
    let mut s = format!("usage: intentocracy {}", sp.name);
    for p in &sp.pos {
        s += &if p.optional { format!(" [{}]", p.name) } else { format!(" {}", p.name) };
    }
    for o in &sp.opts {
        s += &match o.k {
            K::Flag => format!(" [--{}]", o.long),
            _ => format!(" [--{} X]", o.long),
        };
    }
    format!("{s}\n\n{}", sp.help)
}

fn top_help(specs: &[Sub]) -> String {
    let mut s = String::from("usage: intentocracy [-h] [--version] {");
    s += &specs.iter().map(|x| x.name).collect::<Vec<_>>().join(",");
    s += "} ...\n\nHuman intent governs; agents receive mandates.\n\ncommands:\n";
    for x in specs {
        s += &format!("  {}  {}\n", pad(x.name, 14), x.help);
    }
    s
}

/// `Ok(None)` = print help / version already handled by the caller (text in the Err variant "help:" or "version").
pub fn parse(argv: &[String]) -> R<Option<Args>> {
    let all = specs();
    let Some(first) = argv.first() else { return Ok(None) };
    match first.as_str() {
        "-h" | "--help" => return Err(CliErr::Usage("intentocracy".into(), format!("help:{}", top_help(&all)))),
        "--version" => return Err(CliErr::Usage("intentocracy".into(), format!("version:intentocracy {VERSION}"))),
        _ => {}
    }
    let Some(sp) = all.iter().find(|s| s.name == first) else {
        let list = all.iter().map(|s| crate::util::py_repr_str(s.name)).collect::<Vec<_>>().join(", ");
        return Err(CliErr::Usage("intentocracy".into(), format!("argument cmd: invalid choice: {} (choose from {list})", crate::util::py_repr_str(first))));
    };
    parse_sub(sp, &argv[1..]).map(Some).map_err(|e| match e {
        CliErr::Usage(_, m) => CliErr::Usage(format!("intentocracy {}", sp.name), m),
        e => e,
    })
}

// ---------------------------------------------------------------- commands

fn print_agents(cx: &mut Cx, rows: &[Value]) {
    for r in rows {
        let probe = &r["metadata"]["probe"];
        let flag = if crate::security::truthy(&r["healthy"]) { "ok " } else { "-- " };
        let note = if !crate::security::truthy(probe) {
            String::new()
        } else if crate::security::truthy(&probe["ok"]) {
            " probe ok".into()
        } else {
            format!(" probe failed: {}", cut(&py_str(&probe["error"]), 90))
        };
        let enforces: Vec<String> = r["enforces"].as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
        let version = if crate::security::truthy(&r["version"]) { py_str(&r["version"]) } else { String::new() };
        p!(cx, "{flag}{} {} enforces={}{note}", pad(&py_str(&r["agent_id"]), 42), pad(&version, 26), if enforces.is_empty() { "none".into() } else { enforces.join(",") });
    }
}

fn cmd_discover(a: &Args, cx: &mut Cx) -> R<i32> {
    let only = a.s("only");
    if let Some(c) = plane(a, cx)? {
        let agents = match &only {
            Some(o) => Some(c.get("/agents")?.as_array().cloned().unwrap_or_default().iter().filter_map(|x| x["agent_id"].as_str().filter(|id| id.contains(o.as_str())).map(str::to_string)).collect::<Vec<_>>()),
            None => None,
        };
        let rows = c.post("/discover", json!({"probe": a.flag("probe"), "agents": agents}), 900.0)?;
        print_agents(cx, rows.as_array().map_or(&[][..], |v| v.as_slice()));
        return Ok(0);
    }
    let conn = conn(cx)?;
    let mut rows = registry::Ctx::with_system(|ctx| registry::discover(&conn, ctx))?;
    if a.flag("probe") {
        let ids: Vec<String> = rows.iter().map(|r| py_str(&r["agent_id"])).filter(|id| only.as_ref().is_none_or(|o| id.contains(o.as_str()))).collect();
        orchestrator::probe(&conn, Some(&ids), None, 240, 4)?;
        rows = registry::all_agents(&conn)?;
    }
    print_agents(cx, &rows);
    Ok(0)
}

fn load_pt(s: &Settings) -> PriorTable {
    PriorTable::load(&s.home)
}

fn cmd_run(a: &Args, cx: &mut Cx) -> R<i32> {
    let verify_cmds = a.list("verify");
    warn_weak(cx, &verify_cmds);
    let project = project_path(&a.req("project"));
    let intent = a.req("intent");
    let body = json!({"text": intent, "project": project, "allow_write": a.flag("allow-write"), "read_only": a.flag("read-only"), "approve": a.flag("approve"),
                      "verify": verify_cmds, "re_target": a.s("re-target"), "re_basis": a.s("re-basis"), "re_purpose": a.s("re-purpose"),
                      "frontier": a.flag("frontier"), "decompose": a.flag("decompose"), "title": a.s("title"), "summary": a.s("summary")});
    let out = if let Some(c) = plane(a, cx)? {
        let mut b = body;
        b["wait"] = json!(true);
        c.post("/intents", b, (cx.s.run_timeout_s + 600) as f64)?
    } else {
        let conn = conn(cx)?;
        if registry::all_agents(&conn)?.is_empty() {
            registry::Ctx::with_system(|ctx| registry::discover(&conn, ctx))?;
        }
        let pt = load_pt(cx.s);
        let emb = memory::embedder_from(cx.s);
        let vault = crate::vault::root(Some(&conn))?;
        let mut env = Env::new(cx.s, &pt);
        env.ollaya = Some(ollaya(cx.s) as Arc<dyn PlaneClient>);
        env.embedder = emb.as_ref().map(|e| e as &dyn Embedder);
        env.vault_root = vault.as_deref();
        let opts = Opts { allow_write: a.flag("allow-write"), read_only: a.flag("read-only"), approve: a.flag("approve"), verify_cmds: a.list("verify"),
                          re_target: a.s("re-target"), re_basis: a.s("re-basis"), re_purpose: a.s("re-purpose"), frontier: a.flag("frontier"),
                          decompose: a.flag("decompose"), title: a.s("title"), summary: a.s("summary"), ..Default::default() };
        orchestrator::run_intent(&conn, &env, &intent, Some(&project), &opts)?.to_value()
    };
    print_obj(cx, &out, a.flag("json"));
    Ok(if matches!(out["state"].as_str(), Some("ARCHIVED" | "VERIFYING")) { 0 } else { 1 })
}

fn cmd_verdict(a: &Args, cx: &mut Cx) -> R<i32> {
    let accepted = a.cmd == "accept";
    let ft = a.s("failure-type").unwrap_or_else(|| "MODEL".into());
    let run_id = a.req("run_id");
    let reason = a.s("reason").unwrap_or_default();
    let state = if let Some(c) = plane(a, cx)? {
        py_str(&c.post(&format!("/runs/{run_id}/verdict"), json!({"accepted": accepted, "reason": reason, "failure_type": ft}), 30.0)?["mission_state"])
    } else {
        let conn = conn(cx)?;
        let emb = memory::embedder_from(cx.s);
        orchestrator::human_verdict(&conn, &load_pt(cx.s), &run_id, accepted, &reason, &ft, emb.as_ref().map(|e| e as &dyn Embedder))?
    };
    p!(cx, "{run_id}: {}ed; mission {state}", a.cmd);
    Ok(0)
}

fn cmd_grant(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    let mid = a.req("mission_id");
    let out = c.post(&format!("/missions/{mid}/grant"), json!({"approve": a.flag("approve"), "allow_write": a.flag("allow-write"), "read_only": a.flag("read-only"), "verify": a.list("verify")}), 30.0)?;
    p!(cx, "{mid}: superseded; new job {}", py_str(&out["job_id"]));
    Ok(0)
}

fn cmd_cancel(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    let r = a.req("ref");
    let path = if r.starts_with("job_") { format!("/jobs/{r}/cancel") } else { format!("/missions/{r}/cancel") };
    let v = c.post0(&path)?;
    p!(cx, "{}", py_repr(&v));
    Ok(0)
}

fn cmd_pause(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    let v = c.post0(&format!("/{}", a.cmd))?;
    p!(cx, "{}", py_repr(&v));
    Ok(0)
}

fn cmd_why(a: &Args, cx: &mut Cx) -> R<i32> {
    let t = orchestrator::explain(&conn(cx)?, &a.req("ref"))?;
    p!(cx, "{t}");
    Ok(0)
}

fn sql_str(v: &Value) -> String {
    py_str(v)
}

fn cmd_status(a: &Args, cx: &mut Cx) -> R<i32> {
    let conn = conn(cx)?;
    let c = Client::new(cx.s);
    let o = ollaya(cx.s);
    let agents = registry::all_agents(&conn)?;
    let plane = if c.available() { Some(c.get("/health")?) } else { None };
    let running = match &plane {
        Some(h) => format!("running (queue {}, paused {}, active {})", py_str(&h["queue"]), py_str(&h["paused"]), py_str(&h["active_job"])),
        None => "not running".into(),
    };
    p!(cx, "plane      {running}");
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    p!(cx, "state      {} (schema v{v})", cx.s.db_path().display());
    p!(cx, "ollaya     {} {}", if o.health() { "healthy" } else { "UNAVAILABLE (deterministic fallback)" }, cx.s.ollaya_url);
    let healthy = agents.iter().filter(|x| crate::security::truthy(&x["healthy"])).count();
    p!(cx, "agents     {healthy} healthy / {} known", agents.len());
    for r in crate::util::query_maps(&conn, "SELECT state, count(*) n FROM missions GROUP BY state", [])? {
        p!(cx, "missions   {}: {}", sql_str(&r["state"]), sql_str(&r["n"]));
    }
    for r in crate::util::query_maps(&conn, "SELECT r.run_id, r.agent_id, r.status, r.accepted, t.bucket FROM runs r JOIN tasks t ON t.task_id=r.task_id ORDER BY r.started_at DESC LIMIT ?", [a.i("limit")])? {
        p!(cx, "run        {} {} {} {} accepted={}", sql_str(&r["run_id"]), pad(&sql_str(&r["bucket"]), 16), pad(&sql_str(&r["agent_id"]), 40), sql_str(&r["status"]), sql_str(&r["accepted"]));
    }
    Ok(0)
}

fn cmd_leaderboard(a: &Args, cx: &mut Cx) -> R<i32> {
    let rows = router::leaderboard(&conn(cx)?, &load_pt(cx.s), a.s("bucket").as_deref())?;
    if a.flag("json") {
        p!(cx, "{}", dumps_indent(&Value::Array(rows), 2, true));
        return Ok(0);
    }
    for r in &rows {
        let f = |k: &str, w: usize| pad(&py_str(&r[k]), w);
        p!(cx, "{} {} p={} n={} runs={} accepted={} wall={}s tokens={}", f("bucket", 16), f("agent_id", 42), f("p_accept", 6), f("verified_samples", 3), f("runs", 3), f("accepted", 3),
           py_str(&r["mean_wall_s"]), py_str(&r["mean_tokens"]));
    }
    Ok(0)
}

fn cmd_memory(a: &Args, cx: &mut Cx) -> R<i32> {
    let action = a.req("action");
    let emb = memory::embedder_from(cx.s);
    let embr = emb.as_ref().map(|e| e as &dyn Embedder);
    if action == "reindex" {
        let v = match plane(a, cx)? {
            Some(c) => c.post("/memory/reindex", json!({}), 900.0)?,
            None => {
                let e = embr.ok_or_else(|| CliErr::Run("no embedding provider configured".into()))?;
                json!({"reindexed": memory::reindex(&conn(cx)?, e, 64)?})
            }
        };
        p!(cx, "{}", py_repr(&v));
        return Ok(0);
    }
    let conn = conn(cx)?;
    if action == "health" {
        let h = memory::health(&conn, embr)?;
        print_obj(cx, &h, false);
        return Ok(0);
    }
    let hits = memory::search(&conn, &a.s("query").unwrap_or_default(), &memory::SearchOpts { embedder: embr, k: a.i("k").max(0) as usize, ..Default::default() })?;
    for h in &hits.items {
        let sources: Vec<String> = h["sources"].as_array().map(|x| x.iter().map(py_str).collect()).unwrap_or_default();
        p!(cx, "{:.4} [{}] ({}) {}", h["score"].as_f64().unwrap_or(0.0), py_str(&h["entity_type"]), sources.join("+"), cut(&py_str(&h["text"]), 160));
    }
    for d in &hits.degraded {
        p!(cx, "degraded: {d}");
    }
    Ok(0)
}

fn cmd_skills(a: &Args, cx: &mut Cx) -> R<i32> {
    let conn = conn(cx)?;
    let emb = memory::embedder_from(cx.s);
    let embr = emb.as_ref().map(|e| e as &dyn Embedder);
    match a.req("action").as_str() {
        "discover" => {
            if !a.flag("offline") && plane(a, cx)?.is_some() {
                p!(cx, "the control plane re-indexes skills on start and every 15 minutes; use --offline to force now");
                return Ok(0);
            }
            let vroot = crate::vault::root(Some(&conn))?;
            let found = crate::vault::discover(&conn, &crate::config::home_dir(), vroot.as_deref(), embr)?;
            let tools = crate::skills::discover_tools(&conn, &crate::config::home_dir())?;
            p!(cx, "{} tools: {tools}", py_repr(&found));
        }
        "select" => {
            let cands = crate::skills::select_skills(&conn, &a.s("query").unwrap_or_default(), embr, Some(ollaya(cx.s) as Arc<dyn PlaneClient>), 2, 8, None)?;
            for c in cands {
                p!(cx, "{} relevance={} lift={} {}", pad(&py_str(&c["name"]), 32), py_str(&c["relevance"]), py_str(&c["skill_lift"]), py_str(&c["path"]));
            }
        }
        _ => {
            let (n, healthy): (i64, Option<i64>) = conn.query_row("SELECT count(*), sum(healthy) FROM skills", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            p!(cx, "skills: {} healthy / {n} indexed", healthy.unwrap_or(0));
            for r in crate::util::query_maps(&conn, "SELECT source, count(*) n FROM skills WHERE healthy=1 GROUP BY source", [])? {
                p!(cx, "  {} {}", pad(&py_str(&r["source"]), 16), py_str(&r["n"]));
            }
        }
    }
    Ok(0)
}

fn cmd_calibration(_a: &Args, cx: &mut Cx) -> R<i32> {
    for c in crate::classify::calibration(&conn(cx)?)? {
        p!(cx, "{} {} n={} accuracy={} bands={}", pad(&py_str(&c["contract"]), 16), pad(&py_str(&c["question"]), 10), pad(&py_str(&c["n"]), 4), py_str(&c["accuracy"]), py_repr(&c["bands"]));
    }
    Ok(0)
}

const LEDGER_COLUMNS: [&str; 6] = ["bucket", "outcomes", "accepted", "tokens_per_accepted", "work_tokens_per_accepted", "token_coverage"];

/// Pure: one aligned row per bucket (None shown as '-'), then 'reconcile: ok' or 'reconcile: FAILED <checks>'.
pub fn format_ledger_table(summary_rows: &[Value], reconcile: &Value) -> String {
    let mut cells: Vec<Vec<String>> = vec![LEDGER_COLUMNS.iter().map(|s| s.to_string()).collect()];
    for row in summary_rows {
        cells.push(LEDGER_COLUMNS.iter().map(|k| if row[*k].is_null() { "-".into() } else { py_str(&row[*k]) }).collect());
    }
    let widths: Vec<usize> = (0..LEDGER_COLUMNS.len()).map(|i| cells.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    let mut lines: Vec<String> = cells.iter().map(|r| {
        let line = r.iter().enumerate().map(|(i, v)| if i == 0 { pad(v, widths[i]) } else { rpad(v, widths[i]) }).collect::<Vec<_>>().join("  ");
        line.trim_end().to_string()
    }).collect();
    let failed: Vec<&str> = reconcile["checks"].as_object().map(|m| m.iter().filter(|(_, v)| !crate::security::truthy(v)).map(|(k, _)| k.as_str()).collect()).unwrap_or_default();
    if crate::security::truthy(&reconcile["ok"]) && failed.is_empty() {
        lines.push("reconcile: ok".into());
    } else if !failed.is_empty() {
        lines.push(format!("reconcile: FAILED {}", failed.join(" ")));
    } else {
        lines.push("reconcile: FAILED".into());
    }
    lines.join("\n")
}

fn cmd_ledger(a: &Args, cx: &mut Cx) -> R<i32> {
    use crate::metrics;
    let conn = conn(cx)?;
    let since = a.s("since");
    let since = since.as_deref();
    let r = metrics::reconcile(&conn, since)?;
    let by_bucket = metrics::summary(&conn, "bucket", since)?;
    let obj = json!({"reconcile": r, "by_bucket": by_bucket, "by_agent_outcomes": metrics::summary(&conn, "agent", since)?,
                     "by_agent_attempts": metrics::attempts_by_agent(&conn, since)?, "verification_economy": metrics::verification_economy(&conn, since)?});
    if a.flag("table") {
        p!(cx, "{}", format_ledger_table(&by_bucket, &r));
    } else if a.flag("json") {
        print_obj(cx, &obj, true);
    } else {
        p!(cx, "{}", dumps_indent(&obj, 1, true));
    }
    Ok(if crate::security::truthy(&r["ok"]) { 0 } else { 1 })
}

fn cmd_ctxecon(a: &Args, cx: &mut Cx) -> R<i32> {
    use crate::ctxecon;
    let conn = conn(cx)?;
    let since = a.s("since");
    let since = since.as_deref();
    let mut out = ctxecon::report(&conn, since)?;
    if a.flag("baseline") {
        out = ctxecon::baseline(&conn, since)?;
    }
    if a.flag("diagnose") {
        out["diagnostics"] = json!(ctxecon::diagnose(&conn, since, &["mimo", "space-bunny", "longcat", "big-pickle"], 30)?);
    }
    p!(cx, "{}", dumps_indent(&out, 1, true));
    Ok(0)
}

fn cmd_patterns(a: &Args, cx: &mut Cx) -> R<i32> {
    let conn = conn(cx)?;
    crate::patterns::sync(&conn, None)?;
    let fam = a.s("family");
    let rows: Vec<Value> = crate::patterns::report(&conn, None)?.into_iter().filter(|r| fam.as_ref().is_none_or(|f| r["family"].as_str() == Some(f.as_str()))).collect();
    if a.flag("json") {
        p!(cx, "{}", db::dumps(&Value::Array(rows)));
        return Ok(0);
    }
    for r in &rows {
        let t = &r["telemetry"];
        p!(cx, "{} {} {} {} {} calls={} cache={} p50={} outcomes={}", pad(&py_str(&r["id"]), 30), pad(&py_str(&r["family"]), 12), pad(&py_str(&r["kind"]), 10), pad(&py_str(&r["status"]), 12),
           pad(&py_str(&r["mode"]), 8), pad(&py_str(&t["live_calls"]), 4), pad(&py_str(&t["cache_hits"]), 4), py_str(&t["p50_ms"]), py_str(&t["verified_outcomes"]));
    }
    Ok(0)
}

fn cmd_champions(_a: &Args, cx: &mut Cx) -> R<i32> {
    for r in crate::champions::table(&conn(cx)?, &load_pt(cx.s))? {
        p!(cx, "{} {} {} n={} p={} lower={}", pad(&py_str(&r["bucket"]), 16), pad(&py_str(&r["role"]), 10), pad(&py_str(&r["agent_id"]), 42), pad(&py_str(&r["verified_samples"]), 3),
           pad(&py_str(&r["p_accept"]), 6), py_str(&r["lower_bound"]));
    }
    Ok(0)
}

fn cmd_priors(a: &Args, cx: &mut Cx) -> R<i32> {
    if a.req("action") == "refresh" {
        let ids: Vec<String> = registry::all_agents(&conn(cx)?)?.iter().map(|x| py_str(&x["agent_id"])).collect();
        let start = std::time::Instant::now();
        let v = crate::priors::refresh(&cx.s.home, &crate::priors::fetch, &|| start.elapsed().as_secs_f64(), &ids, Some(&crate::priors::fetch_list))?;
        p!(cx, "{}", dumps_indent(&v, 2, true));
    } else {
        let v = crate::priors::view(&cx.s.home, &[]);
        for m in v["models"].as_array().map_or(&[][..], |v| v.as_slice()) {
            p!(cx, "{} {} ii={} tb40={} speed={} fetched={}", pad(&py_str(&m["alias"]), 26), pad(&py_str(&m["slug"]), 24), py_str(&m["intelligence_index"]), py_str(&m["terminal_bench_40"]),
               py_str(&m["output_speed"]), py_str(&m["fetched_at"]));
        }
    }
    Ok(0)
}

fn cmd_router(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    let cur = c.get("/router/overview")?["policy"].clone();
    if a.req("action") == "set" {
        let mut body = Map::new();
        let (pin, unpin) = (a.list("pin"), a.list("unpin"));
        if !pin.is_empty() || !unpin.is_empty() {
            let mut pins = cur["pinned"].as_object().cloned().unwrap_or_default();
            for x in &pin {
                let (k, v) = x.split_once('=').ok_or_else(|| CliErr::Run(format!("not enough values to unpack: {x}")))?;
                pins.insert(k.into(), json!(v));
            }
            pins.retain(|k, _| !unpin.contains(k));
            body.insert("pinned".into(), Value::Object(pins));
        }
        if a.has("exclude") {
            body.insert("excluded_agents".into(), json!(a.list("exclude").into_iter().filter(|x| x != "none").collect::<Vec<_>>()));
        }
        for (flag, key) in [("exploration-rate", "exploration_rate"), ("cost-weight", "cost_weight")] {
            if let Some(v) = a.f(flag) {
                body.insert(key.into(), if v < 0.0 { Value::Null } else { json!(v) });
            }
        }
        let out = c.post("/router/policy", Value::Object(body), 30.0)?;
        print_obj(cx, &out, true);
    } else {
        print_obj(cx, &json!({"policy": cur}), true);
    }
    Ok(0)
}

fn cmd_plane(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    if a.req("action") == "set" {
        if !a.has("n") {
            return Err(CliErr::Run("usage: intentocracy plane concurrency set N  (1..10)".into()));
        }
        let v = c.post("/plane/concurrency", json!({"max_concurrent": a.i("n")}), 30.0)?;
        print_obj(cx, &v, true);
    } else {
        let v = c.get("/plane/concurrency")?;
        print_obj(cx, &v, true);
    }
    Ok(0)
}

fn cmd_titles(a: &Args, cx: &mut Cx) -> R<i32> {
    let v = crate::titles::backfill(&conn(cx)?, a.i("limit"), a.flag("heuristic-only"))?;
    p!(cx, "{}", dumps_indent(&v, 2, true));
    Ok(0)
}

fn cmd_replay(a: &Args, cx: &mut Cx) -> R<i32> {
    let (enq, run) = (a.i("enqueue"), a.i("run"));
    if let Some(c) = plane(a, cx)? {
        if enq != 0 {
            let v = c.post("/replay/enqueue", json!({"limit": enq}), 30.0)?;
            p!(cx, "{}", py_repr(&v));
        }
        if run != 0 {
            let v = c.post("/replay/run", json!({"limit": run}), (cx.s.run_timeout_s * run + 60) as f64)?;
            for r in v.as_array().map_or(&[][..], |v| v.as_slice()) {
                p!(cx, "{}", py_repr(r));
            }
        }
        return Ok(0);
    }
    let conn = conn(cx)?;
    let pt = load_pt(cx.s);
    if enq != 0 {
        let ids = crate::champions::enqueue_coverage_replays(&conn, &pt, enq.max(0) as usize)?;
        p!(cx, "{{'queued': {}}}", py_repr(&json!(ids)));
    }
    let ids: Vec<String> = crate::util::query_maps(&conn, "SELECT replay_id FROM night_replay_queue WHERE status='queued' LIMIT ?", [run])?.iter().map(|r| py_str(&r["replay_id"])).collect();
    for id in ids {
        let v = orchestrator::execute_replay(&conn, cx.s, &pt, &id, None)?;
        p!(cx, "{}", py_repr(&v));
    }
    Ok(0)
}

fn cmd_workflows(_a: &Args, cx: &mut Cx) -> R<i32> {
    let rows = crate::util::query_maps(&conn(cx)?, "SELECT signature, exemplar, agent_id, hits, successes, failures, invalid_reason FROM workflow_cache ORDER BY last_used DESC LIMIT 30", [])?;
    for r in rows {
        let state = if crate::security::truthy(&r["invalid_reason"]) { format!("INVALID ({})", py_str(&r["invalid_reason"])) } else { "valid".into() };
        p!(cx, "{} {} hits={} ok={} fail={} {state} :: {}", cut(&py_str(&r["signature"]), 10), pad(&py_str(&r["agent_id"]), 36), py_str(&r["hits"]), py_str(&r["successes"]), py_str(&r["failures"]),
           cut(&py_str(&r["exemplar"]), 60));
    }
    Ok(0)
}

fn cmd_permit(a: &Args, cx: &mut Cx) -> R<i32> {
    let (subject, cap, scope) = (a.req("subject"), a.req("capability"), a.req("scope"));
    let ttl = a.f("ttl-hours").filter(|t| *t != 0.0);
    let pid = match plane(a, cx)? {
        Some(c) => py_str(&c.post("/permissions/grant", json!({"subject": subject, "capability": cap, "scope": scope, "ttl_hours": ttl}), 30.0)?["permission_id"]),
        None => crate::security::grant(&conn(cx)?, &subject, &cap, &scope, ttl, "sovereign")?,
    };
    p!(cx, "granted {cap} to {subject} on {scope}: {pid}");
    Ok(0)
}

fn cmd_revoke(a: &Args, cx: &mut Cx) -> R<i32> {
    let id = a.req("permission_id");
    match plane(a, cx)? {
        Some(c) => {
            c.post0(&format!("/permissions/{id}/revoke"))?;
        }
        None => crate::security::revoke(&conn(cx)?, &id)?,
    }
    p!(cx, "revoked {id}");
    Ok(0)
}

fn cmd_audit(a: &Args, cx: &mut Cx) -> R<i32> {
    let v = crate::security::audit(&conn(cx)?, &a.req("run_id"))?;
    print_obj(cx, &v, true);
    Ok(0)
}

fn cmd_agent(a: &Args, cx: &mut Cx) -> R<i32> {
    let on = a.req("unfiltered") == "on";
    let id = a.req("agent_id");
    let v = match plane(a, cx)? {
        Some(c) => c.post(&format!("/agents/{id}/unfiltered"), json!({"on": on}), 30.0)?,
        None => {
            let conn = conn(cx)?;
            conn.execute("UPDATE agents SET unfiltered=? WHERE agent_id=?", rusqlite::params![on as i64, id])?;
            db::record_event(&conn, "security.unfiltered", Some(&json!({"agent_id": id, "on": on})), &Default::default(), true)?;
            json!({"agent_id": id, "unfiltered": on})
        }
    };
    p!(cx, "{}", py_repr(&v));
    Ok(0)
}

fn cmd_night(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    let action = a.req("action");
    let v = if action == "status" { c.get("/night")? } else { c.post(&format!("/night/{action}"), json!({}), (cx.s.run_timeout_s + 60) as f64)? };
    print_obj(cx, &v, true);
    Ok(0)
}

fn cmd_improvements(a: &Args, cx: &mut Cx) -> R<i32> {
    let c = need(plane(a, cx)?)?;
    for verb in ["rollback", "approve", "reject"] {
        if let Some(id) = a.s(verb).filter(|s| !s.is_empty()) {
            let v = c.post0(&format!("/improvements/{id}/{verb}"))?;
            p!(cx, "{}", py_repr(&v));
            return Ok(0);
        }
    }
    for r in c.get("/improvements")?.as_array().map_or(&[][..], |v| v.as_slice()) {
        p!(cx, "{} {} {} {} {} -> {} baseline={} observed={} :: {}", py_str(&r["improvement_id"]), pad(&py_str(&r["kind"]), 8), pad(&py_str(&r["status"]), 11), pad(&py_str(&r["key"]), 40),
           py_str(&r["old_value"]), py_str(&r["new_value"]), py_str(&r["baseline"]), py_str(&r["observed"]), cut(&py_str(&r["rationale"]), 80));
    }
    Ok(0)
}

fn cmd_graph(a: &Args, cx: &mut Cx) -> R<i32> {
    let action = a.s("action").unwrap_or_else(|| "summary".into());
    let (key, state) = (a.s("key"), a.s("state"));
    match action.as_str() {
        "mark" => {
            let out = if let Some(c) = plane(a, cx)? {
                c.post("/graph/mark", json!({"key": key, "state": state, "blocker": a.s("blocker"), "executed_by": a.s("by")}), 30.0)?;
                c.get("/graph")?
            } else {
                let conn = conn(cx)?;
                let mid = taskgraph::root(&conn, None)?;
                taskgraph::mark(&conn, &mid, key.as_deref().unwrap_or(""), state.as_deref().unwrap_or(""), a.s("blocker").as_deref(), a.s("by").as_deref(), None)?;
                taskgraph::summary(&conn, &mid)?
            };
            print_obj(cx, &out, true);
        }
        "add" => {
            let c = plane(a, cx)?;
            let key_s = key.clone().unwrap_or_default();
            let desc = a.s("desc").filter(|s| !s.is_empty()).or_else(|| state.clone().filter(|s| !s.is_empty())).unwrap_or_else(|| key_s.clone());
            let (deps, acceptance, verification) = (a.list("deps"), a.list("acceptance"), a.list("verify"));
            warn_weak(cx, &verification);
            let (value, risk, scope, ec) = (a.i("value"), a.req("risk"), a.req("scope"), a.req("executor-class"));
            let out = if let Some(c) = c {
                c.post("/graph/add", json!({"key": key, "description": desc, "deps": deps, "acceptance": acceptance, "verification": verification, "value": value, "risk": risk,
                                            "scope": scope, "executor_class": ec}), 30.0)?
            } else {
                let conn = conn(cx)?;
                let mid = taskgraph::root(&conn, None)?;
                let mut spec = taskgraph::Spec::new(&key_s, &desc);
                spec.deps = deps;
                spec.acceptance = acceptance;
                spec.verification = verification;
                spec.risk = risk;
                spec.scope = scope;
                spec.executor_class = ec;
                spec.value = value as f64;
                let tid = taskgraph::add(&conn, &mid, &spec)?;
                json!({"task_id": tid, "key": key_s, "plan_key": key_s})
            };
            print_obj(cx, &out, true);
        }
        "step" => {
            let c = plane(a, cx)?;
            let proj = project_path(&a.req("project"));
            let res = if let Some(c) = c {
                let r = c.post("/graph/step", json!({"project": proj}), (3 * cx.s.run_timeout_s + 1200) as f64)?;
                if crate::security::truthy(&r) && r["key"].is_null() { None } else { Some(r).filter(crate::security::truthy) }
            } else {
                graph_step_offline(cx, &proj)?
            };
            match res {
                Some(r) => p!(cx, "{}", dumps_indent(&r, 2, true)),
                None => p!(cx, "no runnable task"),
            }
        }
        "next" => {
            let n = a.i("n");
            let mut tasks: Option<Vec<Value>> = None;
            if !a.flag("offline") {
                let c = Client::new(cx.s);
                if c.available() {
                    tasks = c.get(&format!("/graph/next?n={n}"))?.as_array().cloned();
                }
            }
            let tasks = match tasks {
                Some(t) => t,
                None => {
                    let conn = conn(cx)?;
                    let mid = taskgraph::root(&conn, None)?;
                    taskgraph::ready(&conn, &mid)?.into_iter().take(n.max(0) as usize).collect()
                }
            };
            for t in &tasks {
                p!(cx, "{} v{} {} {} {} {}", pad(&py_str(&t["plan_key"]), 28), py_str(&t["value"]), py_str(&t["scope"]), pad(&py_str(&t["risk"]), 6), pad(&py_str(&t["executor_class"]), 10),
                   cut(&py_str(&t["description"]), 80));
            }
        }
        "show" => {
            let mut tasks: Option<Vec<Value>> = None;
            if !a.flag("offline") {
                let c = Client::new(cx.s);
                if c.available() {
                    tasks = c.get("/graph/tasks").ok().and_then(|v| v.as_array().cloned());
                }
            }
            let tasks = match tasks {
                Some(t) => t,
                None => {
                    let conn = conn(cx)?;
                    let mid = taskgraph::root(&conn, None)?;
                    taskgraph::tasks(&conn, &mid)?
                }
            };
            for t in &tasks {
                let deps: Vec<String> = t["deps"].as_array().map(|d| d.iter().map(py_str).collect()).unwrap_or_default();
                let blocker = if crate::security::truthy(&t["blocker"]) { py_str(&t["blocker"]) } else { String::new() };
                p!(cx, "{} {} deps={} {blocker}", pad(&py_str(&t["state"]), 8), pad(&py_str(&t["plan_key"]), 28), if deps.is_empty() { "-".into() } else { deps.join(",") });
            }
        }
        _ => {
            let mut out = None;
            if !a.flag("offline") {
                let c = Client::new(cx.s);
                if c.available() {
                    out = Some(c.get("/graph")?);
                }
            }
            let out = match out {
                Some(o) => o,
                None => {
                    let conn = conn(cx)?;
                    let mid = taskgraph::root(&conn, None)?;
                    taskgraph::summary(&conn, &mid)?
                }
            };
            print_obj(cx, &out, true);
        }
    }
    Ok(0)
}

/// `graph step --offline`: the runner runs the intent in this process, like Python's `offline_runner`.
fn graph_step_offline(cx: &mut Cx, proj: &str) -> R<Option<Value>> {
    let o = ollaya(cx.s);
    with_offline_runner(cx, proj, |conn, run| {
        let mid = taskgraph::root(conn, None)?;
        Ok(taskgraph::step(conn, &mid, proj, run, Some(o as Arc<dyn PlaneClient>))?)
    })
}

/// An intent body runner that runs in this process (no plane): `graph step` and `system fix` offline.
fn with_offline_runner<T>(cx: &mut Cx, proj: &str, f: impl FnOnce(&Connection, &mut taskgraph::Runner) -> R<T>) -> R<T> {
    let conn = conn(cx)?;
    let pt = load_pt(cx.s);
    let emb = memory::embedder_from(cx.s);
    let vault = crate::vault::root(Some(&conn))?;
    let s = cx.s;
    let mut runner = |body: &Value| -> std::result::Result<Value, String> {
        let mut env = Env::new(s, &pt);
        env.ollaya = Some(ollaya(s) as Arc<dyn PlaneClient>);
        env.embedder = emb.as_ref().map(|e| e as &dyn Embedder);
        env.vault_root = vault.as_deref();
        let o = |k: &str, d: bool| body.get(k).map_or(d, crate::security::truthy);
        let verify_cmds: Vec<String> = body.get("verify").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
        let project = body.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or(proj).to_string();
        let opts = Opts { allow_write: o("allow_write", true), read_only: o("read_only", false), approve: o("approve", false), verify_cmds,
                          agent: body.get("agent").and_then(Value::as_str).map(String::from), ..Default::default() };
        orchestrator::run_intent(&conn, &env, body["text"].as_str().unwrap_or_default(), Some(&project), &opts).map(|o| o.to_value()).map_err(|e| e.to_string())
    };
    f(&conn, &mut runner)
}

fn cmd_system(a: &Args, cx: &mut Cx) -> R<i32> {
    let (c, proj, json_out) = (plane(a, cx)?, project_path(&a.req("project")), a.flag("json"));
    let action = a.s("action").unwrap_or_else(|| "list".into());
    if action == "fix" {
        let key = a.s("key").filter(|k| !k.is_empty()).ok_or_else(|| CliErr::Run("system fix needs a problem key (see `intentocracy system`)".into()))?;
        let (agent, router) = (a.s("agent"), a.flag("router"));
        let out = match c {
            Some(c) => c.post("/system/fix", json!({"key": key, "agent": agent, "use_agent": router, "project": proj}), (3 * cx.s.run_timeout_s + 1200) as f64)?,
            None => with_offline_runner(cx, &proj, |conn, run| Ok(crate::sysrouter::fix(conn, &key, agent.as_deref(), router, &proj, Some(run))?))?,
        };
        print_obj(cx, &out, json_out);
        return Ok(0);
    }
    let out = match (action.as_str(), c) {
        ("scan", Some(c)) => c.post0("/system/scan")?,
        ("scan", None) => crate::sysrouter::scan(&conn(cx)?, (3 * cx.s.run_timeout_s) as f64)?,
        (_, Some(c)) => json!({"open": c.get("/system")?["open"]}),
        (_, None) => json!({"open": crate::sysrouter::open_problems(&conn(cx)?)?}),
    };
    if json_out {
        print_obj(cx, &out, true);
        return Ok(0);
    }
    if action == "scan" {
        let n = |k: &str| out[k].as_array().map_or(0, Vec::len);
        p!(cx, "opened {}, resolved {}", n("opened"), n("resolved"));
    }
    let rows = out["open"].as_array().cloned().unwrap_or_default();
    for r in &rows {
        let how = if crate::security::truthy(&r["own_fix"]) { "own fix or --agent" } else { "--agent only" };
        let blocker = if crate::security::truthy(&r["blocker"]) { format!("\n         blocker: {}", py_str(&r["blocker"])) } else { String::new() };
        p!(cx, "{} {}  [{how}]\n         {}{blocker}", pad(&py_str(&r["state"]), 8), py_str(&r["key"]), cut(&py_str(&r["description"]), 200));
    }
    if rows.is_empty() {
        p!(cx, "no open system problems");
    }
    Ok(0)
}

fn cmd_session(a: &Args, cx: &mut Cx) -> R<i32> {
    let conn = conn(cx)?;
    let o = OllayaClient::new(&cx.s.ollaya_url, &cx.s.ollaya_model);
    let v = registry::Ctx::with_system(|ctx| crate::session::start(&conn, cx.s, Some(&project_path(&a.req("project"))), Some(&o), None, false, ctx, None))?;
    print_obj(cx, &v, true);
    Ok(0)
}

fn cmd_daemon(a: &Args, cx: &mut Cx) -> R<i32> {
    match a.req("action").as_str() {
        "run" => {
            p!(cx, "intentocracy control plane on http://{}:{}", cx.s.host, cx.s.port);
            let _ = cx.out.flush();
            crate::daemon::serve(cx.s, None, true).map_err(|e| CliErr::Run(e.to_string()))?;
        }
        "install" => p!(cx, "{}", crate::service::install(&cx.s.home)?),
        _ => p!(cx, "{}", crate::service::uninstall()?),
    }
    Ok(0)
}

/// Python `laya` is not `mutating`, so it has no `--offline` and always needs the plane (tests inject the flag).
fn cmd_laya(a: &Args, cx: &mut Cx) -> R<i32> {
    let obj = match plane(a, cx)? {
        Some(c) => c.get("/laya")?,
        None => crate::plane::get_laya_metrics(&conn(cx)?)?,
    };
    print_obj(cx, &obj, a.flag("json"));
    Ok(0)
}

// ---------------------------------------------------------------- entry points

/// Python `main(argv)`: returns the exit code. `s` is the loaded settings (Python loads them after parsing).
pub fn run_with(argv: &[String], s: &Settings, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let a = match parse(argv) {
        Ok(Some(a)) => a,
        Ok(None) => {
            let _ = write!(out, "{}", top_help(&specs()));
            return 0;
        }
        Err(CliErr::Usage(who, m)) => {
            if let Some(t) = m.strip_prefix("help:") {
                let _ = writeln!(out, "{t}");
                return 0;
            }
            if let Some(t) = m.strip_prefix("version:") {
                let _ = writeln!(out, "{t}");
                return 0;
            }
            let _ = writeln!(err, "usage: {who} [-h] ...\n{who}: error: {m}");
            return 2;
        }
        Err(CliErr::Run(m) | CliErr::NoPlane(m)) => {
            let _ = writeln!(err, "error: {m}");
            return 1;
        }
    };
    let mut cx = Cx { s, out, err };
    let r: R<i32> = match a.cmd.as_str() {
        "init" => conn(&cx).and_then(|c| {
            let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            p!(cx, "state: {} (schema v{v})", s.db_path().display());
            Ok(0)
        }),
        "backup" => conn(&cx).and_then(|c| {
            db::backup(&c, std::path::Path::new(&a.req("dest")))?;
            p!(cx, "backup: {}", a.req("dest"));
            Ok(0)
        }),
        "discover" => cmd_discover(&a, &mut cx),
        "run" => cmd_run(&a, &mut cx),
        "accept" | "reject" => cmd_verdict(&a, &mut cx),
        "grant" => cmd_grant(&a, &mut cx),
        "cancel" => cmd_cancel(&a, &mut cx),
        "pause" | "resume" => cmd_pause(&a, &mut cx),
        "why" => cmd_why(&a, &mut cx),
        "status" => cmd_status(&a, &mut cx),
        "leaderboard" => cmd_leaderboard(&a, &mut cx),
        "daemon" => cmd_daemon(&a, &mut cx),
        "memory" => cmd_memory(&a, &mut cx),
        "skills" => cmd_skills(&a, &mut cx),
        "calibration" => cmd_calibration(&a, &mut cx),
        "patterns" => cmd_patterns(&a, &mut cx),
        "champions" => cmd_champions(&a, &mut cx),
        "priors" => cmd_priors(&a, &mut cx),
        "titles" => cmd_titles(&a, &mut cx),
        "router" => cmd_router(&a, &mut cx),
        "plane" => cmd_plane(&a, &mut cx),
        "replay" => cmd_replay(&a, &mut cx),
        "workflows" => cmd_workflows(&a, &mut cx),
        "permit" => cmd_permit(&a, &mut cx),
        "revoke" => cmd_revoke(&a, &mut cx),
        "audit" => cmd_audit(&a, &mut cx),
        "agent" => cmd_agent(&a, &mut cx),
        "night" => cmd_night(&a, &mut cx),
        "improvements" => cmd_improvements(&a, &mut cx),
        "session" => cmd_session(&a, &mut cx),
        "graph" => cmd_graph(&a, &mut cx),
        "system" => cmd_system(&a, &mut cx),
        "laya" => cmd_laya(&a, &mut cx),
        "ledger" => cmd_ledger(&a, &mut cx),
        "ctxecon" => cmd_ctxecon(&a, &mut cx),
        _ => Ok(0),
    };
    match r {
        Ok(c) => c,
        Err(CliErr::NoPlane(m)) => {
            let _ = writeln!(cx.err, "error: {m}");
            2
        }
        Err(CliErr::Run(m)) => {
            let _ = writeln!(cx.err, "error: {m}");
            1
        }
        Err(CliErr::Usage(who, m)) => {
            let _ = writeln!(cx.err, "{who}: error: {m}");
            2
        }
    }
}

/// The binary's entry: loads settings after parsing succeeds (like Python), then dispatches.
pub fn main_with(argv: &[String]) -> i32 {
    // parse first so usage errors and --version do not need a state directory
    let s = match crate::config::load_settings() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    run_with(argv, &s, &mut std::io::stdout(), &mut std::io::stderr())
}

#[cfg(test)]
mod tests;
