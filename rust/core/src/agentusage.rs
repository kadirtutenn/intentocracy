//! What the Agents screen charts (port of agentusage.py): per agent, how work ended and what a verified-accepted run
//! cost in tokens, plus a daily series. Provider/quota trouble is shown, never scored: it stays out of the accept
//! rate's denominator.
use crate::error::Result;
use crate::util::{round_int, round_to};
use crate::verify;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

/// fewer decided runs than this and the accept rate is noise, the UI dims the point
pub const MIN_SCORED: i64 = 3;

fn outcome(accepted: Option<i64>, failure_type: Option<&str>, error: &str) -> &'static str {
    if accepted == Some(1) {
        return "accepted";
    }
    // runs recorded before a provider message was recognised are read back by text
    let provider_text = verify::PROVIDER_ERRORS.iter().chain(verify::PROVIDER_ERRORS_NET.iter()).any(|k| error.contains(k));
    if failure_type == Some("ENVIRONMENT") || (failure_type == Some("TOOL") && provider_text) {
        return "provider";
    }
    if failure_type == Some("MODEL") {
        return "model";
    }
    if failure_type.is_some_and(|f| !f.is_empty()) { "other" } else { "pending" }
}

#[derive(Default)]
struct Agent {
    id: String,
    runs: i64,
    tokens: i64,
    accepted_tokens: i64,
    accepted: i64,
    model: i64,
    provider: i64,
    other: i64,
    pending: i64,
}

#[derive(Default)]
struct Day {
    day: String,
    primary_tokens: i64,
    replay_tokens: i64,
    accepted: i64,
    accepted_tokens: i64,
}

pub fn view(conn: &Connection, days: i64) -> Result<Value> {
    let mut st = conn.prepare_cached(
        "SELECT r.agent_id, r.mode, substr(r.started_at, 1, 10) AS day, r.accepted, r.failure_type,
                CAST(json_extract(r.cost, '$.total_tokens') AS INTEGER) AS tokens,
                lower(coalesce((SELECT f.root_cause FROM failures f WHERE f.run_id=r.run_id LIMIT 1), '')) AS err
         FROM runs r WHERE r.ended_at IS NOT NULL AND r.started_at >= date('now', ?)")?;
    let rows = st.query_map([format!("-{days} days")], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, Option<i64>>(5)?, r.get::<_, String>(6)?))
    })?.collect::<std::result::Result<Vec<_>, _>>()?;
    let (mut agents, mut a_idx): (Vec<Agent>, HashMap<String, usize>) = (vec![], HashMap::new());
    let (mut daily, mut d_idx): (Vec<Day>, HashMap<String, usize>) = (vec![], HashMap::new());
    for (agent_id, mode, day, accepted, failure_type, tokens, err) in rows {
        let tokens = tokens.unwrap_or(0);
        let di = *d_idx.entry(day.clone()).or_insert_with(|| {
            daily.push(Day { day, ..Default::default() });
            daily.len() - 1
        });
        match mode.as_deref() {
            Some("replay") => {
                daily[di].replay_tokens += tokens;
                continue;
            }
            Some("primary") => {}
            _ => continue,
        }
        let o = outcome(accepted, failure_type.as_deref(), &err);
        let ai = *a_idx.entry(agent_id.clone()).or_insert_with(|| {
            agents.push(Agent { id: agent_id, ..Default::default() });
            agents.len() - 1
        });
        let a = &mut agents[ai];
        a.runs += 1;
        a.tokens += tokens;
        match o {
            "accepted" => a.accepted += 1,
            "model" => a.model += 1,
            "provider" => a.provider += 1,
            "other" => a.other += 1,
            _ => a.pending += 1,
        }
        daily[di].primary_tokens += tokens;
        if o == "accepted" {
            a.accepted_tokens += tokens;
            daily[di].accepted += 1;
            daily[di].accepted_tokens += tokens;
        }
    }
    // (accept_rate, tokens_per_accepted) per agent, as Python's rounded values
    struct Out {
        a: Agent,
        scored: i64,
        rate: Option<f64>,
        tpa: Option<i64>,
    }
    let mut out: Vec<Out> = agents.into_iter().map(|a| {
        let scored = a.runs - a.provider - a.pending;
        let rate = (scored != 0).then(|| round_to(a.accepted as f64 / scored as f64, 3));
        let tpa = (a.accepted != 0 && a.tokens != 0).then(|| round_int(a.tokens as f64 / a.accepted as f64));
        Out { a, scored, rate, tpa }
    }).collect();
    let pts: Vec<(usize, f64, i64)> = out.iter().enumerate().filter_map(|(i, o)| Some((i, o.rate?, o.tpa?))).collect();
    let pareto = |i: usize| -> bool {
        // Pareto: nobody is both cheaper and at least as accurate
        pts.iter().find(|p| p.0 == i).is_some_and(|me| !pts.iter().any(|b| b.0 != i && b.2 <= me.2 && b.1 >= me.1 && (b.2, b.1) != (me.2, me.1)))
    };
    let par: Vec<bool> = (0..out.len()).map(pareto).collect();
    let mut idx: Vec<usize> = (0..out.len()).collect();
    // accepted rate descending (None last), then cheaper per accepted first; stable like Python's sort
    idx.sort_by(|&x, &y| {
        let (ox, oy) = (&out[x], &out[y]);
        ox.rate.is_none().cmp(&oy.rate.is_none())
            .then((-ox.rate.unwrap_or(0.0)).partial_cmp(&-oy.rate.unwrap_or(0.0)).unwrap())
            .then((ox.tpa.map_or(1e18, |v| v as f64)).partial_cmp(&oy.tpa.map_or(1e18, |v| v as f64)).unwrap())
    });
    let agents_json: Vec<Value> = idx.iter().map(|&i| {
        let o = &mut out[i];
        let a = &o.a;
        json!({"agent_id": a.id, "runs": a.runs, "tokens": a.tokens, "accepted_tokens": a.accepted_tokens, "accepted": a.accepted, "model": a.model,
               "provider": a.provider, "other": a.other, "pending": a.pending, "scored": o.scored, "accept_rate": o.rate,
               "tokens_per_accepted": o.tpa, "low_sample": o.scored < MIN_SCORED, "pareto": par[i]})
    }).collect();
    daily.sort_by(|a, b| a.day.cmp(&b.day));
    let series: Vec<Value> = daily.iter().map(|d| json!({
        "day": d.day, "primary_tokens": d.primary_tokens, "replay_tokens": d.replay_tokens, "accepted": d.accepted, "accepted_tokens": d.accepted_tokens,
        "tokens_per_accepted": (d.accepted != 0).then(|| round_int(d.primary_tokens as f64 / d.accepted as f64))})).collect();
    Ok(json!({"days": days, "agents": agents_json, "daily": series,
              "totals": {"primary_tokens": daily.iter().map(|d| d.primary_tokens).sum::<i64>(), "replay_tokens": daily.iter().map(|d| d.replay_tokens).sum::<i64>()}}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::testutil::{agent, mem, task};

    fn run(c: &Connection, agent_id: &str, mode: &str, accepted: Option<i64>, failure: Option<&str>, tokens: i64, root_cause: Option<&str>) -> String {
        let (mid, tid) = task(c, "research");
        let rid = db::new_id("run");
        let t = db::now();
        c.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, mode, failure_type, cost) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
                  rusqlite::params![rid, mid, tid, agent_id, t, t, "done", accepted, mode, failure, db::dumps(&json!({"total_tokens": tokens}))]).unwrap();
        if let Some(rc) = root_cause {
            c.execute("INSERT INTO failures(failure_id, run_id, failure_type, root_cause, created_at) VALUES (?,?,?,?,?)",
                      rusqlite::params![db::new_id("fai"), rid, failure.unwrap_or("TOOL"), rc, t]).unwrap();
        }
        rid
    }

    #[test]
    fn outcomes_accept_rate_pareto_and_daily() {
        let c = mem();
        agent(&c, "a:cheap", 0);
        agent(&c, "a:dear", 0);
        for _ in 0..3 {
            run(&c, "a:cheap", "primary", Some(1), None, 100, None);
        }
        run(&c, "a:cheap", "primary", Some(0), Some("MODEL"), 100, None);
        for _ in 0..3 {
            run(&c, "a:dear", "primary", Some(1), None, 500, None);
        }
        run(&c, "a:dear", "primary", None, Some("ENVIRONMENT"), 50, None); // provider: not scored
        run(&c, "a:dear", "primary", None, Some("TOOL"), 10, Some("Rate limit hit")); // provider by text
        run(&c, "a:dear", "replay", None, None, 77, None);
        let v = view(&c, 30).unwrap();
        let a = v["agents"].as_array().unwrap();
        assert_eq!(a[0]["agent_id"], "a:dear"); // accept rate 1.0 first
        assert_eq!((a[0]["scored"].as_i64(), a[0]["provider"].as_i64(), a[0]["accept_rate"].as_f64()), (Some(3), Some(2), Some(1.0)));
        assert_eq!(a[1]["accept_rate"], 0.75);
        assert_eq!(a[0]["tokens_per_accepted"], 520); // all spend, wasted included: (1500 + 50 + 10) / 3
        assert_eq!(a[1]["tokens_per_accepted"], 133);
        assert!(a[0]["pareto"] == true && a[1]["pareto"] == true); // neither is both cheaper and at least as accurate
        assert_eq!(v["totals"]["replay_tokens"], 77);
        assert_eq!(v["daily"].as_array().unwrap().len(), 1);
    }
}
