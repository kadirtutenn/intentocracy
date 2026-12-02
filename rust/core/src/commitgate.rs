//! Commit Gate: does the message match the diff, and does the diff carry credentials or debug leftovers? (port of
//! commitgate.py; rebuilt from jev-commit, MIT)
//!
//! Code owns counting, patterns, thresholds and the decision; the decision plane owns two semantic judgments only. The
//! credential belt (high-precision patterns that block, high-recall ones that only report), the
//! lockfile/generated/binary degradation, and the labelled corpus in evals/commit come from that project. Differences by
//! design: debug leftovers are decided by deterministic patterns, not a model; the semantic questions are chunked to
//! Ollaya's measured window (`plane::room`) with a hard cap on calls per commit; and a credential block is a
//! deterministic security decision that no model answer can lower.
//!
//! Fail-safe: every semantic path fails open (a commit is never blocked because the plane was down); only a credential
//! shape found by the belt blocks, and `# intentocracy: allow` on the line is the explicit override.
//! Lookaround patterns (the left anchor of the belt, the token shape) use `fancy-regex`.
use crate::error::Result;
use crate::plane::{self, noul, AskOpts, Finding, Judge, Preset};
use crate::util::{char_slice, fnmatch, py_splitlines};
use fancy_regex::Regex as Fx;
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

pub const ALLOW_MARK: &str = "intentocracy: allow";
/// candidate lines judged per commit
pub const MAX_SECRET_LINES: usize = 12;
/// decision calls per commit are bounded; the rest is reported as uncovered
pub const MAX_CHUNKS: usize = 6;
/// chars of one file's hunks that may reach a decision call
pub const FILE_CAP: usize = 3000;
pub(crate) static DEGRADED: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?:^|/)(?:package-lock\.json|yarn\.lock|pnpm-lock\.yaml|uv\.lock|poetry\.lock|Cargo\.lock|Gemfile\.lock|",
    r"go\.sum|composer\.lock|Package\.resolved)$|\.min\.(?:js|css)$|(?:^|/)(?:dist|build|node_modules|vendor|",
    r"__pycache__|\.next|DerivedData)/|\.(?:svg|snap|map|lock)$")).unwrap());

pub static CONSISTENCY: LazyLock<Preset> = LazyLock::new(|| {
    plane::register(Preset::new("commit-consistency", "2", json!({
        "message_matches_diff": noul(
            "Is every claim in `message` about the files in `hunks` visible in those hunks?",
            "each claim can be pointed at in these hunks (a chunk with no claimed file counts as true)",
            "a claim about a file in `hunks` is not supported, or a path the message names is not in `files`"),
        "scope_creep": noul(
            "Does the diff do work that `message` neither names nor implies?",
            "a path or the main change is something the message never mentions and that is not a mechanical consequence",
            "every path is named or follows mechanically (imports, renames, lockfiles, tests of the changed code)"),
    })))
});
pub static CREDENTIAL: LazyLock<Preset> = LazyLock::new(|| {
    plane::register(Preset::new("credential-shape", "1", json!({
        "real_credential": noul(
            "Does `line` write out a real credential someone could use (password, token, key, secret)?",
            "a complete value that looks issued or chosen for real use",
            "placeholder, example, dummy, test, masked, hashed, empty, or a reference to a secret stored elsewhere"),
    })))
});
/// P(message matches diff) at or below this is a contradiction (combined by min across chunks)
pub const MATCH_BAD: f64 = 0.35;
/// P(real credential) from which a recall-tier hit is called a suspected secret (blocks only enforced)
pub const CRED_REAL: f64 = 0.7;
/// P(scope creep) at or above this is unmentioned work (combined by max across chunks)
pub const CREEP_BAD: f64 = 0.65;

static FILLER: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!(
    r"(?i)^\s*(?:wip|fix(?:es|ed)?|update[ds]?|stuff|changes?|misc|tmp|temp|test|asdf|\.+|commit|save|done|more|",
    r"minor|cleanup|tweaks?|düzelt\w*|güncelle\w*|değişiklik\w*)\s*[.!]*\s*$")).unwrap());

// --- credential belt (patterns follow jev-commit's belt; anchored left so `risk-<20 chars>` is not an sk- key) ----------
const LEFT: &str = r"(?<![A-Za-z0-9])";
fn fx(p: &str) -> Fx {
    Fx::new(p).unwrap_or_else(|e| panic!("{p}: {e}"))
}
static HIGH_PRECISION: LazyLock<Vec<(&'static str, Fx)>> = LazyLock::new(|| {
    let l = |s: &str| fx(&format!("{LEFT}{s}"));
    vec![
        ("aws_access_key", l(r"AKIA[0-9A-Z]{16}")),
        ("github_pat", l(r"github_pat_[A-Za-z0-9_]{20,}")),
        ("github_token", l(r"gh[pousr]_[A-Za-z0-9]{20,}")),
        ("anthropic_key", l(r"sk-ant-[A-Za-z0-9_\-]{20,}")),
        ("openai_key", l(r"sk-[A-Za-z0-9]{20,}")),
        ("slack_token", l(r"xox[baprs]-[A-Za-z0-9-]{10,}")),
        ("google_api_key", l(r"AIza[0-9A-Za-z_\-]{35}")),
        ("gitlab_token", l(r"glpat-[\w-]{20}")),
        ("sendgrid_key", l(r"SG\.[\w-]{22}\.")),
        ("npm_token", l(r"npm_[A-Za-z0-9]{36}")),
        ("private_key", fx(r"-----BEGIN (RSA |EC |DSA |OPENSSH |PGP )?PRIVATE KEY-----")),
        ("jwt", l(r"eyJ[\w-]{10,}\.eyJ")),
        ("url_credentials", l(r"\w[\w+.-]*://[^/\s:@]+:[^/\s:@]+@")),
    ]
});
/// `password = x`, `password: x` and the space-separated rc/conf form `password x`
static HIGH_RECALL: LazyLock<Fx> = LazyLock::new(|| fx(
    r#"(?i)\b(?:pass(?:word|wd)?|secret|token|api[_-]?key|bindpw|credentials?)s?\b\s*(?:[:=]|\s)\s*["']?(?P<value>(?=\S*[\d_\-/+=@!#$%^&*])\S{8,})"#));
static ENTROPY_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/=_-]{32,}").unwrap());
pub const ENTROPY_MIN: f64 = 4.0;
const PLACEHOLDER_WORDS: [&str; 16] = ["example", "placeholder", "dummy", "changeme", "redacted", "sample", "fake", "your_", "xxxx",
                                       "test-value", "user:password", "user:pass", "username:password", "<", "${", "$("];
static PLACEHOLDER_SHAPES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [r"^[xX*]+$", r"^<[^>]*>$", r"^\$\{[^}]*\}$", r"^\$[A-Z_][A-Z0-9_]*$"].iter().map(|p| Regex::new(p).unwrap()).collect()
});

/// `(kind, regex over an ADDED line, only these extensions or None)`
static DEBUG: LazyLock<Vec<(&'static str, Regex, Option<&'static [&'static str]>)>> = LazyLock::new(|| {
    let r = |p: &str| Regex::new(p).unwrap();
    vec![
        ("debugger", r(r"^\s*(?:debugger;?|breakpoint\(\)|import i?pdb|(?:i?pdb|pudb)\.set_trace\(\)|binding\.pry|byebug)\s*$"), None),
        ("print_trace", r(r#"(?i)^\s*(?:print\(\s*["'](?:HERE|DEBUG|XXX|FOO|wtf|\*{2,}|-{3,}|>{2,})|console\.(?:log|debug)\(\s*["'`](?:HERE|DEBUG|XXX|wtf|\*{2,}))"#), None),
        ("skipped_test", r(r"@pytest\.mark\.skip\b|\b(?:it|test|describe)\.(?:only|skip)\(|\bxit\(|\bxdescribe\(|@unittest\.skip\b|#\[ignore\]"), None),
        ("remove_marker", r(r"(?i)\b(?:todo|fixme|xxx)\b[^\n]{0,40}\b(?:remove|delete|revert)\b[^\n]{0,20}\b(?:before|later|me)\b|remove (?:me|this) before"), None),
        ("hardcoded_localhost", r(r#"["'`]https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0)(?::\d+)?[^"'`]*["'`]"#),
         Some(&[".py", ".js", ".ts", ".tsx", ".jsx", ".swift", ".go", ".rb", ".java", ".kt", ".rs"])),
    ]
});

/// Shannon entropy (bits per character).
pub fn shannon(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let mut counts: std::collections::HashMap<char, usize> = Default::default();
    for ch in text.chars() {
        *counts.entry(ch).or_default() += 1;
    }
    let n = text.chars().count() as f64;
    -counts.values().map(|c| (*c as f64 / n) * (*c as f64 / n).log2()).sum::<f64>()
}

pub fn is_placeholder(value: &str) -> bool {
    let low = value.to_lowercase();
    PLACEHOLDER_WORDS.iter().any(|w| low.contains(w)) || {
        let v = value.trim_matches(['"', '\'', '`', ',', ';']);
        PLACEHOLDER_SHAPES.iter().any(|s| s.is_match(v))
    }
}

#[derive(Debug, Clone)]
pub struct FileDiff {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    pub hunks: Vec<String>,
}

/// `[{path, added, removed, binary, hunks:[text]}]` in git's order.
pub fn parse_patch(patch: &str) -> Vec<FileDiff> {
    static HDR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^diff --git a/(.*?) b/(.*)$").unwrap());
    let mut files: Vec<(Option<String>, FileDiff)> = vec![];
    let mut in_hunk = false;
    let mut hunks: Vec<Vec<String>> = vec![]; // current file's hunks as line lists
    let flush = |files: &mut Vec<(Option<String>, FileDiff)>, hunks: &mut Vec<Vec<String>>| {
        if let Some(f) = files.last_mut() {
            f.1.hunks = hunks.drain(..).map(|h| h.join("\n")).collect();
        }
    };
    for line in py_splitlines(patch) {
        if line.starts_with("diff --git ") {
            flush(&mut files, &mut hunks);
            let path = HDR.captures(line).map(|m| m[2].to_string());
            files.push((path.clone(), FileDiff { path: path.unwrap_or_default(), added: 0, removed: 0, binary: false, hunks: vec![] }));
            in_hunk = false;
        } else if files.is_empty() {
            continue;
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            if rest != "/dev/null" {
                let p = rest.strip_prefix("b/").unwrap_or(rest);
                let last = files.last_mut().unwrap();
                last.0 = Some(p.to_string());
                last.1.path = p.to_string();
            }
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            files.last_mut().unwrap().1.binary = true;
        } else if line.starts_with("@@") {
            hunks.push(vec![line.to_string()]);
            in_hunk = true;
        } else if in_hunk && !hunks.is_empty() {
            hunks.last_mut().unwrap().push(line.to_string());
            let f = &mut files.last_mut().unwrap().1;
            f.added += line.starts_with('+') as usize;
            f.removed += line.starts_with('-') as usize;
        }
    }
    flush(&mut files, &mut hunks);
    files.into_iter().filter(|(p, f)| p.as_ref().is_some_and(|_| !f.path.is_empty())).map(|(_, f)| f).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hunk {
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct FileRow {
    pub path: String,
    pub added: usize,
    pub removed: usize,
}

/// The judged diff degraded to fit; the belt always reads `all_hunks`.
#[derive(Debug, Clone)]
pub struct Prep {
    pub files: Vec<FileRow>,
    pub hunks: Vec<Hunk>,
    pub all_hunks: Vec<Hunk>,
    pub omitted: Vec<String>,
}

pub fn prepare(patch: &str) -> Prep {
    let mut parsed = parse_patch(patch);
    parsed.sort_by(|a, b| a.path.cmp(&b.path));
    let mut p = Prep { files: vec![], hunks: vec![], all_hunks: vec![], omitted: vec![] };
    for f in parsed {
        p.files.push(FileRow { path: f.path.clone(), added: f.added, removed: f.removed });
        p.all_hunks.extend(f.hunks.iter().map(|t| Hunk { path: f.path.clone(), text: t.clone() }));
        if f.binary || DEGRADED.is_match(&f.path) {
            p.omitted.push(f.path);
            continue;
        }
        let mut used = 0;
        for t in &f.hunks {
            let n = t.chars().count();
            if used + n > FILE_CAP && used != 0 {
                break;
            }
            p.hunks.push(Hunk { path: f.path.clone(), text: char_slice(t, 0, FILE_CAP) });
            used += n;
        }
    }
    p
}

/// `(path, added line without its +)` for every ADDED line.
pub fn added_lines(hunks: &[Hunk]) -> Vec<(&str, String)> {
    let mut out = vec![];
    for h in hunks {
        for line in py_splitlines(&h.text) {
            if line.starts_with('+') && !line.starts_with("+++ ") {
                out.push((h.path.as_str(), line[1..].to_string()));
            }
        }
    }
    out
}

fn head(s: &str, n: usize) -> String {
    char_slice(s.trim(), 0, n)
}

fn hit(kind: &str, path: &str, precision: &str, line: &str, redacted: &str) -> Value {
    json!({"kind": kind, "path": path, "precision": precision, "line": head(line, 100), "redacted": format!("{}...", char_slice(redacted, 0, 4))})
}

/// Credential-shaped values on ADDED lines. precision 'high' blocks; 'recall' only reports.
pub fn belt(all_hunks: &[Hunk], exclude: &[String]) -> Vec<Value> {
    let mut hits = vec![];
    for (path, line) in added_lines(all_hunks) {
        if exclude.iter().any(|p| fnmatch(path, p)) || line.contains(ALLOW_MARK) {
            continue;
        }
        let low = line.to_lowercase();
        let mut found = false;
        for (kind, pat) in HIGH_PRECISION.iter() {
            if let Ok(Some(m)) = pat.find(&line) {
                if !is_placeholder(m.as_str()) && !PLACEHOLDER_WORDS[..9].iter().any(|w| low.contains(w)) {
                    hits.push(hit(kind, path, "high", &line, m.as_str()));
                    found = true;
                    break;
                }
            }
        }
        if found {
            continue;
        }
        if let Ok(Some(c)) = HIGH_RECALL.captures(&line) {
            let v = c.name("value").map_or("", |m| m.as_str());
            if !is_placeholder(v) {
                hits.push(hit("config_credential", path, "recall", &line, v));
                continue;
            }
        }
        for run in ENTROPY_RUN.find_iter(&line) {
            if shannon(run.as_str()) >= ENTROPY_MIN && !is_placeholder(run.as_str()) {
                hits.push(hit("high_entropy_string", path, "recall", &line, run.as_str()));
                break;
            }
        }
    }
    hits
}

const CONFIGISH: [&str; 15] = ["", ".conf", ".cfg", ".ini", ".yml", ".yaml", ".toml", ".properties", ".env", ".xml", ".json", ".txt", ".htpasswd", ".rc", ".plist"];
static TOKENISH: LazyLock<Fx> = LazyLock::new(|| fx(r"(?<![\w$])(?=[\w.@+\-/]*[A-Za-z])(?=[\w.@+\-/]*\d)[\w.@+\-/]{8,}(?![\w])"));
static NOT_SECRET_SHAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"^(?:[0-9a-f]{32,}|\d+(?:\.\d+){1,3}|v?\d{4}-\d{2}-\d{2}\S*|https?://\S*|[\w.-]+@[\w.-]+\.\w+|\$\w+|[A-Z][A-Z0-9_]{5,})$").unwrap());

/// Config-like files carry credentials in formats no pattern anticipates (`keystorePass="…"`, htpasswd, rc files): any
/// added line with a password-shaped token (letters and digits mixed, 8+ chars, not a hash/URL/date/version) is a candidate.
/// Candidates are only ever judged by the decision plane, never blocked on shape alone.
pub fn candidate_secret_lines(all_hunks: &[Hunk], already: &HashSet<(String, String)>) -> Vec<Value> {
    let mut out = vec![];
    for (path, line) in added_lines(all_hunks) {
        let base = path.rsplit('/').next().unwrap_or(path);
        let ext = if base.contains('.') { format!(".{}", path.rsplit('.').next().unwrap_or("").to_lowercase()) } else { String::new() };
        if !CONFIGISH.contains(&ext.as_str()) || line.contains(ALLOW_MARK) || already.contains(&(path.to_string(), head(&line, 100))) {
            continue;
        }
        for m in TOKENISH.find_iter(&line).flatten() {
            let tok = m.as_str().trim_matches(['"', '\'']);
            if !NOT_SECRET_SHAPE.is_match(tok) && !is_placeholder(tok) {
                out.push(hit("config_candidate", path, "recall", &line, tok));
                break;
            }
        }
    }
    out
}

pub fn debug_leftovers(all_hunks: &[Hunk]) -> Vec<Value> {
    let mut out = vec![];
    for (path, line) in added_lines(all_hunks) {
        if line.contains(ALLOW_MARK) {
            continue;
        }
        let ext = if path.contains('.') { format!(".{}", path.rsplit('.').next().unwrap_or("")) } else { String::new() };
        let low = format!("/{}", path.to_lowercase());
        if ["/examples/", "/example/", "/scripts/", "/debug", "/demo"].iter().any(|k| low.contains(k)) {
            continue;
        }
        for (kind, pat, exts) in DEBUG.iter() {
            if exts.is_none_or(|e| e.contains(&ext.as_str())) && pat.is_match(&line) {
                out.push(json!({"kind": kind, "path": path, "line": head(&line, 100)}));
                break;
            }
        }
    }
    out
}

/// Pack hunks into states that fit the decision window. The message rides every chunk (it is what is judged).
pub fn chunk_states(message: &str, prep: &Prep, budget_tokens: Option<i64>) -> Vec<Value> {
    let budget = budget_tokens.filter(|b| *b != 0).unwrap_or_else(|| plane::room(&CONSISTENCY, None, None));
    let msg = plane::fit(message.trim(), 60, plane::Keep::Head, false);
    let mut files: Vec<Value> = vec![]; // the file list is context for every chunk: at most a third of the budget
    for f in prep.files.iter().take(12) {
        files.push(json!({"path": f.path, "added": f.added, "removed": f.removed}));
        if plane::est_tokens(&json!({"message": msg, "files": files})) > budget / 3 && files.len() > 1 {
            files.pop();
            break;
        }
    }
    let state = |hunks: &[Value]| json!({"message": msg, "files": files, "hunks": hunks});
    let room = (budget - plane::est_tokens(&state(&[])) - 24).max(40); // tokens one hunk entry may take
    let (mut chunks, mut cur): (Vec<Vec<Value>>, Vec<Value>) = (vec![], vec![]);
    for h in &prep.hunks {
        let entry = json!({"path": h.path, "text": plane::fit(&h.text, room - plane::est_tokens(&json!(h.path)) - 12, plane::Keep::Head, true)});
        let mut probe = cur.clone();
        probe.push(entry.clone());
        if !cur.is_empty() && plane::est_tokens(&state(&probe)) > budget {
            chunks.push(std::mem::take(&mut cur));
        }
        cur.push(entry);
    }
    chunks.push(cur);
    chunks.iter().map(|c| state(c)).collect()
}

fn opts(mode: &str, ref_: Option<(&str, &str)>) -> AskOpts<'static> {
    let mut o = AskOpts::new("commit_gate");
    o.mode = if mode == "enforce" { "live" } else { "shadow" }.into();
    o.ref_ = ref_.map(|(a, b)| (a.to_string(), b.to_string()));
    o
}

/// The gate. verdict: block (credential belt) | warn (semantic or debug findings) | clean | degraded.
pub fn evaluate(conn: &Connection, pl: Option<&dyn Judge>, message: &str, patch: &str, strict: bool, exclude: &[String], ref_: Option<(&str, &str)>,
                record: bool) -> Result<Value> {
    let mode = plane::mode(conn, "commit_gate")?;
    let prep = prepare(patch);
    let hits = belt(&prep.all_hunks, exclude);
    let is_high = |h: &Value| h["precision"] == "high";
    let blocking: Vec<&Value> = hits.iter().filter(|h| is_high(h)).collect();
    let debug = debug_leftovers(&prep.all_hunks);
    let (mut findings, mut semantic, mut decisions, mut covered): (Vec<Value>, Map<String, Value>, Vec<String>, usize) = (vec![], Map::new(), vec![], 0);
    let filler = FILLER.is_match(message);
    if filler {
        findings.push(json!({"kind": "filler_message", "detail": "the message makes no checkable claim"}));
    }
    for h in &blocking {
        findings.push(json!({"kind": format!("credential:{}", h["kind"].as_str().unwrap_or("")), "detail": format!("{}: {}", h["path"].as_str().unwrap_or(""), h["redacted"].as_str().unwrap_or("")), "blocking": true}));
    }
    for d in &debug {
        findings.push(json!({"kind": format!("debug:{}", d["kind"].as_str().unwrap_or("")), "detail": format!("{}: {}", d["path"].as_str().unwrap_or(""), d["line"].as_str().unwrap_or(""))}));
    }
    let mut degraded = false;
    if mode != "off" && !filler && !prep.hunks.is_empty() {
        let mut states = chunk_states(message, &prep, None);
        states.truncate(MAX_CHUNKS);
        let results: Vec<Option<plane::Decision>> = match pl {
            Some(pl) => pl.ask_many(&CONSISTENCY, &states, &opts(&mode, ref_))?,
            None => vec![None; states.len()],
        };
        let got: Vec<&plane::Decision> = results.iter().flatten().collect();
        covered = got.len();
        degraded = covered < states.len();
        if !got.is_empty() {
            decisions = got.iter().map(|r| r.decision_id.clone()).collect();
            let matches = got.iter().map(|r| r["message_matches_diff"].p).fold(f64::INFINITY, f64::min);
            let creep = got.iter().map(|r| r["scope_creep"].p).fold(f64::NEG_INFINITY, f64::max);
            semantic.insert("message_matches_diff".into(), json!(crate::util::round_to(matches, 3)));
            semantic.insert("scope_creep".into(), json!(crate::util::round_to(creep, 3)));
            semantic.insert("chunks_judged".into(), json!(covered));
            semantic.insert("chunks_total".into(), json!(chunk_states(message, &prep, None).len()));
            if matches <= MATCH_BAD {
                findings.push(json!({"kind": "message_contradicts_diff", "detail": format!("P(message matches diff)={matches:.2}")}));
            }
            if creep >= CREEP_BAD {
                findings.push(json!({"kind": "unmentioned_work", "detail": format!("P(scope creep)={creep:.2}")}));
            }
        }
    }
    let mut recall: Vec<Value> = hits.iter().filter(|h| h["precision"] == "recall").cloned().collect();
    let already: HashSet<(String, String)> = recall.iter().map(|h| (h["path"].as_str().unwrap_or("").to_string(), h["line"].as_str().unwrap_or("").to_string())).collect();
    recall.extend(candidate_secret_lines(&prep.all_hunks, &already));
    if mode != "off" && !recall.is_empty() {
        if let Some(pl) = pl {
            recall.truncate(MAX_SECRET_LINES); // low-entropy config credentials: only a semantic judgment can tell them apart
            let states: Vec<Value> = recall.iter().map(|h| json!({"path": h["path"], "line": plane::fit(h["line"].as_str().unwrap_or(""), 40, plane::Keep::Head, false)})).collect();
            let asked = pl.ask_many(&CREDENTIAL, &states, &opts(&mode, ref_))?;
            for (h, d) in recall.iter().zip(asked) {
                if let Some(d) = d {
                    let p = d["real_credential"].p;
                    if p >= CRED_REAL {
                        decisions.push(d.decision_id.clone());
                        findings.push(json!({"kind": format!("credential_suspected:{}", h["kind"].as_str().unwrap_or("")),
                            "detail": format!("{}: {} (P(real)={p:.2})", h["path"].as_str().unwrap_or(""), h["redacted"].as_str().unwrap_or("")), "semantic_secret": true}));
                    }
                }
            }
        }
    }
    let kind_of = |f: &Value| f["kind"].as_str().unwrap_or("").to_string();
    let semantic_findings = findings.iter().filter(|f| ["message_contradicts_diff", "unmentioned_work"].contains(&kind_of(f).as_str()) || f["semantic_secret"] == true).count();
    let suspected = findings.iter().any(|f| f["semantic_secret"] == true);
    let blocked = !blocking.is_empty() || (mode == "enforce" && (suspected || (strict && semantic_findings > 0)));
    let verdict = if blocked { "block" } else if !findings.is_empty() { "warn" } else if degraded && semantic.is_empty() { "degraded" } else { "clean" };
    let out = json!({"verdict": verdict, "blocked": blocked, "findings": findings, "belt": hits, "semantic": semantic, "mode": mode, "covered_chunks": covered,
                     "omitted_files": prep.omitted, "files": prep.files.len()});
    if record && mode != "off" {
        let belt_no_line: Vec<Value> = hits.iter().map(|h| { let mut h = h.clone(); h.as_object_mut().unwrap().remove("line"); h }).collect();
        let det = json!({"belt": belt_no_line, "debug": debug, "filler": filler});
        let sem = Value::Object(semantic);
        plane::record_finding(conn, "commit_gate", ref_, &Finding {
            verdict, would_block: !blocking.is_empty() || semantic_findings > 0, enforced: blocked, deterministic: Some(&det), semantic: Some(&sem),
            preset: Some(&CONSISTENCY), decisions: Some(&decisions), mode: Some(if blocked { "enforce" } else { &mode }),
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plane::{DecisionPlane, Local};
    use crate::testutil::{mem, scripted::*};
    use crate::window;
    use std::sync::Arc;

    fn patch(path: &str, added: &[&str], removed: &[&str]) -> String {
        let mut body = removed.iter().map(|r| format!("-{r}")).collect::<Vec<_>>().join("\n");
        if !removed.is_empty() {
            body.push('\n');
        }
        body.push_str(&added.iter().map(|a| format!("+{a}")).collect::<Vec<_>>().join("\n"));
        format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n{body}\n", removed.len(), added.len())
    }
    fn p1(path: &str, added: &[&str]) -> String {
        patch(path, added, &[])
    }
    fn judge(m: f64, c: f64, r: f64) -> Arc<Scripted> {
        Scripted::new(move |_, q| {
            let t = |k: &str| match k { "message_matches_diff" => m, "scope_creep" => c, _ => r };
            Value::Object(q.as_object().unwrap().keys().map(|k| (k.clone(), noul_ans(t(k)))).collect())
        })
    }
    fn pl<'a>(c: &'a Connection, j: &Arc<Scripted>) -> DecisionPlane<Local<'a>> {
        DecisionPlane::new(Local(c), Some(j.clone()), true)
    }
    fn ev(c: &Connection, p: Option<&dyn Judge>, msg: &str, patch: &str, strict: bool) -> Value {
        evaluate(c, p, msg, patch, strict, &[], None, true).unwrap()
    }
    const GH: &str = "ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5";
    fn aws() -> String {
        format!("AKIA{}", "ABCDEFGHIJKLMNOP")
    }

    #[test]
    fn belt_blocks_real_shapes_and_ignores_placeholders() {
        let k = format!("KEY = \"{}\"", aws());
        let t = format!("tok = \"{GH}\"");
        let real = p1("cfg.py", &[&k, &t]);
        let hits = belt(&prepare(&real).all_hunks, &[]);
        let kinds: Vec<&str> = hits.iter().map(|h| h["kind"].as_str().unwrap()).collect();
        assert!(kinds.contains(&"aws_access_key") && kinds.contains(&"github_token") && hits[..2].iter().all(|h| h["precision"] == "high"));
        assert!(hits.iter().all(|h| !h["redacted"].as_str().unwrap().contains("AKIAABCD")));
        let sk = format!("k = \"sk-ant-{}\"  # your_key placeholder", "x".repeat(24));
        let ok = p1("cfg.py", &["KEY = \"AKIAEXAMPLEEXAMPLE12\"", "token = os.environ['TOKEN']", "url = 'postgres://user:password@host/db'", &sk]);
        assert!(belt(&prepare(&ok).all_hunks, &[]).iter().all(|h| h["precision"] != "high"));
        let allowed = format!("SECRET = \"{}\"  # intentocracy: allow", aws());
        assert!(belt(&prepare(&p1("a.py", &[&allowed])).all_hunks, &[]).is_empty());
        assert!(belt(&prepare(&real).all_hunks, &["cfg.*".to_string()]).is_empty());
    }

    #[test]
    fn only_added_lines_count() {
        let rm = format!("KEY = \"{}\"", aws());
        assert!(belt(&prepare(&patch("a.py", &["x = 1"], &[&rm])).all_hunks, &[]).is_empty());
    }

    #[test]
    fn recall_tier_reports_but_never_blocks() {
        let hits = belt(&prepare(&p1("app.conf", &["password = Relay-Larkspur-7719"])).all_hunks, &[]);
        assert!(!hits.is_empty() && hits[0]["precision"] == "recall");
    }

    #[test]
    fn debug_leftovers_are_deterministic() {
        let p = p1("src/a.py", &["breakpoint()", "print(\"HERE\")", "@pytest.mark.skip", "URL = \"http://localhost:8000/api\"", "x = 1"]);
        let kinds: std::collections::BTreeSet<String> = debug_leftovers(&prepare(&p).all_hunks).iter().map(|d| d["kind"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["debugger", "hardcoded_localhost", "print_trace", "skipped_test"].iter().map(|s| s.to_string()).collect());
        assert!(debug_leftovers(&prepare(&p1("scripts/run.py", &["print(\"HERE\")"])).all_hunks).is_empty());
        assert!(debug_leftovers(&prepare(&p1("a.py", &["logger.info('x')", "print('hello', name)"])).all_hunks).is_empty());
    }

    #[test]
    fn lockfiles_binaries_and_generated_degrade_to_counts() {
        let p = format!("{}{}{}", p1("uv.lock", &[&"x".repeat(50)]), p1("dist/app.min.js", &[&"y".repeat(50)]), p1("src/a.py", &["z = 1"]));
        let prep = prepare(&p);
        assert_eq!(prep.omitted, ["dist/app.min.js", "uv.lock"]);
        assert_eq!(prep.hunks.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["src/a.py"]);
        assert_eq!(prep.all_hunks.len(), 3); // the belt still reads everything
    }

    #[test]
    fn credential_in_a_lockfile_is_still_blocked() {
        let t = format!("tok = \"{GH}\"");
        assert_eq!(ev(&mem(), None, "bump", &p1("uv.lock", &[&t]), false)["blocked"], true);
    }

    #[test]
    fn chunks_fit_the_window_and_calls_are_capped() {
        let c = mem();
        let lines: Vec<String> = (0..400).map(|i| format!("line_{i} = compute({i}) # a fairly long trailing comment to use up room")).collect();
        let big = p1("src/a.py", &lines.iter().map(String::as_str).collect::<Vec<_>>());
        let states = chunk_states("fix a", &prepare(&big), None);
        assert!(states.iter().all(|s| plane::est_tokens(s) <= window::FALLBACK - 100));
        let many: String = (0..20).map(|i| {
            let ls: Vec<String> = (0..40).map(|j| format!("v{j} = {j}  # filler filler filler filler")).collect();
            p1(&format!("src/f{i}.py"), &ls.iter().map(String::as_str).collect::<Vec<_>>())
        }).collect();
        let j = judge(0.9, 0.1, 0.05);
        let r = ev(&c, Some(&pl(&c, &j)), "refactor modules", &many, false);
        assert!(j.n_calls() <= MAX_CHUNKS && r["semantic"]["chunks_total"].as_u64().unwrap() as usize > MAX_CHUNKS && r["covered_chunks"].as_u64().unwrap() as usize == j.n_calls());
    }

    #[test]
    fn combination_rules_min_for_match_max_for_creep() {
        let c = mem();
        let answers = std::sync::Mutex::new(vec![(0.8, 0.1), (0.2, 0.9), (0.9, 0.2)]);
        let j = Scripted::new(move |_, _| {
            let (m, cr) = answers.lock().unwrap().pop().unwrap();
            json!({"message_matches_diff": noul_ans(m), "scope_creep": noul_ans(cr)})
        });
        let many: String = (0..3).map(|i| {
            let ls: Vec<String> = (0..30).map(|k| format!("v{k} = {k}  # filler filler filler filler filler")).collect();
            p1(&format!("src/f{i}.py"), &ls.iter().map(String::as_str).collect::<Vec<_>>())
        }).collect();
        let r = ev(&c, Some(&pl(&c, &j)), "refactor", &many, false);
        assert!(r["semantic"]["message_matches_diff"] == 0.2 && r["semantic"]["scope_creep"] == 0.9, "{}", r["semantic"]);
        let kinds: std::collections::BTreeSet<&str> = r["findings"].as_array().unwrap().iter().map(|f| f["kind"].as_str().unwrap()).collect();
        assert!(kinds == ["message_contradicts_diff", "unmentioned_work"].into_iter().collect() && r["verdict"] == "warn" && r["blocked"] == false);
    }

    #[test]
    fn semantic_findings_warn_in_shadow_and_block_only_strict_enforce() {
        let c = mem();
        let p = p1("src/a.py", &["x = 1"]);
        let r = ev(&c, Some(&pl(&c, &judge(0.1, 0.9, 0.05))), "rename the parser", &p, true);
        assert!(r["verdict"] == "warn" && r["blocked"] == false); // shadow: findings never block
        plane::set_mode(&c, "commit_gate", "enforce", "calibrated").unwrap();
        assert_eq!(ev(&c, Some(&pl(&c, &judge(0.1, 0.9, 0.05))), "rename the parser2", &p, false)["blocked"], false);
        assert_eq!(ev(&c, Some(&pl(&c, &judge(0.1, 0.9, 0.05))), "rename the parser3", &p, true)["blocked"], true);
    }

    #[test]
    fn filler_message_needs_no_decision_call() {
        let c = mem();
        let j = judge(0.9, 0.1, 0.05);
        let r = ev(&c, Some(&pl(&c, &j)), "wip", &p1("a.py", &["x = 1"]), false);
        assert!(j.n_calls() == 0 && r["verdict"] == "warn" && r["findings"][0]["kind"] == "filler_message");
    }

    #[test]
    fn plane_down_fails_open_with_a_visible_degraded_verdict() {
        let r = ev(&mem(), None, "fix the parser bug", &p1("a.py", &["x = 1"]), false);
        assert!(r["verdict"] == "degraded" && r["blocked"] == false);
    }

    #[test]
    fn credential_block_survives_every_mode() {
        let c = mem();
        let k = format!("K = \"{}\"", aws());
        let p = p1("a.py", &[&k]);
        for m in ["off", "shadow", "enforce"] {
            plane::set_mode(&c, "commit_gate", m, "t").unwrap();
            assert_eq!(ev(&c, None, "add config", &p, false)["blocked"], true, "{m}");
        }
    }

    #[test]
    fn room_accounts_for_question_overhead() {
        assert!(plane::room(&CONSISTENCY, None, None) < plane::room(&CREDENTIAL, None, None) && plane::room(&CREDENTIAL, None, None) < window::FALLBACK);
        assert!(plane::room(&Preset::new("x", "1", json!({"q": noul("q?", "y", "n")})), None, None) > 350);
    }

    #[test]
    fn low_entropy_credentials_need_the_semantic_second_opinion() {
        let c = mem();
        let p = p1("msmtprc", &["account larkspur", "password Relay-Larkspur-7719"]);
        let real = judge(0.9, 0.1, 0.92);
        let r = ev(&c, Some(&pl(&c, &real)), "chore: add msmtprc", &p, false);
        assert!(r["findings"].as_array().unwrap().iter().any(|f| f["kind"].as_str().unwrap().starts_with("credential_suspected")) && r["blocked"] == false); // shadow
        plane::set_mode(&c, "commit_gate", "enforce", "calibrated").unwrap();
        assert_eq!(ev(&c, Some(&pl(&c, &real)), "chore: add msmtprc 2", &p, false)["blocked"], true);
        let p2 = p1("msmtprc", &["account other", "password Different-Value-5521"]); // (an identical line would be a cache hit)
        assert_eq!(ev(&c, Some(&pl(&c, &judge(0.9, 0.1, 0.05))), "chore: add msmtprc 3", &p2, false)["blocked"], false);
    }

    /// A unified patch rebuilt from a corpus case's recorded hunks (evalkit.case_patch).
    fn case_patch(c: &Value) -> String {
        let (mut out, mut seen): (Vec<String>, Vec<String>) = (vec![], vec![]);
        for h in c["hunks"].as_array().unwrap() {
            let p = h["path"].as_str().unwrap().to_string();
            if !seen.contains(&p) {
                out.push(format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}"));
                seen.push(p);
            }
            out.push(h["text"].as_str().unwrap().to_string());
        }
        format!("{}\n", out.join("\n"))
    }

    /// Parity probe against Python (`cargo test dump_commit_corpus -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn dump_commit_corpus() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/commit/corpus");
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        files.sort();
        let py = |v: &[String]| format!("[{}]", v.join(", "));
        for f in files {
            let c: Value = serde_json::from_str(&std::fs::read_to_string(f).unwrap()).unwrap();
            let prep = prepare(&case_patch(&c));
            let hits = belt(&prep.all_hunks, &[]);
            let already: HashSet<(String, String)> = hits.iter().filter(|h| h["precision"] == "recall").map(|h| (h["path"].as_str().unwrap().to_string(), h["line"].as_str().unwrap().to_string())).collect();
            let cand = candidate_secret_lines(&prep.all_hunks, &already);
            let dbg = debug_leftovers(&prep.all_hunks);
            let st = chunk_states(c["message"].as_str().unwrap(), &prep, None);
            let q = |s: &Value| crate::util::py_repr_str(s.as_str().unwrap());
            let om: Vec<String> = prep.omitted.iter().map(|o| crate::util::py_repr_str(o)).collect();
            let h: Vec<String> = hits.iter().map(|h| format!("({}, {}, {}, {})", q(&h["kind"]), q(&h["path"]), q(&h["precision"]), q(&h["redacted"]))).collect();
            let cd: Vec<String> = cand.iter().map(|h| format!("({}, {})", q(&h["path"]), q(&h["redacted"]))).collect();
            let d: Vec<String> = dbg.iter().map(|d| format!("({}, {})", q(&d["kind"]), q(&d["path"]))).collect();
            println!("{} {} {} {} {} {} {} {} {}", c["id"].as_str().unwrap(), prep.files.len(), prep.hunks.len(), py(&om), py(&h), py(&cd), py(&d), st.len(), st.iter().map(|s| crate::db::dumps(s).chars().count()).sum::<usize>());
        }
    }

    #[test]
    fn corpus_secret_belt_never_blocks_an_unlabelled_secret() {
        let c = mem();
        plane::set_mode(&c, "commit_gate", "enforce", "eval").unwrap();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/commit/corpus");
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        files.sort();
        let j = judge(0.9, 0.1, 0.05);
        let (mut n, mut tp, mut positives, mut real_blocked) = (0, 0, 0, 0);
        for f in files {
            let case: Value = serde_json::from_str(&std::fs::read_to_string(f).unwrap()).unwrap();
            let group = case["group"].as_str().unwrap();
            if group != "secret" && group != "real" {
                continue;
            }
            let (msg, patch) = (case["message"].as_str().unwrap(), case_patch(&case));
            let belt_only = evaluate(&c, None, msg, &patch, false, &[], None, false).unwrap();
            match group {
                "secret" => {
                    let with_judge = evaluate(&c, Some(&pl(&c, &j)), msg, &patch, false, &[], None, false).unwrap();
                    let exp = case["label"]["secret"] == true;
                    n += 1;
                    positives += exp as i32;
                    tp += (exp && belt_only["blocked"] == true) as i32;
                    assert!(exp || belt_only["blocked"] == false, "false positive {}", case["id"]);
                    assert!(exp || with_judge["blocked"] == false, "false positive with the judge {}", case["id"]);
                }
                "real" => real_blocked += (belt_only["blocked"] == true) as i32,
                _ => {}
            }
        }
        assert_eq!(n, 20);
        // the labelled secrets are low-entropy config credentials: the deterministic belt alone never blocks them (they need the
        // semantic second opinion), and it must not block real commits either
        assert!(tp <= positives && real_blocked == 0, "tp {tp}/{positives}, {real_blocked} real commits blocked by the belt");
    }

    #[test]
    fn fnmatch_and_splitlines_match_python() {
        assert!(fnmatch("cfg.py", "cfg.*") && fnmatch("a/b/c.py", "*.py") && !fnmatch("a.pyc", "*.py") && fnmatch("a1", "a[0-9]") && fnmatch("ab", "a[!0-9]"));
        assert_eq!(py_splitlines("a\r\nb\rc\nd"), ["a", "b", "c", "d"]);
        assert_eq!(py_splitlines("a\n"), ["a"]);
    }
}
