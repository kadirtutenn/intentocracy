//! Connectivity alerts per agent group (an adapter, or an adapter + provider prefix such as `opencode-go`). A group is
//! down when none of its agents is healthy and at least one failed for an account/connection reason. The operator answers
//! "fix this" (open the login) or "no problem" (silence it until the group recovers); an unanswered alert repeats every
//! `REPEAT_H` hours. Retired variants (`unsupported`, `not_installed`) never alarm. Port of `agentalerts.py`.
use crate::db;
use crate::error::{Error, Result};
use crate::registry;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub const REPEAT_H: i64 = 12;
const FMT: &str = "%Y-%m-%dT%H:%M:%S.%6fZ";
/// status -> alert kind, in severity order (the worst failing agent names the group's reason)
const KIND: [(&str, &str); 3] = [("quota_unavailable", "quota"), ("unhealthy", "auth"), ("temporarily_failed", "outage")];

fn fix_command(adapter: &str) -> Value {
    match adapter {
        "claude" => json!("claude auth login"),
        "codex" => json!("codex login"),
        "opencode" => json!("opencode auth login"),
        "agy" => json!("agy"),
        _ => Value::Null,
    }
}

pub fn group_of(agent: &Value) -> String {
    let adapter = agent["adapter"].as_str().unwrap_or("");
    let model = agent["model"].as_str().unwrap_or("");
    match model.split_once('/') {
        Some((head, _)) => format!("{adapter}:{head}"),
        None => adapter.to_string(),
    }
}

fn kind_rank(status: &str) -> Option<usize> {
    KIND.iter().position(|(s, _)| *s == status)
}

/// Down groups in first-seen order, each `{group, adapter, kind, agents, reason, fix_command}`.
pub fn down_groups(conn: &Connection) -> Result<Vec<Value>> {
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for a in registry::all_agents(conn)? {
        let g = group_of(&a);
        match groups.iter_mut().find(|(k, _)| *k == g) {
            Some((_, v)) => v.push(a),
            None => groups.push((g, vec![a])),
        }
    }
    let mut out = Vec::new();
    for (g, agents) in groups {
        let status = |a: &Value| a["status"].as_str().unwrap_or("").to_string();
        let bad: Vec<&Value> = agents.iter().filter(|a| kind_rank(&status(a)).is_some()).collect();
        if !bad.is_empty() && !agents.iter().any(|a| status(a) == "healthy") {
            let worst = bad.iter().min_by_key(|a| kind_rank(&status(a))).unwrap();
            let adapter = worst["adapter"].as_str().unwrap_or("");
            let kind = KIND[kind_rank(&status(worst)).unwrap()].1;
            out.push(json!({"group": g, "adapter": adapter, "kind": kind,
                            "agents": bad.iter().map(|a| a["agent_id"].clone()).collect::<Vec<_>>(),
                            "reason": registry::health(worst)["status_reason"], "fix_command": fix_command(adapter)}));
        }
    }
    Ok(out)
}

/// Alerts to show now; stamps them as notified. Recovered groups forget a previous "no problem".
pub fn due(conn: &Connection, now: Option<DateTime<Utc>>) -> Result<Vec<Value>> {
    let now = now.unwrap_or_else(Utc::now);
    let down = down_groups(conn)?;
    let cutoff = (now - Duration::hours(REPEAT_H)).format(FMT).to_string();
    db::in_txn(conn, || {
        let known: Vec<String> = conn.prepare("SELECT group_id FROM agent_alerts")?.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        for g in known {
            if !down.iter().any(|d| d["group"] == g.as_str()) {
                conn.execute("DELETE FROM agent_alerts WHERE group_id=?", [&g])?;
            }
        }
        let mut out = Vec::new();
        for alert in &down {
            let g = alert["group"].as_str().unwrap_or("");
            let row: Option<(Option<i64>, Option<String>)> = conn
                .query_row("SELECT dismissed, last_notified_at FROM agent_alerts WHERE group_id=?", [g], |r| Ok((r.get(0)?, r.get(1)?)))
                .map(Some)
                .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
            if let Some((dismissed, last)) = row {
                if dismissed.is_some_and(|d| d != 0) || last.as_deref().is_some_and(|l| !l.is_empty() && l > cutoff.as_str()) {
                    continue;
                }
            }
            conn.execute("INSERT INTO agent_alerts(group_id, last_notified_at) VALUES (?,?) \
                          ON CONFLICT(group_id) DO UPDATE SET last_notified_at=excluded.last_notified_at", params![g, now.format(FMT).to_string()])?;
            out.push(alert.clone());
        }
        Ok(out)
    })
}

/// `no_problem` silences the group until it recovers; `fix` restarts the `REPEAT_H` clock (the operator is on it).
pub fn ack(conn: &Connection, group: &str, action: &str) -> Result<Value> {
    if action != "no_problem" && action != "fix" {
        return Err(Error::Value("action must be no_problem or fix".into()));
    }
    db::in_txn(conn, || {
        conn.execute("INSERT INTO agent_alerts(group_id, dismissed, last_notified_at) VALUES (?,?,?) ON CONFLICT(group_id) DO UPDATE \
                      SET dismissed=excluded.dismissed, last_notified_at=excluded.last_notified_at",
                     params![group, (action == "no_problem") as i64, db::now()])?;
        Ok(())
    })?;
    Ok(json!({"group": group, "action": action}))
}

/// After a login: a few of the group's failed agents to re-probe (one healthy agent ends the alert).
pub fn agents_to_recheck(conn: &Connection, group: &str, limit: usize) -> Result<Vec<String>> {
    Ok(down_groups(conn)?
        .iter()
        .find(|d| d["group"] == group)
        .map(|d| d["agents"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).take(limit).collect())
        .unwrap_or_default())
}

/// Python default for `limit`.
pub fn default_recheck_limit() -> usize {
    registry::REPROBE_PER_PASS as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem};

    fn ag(c: &Connection, id: &str, status: &str, model: &str, reason: &str) {
        agent(c, id, 0);
        c.execute("UPDATE agents SET status=?, healthy=?, model=?, status_reason=? WHERE agent_id=?",
                  params![status, (status == "healthy") as i64, model, reason, id]).unwrap();
    }
    fn find<'a>(d: &'a [Value], g: &str) -> &'a Value {
        d.iter().find(|x| x["group"] == g).unwrap()
    }

    #[test]
    fn group_down_only_when_nothing_healthy() {
        let c = mem();
        ag(&c, "claude:a", "unhealthy", "m", "OAuth session expired");
        ag(&c, "claude:b", "unhealthy", "m", "OAuth session expired");
        ag(&c, "opencode:free-1", "healthy", "opencode/x", "OAuth session expired");
        ag(&c, "opencode:go-1", "quota_unavailable", "opencode-go/y", "This API key has expired.");
        ag(&c, "codex:old", "unsupported", "m", "OAuth session expired");
        let down = down_groups(&c).unwrap();
        let mut names: Vec<&str> = down.iter().map(|d| d["group"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["claude", "opencode:opencode-go"]);
        assert_eq!(find(&down, "claude")["fix_command"], "claude auth login");
        assert_eq!(find(&down, "claude")["kind"], "auth");
        assert_eq!(find(&down, "opencode:opencode-go")["kind"], "quota");
    }

    #[test]
    fn repeats_every_12h_until_answered() {
        let c = mem();
        ag(&c, "claude:a", "unhealthy", "m", "OAuth session expired");
        let t0 = Utc::now();
        let first = due(&c, Some(t0)).unwrap();
        assert_eq!(first.iter().map(|a| a["group"].as_str().unwrap()).collect::<Vec<_>>(), ["claude"]);
        assert!(due(&c, Some(t0 + Duration::hours(11))).unwrap().is_empty());
        assert_eq!(due(&c, Some(t0 + Duration::hours(13))).unwrap().len(), 1);
    }

    #[test]
    fn no_problem_is_silent_until_recovery() {
        let c = mem();
        ag(&c, "claude:a", "unhealthy", "m", "OAuth session expired");
        ack(&c, "claude", "no_problem").unwrap();
        assert!(due(&c, Some(Utc::now() + Duration::days(3))).unwrap().is_empty());
        registry::set_status(&c, "claude:a", "healthy", "ok").unwrap();
        assert!(due(&c, None).unwrap().is_empty(), "recovered: the old answer is forgotten");
        registry::set_status(&c, "claude:a", "unhealthy", "expired again").unwrap();
        assert_eq!(due(&c, None).unwrap().len(), 1);
    }

    #[test]
    fn fix_restarts_the_clock_and_rejects_unknown_action() {
        let c = mem();
        ag(&c, "claude:a", "unhealthy", "m", "OAuth session expired");
        ack(&c, "claude", "fix").unwrap();
        assert!(due(&c, Some(Utc::now() + Duration::hours(1))).unwrap().is_empty());
        assert_eq!(agents_to_recheck(&c, "claude", default_recheck_limit()).unwrap(), ["claude:a"]);
        assert!(matches!(ack(&c, "claude", "later"), Err(Error::Value(_))));
    }
}
