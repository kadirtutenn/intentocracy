//! Port of champions.py: champion / challenger per task bucket. Promotion needs sustained verified evidence; one failure never demotes.
use crate::error::Result;
use crate::router::{self, PriorTable};
use crate::util::round_to;
use crate::db;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

pub const PROMOTE_MIN_SAMPLES: i64 = 5;
pub const PROMOTE_MIN_P: f64 = 0.6;
pub const DEMOTE_CONSECUTIVE_FAILURES: usize = 3;
/// ~80% one-sided lower bound
pub const Z: f64 = 1.28;
/// max share of recent medium-risk primary runs that also get a shadow challenger
pub const SHADOW_RATE: f64 = 0.25;
pub const SHADOW_WINDOW: i64 = 20;

#[derive(Debug, Clone)]
pub struct Stat {
    pub agent_id: String,
    pub n: i64,
    pub p: f64,
    pub lower: f64,
    pub mean_wall_s: Option<f64>,
}

impl Stat {
    pub fn to_value(&self) -> Value {
        json!({"n": self.n, "p": self.p, "lower": self.lower, "mean_wall_s": self.mean_wall_s})
    }
}

/// Per-agent standing in one bucket, in leaderboard order.
pub fn stats(conn: &Connection, pt: &PriorTable, bucket: &str) -> Result<Vec<Stat>> {
    Ok(router::leaderboard(conn, pt, Some(bucket))?
        .iter()
        .map(|row| {
            let agent = row["agent_id"].as_str().unwrap_or("").to_string();
            let p0 = router::prior_for(pt, &agent, Some(bucket));
            let (wins, samples) = (row["wins"].as_i64().unwrap_or(0) as f64, row["verified_samples"].as_i64().unwrap_or(0) as f64);
            let (al, be) = (p0.0 + wins, p0.1 + samples - wins);
            let p = al / (al + be);
            let sd = (al * be / ((al + be).powi(2) * (al + be + 1.0))).sqrt();
            Stat { agent_id: agent, n: samples as i64, p: round_to(p, 4), lower: p - Z * sd, mean_wall_s: row["mean_wall_s"].as_f64() }
        })
        .collect())
}

/// Consecutive verified failures, newest first.
pub fn recent_failures(conn: &Connection, agent_id: &str, bucket: &str) -> Result<usize> {
    let mut st = conn.prepare_cached(
        "SELECT e.passed FROM evaluations e JOIN runs r ON r.run_id=e.run_id JOIN tasks t ON t.task_id=r.task_id
         WHERE r.agent_id=? AND t.bucket=? AND e.counts_for_merit=1 ORDER BY e.created_at DESC")?;
    let mut n = 0;
    for r in st.query_map([agent_id, bucket], |r| r.get::<_, Option<i64>>(0))? {
        if r?.unwrap_or(0) != 0 {
            break;
        }
        n += 1;
    }
    Ok(n)
}

pub fn champion(conn: &Connection, bucket: &str) -> Result<Option<String>> {
    Ok(conn.prepare_cached("SELECT agent_id FROM champions WHERE bucket=?")?.query_row([bucket], |r| r.get(0)).optional()?)
}

/// Re-evaluate a bucket's champion after new verified evidence. Returns what changed.
pub fn update(conn: &Connection, pt: &PriorTable, bucket: &str) -> Result<Value> {
    let st = stats(conn, pt, bucket)?;
    let mut current = champion(conn, bucket)?;
    let mut after = current.clone();
    let out = |before: &Option<String>, after: &Option<String>| json!({"bucket": bucket, "before": before, "after": after});
    let before = current.clone();
    if let Some(c) = current.clone() {
        if recent_failures(conn, &c, bucket)? >= DEMOTE_CONSECUTIVE_FAILURES {
            conn.execute("DELETE FROM champions WHERE bucket=?", [bucket])?;
            db::record_event(conn, "champion.demoted", Some(&json!({"bucket": bucket, "agent_id": c, "reason": format!("{DEMOTE_CONSECUTIVE_FAILURES} consecutive verified failures")})),
                             &Default::default(), true)?;
            current = None;
            after = None;
        }
    }
    // an agent on a verified failure streak cannot be (re)promoted until it succeeds again
    let mut eligible: Vec<&Stat> = vec![];
    for s in &st {
        if s.n >= PROMOTE_MIN_SAMPLES && s.p >= PROMOTE_MIN_P && recent_failures(conn, &s.agent_id, bucket)? == 0 {
            eligible.push(s);
        }
    }
    let Some(mut best) = eligible.first().copied() else { return Ok(out(&before, &after)) };
    for s in &eligible[1..] {
        let key = |x: &Stat| (x.lower, -x.mean_wall_s.filter(|w| *w != 0.0).unwrap_or(1e9));
        let (a, b) = (key(s), key(best));
        if a.0.partial_cmp(&b.0).unwrap().then(a.1.partial_cmp(&b.1).unwrap()) == std::cmp::Ordering::Greater {
            best = s;
        }
    }
    let cur_p = current.as_ref().and_then(|c| st.iter().find(|s| &s.agent_id == c)).map_or(0.0, |s| s.p);
    if current.is_none() || (current.as_deref() != Some(best.agent_id.as_str()) && best.lower > cur_p) {
        conn.execute(
            "INSERT INTO champions(bucket, agent_id, since, evidence) VALUES (?,?,?,?)
             ON CONFLICT(bucket) DO UPDATE SET agent_id=excluded.agent_id, since=excluded.since, evidence=excluded.evidence",
            rusqlite::params![bucket, best.agent_id, db::now(), db::dumps(&best.to_value())])?;
        db::record_event(conn, "champion.promoted", Some(&json!({"bucket": bucket, "agent_id": best.agent_id, "replaced": current, "evidence": best.to_value()})), &Default::default(), true)?;
        after = Some(best.agent_id.clone());
    }
    Ok(out(&before, &after))
}

/// Per bucket: champion and challengers (everyone else with evidence), with their standing.
pub fn table(conn: &Connection, pt: &PriorTable) -> Result<Vec<Value>> {
    let buckets: std::collections::BTreeSet<String> = router::leaderboard(conn, pt, None)?.iter().map(|r| r["bucket"].as_str().unwrap_or("").to_string()).collect();
    let mut out = vec![];
    for bucket in buckets {
        let champ = champion(conn, &bucket)?;
        let mut st = stats(conn, pt, &bucket)?;
        st.sort_by(|a, b| b.p.partial_cmp(&a.p).unwrap());
        for s in st {
            out.push(json!({"bucket": bucket, "agent_id": s.agent_id, "role": if champ.as_deref() == Some(&s.agent_id) { "champion" } else { "challenger" },
                            "verified_samples": s.n, "p_accept": s.p, "lower_bound": round_to(s.lower, 3)}));
        }
    }
    Ok(out)
}

/// Medium risk: the champion works, one under-measured challenger may produce an unapplied artifact.
pub fn pick_shadow(conn: &Connection, pt: &PriorTable, candidates: &[Value], selected: &str, fp: &Value) -> Result<Option<String>> {
    if fp["risk"] != "medium" {
        return Ok(None);
    }
    let rows: Vec<Option<String>> = conn
        .prepare_cached("SELECT shadow_agent_id FROM routing_decisions WHERE json_extract(fingerprint, '$.risk')='medium' ORDER BY created_at DESC LIMIT ?")?
        .query_map([SHADOW_WINDOW], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if !rows.is_empty() && rows.iter().filter(|r| r.is_some()).count() as f64 / rows.len() as f64 >= SHADOW_RATE {
        return Ok(None);
    }
    let bucket = fp["bucket"].as_str().unwrap_or("");
    let mut pool: Vec<(i64, i64, String)> = vec![];
    for c in candidates {
        let id = c["agent_id"].as_str().unwrap_or("");
        if id == selected || c["metadata"]["tier"].as_i64().unwrap_or(2) >= router::FRONTIER_TIER {
            continue;
        }
        let n = router::merit(conn, pt, id, bucket)?.2;
        if n < router::MIN_SAMPLES as i64 {
            pool.push((n, router::coverage(conn, id)?, id.to_string()));
        }
    }
    Ok(pool.into_iter().min().map(|p| p.2))
}

pub fn enqueue(conn: &Connection, source_run_id: &str, agent_id: &str, mode: &str, reason: &str) -> Result<Option<String>> {
    let rid = db::new_id("rpl");
    let n = conn.execute("INSERT OR IGNORE INTO night_replay_queue(replay_id, source_run_id, agent_id, mode, reason, created_at, updated_at) VALUES (?,?,?,?,?,?,?)",
                         rusqlite::params![rid, source_run_id, agent_id, mode, reason, db::now(), db::now()])?;
    Ok((n > 0).then_some(rid))
}

/// Replay verified tasks against healthy agents with coverage debt in that bucket.
pub fn enqueue_coverage_replays(conn: &Connection, pt: &PriorTable, limit: usize) -> Result<Vec<String>> {
    let sources: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT r.run_id, t.bucket FROM runs r JOIN tasks t ON t.task_id=r.task_id
             WHERE r.mode='primary' AND r.accepted=1 AND r.verified=1 AND json_array_length(json_extract(r.metadata, '$.checks')) > 0
             ORDER BY r.started_at DESC LIMIT 50")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut meta: Vec<(String, Value)> = vec![];
    for r in conn.prepare_cached("SELECT agent_id, metadata FROM agents WHERE healthy=1")?.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
        let (a, m) = r?;
        meta.push((a, db::loads(m.as_deref())?.filter(crate::security::truthy).unwrap_or_else(|| json!({}))));
    }
    let agents: Vec<&(String, Value)> = meta.iter().filter(|(_, m)| m["tier"].as_i64().unwrap_or(2) < router::FRONTIER_TIER).collect();
    let mut out = vec![];
    for (run_id, bucket) in &sources {
        let fp: Option<String> = conn.prepare_cached("SELECT fingerprint FROM tasks WHERE task_id=(SELECT task_id FROM runs WHERE run_id=?)")?.query_row([run_id], |r| r.get(0)).optional()?;
        let mutates = db::loads(fp.as_deref())?.is_some_and(|f| f.get("mutates").is_some_and(crate::security::truthy));
        let mut order: Vec<(i64, &(String, Value))> = vec![];
        for a in &agents {
            order.push((router::merit(conn, pt, &a.0, bucket)?.2, a));
        }
        order.sort_by_key(|x| x.0); // stable: sorted(agents, key=merit n)
        for (n, (agent_id, m)) in order {
            if mutates && m["role"] == "plan" {
                continue; // a plan agent cannot edit: replaying a write task on it measures the role, not the model
            }
            if out.len() >= limit {
                return Ok(out);
            }
            if n >= router::MIN_SAMPLES as i64 {
                continue;
            }
            let ran: Option<i64> = conn.prepare_cached("SELECT 1 FROM runs WHERE task_id=(SELECT task_id FROM runs WHERE run_id=?) AND agent_id=?")?.query_row([run_id, agent_id], |r| r.get(0)).optional()?;
            if ran.is_some() {
                continue;
            }
            if let Some(rid) = enqueue(conn, run_id, agent_id, "replay", &format!("coverage debt in {bucket}"))? {
                out.push(rid);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{agent, mem, verified_run};

    fn pt() -> PriorTable {
        PriorTable::empty()
    }
    fn runs(c: &Connection, a: &str, ok: bool, n: usize) {
        for _ in 0..n {
            verified_run(c, a, "testing", ok, None, 1, None);
        }
    }

    #[test]
    fn promotion_requires_n_samples() {
        let c = mem();
        agent(&c, "a:1", 0);
        runs(&c, "a:1", true, 1);
        assert!(update(&c, &pt(), "testing").unwrap()["after"].is_null()); // one run never crowns a champion
        runs(&c, "a:1", true, 5);
        assert_eq!(update(&c, &pt(), "testing").unwrap()["after"], "a:1");
    }

    #[test]
    fn one_failure_no_demotion() {
        let c = mem();
        agent(&c, "a:1", 0);
        runs(&c, "a:1", true, 6);
        update(&c, &pt(), "testing").unwrap();
        runs(&c, "a:1", false, 1);
        assert_eq!(update(&c, &pt(), "testing").unwrap()["after"], "a:1");
        runs(&c, "a:1", false, 2);
        assert!(update(&c, &pt(), "testing").unwrap()["after"].is_null());
        let n: i64 = c.query_row("SELECT count(*) FROM events WHERE kind='champion.demoted'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn challenger_must_beat_champion_clearly() {
        let c = mem();
        agent(&c, "a:1", 0);
        agent(&c, "b:1", 0);
        runs(&c, "a:1", true, 6);
        update(&c, &pt(), "testing").unwrap();
        runs(&c, "b:1", true, 6);
        assert_eq!(update(&c, &pt(), "testing").unwrap()["after"], "a:1"); // equal evidence: no churn
        let t = table(&c, &pt()).unwrap();
        assert!(t.iter().any(|r| r["agent_id"] == "a:1" && r["role"] == "champion") && t.iter().any(|r| r["agent_id"] == "b:1" && r["role"] == "challenger"));
    }

    #[test]
    fn shadow_picks_one_under_measured_challenger_for_medium_risk_only_and_is_rate_limited() {
        let c = mem();
        agent(&c, "a:1", 0);
        agent(&c, "b:1", 0);
        runs(&c, "a:1", true, 6);
        let cands = vec![json!({"agent_id": "a:1", "metadata": {}}), json!({"agent_id": "b:1", "metadata": {}}), json!({"agent_id": "f:1", "metadata": {"tier": 4}})];
        let med = json!({"bucket": "testing", "risk": "medium"});
        assert_eq!(pick_shadow(&c, &pt(), &cands, "a:1", &med).unwrap().as_deref(), Some("b:1")); // frontier tier never; the selected agent never
        assert_eq!(pick_shadow(&c, &pt(), &cands, "a:1", &json!({"bucket": "testing", "risk": "low"})).unwrap(), None);
        for i in 0..4 {
            let (_, tid) = crate::testutil::task(&c, "testing");
            c.execute("INSERT INTO routing_decisions(routing_id, task_id, selected_agent_id, shadow_agent_id, fingerprint, rationale, created_at) VALUES (?,?,?,?,?,?,?)",
                      rusqlite::params![format!("rte_{i}"), tid, "a:1", "b:1", r#"{"risk": "medium"}"#, "x", crate::db::now()]).unwrap();
        }
        assert_eq!(pick_shadow(&c, &pt(), &cands, "a:1", &med).unwrap(), None); // 4/4 recent medium decisions already shadowed
    }

    #[test]
    fn replays_target_coverage_debt_and_never_plan_agents_for_write_tasks() {
        let c = mem();
        for a in ["a:1", "b:1", "p:1"] {
            agent(&c, a, 0);
        }
        c.execute("UPDATE agents SET metadata='{\"role\": \"plan\"}' WHERE agent_id='p:1'", []).unwrap();
        let rid = verified_run(&c, "a:1", "testing", true, None, 1, None);
        c.execute("UPDATE runs SET mode='primary', metadata='{\"checks\": [\"true\"]}' WHERE run_id=?", [&rid]).unwrap();
        c.execute("UPDATE tasks SET fingerprint='{\"mutates\": true}' WHERE task_id=(SELECT task_id FROM runs WHERE run_id=?)", [&rid]).unwrap();
        let q = enqueue_coverage_replays(&c, &pt(), 5).unwrap();
        let agents: Vec<String> = c.prepare("SELECT agent_id FROM night_replay_queue ORDER BY agent_id").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<std::result::Result<_, _>>().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(agents, ["b:1"]); // a:1 already ran it; the plan agent cannot replay a write task
        assert!(enqueue(&c, &rid, "b:1", "replay", "x").unwrap().is_none()); // one queue row per (source run, agent, mode)
    }
}
