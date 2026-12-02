//! Port of registry.py: capability discovery: what is installed, which models it can actually use, how healthy it is.
//!
//! An agent is a (runtime, role, model) triple: `claude:default@sonnet`. Process execution and the environment are
//! injected through [`Ctx`] (Python's `which`, `run`, `env`, `codex_cache` parameters, plus `sandbox.available`).
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use crate::sandbox;
use crate::util::{iso_in, prefix, py_str, query_maps};
use regex::{Regex, RegexBuilder};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const CLAUDE_MODELS: [(&str, i64); 4] = [("haiku", 1), ("sonnet", 2), ("opus", 3), ("fable", 4)];
pub const CODEX_TIERS: [(&str, i64); 3] = [("luna", 1), ("terra", 2), ("sol", 3)];
pub const OPENCODE_INTERNAL: [&str; 3] = ["compaction", "summary", "title"];
pub const CAPABILITIES: [&str; 5] = ["code", "repository", "shell", "planning", "research"];
pub const STATUSES: [&str; 6] = ["healthy", "unhealthy", "unsupported", "quota_unavailable", "temporarily_failed", "not_installed"];
pub const UNVERIFIED: &str = "unverified: awaiting an execution probe";
/// temporarily_failed agents are re-probed after this cool-down
pub const RETRY_AFTER_MIN: f64 = 15.0;
pub const WITHDRAWN: &str = "no longer offers this variant";
pub const PRUNE_AFTER_DAYS: i64 = 14;
/// a negative verdict older than this is re-proved: a CLI/provider change must not pin an agent forever
pub const REPROBE_AFTER_H: f64 = 24.0;
/// a few per pass, so 90 stale variants do not burn quota at once
pub const REPROBE_PER_PASS: i64 = 6;
pub const STALE_PROBE_S: f64 = 24.0 * 3600.0;

pub struct Runtime {
    pub name: &'static str,
    pub display: &'static str,
    pub provider: &'static str,
    pub enforces: &'static [&'static str],
}
pub const RUNTIMES: [Runtime; 4] = [
    Runtime { name: "claude", display: "Claude Code", provider: "anthropic", enforces: &["read", "write"] },
    Runtime { name: "codex", display: "Codex CLI", provider: "openai", enforces: &["read", "write"] },
    Runtime { name: "opencode", display: "OpenCode", provider: "opencode", enforces: &[] },
    Runtime { name: "agy", display: "Antigravity CLI", provider: "google", enforces: &[] },
];

/// Result of one external command (`subprocess.CompletedProcess` with text output).
pub struct CmdOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}
/// `run(cmd, timeout)`: an `Err` stands for OSError / TimeoutExpired.
pub type Run = dyn Fn(&[&str], Duration) -> std::io::Result<CmdOut>;

/// The real thing: spawn, stdin from /dev/null, kill after `timeout`.
pub fn system_run(cmd: &[&str], timeout: Duration) -> std::io::Result<CmdOut> {
    let mut child = Command::new(cmd[0]).args(&cmd[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    fn drain(s: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(mut s) = s {
                let _ = s.read_to_end(&mut b);
            }
            String::from_utf8_lossy(&b).into_owned()
        })
    }
    let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if t0.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "command timed out"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(CmdOut { code: status.code().unwrap_or(-1), stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

pub fn codex_cache_path() -> PathBuf {
    crate::config::expanduser("~/.codex/models_cache.json")
}

/// Everything discovery touches outside the database.
pub struct Ctx<'a> {
    pub which: &'a dyn Fn(&str) -> Option<String>,
    pub run: &'a Run,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub codex_cache: &'a Path,
    pub sandbox_available: &'a dyn Fn() -> bool,
}

impl Ctx<'_> {
    /// Run `f` with the process-wide defaults (PATH lookup, real subprocesses, real environment).
    pub fn with_system<T>(f: impl FnOnce(&Ctx) -> T) -> T {
        let cache = codex_cache_path();
        f(&Ctx {
            which: &|n| sandbox::which(n).map(|p| p.to_string_lossy().into_owned()),
            run: &system_run,
            env: &|k| std::env::var(k).ok(),
            codex_cache: &cache,
            sandbox_available: &sandbox::available,
        })
    }
}

fn first_line(run: &Run, cmd: &[&str]) -> Option<String> {
    let out = run(cmd, Duration::from_secs(20)).ok()?;
    if out.code != 0 {
        return None;
    }
    let text = if out.stdout.is_empty() { out.stderr } else { out.stdout };
    Some(text.trim().lines().next().unwrap_or("").to_string())
}

fn ask(run: &Run, cmd: &[&str], secs: u64) -> String {
    run(cmd, Duration::from_secs(secs)).map(|o| o.stdout).unwrap_or_default()
}

/// Primary agents (roles). opencode 1.x: `agent list` text; 2.x removed it for `debug agents` (JSON). A listing that fails
/// or parses to nothing falls back to the two stock roles: an empty answer must never withdraw every variant (ADR-024).
pub fn opencode_agents(run: &Run) -> Vec<String> {
    static PRIMARY: LazyLock<Regex> = LazyLock::new(|| RegexBuilder::new(r"^(\S+) \(primary\)").multi_line(true).build().unwrap());
    let mut names: Vec<String> = PRIMARY.captures_iter(&ask(run, &["opencode", "agent", "list"], 30)).map(|c| c[1].to_string()).collect();
    if names.is_empty() {
        names = serde_json::from_str::<Value>(&ask(run, &["opencode", "debug", "agents"], 30))
            .ok()
            .and_then(|v| {
                v.as_array()?
                    .iter()
                    .filter(|a| a.get("mode").and_then(|m| m.as_str()) == Some("primary") && !a.get("hidden").is_some_and(crate::security::truthy))
                    .map(|a| a.get("id").and_then(|i| i.as_str()).map(String::from))
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
    }
    let kept: Vec<String> = names.into_iter().filter(|n| !OPENCODE_INTERNAL.contains(&n.as_str())).collect();
    if kept.is_empty() { vec!["build".into(), "plan".into()] } else { kept }
}

/// Models `opencode models` lists for the given providers (one `provider/model` per line).
pub fn opencode_models(run: &Run, providers: &[String]) -> Vec<String> {
    let Ok(out) = run(&["opencode", "models"], Duration::from_secs(60)) else { return vec![] };
    out.stdout
        .lines()
        .filter(|ln| {
            let t = ln.trim();
            !t.is_empty() && providers.iter().any(|p| t.split('/').next() == Some(p.as_str())) && ln.contains('/')
        })
        .map(|ln| ln.trim().to_string())
        .collect()
}

/// `provider/model` -> context window, from `opencode models --verbose` (a header line, then the model's JSON).
pub fn opencode_windows(run: &Run) -> HashMap<String, i64> {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| RegexBuilder::new(r"^(\S+/\S+)\n").multi_line(true).build().unwrap());
    let Ok(o) = run(&["opencode", "models", "--verbose"], Duration::from_secs(60)) else { return HashMap::new() };
    let out = o.stdout;
    let mut found = HashMap::new();
    for m in HEAD.captures_iter(&out) {
        let end = m.get(0).unwrap().end();
        if !out[end..].starts_with('{') {
            continue; // Python: `(?=\{)` lookahead
        }
        let Some(Ok(v)) = serde_json::Deserializer::from_str(&out[end..]).into_iter::<Value>().next() else { continue };
        let ctx = &v["limit"]["context"];
        let n = ctx.as_i64().or_else(|| ctx.as_f64().map(|f| f as i64)).or_else(|| ctx.as_str().and_then(|s| s.trim().parse().ok()));
        if let Some(n) = n {
            found.insert(m[1].to_string(), n);
        }
    }
    found
}

fn codex_models_list(cache: &Path) -> Option<Vec<Value>> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(cache).ok()?).ok()?;
    v.get("models")?.as_array().cloned()
}

pub fn codex_windows(cache: &Path) -> HashMap<String, i64> {
    let Some(models) = codex_models_list(cache) else { return HashMap::new() };
    let mut out = HashMap::new();
    for m in &models {
        let w = m.get("context_window").filter(|w| crate::security::truthy(w));
        match (m.get("slug").and_then(|s| s.as_str()), w.and_then(|w| w.as_i64())) {
            (Some(s), Some(w)) => {
                out.insert(s.to_string(), w);
            }
            (None, Some(_)) => return HashMap::new(), // KeyError in Python
            _ => {}
        }
    }
    out
}

pub fn codex_models(cache: &Path) -> Vec<(String, i64)> {
    let Some(models) = codex_models_list(cache) else { return vec![] };
    models
        .iter()
        .filter(|m| m.get("visibility").and_then(|v| v.as_str()) == Some("list"))
        .filter_map(|m| m.get("slug").and_then(|s| s.as_str()))
        .map(|slug| (slug.to_string(), CODEX_TIERS.iter().find(|(k, _)| slug.contains(k)).map(|(_, t)| *t).unwrap_or(2)))
        .collect()
}

/// Models `agy models` lists (`id<TAB>name` per line).
pub fn agy_models(run: &Run) -> Vec<Value> {
    let Ok(o) = run(&["agy", "models"], Duration::from_secs(30)) else { return vec![] };
    o.stdout
        .lines()
        .filter_map(|ln| ln.split_once('\t'))
        .filter(|(_, b)| !b.is_empty())
        .map(|(a, b)| json!({"id": a, "name": b}))
        .collect()
}

pub fn agy_tier(model_id: &str) -> i64 {
    if model_id.contains("opus") { 3 } else if model_id.contains("pro") || model_id.contains("sonnet") { 2 } else { 1 }
}

/// (role, model, tier) combinations worth registering for a runtime.
pub fn variants(cli: &str, ctx: &Ctx) -> Vec<(String, String, i64)> {
    let d = |m: &str, t: i64| ("default".to_string(), m.to_string(), t);
    match cli {
        "claude" => CLAUDE_MODELS.iter().map(|(m, t)| d(m, *t)).collect(),
        "codex" => codex_models(ctx.codex_cache).iter().map(|(m, t)| d(m, *t)).collect(),
        "opencode" => {
            let models: Vec<String> = if let Some(list) = (ctx.env)("INTENTOCRACY_OPENCODE_MODELS").filter(|s| !s.is_empty()) {
                list.split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect()
            } else {
                let provs: Vec<String> = (ctx.env)("INTENTOCRACY_OPENCODE_PROVIDERS")
                    .unwrap_or_else(|| "opencode,opencode-go".into())
                    .split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect();
                let found = opencode_models(ctx.run, &provs);
                if found.is_empty() { vec!["opencode/big-pickle".into()] } else { found }
            };
            opencode_agents(ctx.run).iter().flat_map(|role| models.iter().map(move |m| (role.clone(), m.clone(), 1))).collect()
        }
        "agy" => std::iter::once(d("default", 2))
            .chain(agy_models(ctx.run).iter().map(|m| {
                let id = m["id"].as_str().unwrap_or_default();
                d(id, agy_tier(id))
            }))
            .collect(),
        _ => vec![],
    }
}

/// One discovered `(runtime, role, model)` variant.
#[derive(Debug, Clone)]
pub struct Found {
    pub agent_id: String,
    pub adapter: String,
    pub display_name: String,
    pub provider: String,
    pub model: String,
    pub version: Option<String>,
    pub enforces: Vec<String>,
    pub source: Option<String>,
    pub metadata: Value,
}

pub fn observe(ctx: &Ctx) -> Vec<Found> {
    let mut found = Vec::new();
    for meta in &RUNTIMES {
        let cli = meta.name;
        if (ctx.which)(cli).is_none() {
            continue;
        }
        let version = first_line(ctx.run, &[cli, "--version"]);
        // known context windows; claude reports its own per run (usage.context_window), agy lists none
        let win: HashMap<String, i64> = match cli {
            "codex" => codex_windows(ctx.codex_cache),
            "opencode" => opencode_windows(ctx.run),
            _ => HashMap::new(),
        };
        for (role, model, tier) in variants(cli, ctx) {
            let mut enforces: Vec<String> = if cli == "opencode" {
                if role == "plan" { vec!["read".into()] } else { vec![] }
            } else {
                meta.enforces.iter().map(|s| s.to_string()).collect()
            };
            if !sandbox::state_dirs(cli).is_empty() && (ctx.sandbox_available)() {
                enforces = vec!["read".into(), "write".into()]; // OS sandbox confines writes to the mandate's workdir
            }
            let mut md = json!({"role": role, "tier": tier});
            if let Some(w) = win.get(&model) {
                md["context_window"] = json!(w);
            }
            found.push(Found {
                agent_id: format!("{cli}:{role}@{model}"),
                adapter: cli.into(),
                display_name: format!("{} {role} ({model})", meta.display),
                provider: meta.provider.into(),
                model,
                version: version.clone(),
                enforces,
                source: (ctx.which)(cli),
                metadata: md,
            });
        }
    }
    found
}

fn rules() -> &'static [(&'static str, Regex)] {
    static R: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
        // provider error text -> status (measured: codex 400 "not supported", claude "requires usage credits")
        [
            ("unsupported", r"not supported|model not found|unknown model|invalid model|does not exist|no such model|not available (?:for|on) (?:your|this) (?:account|plan)|unsupported model|requires a newer version|upgrade to the latest"),
            ("quota_unavailable", r"credit|subscription|quota|billing|payment required|\b402\b|usage limit|insufficient_quota|plan (?:does not|doesn't) include|api key|authentication_error|\b401\b"),
            ("temporarily_failed", r"rate.?limit|\b429\b|overloaded|\b529\b|\b50[234]\b|timed? ?out|timeout|network|connection|temporar|unavailable"),
        ]
        .iter()
        .map(|(s, p)| (*s, Regex::new(p).unwrap()))
        .collect()
    });
    &R
}

pub fn classify_failure(error: Option<&str>) -> &'static str {
    let text = error.unwrap_or("").to_lowercase();
    rules().iter().find(|(_, re)| re.is_match(&text)).map(|(s, _)| *s).unwrap_or("unhealthy")
}

/// "Resets in 138h6m35s" -> the instant the provider says the allowance returns; None when the text names no window.
pub fn quota_reset_at(reason: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"resets? in (?:(\d+)h)?(?:(\d+)m)?").unwrap());
    let low = reason.to_lowercase();
    let m = RE.captures(&low)?;
    if m.get(1).is_none() && m.get(2).is_none() {
        return None;
    }
    let n = |i: usize| m.get(i).map(|x| x.as_str().parse::<f64>().unwrap_or(0.0)).unwrap_or(0.0);
    Some(iso_in(n(1) * 60.0 + n(2)))
}

/// A real run said the quota is gone until a stated time; a cheap probe succeeding does not outweigh that.
pub fn quota_blocked(conn: &Connection, agent_id: &str) -> Result<bool> {
    let r: Option<Option<String>> = conn
        .query_row("SELECT json_extract(metadata,'$.quota_resets_at') FROM agents WHERE agent_id=?", [agent_id], |r| r.get(0))
        .ok();
    Ok(r.flatten().is_some_and(|t| !t.is_empty() && t > db::now()))
}

pub fn set_status(conn: &Connection, agent_id: &str, status: &str, reason: &str) -> Result<()> {
    if !STATUSES.contains(&status) {
        return Err(Error::Value(status.to_string()));
    }
    db::in_txn(conn, || {
        if status == "quota_unavailable" {
            if let Some(until) = quota_reset_at(reason) {
                conn.execute("UPDATE agents SET metadata=json_set(metadata, '$.quota_resets_at', ?) WHERE agent_id=?", [&until, agent_id])?;
            }
        }
        let row: Option<(Option<String>, Option<String>)> = conn
            .query_row("SELECT status, status_reason FROM agents WHERE agent_id=?", [agent_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        let reason300 = prefix(reason, 300);
        conn.execute(
            "UPDATE agents SET status=?, status_reason=?, status_at=?, healthy=? WHERE agent_id=?",
            rusqlite::params![status, reason300, db::now(), (status == "healthy") as i64, agent_id],
        )?;
        if let Some((s, r)) = row {
            if (s.as_deref(), r.as_deref()) != (Some(status), Some(reason300.as_str())) {
                let refs = EventRefs { agent_id: Some(agent_id), ..Default::default() };
                db::insert_event(conn, "registry.status", Some(&json!({"from": s, "to": status, "reason": reason300})), &refs)?;
            }
        }
        Ok(())
    })
}

/// Quota is the account's, not the variant's: `opencode/*-free` share one allowance. When one `adapter` + `prefix/` model
/// reports it exhausted, every healthy sibling of that pool is marked too, so the router stops trying them one by one.
pub fn set_pool_status(conn: &Connection, agent_id: &str, status: &str, reason: &str) -> Result<Vec<String>> {
    let row: Option<(Option<String>, Option<String>)> =
        conn.query_row("SELECT adapter, model FROM agents WHERE agent_id=?", [agent_id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
    set_status(conn, agent_id, status, reason)?;
    let (true, Some((adapter, model))) = (status == "quota_unavailable", row) else { return Ok(vec![]) };
    let model = model.unwrap_or_default();
    // ponytail: agy has one account allowance across every variant (no "provider/" prefix), so its pool is the adapter
    let like = if model.contains('/') {
        format!("{}/%", model.split('/').next().unwrap_or_default())
    } else if adapter.as_deref() == Some("agy") {
        "%".to_string()
    } else {
        return Ok(vec![]);
    };
    let mut st = conn.prepare("SELECT agent_id FROM agents WHERE adapter=? AND model LIKE ? AND status='healthy' AND agent_id!=?")?;
    let sibs: Vec<String> = st.query_map(rusqlite::params![adapter, like, agent_id], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    for s in &sibs {
        set_status(conn, s, status, &format!("pool of {agent_id}: {reason}"))?;
    }
    Ok(sibs)
}

/// Reconcile the registry with what is installed. Candidates are never routable until an execution probe confirms
/// them; identities are never deleted, a vanished runtime is `not_installed`.
pub fn discover(conn: &Connection, ctx: &Ctx) -> Result<Vec<Value>> {
    let t = db::now();
    let found = observe(ctx);
    for a in &found {
        let prev: Option<(Option<String>, Option<String>)> = conn
            .query_row("SELECT status, status_reason FROM agents WHERE agent_id=?", [&a.agent_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        conn.execute(
            "INSERT INTO agents(agent_id, adapter, display_name, provider, model, source, version, capabilities,
                                enforces, healthy, status, status_reason, status_at, last_seen, metadata, created_at)
             VALUES (?,?,?,?,?,?,?,?,?,0,'unhealthy',?,?,?,?,?)
             ON CONFLICT(agent_id) DO UPDATE SET version=excluded.version, source=excluded.source,
               enforces=excluded.enforces, last_seen=excluded.last_seen,
               metadata=json_patch(agents.metadata, excluded.metadata)",
            rusqlite::params![a.agent_id, a.adapter, a.display_name, a.provider, a.model, a.source, a.version,
                              db::dumps(&json!(CAPABILITIES)), db::dumps(&json!(a.enforces)), UNVERIFIED, t, t, db::dumps(&a.metadata), t],
        )?;
        // reinstalled, or a variant discovery itself withdrew (a transient listing failure) is offered again: re-prove it.
        // An `unsupported` verdict that came from a probe stays until the runtime changes its answer elsewhere.
        if let Some((ps, pr)) = prev {
            if ps.as_deref() == Some("not_installed") || (ps.as_deref() == Some("unsupported") && pr.unwrap_or_default().ends_with(WITHDRAWN)) {
                set_status(conn, &a.agent_id, "unhealthy", UNVERIFIED)?;
            }
        }
    }
    let seen: Vec<String> = found.iter().map(|a| a.agent_id.clone()).collect();
    let sql = format!("SELECT agent_id, adapter, status FROM agents WHERE agent_id NOT IN ({})", vec!["?"; seen.len()].join(","));
    let mut st = conn.prepare(&sql)?;
    type Gone = (String, Option<String>, Option<String>);
    let gone: Vec<Gone> = st
        .query_map(rusqlite::params_from_iter(seen.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (agent_id, adapter, status) in gone {
        let adapter = adapter.unwrap_or_default();
        if (ctx.which)(&adapter).is_none() {
            if status.as_deref() != Some("not_installed") {
                set_status(conn, &agent_id, "not_installed", &format!("{adapter} is not installed on this machine"))?;
            }
        } else if status.as_deref() != Some("unsupported") {
            // the runtime is here but no longer offers this model/role
            set_status(conn, &agent_id, "unsupported", &format!("{adapter} {WITHDRAWN}"))?;
        }
    }
    db::record_event(conn, "registry.discovery", Some(&json!({"observed": seen, "resources": resources()})), &EventRefs::default(), true)?;
    all_agents(conn)
}

/// Delete agents discovery has not observed for `days` and that no run, champion or replay references.
/// Agents with history keep their identity; healthy-but-unused agents are never pruned (they are still being explored).
pub fn prune(conn: &Connection, days: i64) -> Result<Vec<String>> {
    let cutoff = iso_in(-(days as f64) * 24.0 * 60.0);
    let mut st = conn.prepare(
        "SELECT agent_id FROM agents a WHERE last_seen < ? AND NOT EXISTS (SELECT 1 FROM runs WHERE agent_id=a.agent_id)
         AND NOT EXISTS (SELECT 1 FROM champions WHERE agent_id=a.agent_id)
         AND NOT EXISTS (SELECT 1 FROM night_replay_queue WHERE agent_id=a.agent_id)",
    )?;
    let gone: Vec<String> = st.query_map([&cutoff], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    drop(st);
    db::in_txn(conn, || {
        for a in &gone {
            conn.execute("DELETE FROM agents WHERE agent_id=?", [a])?;
        }
        if !gone.is_empty() {
            db::insert_event(conn, "registry.pruned", Some(&json!({"agents": gone, "unseen_days": days})), &EventRefs::default())?;
        }
        Ok(())
    })?;
    Ok(gone)
}

/// Unverified candidates, temporarily failed agents whose cool-down has passed, and (a few at a time) agents still
/// discovered whose negative verdict (unsupported / unhealthy / quota) is older than REPROBE_AFTER_H.
pub fn needs_probe(conn: &Connection) -> Result<Vec<String>> {
    let cutoff = iso_in(-RETRY_AFTER_MIN);
    let stale = iso_in(-REPROBE_AFTER_H * 60.0);
    let now = iso_in(0.0);
    let col = |sql: &str, p: Vec<rusqlite::types::Value>| -> Result<Vec<String>> {
        let mut st = conn.prepare(sql)?;
        let v = st.query_map(rusqlite::params_from_iter(p), |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        Ok(v)
    };
    let first = col(
        "SELECT agent_id FROM agents WHERE (status='unhealthy' AND status_reason=?)
         OR (status='temporarily_failed' AND status_at <= ?) ORDER BY agent_id",
        vec![UNVERIFIED.to_string().into(), cutoff.into()],
    )?;
    let marks = if first.is_empty() { "''".to_string() } else { vec!["?"; first.len()].join(",") };
    let sql = format!(
        "SELECT agent_id FROM agents WHERE status IN ('unsupported','unhealthy','quota_unavailable')
         AND (status_at <= ? OR (status='quota_unavailable' AND status_at < json_extract(metadata,'$.quota_resets_at')))   -- re-probe once a stated quota window passes
         AND last_seen >= ? AND coalesce(json_extract(metadata,'$.quota_resets_at'), '') <= ?
         AND agent_id NOT IN ({marks}) ORDER BY status_at LIMIT ?"
    );
    let mut p: Vec<rusqlite::types::Value> = vec![stale.clone().into(), stale.into(), now.into()];
    p.extend(first.iter().map(|f| f.clone().into()));
    p.push(REPROBE_PER_PASS.into());
    let old = col(&sql, p)?;
    Ok(first.into_iter().chain(old).collect())
}

fn row_value(mut r: Map<String, Value>) -> Result<Value> {
    let dec = |r: &Map<String, Value>, k: &str| -> Result<Value> { Ok(db::loads(r.get(k).and_then(|v| v.as_str()))?.unwrap_or(Value::Null)) };
    let (e, m) = (dec(&r, "enforces")?, dec(&r, "metadata")?);
    r.insert("enforces".into(), e);
    r.insert("metadata".into(), m);
    Ok(Value::Object(r))
}

pub fn all_agents(conn: &Connection) -> Result<Vec<Value>> {
    query_maps(conn, "SELECT * FROM agents ORDER BY agent_id", [])?.into_iter().map(row_value).collect()
}

/// The only agents normal routing may ever consider.
pub fn healthy_agents(conn: &Connection) -> Result<Vec<Value>> {
    query_maps(conn, "SELECT * FROM agents WHERE status='healthy' ORDER BY agent_id", [])?.into_iter().map(row_value).collect()
}

pub fn record_probe(conn: &Connection, agent_id: &str, ok: bool, detail: &Value) -> Result<()> {
    let mut probe = json!({"ok": ok, "at": db::now()});
    if let Some(d) = detail.as_object() {
        probe.as_object_mut().unwrap().extend(d.clone());
    }
    conn.execute("UPDATE agents SET metadata=json_set(metadata, '$.probe', json(?)) WHERE agent_id=?", [&db::dumps(&probe), agent_id])?;
    if ok && quota_blocked(conn, agent_id)? {
        probe["kept"] = json!("quota window from a real run has not passed");
    } else if ok {
        set_status(conn, agent_id, "healthy", "execution probe succeeded")?;
    } else {
        let err = match detail.get("error") {
            Some(e) if crate::security::truthy(e) => py_str(e),
            _ => "probe failed".to_string(),
        };
        set_status(conn, agent_id, classify_failure(Some(&err)), &err)?;
    }
    db::record_event(conn, "registry.probe", Some(&probe), &EventRefs { agent_id: Some(agent_id), ..Default::default() }, true)?;
    Ok(())
}

pub fn resources() -> Value {
    let (load1, load5, _) = crate::util::loadavg();
    // hw.memsize never changes in a process: one sysctl, not one per run
    static RAM: std::sync::OnceLock<Option<i64>> = std::sync::OnceLock::new();
    let mem = *RAM.get_or_init(|| system_run(&["sysctl", "-n", "hw.memsize"], Duration::from_secs(5)).ok().and_then(|o| o.stdout.trim().parse::<i64>().ok()));
    json!({"cpu_count": crate::util::cpu_count(), "load1": crate::util::round_to(load1, 2), "load5": crate::util::round_to(load5, 2), "ram_bytes": mem})
}

static INVENTORY: Mutex<(Option<Instant>, Vec<Value>)> = Mutex::new((None, Vec::new()));

/// Read-only inventory of what each CLI offers (not what is routable): codex slugs with context windows, and the
/// models `agy models` lists. The agy listing shells out, so it is cached for `ttl`.
pub fn model_inventory(codex_cache: &Path, run: &Run, ttl: Duration) -> Value {
    let mut inv = INVENTORY.lock().unwrap();
    if inv.0.is_none_or(|t| t.elapsed() > ttl) {
        let listed = agy_models(run);
        if !listed.is_empty() {
            inv.1 = listed;
        }
        inv.0 = Some(Instant::now());
    }
    let codex = (|| -> Option<Vec<Value>> {
        codex_models_list(codex_cache)?
            .iter()
            .map(|m| {
                let slug = m.get("slug")?;
                Some(json!({"slug": slug, "name": m.get("display_name").unwrap_or(slug), "context": m.get("context_window").cloned().unwrap_or(Value::Null)}))
            })
            .collect()
    })()
    .unwrap_or_default();
    json!({"agy": inv.1, "codex": codex})
}

/// raw provider/probe text -> short human reason, first match wins
fn human() -> &'static [(Regex, &'static str)] {
    static H: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (r"oauth|failed to authenticate|not logged in|login|expired and could not be refreshed", "login expired: sign in again with the CLI (e.g. `claude /login`)"),
            (r"api key.*expired|expired.*api key|invalid api key|api key", "API key expired or invalid: replace it in the provider console"),
            (r"credit|quota|billing|payment required|\b402\b|usage limit|insufficient_quota|subscription|plan (?:does not|doesn't) include", "quota exhausted or plan lacks this model"),
            (r"no longer offers", "model not offered by this CLI any more"),
            (r"not supported|model not found|unknown model|invalid model|does not exist|no such model|requires a newer version|upgrade to the latest|not available (?:for|on)", "model not offered by this CLI or account"),
            (r"timed? ?out|timeout", "probe timed out"),
            (r"rate.?limit|\b429\b|overloaded|\b529\b|\b50[234]\b|model is unavailable|unavailable", "provider temporarily unavailable or rate limited"),
            (r"network|connection", "network error reaching the provider"),
            (r"awaiting an execution probe", "not probed yet"),
        ]
        .iter()
        .map(|(p, t)| (RegexBuilder::new(p).case_insensitive(true).build().unwrap(), *t))
        .collect()
    });
    &H
}

pub fn probe_age_s(row: &Value) -> Option<f64> {
    let at = row["metadata"]["probe"]["at"].as_str().filter(|s| !s.is_empty()).or_else(|| row["status_at"].as_str().filter(|s| !s.is_empty()))?;
    let t = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    let secs = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_microseconds()? as f64 / 1e6;
    Some(crate::util::round_to(secs, 1))
}

/// status + a short human reason (None when healthy), status_at and probe age; the raw text stays in status_reason_raw.
pub fn health(row: &Value) -> Value {
    let raw = row["status_reason"].as_str().unwrap_or("");
    let status = row["status"].as_str().unwrap_or("");
    let age = probe_age_s(row);
    let reason: Value = match status {
        "healthy" => match age {
            Some(a) if a > STALE_PROBE_S => json!("probe stale: last verified over a day ago"),
            _ => Value::Null,
        },
        "not_installed" => json!("CLI not installed"),
        _ => json!(human().iter().find(|(re, _)| re.is_match(raw)).map(|(_, t)| t.to_string()).unwrap_or_else(|| {
            format!("unhealthy: {}", if raw.is_empty() { "no error recorded".to_string() } else { prefix(raw, 120) })
        })),
    };
    json!({"status": status, "status_reason": reason, "status_reason_raw": if raw.is_empty() { Value::Null } else { json!(raw) },
           "status_at": row["status_at"], "probe_age_s": age})
}

pub fn health_map(conn: &Connection) -> Result<Value> {
    Ok(Value::Object(all_agents(conn)?.iter().map(|a| (a["agent_id"].as_str().unwrap_or_default().to_string(), health(a))).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use std::collections::HashSet;

    const OPENCODE_LIST: &str = "build (primary)\n  [\n  {\"permission\": \"*\"}\n  ]\ncompaction (primary)\nexplore (subagent)\nplan (primary)\nsummary (primary)\ntitle (primary)\n";

    fn out(stdout: &str) -> std::io::Result<CmdOut> {
        Ok(CmdOut { code: 0, stdout: stdout.into(), stderr: String::new() })
    }
    fn fake_run(cmd: &[&str], _t: Duration) -> std::io::Result<CmdOut> {
        if cmd.len() >= 3 && cmd[..3] == ["opencode", "agent", "list"] {
            return out(OPENCODE_LIST);
        }
        out(&format!("{} 1.2.3\n", cmd[0]))
    }
    fn which_of(present: &'static [&'static str]) -> impl Fn(&str) -> Option<String> {
        move |n| present.contains(&n).then(|| format!("/bin/{n}"))
    }
    fn codex_cache(dir: &Path) -> PathBuf {
        let p = dir.join("models_cache.json");
        std::fs::write(&p, r#"{"models": [{"slug": "gpt-5.6-luna", "visibility": "list"}, {"slug": "gpt-reserve", "visibility": "hide"}]}"#).unwrap();
        p
    }
    fn ctx<'a>(which: &'a dyn Fn(&str) -> Option<String>, run: &'a Run, cache: &'a Path, sb: &'a dyn Fn() -> bool) -> Ctx<'a> {
        Ctx { which, run, env: &|_| None, codex_cache: cache, sandbox_available: sb }
    }
    fn ids(rows: &[Value]) -> HashSet<String> {
        rows.iter().map(|r| r["agent_id"].as_str().unwrap().to_string()).collect()
    }
    fn status(c: &Connection, id: &str) -> String {
        c.query_row("SELECT status FROM agents WHERE agent_id=?", [id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn opencode_agent_list_parse() {
        assert_eq!(opencode_agents(&fake_run), ["build", "plan"]);
    }

    #[test]
    fn discover_variants() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let w = which_of(&["claude", "codex", "opencode"]);
        let rows = discover(&c, &ctx(&w, &fake_run, &cache, &|| false)).unwrap();
        let want: HashSet<String> = ["claude:default@haiku", "claude:default@sonnet", "claude:default@opus", "claude:default@fable",
            "codex:default@gpt-5.6-luna", "opencode:build@opencode/big-pickle", "opencode:plan@opencode/big-pickle"].iter().map(|s| s.to_string()).collect();
        assert_eq!(ids(&rows), want);
        let by = |id: &str| rows.iter().find(|r| r["agent_id"] == id).unwrap().clone();
        assert_eq!(by("opencode:plan@opencode/big-pickle")["enforces"], json!(["read"]));
        assert_eq!(by("claude:default@haiku")["metadata"]["tier"], 1);
        assert_eq!(by("claude:default@haiku")["model"], "haiku");
    }

    #[test]
    fn missing_cli_marked_unhealthy() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let (w1, w2) = (which_of(&["claude", "agy"]), which_of(&["claude"]));
        discover(&c, &ctx(&w1, &fake_run, &cache, &|| false)).unwrap();
        discover(&c, &ctx(&w2, &fake_run, &cache, &|| false)).unwrap();
        let h: i64 = c.query_row("SELECT healthy FROM agents WHERE agent_id='agy:default@default'", [], |r| r.get(0)).unwrap();
        assert_eq!(h, 0);
        assert_eq!(status(&c, "agy:default@default"), "not_installed");
    }

    #[test]
    fn failed_probe_survives_rediscovery() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let w = which_of(&["agy"]);
        let cx = ctx(&w, &fake_run, &cache, &|| false);
        discover(&c, &cx).unwrap();
        record_probe(&c, "agy:default@default", false, &json!({"error": "model unsupported"})).unwrap();
        discover(&c, &cx).unwrap();
        assert!(healthy_agents(&c).unwrap().is_empty());
        record_probe(&c, "agy:default@default", true, &json!({})).unwrap();
        assert_eq!(healthy_agents(&c).unwrap().len(), 1);
    }

    #[test]
    fn version_probe_failure_tolerated() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let w = which_of(&["agy"]);
        let broken = |_: &[&str], _: Duration| -> std::io::Result<CmdOut> { Err(std::io::ErrorKind::TimedOut.into()) };
        let rows = discover(&c, &ctx(&w, &broken, &cache, &|| false)).unwrap();
        assert_eq!(rows[0]["version"], Value::Null);
    }

    #[test]
    fn os_sandbox_upgrades_enforcement() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let w = which_of(&["opencode", "agy"]);
        let rows = discover(&c, &ctx(&w, &fake_run, &cache, &|| true)).unwrap();
        let by = |id: &str| rows.iter().find(|r| r["agent_id"] == id).unwrap().clone();
        assert_eq!(by("opencode:build@opencode/big-pickle")["enforces"], json!(["read", "write"]));
        assert_eq!(by("agy:default@default")["enforces"], json!(["read", "write"]));
    }

    #[test]
    fn failure_classification() {
        for (err, st) in [
            (r#"{"status":400,"error":{"message":"The 'gpt-6.1-sol' model is not supported when using Codex"}}"#, "unsupported"),
            ("Fable 5.1 requires usage credits. Switch to another model", "quota_unavailable"),
            ("An active OpenCode Go subscription is required", "quota_unavailable"),
            ("The 'gpt-6-astra' model requires a newer version of Codex. Please upgrade", "unsupported"),
            ("rate limit exceeded (429)", "temporarily_failed"),
            ("timed out after 900s", "temporarily_failed"),
            ("contract not honored: blah", "unhealthy"),
            ("This API key has expired.", "quota_unavailable"),
            ("Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.", "quota_unavailable"),
        ] {
            assert_eq!(classify_failure(Some(err)), st, "{err}");
        }
        assert_eq!(classify_failure(None), "unhealthy");
    }

    #[test]
    fn candidates_not_routable_until_probed() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let w = which_of(&["claude"]);
        discover(&c, &ctx(&w, &fake_run, &cache, &|| false)).unwrap();
        assert!(healthy_agents(&c).unwrap().is_empty());
        assert!(needs_probe(&c).unwrap().contains(&"claude:default@haiku".to_string()));
        record_probe(&c, "claude:default@haiku", true, &json!({})).unwrap();
        assert_eq!(healthy_agents(&c).unwrap().iter().map(|a| a["agent_id"].as_str().unwrap()).collect::<Vec<_>>(), ["claude:default@haiku"]);
        record_probe(&c, "claude:default@fable", false, &json!({"error": "requires usage credits"})).unwrap();
        assert_eq!(status(&c, "claude:default@fable"), "quota_unavailable");
        assert!(!needs_probe(&c).unwrap().contains(&"claude:default@fable".to_string()));
    }

    #[test]
    fn not_installed_keeps_identity_and_reinstall_reverifies() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let (w, none) = (which_of(&["agy"]), which_of(&[]));
        discover(&c, &ctx(&w, &fake_run, &cache, &|| false)).unwrap();
        record_probe(&c, "agy:default@default", true, &json!({})).unwrap();
        discover(&c, &ctx(&none, &fake_run, &cache, &|| false)).unwrap();
        assert_eq!(status(&c, "agy:default@default"), "not_installed");
        assert!(healthy_agents(&c).unwrap().is_empty());
        discover(&c, &ctx(&w, &fake_run, &cache, &|| false)).unwrap();
        assert_eq!(needs_probe(&c).unwrap(), ["agy:default@default"]);
    }

    #[test]
    fn temporarily_failed_reprobed_after_cooldown() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = codex_cache(d.path());
        let w = which_of(&["agy"]);
        discover(&c, &ctx(&w, &fake_run, &cache, &|| false)).unwrap();
        set_status(&c, "agy:default@default", "temporarily_failed", "429").unwrap();
        assert!(needs_probe(&c).unwrap().is_empty());
        c.execute("UPDATE agents SET status_at='2000-01-01T00:00:00.000000Z'", []).unwrap();
        assert_eq!(needs_probe(&c).unwrap(), ["agy:default@default"]);
    }

    #[test]
    fn variant_withdrawn_is_unsupported_and_offered_again_must_be_reprobed() {
        let (c, d) = (mem(), tempfile::tempdir().unwrap());
        let cache = d.path().join("c.json");
        let both = r#"{"models": [{"slug": "gpt-a", "visibility": "list"}, {"slug": "gpt-b", "visibility": "list"}]}"#;
        let only_a = r#"{"models": [{"slug": "gpt-a", "visibility": "list"}]}"#;
        let w = which_of(&["codex"]);
        let cx = ctx(&w, &fake_run, &cache, &|| false);
        std::fs::write(&cache, both).unwrap();
        discover(&c, &cx).unwrap();
        std::fs::write(&cache, only_a).unwrap();
        discover(&c, &cx).unwrap();
        assert_eq!(status(&c, "codex:default@gpt-b"), "unsupported");
        std::fs::write(&cache, both).unwrap();
        discover(&c, &cx).unwrap();
        assert_eq!(status(&c, "codex:default@gpt-b"), "unhealthy");
        assert!(needs_probe(&c).unwrap().contains(&"codex:default@gpt-b".to_string()));
    }

    #[test]
    fn prune_removes_only_unseen_unreferenced_agents() {
        let c = mem();
        let old = "2020-01-01T00:00:00.000000Z".to_string();
        for (aid, seen) in [("x:stale", old.clone()), ("x:fresh", db::now()), ("x:stale_with_champion", old.clone())] {
            c.execute("INSERT INTO agents(agent_id, adapter, display_name, provider, model, last_seen, created_at) VALUES (?,?,?,?,?,?,?)",
                      rusqlite::params![aid, "x", aid, "p", "m", seen, seen]).unwrap();
        }
        c.execute("INSERT INTO champions(bucket, agent_id, since) VALUES ('b','x:stale_with_champion',?)", [&old]).unwrap();
        assert_eq!(prune(&c, PRUNE_AFTER_DAYS).unwrap(), ["x:stale"]);
    }

    #[test]
    fn agy_registers_every_listed_model_as_its_own_agent() {
        let run = |cmd: &[&str], _t: Duration| out(if cmd[1] == "models" { "gemini-3.8-flash-low\tFlash\nclaude-opus-4-6-thinking\tOpus\n" } else { "" });
        let cache = PathBuf::from("/nonexistent");
        let w = which_of(&[]);
        let v = variants("agy", &ctx(&w, &run, &cache, &|| false));
        let want: Vec<(String, String, i64)> = [("default", "default", 2), ("default", "gemini-3.8-flash-low", 1), ("default", "claude-opus-4-6-thinking", 3)]
            .iter().map(|(a, b, t)| (a.to_string(), b.to_string(), *t)).collect();
        assert_eq!(v, want);
    }

    #[test]
    fn opencode_v2_roles_come_from_debug_agents_and_an_empty_listing_never_withdraws_variants() {
        let agents = r#"[{"id": "build", "mode": "primary", "hidden": false}, {"id": "plan", "mode": "primary", "hidden": false},
                         {"id": "title", "mode": "primary", "hidden": true}, {"id": "explore", "mode": "subagent"}]"#;
        let v2 = |cmd: &[&str], _t: Duration| out(if cmd[1..3] == ["debug", "agents"] { agents } else { "usage text" });
        assert_eq!(opencode_agents(&v2), ["build", "plan"]);
        let nothing = |_: &[&str], _t: Duration| out("usage text");
        assert_eq!(opencode_agents(&nothing), ["build", "plan"]);
    }

    #[test]
    fn stale_negative_verdicts_are_reprobed_a_few_at_a_time() {
        let c = mem();
        for i in 0..10 {
            c.execute("INSERT INTO agents(agent_id, adapter, display_name, healthy, status, status_reason, status_at, last_seen, created_at)
                       VALUES (?,?,?,0,'unsupported','probe: bad flag','2026-01-01T00:00:00.000000Z',?, '2026-01-01T00:00:00.000000Z')",
                      rusqlite::params![format!("opencode:build@m{i}"), "opencode", "x", db::now()]).unwrap();
        }
        c.execute("INSERT INTO agents(agent_id, adapter, display_name, healthy, status, status_reason, status_at, last_seen, created_at)
                   VALUES ('opencode:build@gone','opencode','x',0,'unsupported','r','2026-01-01T00:00:00.000000Z',
                   '2026-01-01T00:00:00.000000Z','2026-01-01T00:00:00.000000Z')", []).unwrap();
        let due = needs_probe(&c).unwrap();
        assert_eq!(due.len() as i64, REPROBE_PER_PASS);
        assert!(!due.contains(&"opencode:build@gone".to_string()));
    }

    fn pooled(c: &Connection, id: &str, adapter: &str, model: &str) {
        agent(c, id, 0);
        c.execute("UPDATE agents SET adapter=?, model=? WHERE agent_id=?", [adapter, model, id]).unwrap();
    }
    const LIMIT: &str = "Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.";

    #[test]
    fn quota_marks_the_whole_pool_not_one_variant() {
        let c = mem();
        pooled(&c, "opencode:build@opencode/beam-free", "opencode", "opencode/beam-free");
        pooled(&c, "opencode:build@opencode/glm-free", "opencode", "opencode/glm-free");
        pooled(&c, "opencode:build@opencode-go/glm", "opencode", "opencode-go/glm"); // a different allowance
        agent(&c, "codex:default@gpt", 0);
        let hit = set_pool_status(&c, "opencode:build@opencode/beam-free", "quota_unavailable", LIMIT).unwrap();
        assert_eq!(hit, ["opencode:build@opencode/glm-free"]);
        let healthy: HashSet<String> = healthy_agents(&c).unwrap().iter().map(|a| a["agent_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(healthy, ["opencode:build@opencode-go/glm", "codex:default@gpt"].iter().map(|s| s.to_string()).collect());
    }

    #[test]
    fn non_quota_failure_stays_on_one_agent() {
        let c = mem();
        pooled(&c, "opencode:build@opencode/a", "opencode", "opencode/a");
        pooled(&c, "opencode:build@opencode/b", "opencode", "opencode/b");
        assert!(set_pool_status(&c, "opencode:build@opencode/a", "temporarily_failed", "429").unwrap().is_empty());
        assert_eq!(healthy_agents(&c).unwrap().iter().map(|a| a["agent_id"].as_str().unwrap().to_string()).collect::<Vec<_>>(), ["opencode:build@opencode/b"]);
    }

    #[test]
    fn agy_quota_is_one_account_pool_and_a_probe_cannot_reopen_it() {
        const AGY_LIMIT: &str = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 138h6m35s.";
        assert!(quota_reset_at("no window here").is_none());
        assert!(quota_reset_at(AGY_LIMIT).unwrap() > db::now());
        let c = mem();
        pooled(&c, "agy:default@default", "agy", "default");
        pooled(&c, "agy:default@opus", "agy", "claude-opus-4-6-thinking");
        assert_eq!(set_pool_status(&c, "agy:default@default", "quota_unavailable", AGY_LIMIT).unwrap(), ["agy:default@opus"]);
        assert!(quota_blocked(&c, "agy:default@opus").unwrap());
        record_probe(&c, "agy:default@opus", true, &json!({})).unwrap();
        assert!(healthy_agents(&c).unwrap().is_empty());
        assert!(!needs_probe(&c).unwrap().contains(&"agy:default@opus".to_string()));
    }

    #[test]
    fn opencode_windows_parse_and_codex_cache_readers() {
        let o = "opencode/a\n{\n  \"id\": \"a\",\n  \"limit\": {\"context\": 200000, \"output\": 1}\n}\nopencode/b\n{\"limit\": {}}\n";
        let fake = |_: &[&str], _t: Duration| out(o);
        assert_eq!(opencode_windows(&fake), HashMap::from([("opencode/a".to_string(), 200000)]));
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.json");
        std::fs::write(&p, r#"{"models": [{"slug": "gpt-x-sol", "visibility": "list", "context_window": 1000, "display_name": "X"}, {"slug": "y", "visibility": "list"}]}"#).unwrap();
        assert_eq!(codex_windows(&p), HashMap::from([("gpt-x-sol".to_string(), 1000)]));
        assert_eq!(codex_models(&p), [("gpt-x-sol".to_string(), 3), ("y".to_string(), 2)]);
        let inv = model_inventory(&p, &|_: &[&str], _t: Duration| out(""), Duration::from_secs(300));
        assert_eq!(inv["codex"][0], json!({"slug": "gpt-x-sol", "name": "X", "context": 1000}));
    }

    #[test]
    fn health_reasons() {
        let h = |st: &str, reason: &str| health(&json!({"status": st, "status_reason": reason, "status_at": db::now(), "metadata": {}}));
        assert_eq!(h("healthy", "ok")["status_reason"], Value::Null);
        assert_eq!(h("not_installed", "x")["status_reason"], "CLI not installed");
        assert_eq!(h("unsupported", "model not found")["status_reason"], "model not offered by this CLI or account");
        assert_eq!(h("unhealthy", "")["status_reason"], "unhealthy: no error recorded");
        assert_eq!(h("unhealthy", "weird")["status_reason_raw"], "weird");
        let old = health(&json!({"status": "healthy", "status_reason": "", "status_at": "2000-01-01T00:00:00.000000Z", "metadata": {}}));
        assert_eq!(old["status_reason"], "probe stale: last verified over a day ago");
    }
}
