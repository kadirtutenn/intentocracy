//! Human titles for intents: a short title + one-sentence summary for the UI (port of titles.py).
//!
//! Never Ollaya (it is never a generator). The cheapest healthy agent that the runtime itself guarantees read-only
//! (haiku/flash/luna class preferred) is asked once per intent, in an empty temp dir (no worktree, no project access),
//! under hard caps. Any miss falls back to a deterministic heuristic. Intake never waits for this.
use crate::adapters::{self, ExecResult};
use crate::db::{self, EventRefs};
use crate::error::Result;
use crate::registry;
use crate::security::redact;
use crate::util::{char_slice, iso_in, py_str};
use regex::Regex;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

pub const TIMEOUT_S: i64 = 45;
pub const MAX_PER_HOUR: i64 = 20;
pub const DAILY_TOKENS: i64 = 150_000;
/// pessimistic charge when a runtime reports no usage
pub const UNKNOWN_TOKENS: i64 = 3_000;
pub const BATCH: i64 = 3;
pub const PREFER: [&str; 3] = ["haiku", "flash", "luna"];

/// The two caps (tests lower them; Python monkeypatches the module constants).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_per_hour: i64,
    pub daily_tokens: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_per_hour: MAX_PER_HOUR, daily_tokens: DAILY_TOKENS }
    }
}

/// `execute(agent, prompt, workdir, write, timeout_s)`: injected; the default runs the real adapter.
pub type Exec<'a> = dyn Fn(&Value, &str, &Path, bool, i64) -> Result<ExecResult> + 'a;

pub fn default_exec(agent: &Value, prompt: &str, workdir: &Path, write: bool, timeout_s: i64) -> Result<ExecResult> {
    adapters::execute(agent, prompt, workdir, write, timeout_s, None, None, &[])
}

static BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":|\n|[.!?](?:\s|$)").unwrap());
static SENTENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.!?](?:\s|$)").unwrap());

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Title = text before the first ':' / newline / sentence end (<= 70 chars); summary = the next sentence.
pub fn heuristic(text: &str) -> (String, Option<String>) {
    let t = text.trim();
    let (head, rest) = match BREAK.find(t) {
        Some(m) => (&t[..m.start()], &t[m.end()..]),
        None => (t, ""),
    };
    let mut head = squash(head);
    if head.is_empty() {
        head = squash(t);
    }
    if head.chars().count() > 70 {
        let cut = char_slice(&head, 0, 70);
        let r = cut.rsplit_once(' ').map_or(cut.clone(), |(a, _)| a.to_string());
        head = if r.is_empty() { cut } else { r };
    }
    let rest = squash(rest);
    let summ = match SENTENCE.find(&rest) {
        Some(m) => &rest[..m.end()],
        None => &rest[..],
    };
    let summ = char_slice(summ.trim(), 0, 200);
    (head, (!summ.is_empty()).then_some(summ))
}

pub fn pick_agent(conn: &Connection) -> Result<Option<Value>> {
    let ok: Vec<Value> = registry::healthy_agents(conn)?.into_iter()
        .filter(|a| adapters::adapter(a["adapter"].as_str().unwrap_or("")).is_some() && a["enforces"].as_array().is_some_and(|e| e.iter().any(|x| x == "read"))).collect();
    let key = |a: &Value| -> (usize, i64, String) {
        let id = a["agent_id"].as_str().unwrap_or("");
        let low = id.to_lowercase();
        let pref = PREFER.iter().position(|k| low.contains(k)).unwrap_or(PREFER.len());
        let tier = a["metadata"].get("tier").and_then(Value::as_i64).unwrap_or(4);
        (pref, tier, id.to_string())
    };
    Ok(ok.into_iter().min_by_key(key))
}

/// `(title, summary)` from the first JSON object in `text` that has a non-empty string `title`.
pub fn parse(text: Option<&str>) -> Option<(String, Option<String>)> {
    let text = text.filter(|t| !t.is_empty())?;
    let mut i = 0;
    while let Some(off) = text[i..].find('{') {
        let at = i + off;
        let mut it = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>();
        match it.next() {
            Some(Ok(obj)) => {
                let end = at + it.byte_offset();
                if let Some(title) = obj.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
                    let s = obj.get("summary").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                    return Some((char_slice(title, 0, 120), s.map(|s| char_slice(s, 0, 300))));
                }
                i = end;
            }
            _ => i = at + 1,
        }
    }
    None
}

/// None when the titler may call an agent now, else why not.
pub fn budget_left(conn: &Connection, lim: &Limits) -> Result<Option<String>> {
    let n: i64 = conn.prepare_cached("SELECT count(*) FROM events WHERE kind='titles.agent' AND ts >= ?")?.query_row([iso_in(-60.0)], |r| r.get(0))?;
    if n >= lim.max_per_hour {
        return Ok(Some(format!("hourly cap ({} calls)", lim.max_per_hour)));
    }
    let spent: f64 = conn.prepare_cached("SELECT COALESCE(SUM(json_extract(payload,'$.tokens')),0) FROM events WHERE kind='titles.agent' AND ts >= ?")?
        .query_row([iso_in(-24.0 * 60.0)], |r| r.get(0))?;
    Ok((spent >= lim.daily_tokens as f64).then(|| format!("daily token budget ({})", lim.daily_tokens)))
}

fn ask(conn: &Connection, agent: &Value, text: &str, execute: &Exec<'_>) -> Result<Option<(String, Option<String>)>> {
    let wd = crate::util::TempDir::new("intentocracy-title-")?;
    let prompt = format!(
        "Name this software task for a task list. Do not use tools and do not do the task. Reply with ONE JSON object only: {{\"title\": \"<= 8 words, imperative, in the SAME language as the request\", \"summary\": \"<= 1 sentence, same language\"}}.\n\nREQUEST:\n{}",
        char_slice(&redact(text), 0, 1500));
    let res = execute(agent, &prompt, &wd.0, false, TIMEOUT_S)?;
    drop(wd);
    let tokens = res.usage.get("total_tokens").filter(|t| !t.is_null()).and_then(|t| t.as_i64().or_else(|| t.as_f64().map(|f| f as i64)));
    let aid = agent["agent_id"].as_str();
    db::record_event(conn, "titles.agent", Some(&json!({"agent_id": aid, "ok": res.error.is_none(), "tokens": tokens.unwrap_or(UNKNOWN_TOKENS), "error": res.error})),
                     &EventRefs { agent_id: aid, ..Default::default() }, true)?;
    Ok(if res.error.is_some() { None } else { parse(res.final_text.as_deref()) })
}

/// Title up to `limit` untitled intents, newest first. Returns counts and why agent calls were skipped.
pub fn run_batch(conn: &Connection, limit: i64, heuristic_only: bool, execute: &Exec<'_>, lim: &Limits) -> Result<Value> {
    let (mut n_agent, mut n_heur, mut skipped) = (0, 0, None::<String>);
    let mut agent = if heuristic_only { None } else { pick_agent(conn)? };
    if !heuristic_only && agent.is_none() {
        skipped = Some("no healthy read-only agent".to_string());
    }
    let rows: Vec<(String, String)> = conn.prepare_cached("SELECT intent_id, raw_request FROM intents WHERE title IS NULL ORDER BY created_at DESC LIMIT ?")?
        .query_map([limit], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
    for (iid, text) in rows {
        let mut got: Option<(String, Option<String>)> = None;
        let mut source = "heuristic".to_string();
        if let Some(a) = agent.clone() {
            if let Some(why) = budget_left(conn, lim)? {
                skipped = Some(why);
                agent = None;
            } else {
                got = ask(conn, &a, &text, execute).ok().flatten(); // titles must never raise into the daemon
                source = format!("agent:{}", py_str(&a["agent_id"]));
            }
        }
        let got = got.unwrap_or_else(|| {
            source = "heuristic".into();
            heuristic(&text)
        });
        conn.execute("UPDATE intents SET title=?, summary=?, title_source=? WHERE intent_id=? AND title IS NULL", params![got.0, got.1, source, iid])?;
        if source == "heuristic" { n_heur += 1 } else { n_agent += 1 }
    }
    Ok(json!({"agent": n_agent, "heuristic": n_heur, "skipped": skipped}))
}

pub fn backfill(conn: &Connection, limit: i64, heuristic_only: bool) -> Result<Value> {
    run_batch(conn, limit, heuristic_only, &default_exec, &Limits::default())
}

/// Daemon thread body: a small batch every 2 minutes, never while paused (one tiny capped call; not gated on foreground
/// work so titles appear while a task runs). `wait(delay)` blocks up to `delay` and returns true once the daemon is
/// stopping; `open` gives a fresh connection per batch.
pub fn run_loop(wait: &dyn Fn(Duration) -> bool, paused: &dyn Fn() -> bool, open: &dyn Fn() -> Result<Connection>, batch: &dyn Fn(&Connection) -> Result<Value>) {
    let mut delay = 60;
    while !wait(Duration::from_secs(delay)) {
        delay = 120;
        if paused() {
            continue;
        }
        if let Ok(conn) = open() {
            let _ = batch(&conn); // the titler must never take the plane down
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem};
    use std::cell::RefCell;

    fn intent(c: &Connection, text: &str, title: Option<&str>, ago: u32) -> String {
        let iid = db::new_id("int");
        let t = db::now();
        let ts = format!("{}{:02}.000000Z", &t[..t.len() - 8], ago);
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at, title) VALUES (?,?,?,?,?,?)", params![iid, text, text, "low", ts, title]).unwrap();
        iid
    }

    #[test]
    fn heuristic_titles() {
        assert_eq!(heuristic("Fix the login bug: users get 500 on submit. Check logs."), ("Fix the login bug".to_string(), Some("users get 500 on submit.".to_string())));
        assert_eq!(heuristic("Do X. Then Y happens. Z."), ("Do X".to_string(), Some("Then Y happens.".to_string())));
        let (t, s) = heuristic(&"word ".repeat(40));
        assert!(t.chars().count() <= 70 && s.is_none());
        assert_eq!(heuristic("Satır bir\nikinci satır"), ("Satır bir".to_string(), Some("ikinci satır".to_string())));
    }

    #[test]
    fn parse_finds_the_first_titled_object() {
        assert_eq!(parse(Some("noise {\"x\": 1} then {\"title\": \" T \", \"summary\": \"S\"}")), Some(("T".to_string(), Some("S".to_string()))));
        assert_eq!(parse(Some("{\"title\": \"  \"} {\"title\": \"B\"}")), Some(("B".to_string(), None)));
        assert_eq!(parse(Some("no json")), None);
        assert_eq!(parse(None), None);
    }

    struct Fake {
        text: String,
        error: Option<String>,
        tokens: i64,
        calls: RefCell<Vec<(String, bool, i64)>>,
    }
    impl Fake {
        fn new() -> Fake {
            Fake { text: "{\"title\": \"Fix login bug\", \"summary\": \"Users get a 500.\"}".into(), error: None, tokens: 100, calls: RefCell::new(vec![]) }
        }
        fn run(&self, c: &Connection, limit: i64, heuristic_only: bool, lim: &Limits) -> Value {
            let ex = |a: &Value, _p: &str, _w: &Path, write: bool, t: i64| -> Result<ExecResult> {
                self.calls.borrow_mut().push((a["agent_id"].as_str().unwrap().to_string(), write, t));
                let mut r = ExecResult::new(Some(0), "", "", 0.1);
                r.final_text = Some(self.text.clone());
                r.usage = json!({"total_tokens": self.tokens});
                r.error = self.error.clone();
                Ok(r)
            };
            run_batch(c, limit, heuristic_only, &ex, lim).unwrap()
        }
    }

    #[test]
    fn agent_pick_and_titles() {
        let c = mem();
        agent(&c, "claude:default@sonnet", 0);
        agent(&c, "claude:default@haiku", 0);
        agent(&c, "opencode:plan@x", 0);
        c.execute("UPDATE agents SET enforces='[]' WHERE agent_id='opencode:plan@x'", []).unwrap(); // cannot guarantee read-only: never picked
        let a = intent(&c, "fix login", None, 0);
        let ex = Fake::new();
        let out = ex.run(&c, BATCH, false, &Limits::default());
        assert_eq!(out["agent"], 1);
        assert_eq!(*ex.calls.borrow(), [("claude:default@haiku".to_string(), false, TIMEOUT_S)]);
        let row: (String, String, String) = c.query_row("SELECT title, summary, title_source FROM intents WHERE intent_id=?", [&a], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(row, ("Fix login bug".into(), "Users get a 500.".into(), "agent:claude:default@haiku".into()));
        assert_eq!(ex.run(&c, BATCH, false, &Limits::default())["agent"], 0); // already titled: no second call
    }

    #[test]
    fn caller_title_never_overwritten_and_newest_first() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        let keep = intent(&c, "a", Some("Mine"), 0);
        let (old, new) = (intent(&c, "old", None, 1), intent(&c, "new", None, 5));
        Fake::new().run(&c, 1, false, &Limits::default());
        let title = |id: &str| -> Option<String> { c.query_row("SELECT title FROM intents WHERE intent_id=?", [id], |r| r.get(0)).unwrap() };
        assert_eq!(title(&keep).as_deref(), Some("Mine"));
        assert!(title(&new).is_some() && title(&old).is_none());
    }

    #[test]
    fn failure_and_no_agent_fall_back() {
        let c = mem();
        let i = intent(&c, "Do thing: details here.", None, 0);
        let out = Fake::new().run(&c, BATCH, false, &Limits::default()); // no agent registered
        assert_eq!(out, json!({"agent": 0, "heuristic": 1, "skipped": "no healthy read-only agent"}));
        let src = |id: &str| -> String { c.query_row("SELECT title_source FROM intents WHERE intent_id=?", [id], |r| r.get(0)).unwrap() };
        assert_eq!(src(&i), "heuristic");
        agent(&c, "claude:default@haiku", 0);
        intent(&c, "Other. More.", None, 0);
        let mut boom = Fake::new();
        boom.error = Some("boom".into());
        assert_eq!(boom.run(&c, BATCH, false, &Limits::default())["heuristic"], 1);
        let k = intent(&c, "Third. Bits.", None, 0);
        let mut nojson = Fake::new();
        nojson.text = "no json".into();
        assert_eq!(nojson.run(&c, BATCH, false, &Limits::default())["heuristic"], 1);
        assert_eq!(src(&k), "heuristic");
        let ex = Fake::new();
        intent(&c, "Fourth", None, 0);
        assert_eq!(ex.run(&c, BATCH, true, &Limits::default())["heuristic"], 1);
        assert!(ex.calls.borrow().is_empty());
    }

    #[test]
    fn hourly_and_daily_caps() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        for n in 0..4 {
            intent(&c, &format!("task {n}"), None, 0);
        }
        let ex = Fake::new();
        let out = ex.run(&c, 4, false, &Limits { max_per_hour: 2, ..Default::default() });
        assert!(ex.calls.borrow().len() == 2 && out["agent"] == 2 && out["heuristic"] == 2 && out["skipped"].as_str().unwrap().contains("hourly"));
        intent(&c, "more", None, 0);
        let ex2 = Fake::new();
        let out = ex2.run(&c, BATCH, false, &Limits { max_per_hour: 99, daily_tokens: 150 }); // 2 calls x 100 tokens already spent
        assert!(out["skipped"].as_str().unwrap().contains("daily") && ex2.calls.borrow().is_empty());
    }

    #[test]
    fn loop_skips_when_paused() {
        let calls = std::cell::Cell::new(0);
        let ticks = std::cell::Cell::new(0);
        let wait = |_: Duration| { ticks.set(ticks.get() + 1); ticks.get() > 1 };
        run_loop(&wait, &|| true, &|| Ok(mem()), &|_| { calls.set(calls.get() + 1); Ok(json!({})) });
        assert_eq!(calls.get(), 0);
        let ticks2 = std::cell::Cell::new(0);
        run_loop(&|_| { ticks2.set(ticks2.get() + 1); ticks2.get() > 1 }, &|| false, &|| Ok(mem()), &|_| { calls.set(calls.get() + 1); Ok(json!({})) });
        assert_eq!(calls.get(), 1);
    }
}
