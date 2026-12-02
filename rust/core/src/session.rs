//! Port of session.py: session start: load the constitution version, discover capabilities, reconcile the registry,
//! health-check Ollaya, expose pending missions and only the compact current project state. Never loads full history.
use crate::config::Settings;
use crate::error::Result;
use crate::memory::Embedder;
use crate::ollaya::OllayaClient;
use crate::registry::{self, Ctx};
use crate::{config, db, intent, vault};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const RECENT_DECISIONS: i64 = 5;

pub fn constitution_version(settings: &Settings) -> String {
    match std::fs::read(settings.spec_dir.join("CONSTITUTION.md")) {
        Ok(b) => Sha256::digest(&b).iter().take(6).map(|x| format!("{x:02x}")).collect(),
        Err(_) => "unavailable".into(),
    }
}

/// `registry_ctx` = the outside world for discovery (`Ctx::with_system` in production); `vault_root` = `vault::root` (skills +
/// notes rescan only). `ollaya = None` builds the configured client.
pub fn start(conn: &Connection, settings: &Settings, project_path: Option<&str>, ollaya: Option<&OllayaClient>, embedder: Option<&dyn Embedder>, rescan_skills: bool,
             registry_ctx: &Ctx, vault_root: Option<&Path>) -> Result<Value> {
    let own;
    let ollaya = match ollaya {
        Some(o) => o,
        None => {
            own = OllayaClient::new(&settings.ollaya_url, &settings.ollaya_model);
            &own
        }
    };
    let agents = registry::discover(conn, registry_ctx)?;
    if rescan_skills {
        vault::discover(conn, &config::home_dir(), vault_root, embedder)?;
    }
    let count = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    let mut out = json!({
        "constitution_version": constitution_version(settings),
        "discovery": {"ollaya": if ollaya.health() { "healthy" } else { "unavailable" },
                      "agents": agents.iter().filter(|a| crate::security::truthy(&a["healthy"])).map(|a| a["agent_id"].clone()).collect::<Vec<_>>(),
                      "skills_discovered": count("SELECT count(*) FROM skills WHERE healthy=1")?, "tools_discovered": count("SELECT count(*) FROM tools WHERE healthy=1")?},
        "pending_missions": count("SELECT count(*) FROM missions WHERE state NOT IN ('ARCHIVED','CANCELLED','FAILED','QUARANTINED')")?,
        "load_policy": {"full_history": false, "recent_decisions": RECENT_DECISIONS, "hot_project_state_only": true, "retrieve_memory_lazily": true},
    });
    if let Some(path) = project_path {
        let p = intent::resolve_project(conn, path)?;
        let sha: String = p["git_sha"].as_str().unwrap_or("").chars().take(10).collect();
        out["session"] = json!({"project": p["path"], "project_stage": p["stage"], "language": p["dominant_language"], "git_sha": sha});
        let decisions: Vec<String> = conn
            .prepare_cached(
                "SELECT rd.rationale FROM routing_decisions rd JOIN tasks t ON t.task_id=rd.task_id JOIN missions m ON m.mission_id=t.mission_id
                 WHERE m.project_id=? ORDER BY rd.created_at DESC LIMIT ?")?
            .query_map(rusqlite::params![p["project_id"].as_str(), RECENT_DECISIONS], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        out["recent_decisions"] = json!(decisions);
    }
    db::record_event(conn, "session.start", Some(&out), &Default::default(), true)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::CmdOut;
    use crate::testutil::{git_repo, mem};
    use std::time::Duration;

    #[test]
    fn session_start_is_compact() {
        let c = mem();
        let tmp = tempfile::tempdir().unwrap();
        let repo = git_repo(&tmp.path().join("p"));
        std::fs::write(repo.join("main.py"), "print(1)\n").unwrap();
        let settings = config::load_settings_from(|k| (k == "INTENTOCRACY_HOME").then(|| tmp.path().join("home").to_string_lossy().into_owned())).unwrap();
        let which = |_: &str| None::<String>; // nothing installed: observe() finds no runtimes
        let run = |_: &[&str], _: Duration| -> std::io::Result<CmdOut> { Err(std::io::Error::new(std::io::ErrorKind::NotFound, "none")) };
        let cache = tmp.path().join("models_cache.json");
        let sb = || false;
        let ctx = Ctx { which: &which, run: &run, env: &|_| None, codex_cache: &cache, sandbox_available: &sb };
        // an unreachable Ollaya
        let dead = OllayaClient::new("http://127.0.0.1:9", "x");
        let out = start(&c, &settings, repo.to_str(), Some(&dead), None, false, &ctx, None).unwrap();
        assert!(out["discovery"]["ollaya"] == "unavailable" && out["load_policy"]["full_history"] == false);
        assert!(out["session"]["language"] == "python" && out["pending_missions"] == 0, "{out}");
        assert_eq!(out["session"]["git_sha"].as_str().unwrap().len(), 10);
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='session.start'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert!(constitution_version(&settings).len() == 12 || constitution_version(&settings) == "unavailable");
    }
}
