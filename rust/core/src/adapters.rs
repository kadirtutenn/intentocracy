//! Port of adapters.py: adapters around existing agent runtimes (claude, codex, opencode, agy). Command shapes and
//! output parsing come from probed real output (tests/fixtures/*.out). Every runtime gets stdin closed.
//!
//! The subprocess seam is `Runner` (Python's injectable `run=`): a closure receiving the command, cwd, timeout and
//! stdin policy and returning captured output or a `RunError` (Timeout = TimeoutExpired, NotFound =
//! FileNotFoundError). `None` = the real thing (own session + process-group kill; opencode writers are watched).
use crate::error::{Error, Result};
use crate::security::{redact, truthy};
use crate::util::{or_zero, py_add, py_str, py_sub, py_sum, prefix, TempDir};
use crate::sandbox;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const TELEMETRY: &str = "usage/2";
pub const FIELDS: [&str; 6] = ["input_fresh_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens", "reasoning_tokens", "total_tokens"];
/// Sovereign decision 2026-10-15 (ADR-015): agy's default identity runs the low-effort flash model.
pub const AGY_DEFAULT_MODEL: &str = "gemini-3.8-flash-low";
/// Runtimes that read the OPERATOR's global config and so feed it to every worker request.
pub const ISOLATE_CONFIG: [&str; 1] = ["opencode"];
/// Tool steps a writing agent may take without one edit; every step re-reads the whole growing context.
pub const MAX_WANDER_STEPS: usize = 30;
pub const EDIT_TOOLS: [&str; 5] = ["edit", "write", "patch", "multiedit", "apply_patch"];

#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
    pub wall_time_s: f64,
    pub timed_out: bool,
    pub final_text: Option<String>,
    /// usage/2 telemetry (JSON object) or `{}`
    pub usage: Value,
    pub error: Option<String>,
}

impl ExecResult {
    pub fn new(exit_code: Option<i64>, stdout: &str, stderr: &str, wall_time_s: f64) -> Self {
        ExecResult { exit_code, stdout: stdout.into(), stderr: stderr.into(), wall_time_s, usage: json!({}), ..Default::default() }
    }
}

// ---------------------------------------------------------------- usage/2

#[derive(Default)]
pub struct U2<'a> {
    pub fresh: Value,
    pub cache_read: Value,
    pub cache_write: Value,
    pub output: Value,
    pub reasoning: Value,
    pub total: Value,
    pub total_source: Option<&'a str>,
    pub derived: &'a [&'a str],
    pub extra: Vec<(&'a str, Value)>,
}

/// Normalized token telemetry (meanings measured from real CLI output, see the Python docstring). A field a runtime
/// does not report stays Null; it is never assumed to be 0. `sources` says reported / derived / unavailable.
pub fn usage2(a: U2) -> Value {
    let mut u = Map::new();
    u.insert("telemetry".into(), json!(TELEMETRY));
    for (k, v) in FIELDS.iter().zip([&a.fresh, &a.cache_read, &a.cache_write, &a.output, &a.reasoning, &a.total]) {
        u.insert(k.to_string(), v.clone());
    }
    u.insert("total_source".into(), json!(a.total_source));
    u.insert("prefill_tokens".into(), Value::Null);
    for (k, v) in a.extra {
        u.insert(k.into(), v);
    }
    let sources: Map<String, Value> = FIELDS.iter().map(|k| (k.to_string(), json!(
        if u[*k].is_null() { "unavailable" } else if a.derived.contains(k) { "derived" } else { "reported" }))).collect();
    u.insert("sources".into(), Value::Object(sources));
    Value::Object(u)
}

/// `_sum(*xs)`: None if any is None.
fn sum_opt(xs: &[&Value]) -> Value {
    if xs.iter().any(|x| x.is_null()) { Value::Null } else { py_sum(xs.iter().copied()) }
}

fn g(v: &Value, k: &str) -> Value {
    v.get(k).cloned().unwrap_or(Value::Null)
}

/// `v.get(k) or {}`
fn og(v: &Value, k: &str) -> Value {
    match v.get(k) {
        Some(x) if truthy(x) => x.clone(),
        _ => json!({}),
    }
}

fn py_max<'a>(it: impl IntoIterator<Item = &'a Value>) -> Option<Value> {
    let mut best: Option<&Value> = None;
    for v in it {
        if best.is_none_or(|b| v.as_f64().unwrap_or(0.0) > b.as_f64().unwrap_or(0.0)) {
            best = Some(v);
        }
    }
    best.cloned()
}

fn json_lines(text: &str) -> impl Iterator<Item = Value> + '_ {
    text.lines().map(str::trim).filter(|l| l.starts_with('{')).filter_map(|l| serde_json::from_str::<Value>(l).ok())
}

fn opt_str(v: Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s),
        o => Some(py_str(&o)),
    }
}

/// `(final_text, usage, error)`
pub type Extracted = (Option<String>, Value, Option<String>);

fn first_truthy(vs: &[Value]) -> Option<&Value> {
    vs.iter().find(|v| truthy(v))
}

// ---------------------------------------------------------------- adapters

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adapter {
    Claude,
    Codex,
    OpenCode,
    Agy,
}

/// `ADAPTERS[name]`
pub fn adapter(name: &str) -> Option<Adapter> {
    Some(match name {
        "claude" => Adapter::Claude,
        "codex" => Adapter::Codex,
        "opencode" => Adapter::OpenCode,
        "agy" => Adapter::Agy,
        _ => return None,
    })
}

fn model_of(agent: &Value) -> Result<String> {
    agent.get("model").map(py_str).ok_or_else(|| Error::KeyNotFound("model".into()))
}

fn s(x: &str) -> String {
    x.to_string()
}

impl Adapter {
    pub fn command(self, agent: &Value, prompt: &str, workdir: &Path, write: bool, out_file: &Path, timeout_s: i64,
                   effort: Option<&str>, allow: &[String]) -> Result<Vec<String>> {
        let effort = effort.filter(|e| !e.is_empty());
        let mut c: Vec<String> = Vec::new();
        match self {
            // --safe-mode: the Context Compiler decides worker context; user CLAUDE.md/hooks/skills are not inherited
            Adapter::Claude => {
                c.extend(["claude", "-p", prompt, "--output-format", "json", "--model", &model_of(agent)?, "--permission-mode",
                          if write { "acceptEdits" } else { "plan" }, "--safe-mode", "--no-session-persistence"].map(s));
                if let Some(e) = effort {
                    c.extend(["--effort".into(), e.into()]);
                }
                if !allow.is_empty() && write {
                    // least privilege: only the exact verification commands the mandate admits
                    c.push("--allowedTools".into());
                    c.extend(allow.iter().map(|a| format!("Bash({a})")));
                }
            }
            Adapter::Codex => {
                c.extend(["codex", "exec", "--json", "--skip-git-repo-check", "-m", &model_of(agent)?].map(s));
                if let Some(e) = effort {
                    c.extend(["-c".into(), format!("model_reasoning_effort=\"{e}\"")]);
                }
                c.extend(["-s", if write { "workspace-write" } else { "read-only" }, "-C", &workdir.to_string_lossy(), "-o",
                          &out_file.to_string_lossy(), prompt].map(s));
            }
            Adapter::OpenCode => {
                // no effort control; cwd is the workdir (opencode 2.x dropped --dir)
                let role = agent.get("metadata").and_then(|m| m.get("role")).map(py_str).ok_or_else(|| Error::KeyNotFound("role".into()))?;
                c.extend(["opencode", "run", "--format", "json", "--agent", &role, "-m", &model_of(agent)?, prompt].map(s));
            }
            Adapter::Agy => {
                c.extend(["agy", "-p", prompt, "--output-format", "json", "--print-timeout", &format!("{timeout_s}s")].map(s));
                if let Some(e) = effort {
                    c.extend(["--effort".into(), e.into()]); // low|medium|high|xhigh|max
                }
                let m = model_of(agent)?;
                c.extend(["--model".into(), if m == "default" { AGY_DEFAULT_MODEL.into() } else { m }]);
                if write {
                    c.push("--dangerously-skip-permissions".into());
                }
            }
        }
        Ok(c)
    }

    pub fn extract(self, stdout: &str, out_file: Option<&Path>) -> Extracted {
        match self {
            Adapter::Claude => extract_claude(stdout),
            Adapter::Codex => extract_codex(stdout, out_file),
            Adapter::OpenCode => extract_opencode(stdout),
            Adapter::Agy => extract_agy(stdout),
        }
    }
}

fn parse_obj(stdout: &str) -> Option<Value> {
    serde_json::from_str::<Value>(stdout).ok().filter(Value::is_object)
}

fn extract_claude(stdout: &str) -> Extracted {
    let Some(d) = parse_obj(stdout) else { return (None, json!({}), Some("unparseable claude output".into())) };
    let u = og(&d, "usage");
    // claude: input_tokens excludes cache; thinking is a subset of output_tokens
    let (f, r, w, o) = (g(&u, "input_tokens"), g(&u, "cache_read_input_tokens"), g(&u, "cache_creation_input_tokens"), g(&u, "output_tokens"));
    let usage = if truthy(&u) {
        let its = first_truthy(&[g(&d, "iterations"), g(&u, "iterations")]).and_then(|v| v.as_array().cloned()).unwrap_or_default();
        // largest single model call: the number a context window has to hold
        let peak = py_max(its.iter().map(|it| py_sum(["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter()
            .map(|k| or_zero(it.get(k))).collect::<Vec<_>>().iter())).collect::<Vec<_>>().iter()).unwrap_or(Value::Null);
        let window = og(&d, "modelUsage").as_object().and_then(|m| py_max(m.values().map(|x| or_zero(x.get("contextWindow"))).collect::<Vec<_>>().iter()))
            .filter(truthy).unwrap_or(Value::Null);
        usage2(U2 {
            reasoning: g(&og(&u, "output_tokens_details"), "thinking_tokens"), total: sum_opt(&[&f, &r, &w, &o]),
            total_source: Some("input+cache_read+cache_write+output"), derived: &["total_tokens"],
            extra: vec![("turns", g(&d, "num_turns")), ("model_calls", g(&d, "num_turns")), ("model_calls_source", json!("reported")),
                        ("peak_context_tokens", peak), ("context_window", window),
                        ("monetary_estimated_usd", g(&d, "total_cost_usd")), // list-price estimate, not a known charge
                        ("permission_denials", json!(d.get("permission_denials").and_then(Value::as_array).map_or(0, Vec::len)))],
            fresh: f, cache_read: r, cache_write: w, output: o,
        })
    } else {
        json!({})
    };
    let err = truthy(&g(&d, "is_error")).then(|| {
        first_truthy(&[g(&d, "result"), g(&d, "subtype")]).map(py_str).unwrap_or_else(|| "claude error".into())
    });
    (opt_str(g(&d, "result")), usage, err)
}

fn extract_codex(stdout: &str, out_file: Option<&Path>) -> Extracted {
    let (mut usage, mut err, mut last_msg, mut tools) = (json!({}), None, None, 0i64);
    for ev in json_lines(stdout) {
        let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let item_ty = ev.get("item").and_then(|i| i.get("type")).and_then(Value::as_str);
        if ty == "item.completed" && !matches!(item_ty, Some("agent_message" | "reasoning")) {
            tools += 1;
        }
        if ty == "turn.completed" {
            let u = og(&ev, "usage");
            // codex: input_tokens INCLUDES cached_input_tokens; reasoning_output_tokens is a subset of output
            let (inp, cached, out) = (g(&u, "input_tokens"), g(&u, "cached_input_tokens"), g(&u, "output_tokens"));
            usage = usage2(U2 {
                fresh: if inp.is_null() || cached.is_null() { Value::Null } else { py_sub(&inp, &cached) },
                reasoning: g(&u, "reasoning_output_tokens"), total: sum_opt(&[&inp, &out]),
                total_source: Some("input(incl. cached)+output"), derived: &["input_fresh_tokens", "total_tokens"],
                extra: vec![("tool_calls", json!(tools))], // model requests: not exposed
                cache_read: cached, output: out, ..Default::default()
            });
        } else if ty == "turn.failed" || ty == "error" {
            let m = first_truthy(&[g(&og(&ev, "error"), "message")]).cloned().unwrap_or_else(|| g(&ev, "message"));
            err = Some(prefix(&py_str(&m), 500));
        } else if ty == "item.completed" && item_ty == Some("agent_message") {
            last_msg = opt_str(g(&ev["item"], "text"));
        }
    }
    let from_file = out_file.filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0))
        .and_then(|p| std::fs::read(p).ok()).map(|b| String::from_utf8_lossy(&b).into_owned());
    let final_text = from_file.or(last_msg);
    let err = if final_text.as_deref().is_some_and(|f| !f.is_empty()) { None } else { err };
    (final_text, usage, err)
}

fn extract_opencode(stdout: &str) -> Extracted {
    let (mut texts, mut err, mut steps, mut tools) = (Vec::<String>::new(), None, Vec::<Value>::new(), 0i64);
    for ev in json_lines(stdout) {
        let part = og(&ev, "part");
        match ev.get("type").and_then(Value::as_str) {
            Some("text") => texts.push(part.get("text").map(py_str).filter(|_| !part["text"].is_null()).unwrap_or_default()),
            Some("step_finish") => steps.push(part),
            Some("tool_use") => tools += 1,
            Some("error") => {
                let e = og(&ev, "error");
                let m = first_truthy(&[g(&og(&e, "data"), "message"), g(&e, "message"), g(&e, "name")]).map(py_str)
                    .unwrap_or_else(|| "opencode error".into()); // 2.x: error.message
                err = Some(prefix(&m, 500));
            }
            _ => {}
        }
    }
    let joined = texts.join("\n");
    let final_text = (!joined.is_empty()).then_some(joined);
    let mut usage = json!({});
    if !steps.is_empty() {
        // opencode: total = input + output + reasoning + cache.read + cache.write; reasoning is NOT inside output
        let tk = |k: &str| py_sum(steps.iter().map(|s| or_zero(og(s, "tokens").get(k))).collect::<Vec<_>>().iter());
        let ck1 = |s: &Value, k: &str| or_zero(og(&og(s, "tokens"), "cache").get(k));
        let ck = |k: &str| py_sum(steps.iter().map(|s| ck1(s, k)).collect::<Vec<_>>().iter());
        let ctx: Vec<Value> = steps.iter().map(|s| py_add(&py_add(&or_zero(og(s, "tokens").get("input")), &ck1(s, "read")), &ck1(s, "write"))).collect();
        // every step_finish is ONE model request and its `total` is that request's own context, so the sums are over requests
        usage = usage2(U2 {
            fresh: tk("input"), cache_read: ck("read"), cache_write: ck("write"), output: py_add(&tk("output"), &tk("reasoning")),
            reasoning: tk("reasoning"), total: tk("total"), total_source: Some("reported"), derived: &["output_tokens"],
            extra: vec![("turns", json!(steps.len())), ("model_calls", json!(steps.len())), ("model_calls_source", json!("derived")),
                        ("tool_calls", json!(tools)), ("usage_scope", json!("sum_of_requests")), ("first_request_tokens", ctx[0].clone()),
                        ("peak_context_tokens", py_max(ctx.iter()).unwrap_or(Value::Null)),
                        ("monetary_known_usd", py_sum(steps.iter().map(|s| or_zero(s.get("cost"))).collect::<Vec<_>>().iter()))],
        });
    }
    let err = if final_text.is_some() { None } else { err };
    (final_text, usage, err)
}

fn extract_agy(stdout: &str) -> Extracted {
    let Some(d) = parse_obj(stdout) else { return (None, json!({}), Some("unparseable agy output".into())) };
    let u = og(&d, "usage");
    // agy: total = input + output; thinking is a subset of output. input EXCLUDES cache reads (measured on the ledger),
    // so total_tokens is cache-free too. `num_turns` counts conversation turns (always 1), not model requests.
    let usage = if truthy(&u) {
        usage2(U2 { fresh: g(&u, "input_tokens"), cache_read: g(&u, "cache_read_tokens"), output: g(&u, "output_tokens"),
                    reasoning: g(&u, "thinking_tokens"), total: g(&u, "total_tokens"),
                    total_source: Some("input+output (cache reads excluded)"),
                    extra: vec![("conversation_turns", g(&d, "num_turns"))], ..Default::default() })
    } else {
        json!({})
    };
    let mut err = if d.get("status").and_then(Value::as_str) == Some("SUCCESS") { None } else {
        Some(py_str(first_truthy(&[g(&d, "error"), g(&d, "status")]).unwrap_or(&json!("agy error")))) // `error` carries quota/auth text
    };
    let denied = d.get("denied_actions").and_then(Value::as_array).cloned().unwrap_or_default();
    if err.is_none() && !truthy(&g(&d, "response")) && !denied.is_empty() { // headless mode auto-denies tools
        let mut acts: Vec<String> = denied.iter().map(|x| py_str(&g(x, "action"))).collect();
        acts.sort();
        acts.dedup();
        err = Some(format!("permission denied in headless mode: {}", acts.join(", ")));
    }
    (opt_str(g(&d, "response")), usage, err)
}

// ---------------------------------------------------------------- subprocess

pub struct Captured {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub enum RunError {
    /// `subprocess.TimeoutExpired` with whatever was streamed before the kill.
    Timeout { stdout: String, stderr: String },
    /// `adapters.Wandered`
    Wandered { steps: usize, stdout: String, stderr: String },
    /// `FileNotFoundError` (message as Python's `str(e)`).
    NotFound(String),
    Io(std::io::Error),
}

impl From<RunError> for Error {
    fn from(e: RunError) -> Self {
        match e {
            RunError::Timeout { .. } => Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")),
            RunError::Wandered { steps, .. } => Error::Value(format!("no edit after {steps} tool steps")),
            RunError::NotFound(m) => Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, m)),
            RunError::Io(e) => Error::Io(e),
        }
    }
}

/// What a runner is asked to run (Python passes `cwd=`, `timeout=`, `stdin=DEVNULL`, `capture_output`, `text`).
pub struct RunSpec<'a> {
    pub cmd: &'a [String],
    pub cwd: &'a Path,
    pub timeout_s: i64,
    pub stdin_devnull: bool,
    /// overrides on top of the inherited environment
    pub env: &'a [(String, String)],
}

pub type Runner<'a> = dyn Fn(&RunSpec) -> std::result::Result<Captured, RunError> + 'a;

fn killpg(pid: u32) {
    // SAFETY: plain signal delivery to a process group we started.
    unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
}

/// How a spawned worker is supervised.
pub enum Watch {
    None,
    /// opencode writers: stop an agent that explores `limit` tool steps without one edit.
    /// ponytail: counts tool events, not edits made through `shell` (sed -i, tee); a shell-editing agent trips the cap too.
    Wander(usize),
}

fn drain(mut r: impl Read + Send + 'static, buf: Arc<Mutex<Vec<u8>>>, watch: Option<(Arc<AtomicUsize>, Arc<AtomicUsize>)>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut rd = BufReader::new(&mut r);
        let mut line = Vec::new();
        loop {
            line.clear();
            match rd.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            buf.lock().unwrap().extend_from_slice(&line);
            if let Some((steps, edits)) = &watch {
                if let Ok(Value::Object(ev)) = serde_json::from_slice::<Value>(&line) {
                    if ev.get("type").and_then(Value::as_str) == Some("tool_use") {
                        steps.fetch_add(1, Ordering::SeqCst);
                        let tool = ev.get("part").and_then(|p| p.get("tool")).map(py_str).unwrap_or_default().to_lowercase();
                        if EDIT_TOOLS.contains(&tool.as_str()) {
                            edits.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
    })
}

fn text(b: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&b.lock().unwrap()).into_owned()
}

/// Run `cmd` with stdin closed and output captured. `session`: start in its own session so a timeout kills the whole
/// process group (a worker is a tree: sandbox-exec -> CLI -> tool shells; killing only the top leaves orphans that keep
/// spending tokens and writing the worktree); otherwise only the direct child is killed (`subprocess.run`).
pub fn run_proc(cmd: &[String], cwd: &Path, env: &[(String, String)], timeout: Duration, session: bool, watch: Watch)
    -> std::result::Result<Captured, RunError> {
    run_proc_hooked(cmd, cwd, env, timeout, session, watch, None)
}

/// `run_proc` that reports the child's pid right after spawn (the daemon registers it so another thread can kill the job).
pub fn run_proc_hooked(cmd: &[String], cwd: &Path, env: &[(String, String)], timeout: Duration, session: bool, watch: Watch,
                       on_spawn: Option<&dyn Fn(u32)>) -> std::result::Result<Captured, RunError> {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        c.env(k, v);
    }
    if session {
        // SAFETY: setsid in the forked child before exec; no allocation or locking.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = c.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound { RunError::NotFound(format!("[Errno 2] No such file or directory: '{}'", cmd[0])) } else { RunError::Io(e) }
    })?;
    let (out, err) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
    let (steps, edits) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let wander = match watch { Watch::Wander(l) => Some(l), Watch::None => None };
    let threads = [
        drain(child.stdout.take().unwrap(), out.clone(), wander.map(|_| (steps.clone(), edits.clone()))),
        drain(child.stderr.take().unwrap(), err.clone(), None),
    ];
    let pid = child.id();
    if let Some(f) = on_spawn {
        f(pid);
    }
    let kill = |child: &mut std::process::Child| {
        if session { killpg(pid) } else { let _ = child.kill(); }
        let _ = child.wait();
        let t = Instant::now();
        while !threads.iter().all(|h| h.is_finished()) && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let t0 = Instant::now();
    let mut status = None;
    let mut exited_at = None;
    loop {
        if status.is_none() {
            status = child.try_wait().map_err(RunError::Io)?;
            if status.is_some() {
                exited_at = Some(Instant::now());
            }
        }
        let done = threads.iter().all(|h| h.is_finished());
        if status.is_some() && (done || (wander.is_some() && exited_at.is_some_and(|t| t.elapsed() > Duration::from_secs(5)))) {
            break;
        }
        if t0.elapsed() >= timeout {
            kill(&mut child);
            return Err(RunError::Timeout { stdout: text(&out), stderr: text(&err) });
        }
        if let (Some(limit), None) = (wander, status) {
            if steps.load(Ordering::SeqCst) >= limit && edits.load(Ordering::SeqCst) == 0 {
                kill(&mut child);
                return Err(RunError::Wandered { steps: steps.load(Ordering::SeqCst), stdout: text(&out), stderr: text(&err) });
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let st = status.unwrap();
    let code = st.code().unwrap_or_else(|| -st.signal().unwrap_or(0));
    Ok(Captured { code, stdout: text(&out), stderr: text(&err) })
}

/// `subprocess.run(capture_output, text, stdin=DEVNULL, timeout)` whose timeout kills the worker's whole process group.
pub fn run_group(cmd: &[String], cwd: &Path, timeout: Duration) -> std::result::Result<Captured, RunError> {
    run_proc(cmd, cwd, &[], timeout, true, Watch::None)
}

/// Like `run_group` for opencode (one JSON event per line), also stopping an agent exploring without ever editing.
pub fn run_watched(cmd: &[String], cwd: &Path, timeout: Duration, limit: usize) -> std::result::Result<Captured, RunError> {
    run_proc(cmd, cwd, &[], timeout, true, Watch::Wander(limit))
}

pub fn execute(agent: &Value, prompt: &str, workdir: &Path, write: bool, timeout_s: i64, run: Option<&Runner>, effort: Option<&str>,
               allow: &[String]) -> Result<ExecResult> {
    let name = agent.get("adapter").and_then(Value::as_str).unwrap_or_default();
    let ad = adapter(name).ok_or_else(|| Error::KeyNotFound(name.into()))?;
    let tmp = TempDir::new("intentocracy-")?;
    let out_file = tmp.0.join("last_message.txt");
    // worker verification scope is expressible only for runtimes whose CLI can allow exact commands (claude); the
    // OS-sandboxed and codex runtimes keep host-only verification rather than a broader grant
    let mut cmd = ad.command(agent, prompt, workdir, write, &out_file, timeout_s, effort, if ad == Adapter::Claude { allow } else { &[] })?;
    if ISOLATE_CONFIG.contains(&name) {
        let xdg = tmp.0.join("xdg-config");
        std::fs::create_dir(&xdg)?;
        let mut c = vec!["env".to_string(), format!("XDG_CONFIG_HOME={}", xdg.display())]; // under the temp dir the sandbox already allows
        c.extend(cmd);
        cmd = c;
    }
    if !sandbox::state_dirs(name).is_empty() && sandbox::available() {
        cmd = sandbox::wrap(&cmd, name, workdir, write); // the OS, not the model, holds the line
    }
    let t0 = Instant::now();
    let timeout = Duration::from_secs(timeout_s.max(0) as u64);
    let res = match run {
        Some(r) => r(&RunSpec { cmd: &cmd, cwd: workdir, timeout_s, stdin_devnull: true, env: &[] }),
        None if write && ad == Adapter::OpenCode => run_watched(&cmd, workdir, timeout, MAX_WANDER_STEPS),
        None => run_group(&cmd, workdir, timeout),
    };
    let wall = || t0.elapsed().as_secs_f64();
    let partial = |usage: Value| if truthy(&usage) { let mut u = usage; u["usage_partial"] = json!(true); u } else { json!({}) };
    let p = match res {
        Ok(p) => p,
        Err(RunError::Wandered { steps, stdout, stderr }) => {
            let usage = ad.extract(&stdout, Some(&out_file)).1;
            let mut r = ExecResult::new(None, &redact(&stdout), &redact(&stderr), wall());
            r.usage = partial(usage);
            r.error = Some(format!("no edit after {steps} tool steps (killed: exploring without editing)"));
            return Ok(r);
        }
        Err(RunError::Timeout { stdout, stderr }) => {
            // the tokens a killed run already spent are real: read what it streamed; the unfinished request is missing,
            // so this is a lower bound (usage_partial), not a complete count
            let usage = ad.extract(&stdout, Some(&out_file)).1;
            let mut r = ExecResult::new(None, &redact(&stdout), &redact(&stderr), wall());
            r.timed_out = true;
            r.usage = partial(usage);
            r.error = Some(format!("timed out after {timeout_s}s"));
            return Ok(r);
        }
        Err(RunError::NotFound(m)) => {
            let mut r = ExecResult::new(None, "", "", wall());
            r.error = Some(format!("missing binary: {m}"));
            return Ok(r);
        }
        Err(RunError::Io(e)) => return Err(e.into()),
    };
    let wall = wall();
    let (final_text, usage, mut err) = ad.extract(&p.stdout, Some(&out_file));
    drop(tmp);
    let final_text = final_text.map(|f| redact(&f));
    if err.is_none() && p.code != 0 && final_text.as_deref().unwrap_or("").is_empty() {
        let last = p.stderr.trim().lines().last().map(str::to_string).unwrap_or_else(|| format!("exit {}", p.code));
        err = Some(prefix(&last, 500));
    }
    let mut r = ExecResult::new(Some(p.code as i64), &redact(&p.stdout), &redact(&p.stderr), wall);
    r.final_text = final_text;
    r.usage = usage;
    r.error = err.map(|e| redact(&e));
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mandate::parse_worker_return;
    use crate::util::TempDir;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    fn fix(name: &str) -> String {
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name)).unwrap()
    }
    fn ag(name: &str) -> Value {
        match name {
            "claude" => json!({"agent_id": "claude:default@haiku", "adapter": "claude", "model": "haiku", "metadata": {"role": "default"}}),
            "codex" => json!({"agent_id": "codex:default@gpt-5.6-luna", "adapter": "codex", "model": "gpt-5.6-luna", "metadata": {"role": "default"}}),
            "opencode" => json!({"agent_id": "opencode:plan@opencode/big-pickle", "adapter": "opencode", "model": "opencode/big-pickle", "metadata": {"role": "plan"}}),
            _ => json!({"agent_id": "agy:default@default", "adapter": "agy", "model": "default", "metadata": {"role": "default"}}),
        }
    }
    fn cmd(a: Adapter, agent: &Value, write: bool, effort: Option<&str>, workdir: &str) -> Vec<String> {
        a.command(agent, "p", Path::new(workdir), write, Path::new("/o"), 60, effort, &[]).unwrap()
    }
    fn after<'a>(c: &'a [String], flag: &str) -> &'a str {
        &c[c.iter().position(|x| x == flag).unwrap() + 1]
    }
    fn extract(cli: &str, text: &str) -> Extracted {
        adapter(cli).unwrap().extract(text, Some(Path::new("/nonexistent/none")))
    }
    fn captured(stdout: &str) -> std::result::Result<Captured, RunError> {
        Ok(Captured { code: 0, stdout: stdout.into(), stderr: String::new() })
    }

    #[test]
    fn claude_command_modes() {
        let (r, w) = (cmd(Adapter::Claude, &ag("claude"), false, None, "."), cmd(Adapter::Claude, &ag("claude"), true, None, "."));
        assert_eq!(after(&r, "--permission-mode"), "plan");
        assert!(r.contains(&"--safe-mode".to_string()));
        assert_eq!(after(&w, "--permission-mode"), "acceptEdits");
    }

    #[test]
    fn codex_command_sandbox() {
        let c = cmd(Adapter::Codex, &ag("codex"), false, None, "/w");
        assert_eq!((after(&c, "-s"), after(&c, "-C"), c.last().unwrap().as_str()), ("read-only", "/w", "p"));
    }

    #[test]
    fn agy_write_only_with_skip_permissions() {
        let f = "--dangerously-skip-permissions".to_string();
        assert!(!cmd(Adapter::Agy, &ag("agy"), false, None, ".").contains(&f));
        assert!(cmd(Adapter::Agy, &ag("agy"), true, None, ".").contains(&f));
    }

    #[test]
    fn parse_real_fixture() {
        for cli in ["claude", "codex", "opencode", "agy"] {
            let (final_text, usage, err) = extract(cli, &fix(&format!("{cli}.out")));
            assert!(err.is_none() || cli == "agy", "{cli}: {err:?}"); // the agy fixture is an empty reply with a denied tool: an error by design
            assert_eq!(parse_worker_return(final_text.as_deref()).unwrap()["RESULT"], "probe ok", "{cli}");
            assert_eq!(usage["telemetry"], TELEMETRY);
            assert!(usage["total_tokens"].as_i64().unwrap() > 0, "{cli}");
        }
    }

    #[test]
    fn token_semantics_regression() {
        // fresh = uncached input; output INCLUDES reasoning; unreported fields are null, never 0 (measured from real output)
        let expected: [(&str, [(&str, Option<i64>); 6]); 4] = [
            ("claude", [("input_fresh_tokens", Some(2)), ("cache_read_tokens", Some(8368)), ("cache_write_tokens", Some(6728)), ("output_tokens", Some(189)), ("reasoning_tokens", Some(163)), ("total_tokens", Some(15287))]),
            ("codex", [("input_fresh_tokens", Some(10415)), ("cache_read_tokens", Some(8960)), ("cache_write_tokens", None), ("output_tokens", Some(78)), ("reasoning_tokens", Some(61)), ("total_tokens", Some(19453))]),
            ("opencode", [("input_fresh_tokens", Some(15071)), ("cache_read_tokens", Some(98)), ("cache_write_tokens", Some(0)), ("output_tokens", Some(455)), ("reasoning_tokens", Some(434)), ("total_tokens", Some(15624))]),
            ("agy", [("input_fresh_tokens", Some(18608)), ("cache_read_tokens", Some(0)), ("cache_write_tokens", None), ("output_tokens", Some(1071)), ("reasoning_tokens", Some(921)), ("total_tokens", Some(19679))]),
        ];
        for (cli, fields) in expected {
            let (_, usage, err) = extract(cli, &fix(&format!("{cli}_reasoning.out")));
            assert!(err.is_none() || cli == "agy", "{cli}");
            for (k, v) in fields {
                assert_eq!(usage[k].as_i64(), v, "{cli}.{k}");
            }
            assert!(usage["reasoning_tokens"].as_i64() <= usage["output_tokens"].as_i64());
            assert!(usage["prefill_tokens"].is_null(), "no runtime reports prefill: unknown, not zero");
        }
        assert_eq!(extract("codex", &fix("codex_reasoning.out")).1["output_tokens"], 78, "reasoning not double counted");
    }

    #[test]
    fn agy_input_excludes_cache_reads() {
        let out = json!({"status": "SUCCESS", "response": "x", "usage": {"input_tokens": 100, "output_tokens": 5, "cache_read_tokens": 40, "total_tokens": 105}}).to_string();
        let (_, u, _) = extract("agy", &out);
        assert_eq!((&u["input_fresh_tokens"], &u["cache_read_tokens"], &u["total_tokens"]), (&json!(100), &json!(40), &json!(105)));
        assert!(u.get("turns").is_none() && u["conversation_turns"].is_null());
    }

    #[test]
    fn parse_real_error_fixture() {
        for (cli, needle) in [("codex", "not supported"), ("opencode", "subscription")] {
            let (final_text, _, err) = extract(cli, &fix(&format!("{cli}_error.out")));
            assert!(final_text.is_none() && err.unwrap().contains(needle), "{cli}");
        }
    }

    #[test]
    fn timeout_kills_and_missing_binary() {
        let t = TempDir::new("ad-").unwrap();
        let slow = |_: &RunSpec| Err(RunError::Timeout { stdout: String::new(), stderr: String::new() });
        let r = execute(&ag("claude"), "p", &t.0, false, 1, Some(&slow), None, &[]).unwrap();
        assert!(r.timed_out && r.exit_code.is_none() && r.error.unwrap().contains("timed out"));
        let missing = |_: &RunSpec| Err(RunError::NotFound("[Errno 2] No such file or directory: 'agy'".into()));
        let r = execute(&ag("agy"), "p", &t.0, false, 5, Some(&missing), None, &[]).unwrap();
        assert!(r.error.unwrap().starts_with("missing binary"));
    }

    #[test]
    fn execute_closes_stdin_and_uses_workdir() {
        let t = TempDir::new("ad-").unwrap();
        let seen = Arc::new(Mutex::new((false, String::new())));
        let (out, s2) = (fix("claude.out"), seen.clone());
        let fake = move |s: &RunSpec| { *s2.lock().unwrap() = (s.stdin_devnull, s.cwd.to_string_lossy().into_owned()); captured(&out) };
        let r = execute(&ag("claude"), "p", &t.0, false, 5, Some(&fake), None, &[]).unwrap();
        assert_eq!(*seen.lock().unwrap(), (true, t.0.to_string_lossy().into_owned()));
        assert!(r.error.is_none());
    }

    #[test]
    fn effort_flag_reaches_the_runtimes_that_support_it() {
        let claude = cmd(Adapter::Claude, &json!({"model": "sonnet"}), false, Some("high"), ".");
        assert_eq!(after(&claude, "--effort"), "high");
        let codex = cmd(Adapter::Codex, &json!({"model": "m"}), false, Some("low"), ".");
        assert!(codex.contains(&"model_reasoning_effort=\"low\"".to_string()));
        for (a, name) in [(Adapter::Claude, "claude"), (Adapter::Codex, "codex")] {
            let c = cmd(a, &json!({"model": "m"}), false, None, ".");
            assert!(!c.contains(&"--effort".to_string()) && !c.iter().any(|x| x.contains("reasoning_effort")), "{name}: default = runtime default");
        }
        cmd(Adapter::OpenCode, &json!({"model": "m", "metadata": {"role": "build"}}), false, Some("high"), ".");
        cmd(Adapter::Agy, &json!({"model": "default"}), false, Some("high"), ".");
    }

    #[test]
    fn agy_error_text_reaches_attribution() {
        let out = r#"{"status":"ERROR","response":"","error":"Individual quota reached. Resets in 4h","usage":{"total_tokens":0}}"#;
        let (_, _, err) = extract("agy", out);
        let err = err.unwrap().to_lowercase();
        assert!(err.contains("quota"));
        let e = ExecResult { error: Some(err), ..ExecResult::new(None, "", "", 1.0) };
        assert_eq!(crate::verify::attribute(&e, None, None, true, &[], false, false), Some("ENVIRONMENT"));
    }

    fn oc_steps(steps: &[(i64, i64, i64)]) -> String {
        let ev: Vec<Value> = steps.iter().map(|(i, r, o)| json!({"type": "step_finish", "part": {"tokens": {"total": i + r + o, "input": i, "output": o, "reasoning": 0, "cache": {"write": 0, "read": r}}}})).collect();
        let mut all = vec![ev[0].clone(), json!({"type": "tool_use", "part": {"tool": "bash"}})];
        all.extend(ev[1..].iter().cloned());
        all.push(json!({"type": "text", "part": {"text": "ok"}}));
        all.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn opencode_sums_requests_and_counts_calls() {
        // each step_finish is one request with its own context, so sums are not double counts
        let (_, u, _) = extract("opencode", &oc_steps(&[(1000, 0, 10), (100, 1000, 10), (50, 1100, 10)]));
        assert_eq!((&u["model_calls"], &u["model_calls_source"], &u["tool_calls"], &u["usage_scope"]), (&json!(3), &json!("derived"), &json!(1), &json!("sum_of_requests")));
        assert_eq!((&u["input_fresh_tokens"], &u["cache_read_tokens"], &u["output_tokens"]), (&json!(1150), &json!(2100), &json!(30)));
        assert_eq!(u["total_tokens"], 1150 + 2100 + 30);
        assert_eq!((&u["first_request_tokens"], &u["peak_context_tokens"]), (&json!(1000), &json!(1150)));
        assert_eq!((&u["sources"]["input_fresh_tokens"], &u["sources"]["output_tokens"], &u["sources"]["cache_write_tokens"]), (&json!("reported"), &json!("derived"), &json!("reported")));
    }

    #[test]
    fn codex_and_agy_never_invent_model_calls() {
        let (_, cu, _) = extract("codex", &fix("codex.out"));
        assert!(cu["model_calls"].is_null() && cu["sources"]["cache_write_tokens"] == "unavailable");
        assert!(cu["sources"]["input_fresh_tokens"] == "derived" && cu["tool_calls"].is_i64());
        let (_, au, _) = extract("agy", &fix("agy.out"));
        assert!(au["model_calls"].is_null() && au["conversation_turns"] == 1 && au.get("turns").is_none());
    }

    #[test]
    fn killed_run_keeps_the_tokens_it_already_streamed() {
        let t = TempDir::new("ad-").unwrap();
        let out = oc_steps(&[(1000, 0, 10), (100, 1000, 10)]) + "\n{\"type\":\"step_start\"}"; // killed mid-request
        let streamed = out.clone();
        let slow = move |_: &RunSpec| Err(RunError::Timeout { stdout: streamed.clone(), stderr: String::new() });
        let r = execute(&ag("opencode"), "p", &t.0, false, 1, Some(&slow), None, &[]).unwrap();
        assert!(r.timed_out && r.usage["usage_partial"] == true && r.usage["model_calls"] == 2);
        assert_eq!(r.usage["total_tokens"], 1000 + 10 + 100 + 1000 + 10);
    }

    #[test]
    fn opencode_runs_without_the_operators_global_config() {
        let t = TempDir::new("ad-").unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s2 = seen.clone();
        let fake = move |s: &RunSpec| { *s2.lock().unwrap() = s.cmd.to_vec(); captured("") };
        execute(&ag("opencode"), "p", &t.0, false, 5, Some(&fake), None, &[]).unwrap();
        let env = seen.lock().unwrap().iter().find(|c| c.starts_with("XDG_CONFIG_HOME=")).cloned().unwrap();
        let home_cfg = crate::config::home_dir().join(".config");
        assert_ne!(env.split_once('=').unwrap().1, home_cfg.to_string_lossy());
        execute(&ag("codex"), "p", &t.0, false, 5, Some(&fake), None, &[]).unwrap();
        assert!(!seen.lock().unwrap().iter().any(|c| c.starts_with("XDG_CONFIG_HOME=")));
    }
}
