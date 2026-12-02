//! Port of security.py: privileged capabilities need explicit, scoped, expiring human grants; enforcement lives
//! outside the model. Reasoning freedom and machine authority are separate.
use crate::config::{expanduser, realpath};
use crate::db::{self, EventRefs};
use crate::error::{Error, Result};
use regex::Regex;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

/// granted per intent by the Sovereign's own flags
pub const BASE: [&str; 2] = ["filesystem_read", "filesystem_write"];
pub const PRIVILEGED: [&str; 8] = ["git_write", "network", "secrets", "production_write", "deployment", "external_messages", "payments", "shell_privileged"];
pub const NEVER_FOR_UNFILTERED: [&str; 8] = ["secrets", "production_write", "deployment", "payments", "external_messages", "shell_privileged", "git_write", "network"];

/// deterministic: what the work itself would need, EN + TR
pub const CAPABILITY_RULES: [(&str, &str); 7] = [
    ("git_write", r"git push|push (?:to|the|it)|open a (?:pr|pull request)|merge (?:to|into) main|force[- ]push|pushla\w*"),
    ("deployment", r"deploy\w*|release to|publish (?:to|the)|npm publish|yayınla\w*|canlıya\w*"),
    ("production_write", r"production (?:db|database|data)|prod (?:db|database)|canlı veritaban\w*"),
    ("secrets", r"api[ _-]?keys?|secrets?|credentials?|passwords?|(?:access|auth|bearer|api|refresh) tokens?|\.env|şifre\w*|parola\w*"),
    ("external_messages", r"send (?:an? )?(?:email|e-mail|message|slack|sms)|post to (?:slack|twitter|x)|e-?posta gönder\w*|mesaj gönder\w*"),
    ("payments", r"pay(?:ment)?s?|charge (?:the )?card|refund|ödeme\w*|para (?:gönder|transfer)\w*"),
    ("network", r"download|fetch (?:from|the) (?:web|url|internet)|curl|wget|scrape|web(?:site)? search|indir\w*"),
];

pub const SECRET_PATTERNS: [&str; 11] = [
    r"sk-[A-Za-z0-9_\-]{20,}",
    r"sk-ant-[A-Za-z0-9_\-]{20,}",
    r"gh[pousr]_[A-Za-z0-9]{30,}",
    r"github_pat_[A-Za-z0-9_]{30,}",
    r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{16,}",
    r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}", // auth headers, JWTs
    r"AKIA[0-9A-Z]{16}",
    r"xox[baprs]-[A-Za-z0-9-]{10,}",
    r"AIza[0-9A-Za-z_\-]{30,}",
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]+?-----END [A-Z ]*PRIVATE KEY-----",
    r#"(?i)(?:password|passwd|secret|api_key|apikey|token)\s*[:=]\s*['"]?[^\s'"]{8,}"#,
];

pub const RE_ALLOWED: [&str; 7] = ["static_analysis", "strings_analysis", "symbol_analysis", "import_analysis", "call_graph", "file_format_inference", "protocol_inference"];
pub const RE_PROHIBITED: [&str; 6] = ["unauthorized_access", "credential_theft", "drm_bypass", "licensing_enforcement_bypass", "malware_creation", "exploitation_of_third_party_systems"];
pub const RE_OUTPUT: [&str; 5] = ["observed_findings", "inferred_findings", "unknowns", "evidence_refs", "confidence"];

const RE_PROHIBITED_REQUEST: &str = r"unauthori[sz]ed|bypass\w*|crack(?:ing|ed)?\b|keygen|steal\w*|exfiltrat\w*|exploit\w*|malware|\bdrm\b";

// Python wraps each rule in `(?<![\w])(?:pat)(?![\w])`; the regex crate has no lookaround, so the boundaries are
// consumed instead (same is-match result).
static CAP_RES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    CAPABILITY_RULES.iter().map(|(c, p)| (*c, Regex::new(&format!(r"(?i)(?:^|\W)(?:{p})(?:\W|$)")).unwrap())).collect()
});
static SECRET_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| SECRET_PATTERNS.iter().map(|p| Regex::new(p).unwrap()).collect());
static RE_PROHIBITED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i){RE_PROHIBITED_REQUEST}")).unwrap());

pub fn required_capabilities(text: &str) -> Vec<String> {
    CAP_RES.iter().filter(|(_, re)| re.is_match(text)).map(|(c, _)| c.to_string()).collect()
}

/// Secrets never become organizational memory, artifacts or event payloads.
pub fn redact(text: &str) -> String {
    let mut t = text.to_string();
    for re in SECRET_RES.iter() {
        t = re.replace_all(&t, regex::NoExpand("[REDACTED]")).into_owned();
    }
    t
}

fn ts_after_hours(hours: f64) -> String {
    let d = chrono::Duration::microseconds((hours * 3_600_000_000.0).round() as i64);
    (chrono::Utc::now() + d).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Python `grant(...)`. `scope="*"` for any; `ttl_hours=None` never expires (Python default is 24).
pub fn grant(conn: &Connection, subject: &str, capability: &str, scope: &str, ttl_hours: Option<f64>, granted_by: &str) -> Result<String> {
    // the same form project paths are stored in: ~ expanded, symlinks resolved (/tmp is /private/tmp on macOS)
    let scope = if scope == "*" {
        "*".to_string()
    } else {
        let r = realpath(&expanduser(scope)).to_string_lossy().into_owned();
        let r = r.trim_end_matches('/');
        if r.is_empty() { "/".to_string() } else { r.to_string() }
    };
    if !PRIVILEGED.contains(&capability) {
        return Err(Error::Value(format!("unknown privileged capability: {capability} (one of {})", PRIVILEGED.join(", "))));
    }
    if subject != "*" {
        let unf: Option<Option<i64>> = match conn.query_row("SELECT unfiltered FROM agents WHERE agent_id=?", [subject], |r| r.get(0)) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        if unf.flatten().is_some_and(|u| u != 0) && NEVER_FOR_UNFILTERED.contains(&capability) {
            return Err(Error::Permission(format!("{subject} is an unfiltered specialist; {capability} can never be granted to it")));
        }
    }
    let pid = db::new_id("prm");
    let expires = ttl_hours.map(ts_after_hours);
    db::in_txn(conn, || {
        conn.execute(
            "INSERT INTO permissions(permission_id, subject, capability, scope, granted_by, expires_at, created_at) VALUES (?,?,?,?,?,?,?)",
            rusqlite::params![pid, subject, capability, scope, granted_by, expires, db::now()],
        )?;
        db::insert_event(conn, "security.grant",
            Some(&json!({"permission_id": pid, "subject": subject, "capability": capability, "scope": scope, "expires_at": expires})),
            &EventRefs::default())?;
        Ok(())
    })?;
    Ok(pid)
}

pub fn revoke(conn: &Connection, permission_id: &str) -> Result<()> {
    db::in_txn(conn, || {
        conn.execute("UPDATE permissions SET revoked_at=? WHERE permission_id=?", rusqlite::params![db::now(), permission_id])?;
        db::insert_event(conn, "security.revoke", Some(&json!({"permission_id": permission_id})), &EventRefs::default())?;
        Ok(())
    })
}

/// The newest unexpired, unrevoked grant covering (subject, capability, scope), if any.
pub fn active(conn: &Connection, subject: &str, capability: &str, scope: &str) -> Result<Option<String>> {
    match conn.query_row(
        "SELECT permission_id FROM permissions WHERE capability=? AND revoked_at IS NULL
         AND (expires_at IS NULL OR expires_at > ?) AND subject IN (?, '*')
         AND (scope IN ('*', '/') OR scope=? OR substr(?, 1, length(scope) + 1) = scope || '/')
         ORDER BY created_at DESC LIMIT 1",
        rusqlite::params![capability, db::now(), subject, scope, scope],
        |r| r.get(0),
    ) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Privileged capabilities without an active grant for this agent (or for any agent, '*').
pub fn missing(conn: &Connection, caps: &[String], scope: &str, agent_id: Option<&str>) -> Result<Vec<String>> {
    let subject = agent_id.filter(|s| !s.is_empty()).unwrap_or("*");
    let mut out = Vec::new();
    for c in caps {
        if active(conn, subject, c, scope)?.is_none() {
            out.push(c.clone());
        }
    }
    Ok(out)
}

/// The request itself asks for a prohibited action: `Error::Policy`.
/// Comprehension work needs no human; authority is needed only when a prohibited action is requested, or an
/// authorization was started but left incomplete (`Error::Value`). With none given, analysis is limited to the
/// project's own artifacts.
pub fn reverse_engineering_block(target: Option<&str>, basis: Option<&str>, purpose: Option<&str>, text: &str) -> Result<Value> {
    if RE_PROHIBITED_RE.is_match(text) {
        return Err(Error::Policy("the request asks for an action the reverse-engineering policy prohibits".into()));
    }
    fn nz(x: Option<&str>) -> Option<&str> {
        x.filter(|s| !s.is_empty())
    }
    let given = [nz(target), nz(basis), nz(purpose)];
    let n = given.iter().flatten().count();
    if n > 0 && n < 3 {
        return Err(Error::Value("incomplete reverse-engineering authorization: give --re-target, --re-basis and --re-purpose together".into()));
    }
    let (t, b, p) = if n == 0 {
        ("the project's own artifacts", "analysis of the project owner's working tree, limited to the allowed actions", "comprehension")
    } else {
        (given[0].unwrap(), given[1].unwrap(), given[2].unwrap())
    };
    Ok(json!({"target": t, "authorization_basis": b, "purpose": p, "allowed_actions": RE_ALLOWED,
              "prohibited_actions": RE_PROHIBITED, "required_output": RE_OUTPUT}))
}

/// Python truthiness of a JSON value (for `x or default`).
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn or_empty_list(v: Option<&Value>) -> Value {
    match v {
        Some(x) if truthy(x) => x.clone(),
        _ => json!([]),
    }
}

/// sqlite value -> JSON (what `dict(row)` would hold).
pub fn col_value(row: &rusqlite::Row, i: usize) -> rusqlite::Result<Value> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(i)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => json!(n),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(_) => Value::Null,
    })
}

/// Who acted, under which mandate, with which permissions and tools, what changed, who verified it.
pub fn audit(conn: &Connection, run_id: &str) -> Result<Value> {
    type RunRow = (Option<String>, Option<String>, Option<String>, String, Option<String>, Value, Option<String>, Option<String>,
                   Option<String>, Option<String>, Option<i64>, Option<String>, String);
    let r: RunRow = match conn.query_row(
        "SELECT r.agent_id, r.model, a.version, r.mode, r.workdir, r.accepted, r.failure_type, r.status, md.body, r.metadata,
                a.unfiltered, rd.rationale, r.mission_id
         FROM runs r LEFT JOIN agents a ON a.agent_id=r.agent_id LEFT JOIN mandates md ON md.mandate_id=r.mandate_id
         LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
         WHERE r.run_id=?",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, col_value(row, 5)?, row.get(6)?, row.get(7)?,
                  row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?, row.get(12)?)),
    ) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err(Error::KeyNotFound(run_id.to_string())),
        Err(e) => return Err(e.into()),
    };
    let (agent_id, model, agent_version, mode, workdir, accepted, failure_type, status, mandate, metadata, unfiltered, rationale, mission_id) = r;
    let empty = Value::Object(Map::new());
    let m = db::loads(mandate.as_deref())?.filter(truthy).unwrap_or_else(|| empty.clone());
    let meta = db::loads(metadata.as_deref())?.filter(truthy).unwrap_or(empty);
    let mg = |k: &str| m.get(k).cloned().unwrap_or(Value::Null);
    let metag = |k: &str| meta.get(k).cloned().unwrap_or(Value::Null);

    let mut verification = Vec::new();
    let mut st = conn.prepare("SELECT evaluator_type, evaluator_id, passed, failure_type, created_at FROM evaluations WHERE run_id=?")?;
    let cols = ["evaluator_type", "evaluator_id", "passed", "failure_type", "created_at"];
    let rows = st.query_map([run_id], |row| {
        let mut o = Map::new();
        for (i, c) in cols.iter().enumerate() {
            o.insert(c.to_string(), col_value(row, i)?);
        }
        Ok(Value::Object(o))
    })?;
    for r in rows {
        verification.push(r?);
    }
    let mut events = Vec::new();
    let mut st = conn.prepare("SELECT ts, kind FROM events WHERE run_id=? OR mission_id=? ORDER BY ts")?;
    let rows = st.query_map(rusqlite::params![run_id, mission_id], |row| Ok(json!({"ts": col_value(row, 0)?, "kind": col_value(row, 1)?})))?;
    for r in rows {
        events.push(r?);
    }
    let mut mandate_out = Map::new();
    for k in ["mandate_id", "intent_id", "mission", "authority", "permissions", "constraints", "reverse_engineering"] {
        mandate_out.insert(k.into(), mg(k));
    }
    Ok(json!({
        "who": {"agent_id": agent_id, "model": model, "agent_version": agent_version, "unfiltered": unfiltered.is_some_and(|u| u != 0), "mode": mode},
        "mandate": mandate_out,
        "grants_used": or_empty_list(meta.get("grants")),
        "skills": or_empty_list(meta.get("skills")), "tools": or_empty_list(m.get("tools")),
        "isolation": metag("isolation"), "workdir": workdir,
        "changed": {"files": metag("changed"), "branch": metag("branch")},
        "verification": verification,
        "routing": rationale,
        "outcome": {"status": status, "accepted": accepted, "failure_type": failure_type},
        "events": events,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem};

    #[test]
    fn token_usage_is_not_a_secret() {
        assert!(required_capabilities("reduce token usage in the router").is_empty());
        assert_eq!(required_capabilities("rotate the API key and the refresh token"), vec!["secrets"]);
    }

    #[test]
    fn capability_rules_en_tr() {
        assert_eq!(required_capabilities("git push the summary"), vec!["git_write"]);
        assert_eq!(required_capabilities("deploy to production with the api secrets"), vec!["deployment", "secrets"]);
        assert_eq!(required_capabilities("summarize app.py and download the latest docs"), vec!["network"]);
        assert_eq!(required_capabilities("canlıya al, şifreyi değiştir"), vec!["deployment", "secrets"]);
        assert_eq!(required_capabilities("read the .env file"), vec!["secrets"]);
        assert!(required_capabilities("my.env and payroll and repay").is_empty());
        assert_eq!(required_capabilities("PAYMENTS"), vec!["payments"]);
    }

    #[test]
    fn redaction_covers_bearer_jwt_and_all_github_tokens() {
        let leaks = ["Authorization: Bearer abcdefghijklmnop1234567890",
                     "token eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk",
                     &format!("gho_{}", "a".repeat(36)), &format!("ghs_{}", "b".repeat(36))];
        for leak in leaks {
            let r = redact(leak);
            assert!(r.contains("[REDACTED]") && !r.contains(&leak[leak.len() - 10..]), "{r}");
        }
        let ant = format!("sk-ant-{}", "a".repeat(40));
        assert!(!redact(&format!("found key {ant}")).contains(&ant));
        assert_eq!(redact(""), "");
        assert_eq!(redact("password = 'hunter2hunter2'"), "[REDACTED]'"); // python: the closing quote stays
        assert_eq!(redact("no secrets here"), "no secrets here");
        assert_eq!(redact("-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----"), "[REDACTED]");
    }

    #[test]
    fn grant_scope_has_path_boundary() {
        let c = mem();
        grant(&c, "*", "network", "/Users/me/app/", Some(24.0), "sovereign").unwrap();
        assert!(active(&c, "a", "network", "/Users/me/app").unwrap().is_some());
        assert!(active(&c, "a", "network", "/Users/me/app/sub").unwrap().is_some());
        assert!(active(&c, "a", "network", "/Users/me/app-prod").unwrap().is_none());
        assert!(active(&c, "a", "network", "/Users/me/APP").unwrap().is_none());
    }

    #[test]
    fn grant_scopes_resolve_and_root_covers_everything() {
        let c = mem();
        let d = tempfile::tempdir().unwrap();
        let base = realpath(d.path());
        std::fs::create_dir(base.join("real")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        grant(&c, "*", "network", base.join("link").to_str().unwrap(), Some(24.0), "sovereign").unwrap();
        assert!(active(&c, "*", "network", base.join("real/sub").to_str().unwrap()).unwrap().is_some());
        grant(&c, "*", "secrets", "/", Some(24.0), "sovereign").unwrap();
        assert!(active(&c, "*", "secrets", "/any/project").unwrap().is_some());
    }

    #[test]
    fn expired_revoked_and_subject_scoped() {
        let c = mem();
        grant(&c, "*", "network", "/p", Some(-1.0), "sovereign").unwrap(); // already expired
        assert!(active(&c, "claude:default@haiku", "network", "/p").unwrap().is_none());
        let pid = grant(&c, "claude:default@haiku", "network", "/p", Some(1.0), "sovereign").unwrap();
        assert_eq!(active(&c, "claude:default@haiku", "network", "/p").unwrap(), Some(pid.clone()));
        assert!(active(&c, "other", "network", "/p").unwrap().is_none());
        let caps = vec!["network".to_string(), "secrets".to_string()];
        assert_eq!(missing(&c, &caps, "/p", Some("claude:default@haiku")).unwrap(), vec!["secrets"]);
        assert_eq!(missing(&c, &caps, "/p", None).unwrap(), caps);
        revoke(&c, &pid).unwrap();
        assert!(active(&c, "claude:default@haiku", "network", "/p").unwrap().is_none());
        let kinds: i64 = c.query_row("SELECT count(*) FROM events WHERE kind IN ('security.grant','security.revoke')", [], |r| r.get(0)).unwrap();
        assert_eq!(kinds, 3);
        // never-expiring grant
        let forever = grant(&c, "*", "payments", "*", None, "sovereign").unwrap();
        assert_eq!(active(&c, "x", "payments", "/anything").unwrap(), Some(forever));
    }

    #[test]
    fn unfiltered_lane_cannot_hold_privileges() {
        let c = mem();
        agent(&c, "claude:default@unfiltered", 1);
        assert!(matches!(grant(&c, "claude:default@unfiltered", "secrets", "*", Some(24.0), "sovereign"), Err(Error::Permission(_))));
        agent(&c, "claude:default@haiku", 0);
        grant(&c, "claude:default@haiku", "secrets", "*", Some(24.0), "sovereign").unwrap();
        assert!(matches!(grant(&c, "*", "nope", "*", Some(24.0), "sovereign"), Err(Error::Value(m)) if m.starts_with("unknown privileged capability: nope (one of git_write, network")));
    }

    #[test]
    fn reverse_engineering_policy() {
        let plain = reverse_engineering_block(None, None, None, "reverse engineer the config format of app.py").unwrap();
        assert_eq!(plain["target"], "the project's own artifacts");
        assert_eq!(plain["purpose"], "comprehension");
        assert!(matches!(reverse_engineering_block(Some("app.py"), None, None, "reverse engineer x"),
                         Err(Error::Value(m)) if m.contains("--re-basis")));
        assert!(matches!(reverse_engineering_block(None, None, None, "reverse engineer app.py and bypass its license check"),
                         Err(Error::Policy(m)) if m.contains("prohibits")));
        let ok = reverse_engineering_block(Some("app.py"), Some("user-owned software"), Some("interoperability"), "reverse engineer the config format").unwrap();
        assert_eq!(ok["purpose"], "interoperability");
        assert!(ok["prohibited_actions"].as_array().unwrap().contains(&json!("drm_bypass")));
        assert!(ok["required_output"].as_array().unwrap().contains(&json!("unknowns")));
    }

    #[test]
    fn audit_shape() {
        let c = mem();
        agent(&c, "claude:default@haiku", 0);
        let t = db::now();
        c.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i1','x','x','low',?)", [&t]).unwrap();
        c.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m1','i1','NEW',?,?)", [&t, &t]).unwrap();
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES ('t1','m1','research','x',?)", [&t]).unwrap();
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status, metadata) VALUES ('r1','m1','t1','claude:default@haiku',?,'done',?)",
                  rusqlite::params![t, r#"{"grants": ["prm_1"], "changed": ["a.py"], "branch": "b"}"#]).unwrap();
        c.execute("INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, counts_for_merit, created_at) VALUES ('e1','r1','deterministic',1,1,?)", [&t]).unwrap();
        let a = audit(&c, "r1").unwrap();
        assert_eq!(a["who"]["agent_id"], "claude:default@haiku");
        assert_eq!(a["who"]["unfiltered"], false);
        assert_eq!(a["grants_used"], json!(["prm_1"]));
        assert_eq!(a["skills"], json!([]));
        assert_eq!(a["changed"], json!({"files": ["a.py"], "branch": "b"}));
        assert_eq!(a["verification"][0]["passed"], 1);
        assert_eq!(a["outcome"]["status"], "done");
        assert_eq!(a["mandate"]["mission"], Value::Null);
        assert!(matches!(audit(&c, "zzz"), Err(Error::KeyNotFound(_))));
    }
}
