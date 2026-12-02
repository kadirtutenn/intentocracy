//! Port of priors.py: external benchmark priors (Artificial Analysis), the starting guess for every agent, refreshed
//! weekly. epistemic='external': never verified by this system; unknown stays null (never 0).
//!
//! Deviations: the file location is explicit (`home`) instead of read from the environment on every call, the seed is
//! embedded (`include_str!`), model order is preserved (Vec) because `GET /priors` lists models in file order, and HTTPS
//! fetches go through `curl` (the crate's ureq has no TLS); fetchers/listers are injectable.
use crate::db;
use crate::error::Result;
use chrono::{DateTime, Duration as Dur, Utc};
use regex::Regex;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

pub const SOURCE: &str = "https://artificialanalysis.ai/models";
pub const SEED_JSON: &str = include_str!("../../../src/intentocracy/benchmark_priors.json");
pub const REFRESH_EVERY_DAYS: i64 = 7;
pub const FETCH_TIMEOUT_S: f64 = 10.0;
pub const TOTAL_BUDGET_S: f64 = 120.0;
pub const STRENGTH: f64 = 6.0;
pub const P_LO: f64 = 0.3;
pub const P_HI: f64 = 0.8;
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
pub const TERMINAL_BUCKETS: [&str; 5] = ["code_repo_change", "code_small_edit", "debugging", "testing", "devops"];
pub const BUCKETS: [&str; 15] = ["architecture", "code_repo_change", "code_review", "code_small_edit", "debugging", "devops", "extraction",
    "implementation", "other", "planning", "research", "testing", "verification", "writing", "data_analysis"];
pub const METRICS: [&str; 5] = ["intelligence_index", "terminal_bench_40", "cost_per_task", "output_speed", "time_per_task"];
const KEYS: [(&str, &[&str]); 5] = [
    ("intelligence_index", &["intelligenceIndex"]), ("terminal_bench_40", &["terminalBench40"]),
    ("cost_per_task", &["intelligenceIndexCostPerTask", "costPerTask"]), ("output_speed", &["medianOutputSpeed"]),
    ("time_per_task", &["intelligenceIndexTimePerTask"]),
];
const CLAUDE_ALIASES: [(&str, &str); 4] = [("opus", "claude-opus-5-5"), ("sonnet", "claude-sonnet-5-5"), ("haiku", "claude-haiku-5-5"), ("fable", "claude-fable-5-1")];

static LOCK: Mutex<()> = Mutex::new(());

pub type Metrics = Map<String, Value>;
/// alias -> entry, in file order.
pub type Models = Vec<(String, Metrics)>;

#[derive(Debug, Clone, Default)]
pub struct Priors {
    /// every top-level key except `models` (source, attempted_at, fetched_at, ...)
    pub top: Map<String, Value>,
    pub models: Models,
}

struct Ordered(Models);
impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a map") }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut a: A) -> std::result::Result<Ordered, A::Error> {
                let mut v = Vec::new();
                while let Some((k, x)) = a.next_entry::<String, Value>()? {
                    let m = match x { Value::Object(m) => m, _ => Map::new() };
                    v.retain(|(e, _): &(String, Metrics)| *e != k);
                    v.push((k, m));
                }
                Ok(Ordered(v))
            }
        }
        d.deserialize_map(V)
    }
}
#[derive(Deserialize)]
struct Doc {
    models: Ordered,
}

impl Priors {
    pub fn parse(text: &str) -> Option<Priors> {
        let Value::Object(mut top) = serde_json::from_str::<Value>(text).ok()? else { return None };
        let models = serde_json::from_str::<Doc>(text).ok()?.models.0;
        top.remove("models");
        Some(Priors { top, models })
    }

    pub fn seed() -> Priors {
        Priors::parse(SEED_JSON).expect("embedded seed")
    }

    pub fn get(&self, k: &str) -> Option<&Value> {
        self.top.get(k).filter(|v| !v.is_null())
    }

    /// The JSON the file holds (models as an object; key order sorted).
    pub fn to_value(&self) -> Value {
        let mut m = self.top.clone();
        m.insert("models".into(), Value::Object(self.models.iter().map(|(k, v)| (k.clone(), Value::Object(v.clone()))).collect()));
        Value::Object(m)
    }

    /// `json.dumps(data, indent=2)` with models kept in order.
    fn dump(&self) -> String {
        let ind = |s: String, n: usize| s.replace('\n', &format!("\n{}", " ".repeat(n)));
        let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap();
        let mut parts: Vec<String> = self.top.iter().map(|(k, v)| format!("  {}: {}", json!(k), ind(pretty(v), 2))).collect();
        let models = if self.models.is_empty() { "{}".to_string() } else {
            let inner: Vec<String> = self.models.iter().map(|(k, v)| format!("    {}: {}", json!(k), ind(pretty(&Value::Object(v.clone())), 4))).collect();
            format!("{{\n{}\n  }}", inner.join(",\n"))
        };
        parts.push(format!("  \"models\": {models}"));
        format!("{{\n{}\n}}", parts.join(",\n"))
    }

    #[cfg(test)]
    fn model(&self, alias: &str) -> Option<&Metrics> {
        self.models.iter().find(|(k, _)| k == alias).map(|(_, m)| m)
    }
}

pub fn bucket_metric(bucket: &str) -> &'static str {
    if TERMINAL_BUCKETS.contains(&bucket) { "terminal_bench_40" } else { "intelligence_index" }
}

pub fn path(home: &Path) -> PathBuf {
    home.join("benchmark_priors.json")
}

pub fn load(home: &Path) -> Priors {
    if let Some(p) = std::fs::read_to_string(path(home)).ok().and_then(|t| Priors::parse(&t)) {
        return p;
    }
    Priors::parse(SEED_JSON).unwrap_or_else(|| Priors { top: Map::from_iter([("source".to_string(), json!(SOURCE))]), models: vec![] })
}

pub fn save(home: &Path, data: &Priors) -> Result<()> {
    let p = path(home);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, data.dump())?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

static RE_TRAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-(free|preview|thinking|contributor)$").unwrap());
static RE_EFFORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-(low|medium|high)$").unwrap());

/// Runtime model name -> AA slug guess: 'opencode/deepseek-v4.1-flash-free' -> 'deepseek-v4-1-flash'. A wrong guess just
/// finds no page (stays unknown).
pub fn slug_for(model: &str) -> Option<String> {
    let m = model.rsplit('/').next().unwrap_or("").to_lowercase();
    if let Some((_, v)) = CLAUDE_ALIASES.iter().find(|(k, _)| *k == m) {
        return Some(v.to_string());
    }
    if m == "default" {
        return None;
    }
    let m = RE_TRAIL.replace(&m, "");
    let m = RE_EFFORT.replace(&m, ""); // effort suffixes only: "-max" is part of names like qwen3.8-max
    let m = RE_TRAIL.replace(&m, "");
    let m = m.replace('.', "-");
    (!m.is_empty()).then_some(m)
}

/// Agent id 'runtime:role@model' -> alias key: the model itself, its effort-free base, or its AA slug.
pub fn alias_for(agent_id: &str, models: &Models) -> Option<String> {
    let model = agent_id.split_once('@').map(|(_, m)| m).unwrap_or(agent_id);
    [Some(model.to_string()), Some(RE_EFFORT.replace(model, "").into_owned()), slug_for(model)]
        .into_iter().flatten().find(|c| !c.is_empty() && models.iter().any(|(k, _)| k == c))
}

/// alias -> metric -> min-max normalised 0..1 across models with a known value (None if < 2 distinct values).
pub fn scores(models: &Models) -> HashMap<String, HashMap<&'static str, Option<f64>>> {
    let mut out: HashMap<String, HashMap<&'static str, Option<f64>>> = models.iter().map(|(a, _)| (a.clone(), HashMap::new())).collect();
    for m in ["intelligence_index", "terminal_bench_40", "output_speed"] {
        let known: HashMap<&str, f64> = models.iter().filter_map(|(a, v)| v.get(m).filter(|x| x.is_number()).and_then(Value::as_f64).map(|x| (a.as_str(), x))).collect();
        let lo = known.values().copied().fold(f64::INFINITY, f64::min);
        let hi = known.values().copied().fold(f64::NEG_INFINITY, f64::max);
        let (lo, hi) = if known.is_empty() { (0.0, 0.0) } else { (lo, hi) };
        for (a, _) in models {
            out.get_mut(a).unwrap().insert(m, known.get(a.as_str()).filter(|_| hi > lo).map(|k| (k - lo) / (hi - lo)));
        }
    }
    out
}

pub fn score(agent_id: &str, bucket: &str, models: &Models) -> Option<f64> {
    let alias = alias_for(agent_id, models)?;
    scores(models)[&alias][bucket_metric(bucket)]
}

/// AA median output speed, min-max normalised 0..1 across known models (None = unknown).
pub fn speed(agent_id: &str, models: &Models) -> Option<f64> {
    let alias = alias_for(agent_id, models)?;
    scores(models)[&alias]["output_speed"]
}

pub fn beta_for(score: f64) -> (f64, f64) {
    let p = P_LO + (P_HI - P_LO) * score.clamp(0.0, 1.0);
    (STRENGTH * p, STRENGTH * (1.0 - p))
}

static KEY_RES: LazyLock<Vec<(&'static str, Vec<(Regex, Regex)>)>> = LazyLock::new(|| {
    KEYS.iter().map(|(m, ks)| (*m, ks.iter().map(|k| (
        Regex::new(&format!(r#""{k}"\s*:"#)).unwrap(),
        Regex::new(&format!(r#""{k}"\s*:\s*(-?\d+(?:\.\d+)?)"#)).unwrap())).collect())).collect()
});

fn unescape(html: &str) -> String {
    html.replace("\\\"", "\"").replace("\\\\", "\\")
}

/// Metrics of the FIRST model object in the page's backslash-escaped embedded JSON (absent -> null).
pub fn parse_page(html: &str) -> Metrics {
    parse_text(&unescape(html))
}

/// index of the innermost `{` enclosing byte `from` (scanning back), if any
fn enclosing(text: &[u8], from: usize) -> Option<usize> {
    let mut depth = 0i32;
    for i in (0..=from.min(text.len().saturating_sub(1))).rev() {
        depth += i32::from(text[i] == b'}') - i32::from(text[i] == b'{');
        if depth < 0 {
            return Some(i);
        }
    }
    None
}

fn parse_text(text: &str) -> Metrics {
    let mut out: Metrics = METRICS.iter().map(|m| (m.to_string(), Value::Null)).collect();
    let first = KEY_RES.iter().flat_map(|(_, ks)| ks.iter()).filter_map(|(re, _)| re.find(text).map(|m| m.start())).min();
    let Some(first) = first else { return out };
    let b = text.as_bytes();
    let start = enclosing(b, first).unwrap_or(0);
    let mut depth = 0i32;
    let mut end = b.len();
    for (i, c) in b.iter().enumerate().skip(start) {
        depth += i32::from(*c == b'{') - i32::from(*c == b'}');
        if depth == 0 {
            end = i + 1;
            break;
        }
    }
    let obj = &text[start..end];
    for (metric, ks) in KEY_RES.iter() {
        for (_, re) in ks {
            if let Some(c) = re.captures(obj) {
                out.insert(metric.to_string(), json!(c[1].parse::<f64>().unwrap_or(0.0)));
                break;
            }
        }
    }
    out
}

static ANCHOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""intelligenceIndexIsEstimated""#).unwrap());
static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^\{"id":"[^"]*","slug":"([^"]+)""#).unwrap());

/// The /models listing: slug -> metrics for every full model record embedded in the page.
pub fn parse_list(html: &str) -> BTreeMap<String, Metrics> {
    let text = unescape(html);
    let mut out = BTreeMap::new();
    for a in ANCHOR.find_iter(&text) {
        let Some(start) = enclosing(text.as_bytes(), a.start()) else { continue };
        let head = crate::util::char_slice(&text[start..], 0, 200);
        let Some(c) = HEAD.captures(&head) else { continue };
        out.entry(c[1].to_string()).or_insert_with(|| parse_text(&crate::util::char_slice(&text[start..], 0, 40000)));
    }
    out
}

fn http_get(url: &str, timeout_s: f64) -> std::io::Result<String> {
    let t = format!("{}", timeout_s as u64);
    let out = crate::registry::system_run(&["curl", "-sS", "-f", "-L", "-m", &t, "-A", UA, url], std::time::Duration::from_secs_f64(timeout_s + 5.0))?;
    if out.code != 0 {
        return Err(std::io::Error::other(out.stderr.trim().to_string()));
    }
    Ok(out.stdout)
}

pub fn fetch_list() -> std::io::Result<BTreeMap<String, Metrics>> {
    Ok(parse_list(&http_get(SOURCE, FETCH_TIMEOUT_S * 3.0)?))
}

pub fn fetch(slug: &str) -> std::io::Result<Metrics> {
    Ok(parse_page(&http_get(&format!("{SOURCE}/{slug}"), FETCH_TIMEOUT_S)?))
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc))
}

pub fn due(attempted_at: Option<&str>, now: Option<DateTime<Utc>>) -> bool {
    let Some(last) = attempted_at.filter(|s| !s.is_empty()) else { return true };
    match parse_ts(last) {
        None => true,
        Some(t) => now.unwrap_or_else(Utc::now) - t >= Dur::days(REFRESH_EVERY_DAYS),
    }
}

pub fn next_refresh_at(data: &Priors) -> Option<String> {
    let t = parse_ts(data.get("attempted_at")?.as_str()?)?;
    Some((t + Dur::days(REFRESH_EVERY_DAYS)).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string())
}

pub type Fetcher<'a> = dyn Fn(&str) -> std::io::Result<Metrics> + 'a;
pub type Lister<'a> = dyn Fn() -> std::io::Result<BTreeMap<String, Metrics>> + 'a;

/// Per-slug failures keep the previous values; an empty parse never overwrites known numbers with null. `agents`:
/// registered agent ids; each one's model gets an entry (slug guessed by `slug_for`). `lister`: the one-request listing.
pub fn refresh(home: &Path, fetcher: &Fetcher, clock: &dyn Fn() -> f64, agents: &[String], lister: Option<&Lister>) -> Result<Value> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = load(home);
    let seed = Priors::seed().models;
    let slug_of = |m: &Metrics| m.get("slug").filter(|v| crate::security::truthy(v)).cloned();
    data.models.retain(|(a, m)| slug_of(m).is_some() || seed.iter().any(|(s, _)| s == a)); // legacy "no slug" placeholders
    for (alias, m) in &seed {
        let want = m.get("slug").cloned().unwrap_or(Value::Null);
        match data.models.iter_mut().find(|(a, _)| a == alias) {
            Some((_, cur)) => {
                if cur.get("slug").cloned().unwrap_or(Value::Null) != want {
                    *cur = Map::from_iter([("slug".to_string(), want)]); // a changed slug drops stale numbers
                }
            }
            None => data.models.push((alias.clone(), Map::from_iter([("slug".to_string(), want)]))),
        }
    }
    for agent_id in agents {
        if alias_for(agent_id, &data.models).is_none() {
            if let Some(sl) = slug_for(agent_id.rsplit('@').next().unwrap_or(agent_id)) {
                data.models.retain(|(a, _)| *a != sl);
                data.models.push((sl.clone(), Map::from_iter([("slug".to_string(), json!(sl))])));
            }
        }
    }
    let t0 = clock();
    let mut errors: Map<String, Value> = Map::new();
    let mut updated = 0;
    let mut listing = BTreeMap::new();
    if let Some(l) = lister {
        match l() {
            Ok(x) => listing = x,
            Err(e) => { errors.insert("_listing".into(), json!(format!("OSError: {e}"))); } // per-model pages are still tried
        }
    }
    for (alias, m) in data.models.iter_mut() {
        let Some(slug) = slug_of(m).and_then(|v| v.as_str().map(str::to_string)) else { continue };
        if !listing.contains_key(&slug) && clock() - t0 > TOTAL_BUDGET_S {
            errors.insert(alias.clone(), json!("budget exhausted"));
            continue;
        }
        let got = match listing.get(&slug) {
            Some(g) => g.clone(),
            None => match fetcher(&slug) { // one dead page must not lose the others
                Ok(g) => g,
                Err(e) => { errors.insert(alias.clone(), json!(format!("OSError: {e}"))); continue; }
            },
        };
        if got.values().all(Value::is_null) {
            errors.insert(alias.clone(), json!("no metrics found in page"));
            continue;
        }
        for (k, v) in got {
            if !v.is_null() {
                m.insert(k, v);
            }
        }
        m.insert("source".into(), json!(format!("{SOURCE}/{slug}")));
        m.insert("fetched_at".into(), json!(db::now()));
        m.insert("epistemic".into(), json!("external"));
        updated += 1;
    }
    let at = db::now();
    data.top.insert("attempted_at".into(), json!(at));
    if updated > 0 {
        data.top.insert("fetched_at".into(), json!(at));
    }
    save(home, &data)?;
    Ok(json!({"updated": updated, "errors": errors}))
}

/// The GET /priors contract. `agents`: registered agent rows.
pub fn view(home: &Path, agents: &[Value]) -> Value {
    let data = load(home);
    let sc = scores(&data.models);
    let g = |m: &Metrics, k: &str| m.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "source": SOURCE, "fetched_at": data.top.get("fetched_at").cloned().unwrap_or(Value::Null), "next_refresh_at": next_refresh_at(&data),
        "bucket_metric": BUCKETS.iter().map(|b| (b.to_string(), json!(bucket_metric(b)))).collect::<Map<_, _>>(),
        "models": data.models.iter().map(|(a, m)| json!({"alias": a, "slug": g(m, "slug"), "intelligence_index": g(m, "intelligence_index"),
            "terminal_bench_40": g(m, "terminal_bench_40"), "cost_per_task": g(m, "cost_per_task"), "output_speed": g(m, "output_speed"),
            "time_per_task": g(m, "time_per_task"), "fetched_at": g(m, "fetched_at")})).collect::<Vec<_>>(),
        "agents": agents.iter().map(|ag| {
            let id = ag["agent_id"].as_str().unwrap_or_default();
            let al = alias_for(id, &data.models);
            json!({"agent_id": id, "alias": al, "family": id.split(':').next().unwrap_or(""),
                   "bucket_scores": BUCKETS.iter().map(|b| (b.to_string(), match &al { Some(a) => json!(sc[a][bucket_metric(b)]), None => Value::Null })).collect::<Map<_, _>>()})
        }).collect::<Vec<_>>(),
    })
}

/// One pass of the daemon loop: at most one refresh per week, never while paused (the caller schedules it hourly).
/// Never takes the plane down: refresh errors are swallowed like Python's `except Exception`.
pub fn tick(conn: &Connection, home: &Path, paused: bool) -> Option<Value> {
    if paused || !due(load(home).get("attempted_at").and_then(Value::as_str), None) {
        return None;
    }
    let run = || -> Result<Value> {
        let ids: Vec<String> = crate::registry::all_agents(conn)?.iter().filter_map(|a| a["agent_id"].as_str().map(str::to_string)).collect();
        let start = std::time::Instant::now();
        let res = refresh(home, &fetch, &|| start.elapsed().as_secs_f64(), &ids, Some(&fetch_list))?;
        db::record_event(conn, "priors.refresh", Some(&res), &Default::default(), true)?;
        Ok(res)
    };
    run().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;

    const PAGE: &str = r##"<script>self.__next_f.push([1,"{\"models\":[{\"slug\":\"glm-5-3\",\"intelligenceIndex\":52.5,\"terminalBench40\":31,\"intelligenceIndexCostPerTask\":0.42}, {\"intelligenceIndex\":99,\"terminalBench40\":88}]}"])</script>"##;
    const LIST: &str = r##"<script>self.__next_f.push([1,"[{"id":"u1","slug":"glm-5-3","name":"GLM-5.3","intelligenceIndex":44.7,"intelligenceIndexIsEstimated":false,"terminalBench40":0.42,"timescaleData":{"medianOutputSpeed":76.7}},{"id":"u2","slug":"deepseek-v4-1-flash","intelligenceIndex":39.4,"intelligenceIndexIsEstimated":false,"terminalBench40":0.27,"timescaleData":{"medianOutputSpeed":175.8}}]"])</script>"##;

    fn m(kv: &[(&str, Value)]) -> Metrics {
        kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }
    fn seed(home: &Path, models: Models, attempted: Option<&str>) {
        let top = m(&[("source", json!(SOURCE)), ("attempted_at", json!(attempted)), ("fetched_at", Value::Null)]);
        save(home, &Priors { top, models }).unwrap();
    }
    fn model<'a>(p: &'a Priors, a: &str) -> Option<&'a Metrics> {
        p.model(a)
    }
    fn ok(v: Value) -> std::io::Result<Metrics> {
        Ok(v.as_object().unwrap().clone())
    }

    #[test]
    fn parse_first_model_only_and_unknown_is_null() {
        let got = parse_page(PAGE);
        assert_eq!(Value::Object(got), json!({"intelligence_index": 52.5, "terminal_bench_40": 31.0, "cost_per_task": 0.42, "output_speed": null, "time_per_task": null}));
        assert!(parse_page("<html>nothing</html>").values().all(Value::is_null));
    }

    #[test]
    fn refresh_failure_keeps_previous_values() {
        let h = TempDir::new("pri-").unwrap();
        seed(&h.0, vec![("a".into(), m(&[("slug", json!("a")), ("intelligence_index", json!(10.0))])), ("b".into(), m(&[("slug", json!("b"))])), ("c".into(), m(&[("slug", Value::Null)]))], None);
        let fetch = |slug: &str| -> std::io::Result<Metrics> {
            if slug == "a" { return Err(std::io::Error::other("down")); }
            ok(json!({"intelligence_index": 5.0, "terminal_bench_40": null, "cost_per_task": null}))
        };
        let res = refresh(&h.0, &fetch, &|| 0.0, &[], None).unwrap();
        let p = load(&h.0);
        assert_eq!(model(&p, "a").unwrap()["intelligence_index"], 10.0);
        assert!(res["errors"].get("a").is_some());
        let b = model(&p, "b").unwrap();
        assert_eq!((&b["intelligence_index"], &b["epistemic"]), (&json!(5.0), &json!("external")));
        assert!(model(&p, "c").is_none() && p.get("fetched_at").is_some(), "slug-less placeholders outside the seed are pruned");
    }

    #[test]
    fn weekly_schedule_decision() {
        let now = Utc::now();
        let ts = |d: i64| (now - Dur::days(d)).format("%Y-%m-%dT%H:%M:%S.%6fZ").to_string();
        assert!(due(None, Some(now)));
        assert!(!due(Some(&ts(6)), Some(now)));
        assert!(due(Some(&ts(8)), Some(now)));
    }

    #[test]
    fn listing_and_slug_guess_cover_unmapped_free_models() {
        let got = parse_list(LIST);
        assert_eq!(got["glm-5-3"]["intelligence_index"], 44.7);
        assert_eq!(got["deepseek-v4-1-flash"]["output_speed"], 175.8);
        let slug = |s: &str| slug_for(s).unwrap();
        assert_eq!(slug("opencode/deepseek-v4.1-flash-free"), "deepseek-v4-1-flash");
        assert_eq!((slug("opencode-go/glm-5.3"), slug("gemini-3.8-flash-high")), ("glm-5-3".to_string(), "gemini-3-8-flash".to_string()));
        assert_eq!((slug("opencode/step-5-preview-free"), slug("haiku")), ("step-5".to_string(), "claude-haiku-5-5".to_string()));
        let h = TempDir::new("pri-").unwrap();
        seed(&h.0, vec![], None);
        let pages = std::cell::RefCell::new(Vec::<String>::new());
        let fetch = |s: &str| -> std::io::Result<Metrics> {
            pages.borrow_mut().push(s.into());
            Ok(METRICS.iter().map(|k| (k.to_string(), Value::Null)).collect())
        };
        let agents = vec!["opencode:build@opencode/deepseek-v4.1-flash-free".to_string(), "opencode:build@opencode-go/glm-5.3".to_string()];
        let lister = || Ok(got.clone());
        let res = refresh(&h.0, &fetch, &|| 0.0, &agents, Some(&lister)).unwrap();
        let p = load(&h.0);
        assert_eq!(model(&p, "deepseek-v4-1-flash").unwrap()["output_speed"], 175.8);
        assert_eq!(model(&p, "glm-5-3").unwrap()["terminal_bench_40"], 0.42);
        assert!(!pages.borrow().contains(&"glm-5-3".to_string()) && res["updated"].as_i64().unwrap() >= 2, "listed models need no page fetch");
        assert_eq!(alias_for(&agents[0], &p.models).as_deref(), Some("deepseek-v4-1-flash"));
        assert_eq!(speed(&agents[0], &p.models), Some(1.0));
        assert_eq!(speed(&agents[1], &p.models), Some(0.0));
    }

    #[test]
    fn beta_prior_is_clamped_and_bucket_metric_split() {
        let (a, b) = beta_for(-1.0);
        assert!((a - 1.8).abs() < 1e-9 && (b - 4.2).abs() < 1e-9);
        let (a, b) = beta_for(7.0);
        assert!((a - 4.8).abs() < 1e-9 && (b - 1.2).abs() < 1e-9);
        assert_eq!((bucket_metric("debugging"), bucket_metric("architecture")), ("terminal_bench_40", "intelligence_index"));
    }

    #[test]
    fn missing_file_loads_the_embedded_seed_and_save_round_trips() {
        let h = TempDir::new("pri-").unwrap();
        let p = load(&h.0);
        assert!(!p.models.is_empty() && p.get("source").is_some());
        save(&h.0, &p).unwrap();
        assert_eq!(load(&h.0).to_value(), p.to_value());
    }
}
