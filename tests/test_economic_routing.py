"""Routing on expected cost per ACCEPTED outcome, low-risk S implementation work only; unknown cost is never imputed."""
from intentocracy import db, economics, router
from tests.helpers import agent

FP = {"bucket": "code_small_edit", "risk": "low", "complexity": 1, "mutates": True}
CHEAP, CHEAP2, STRONG = "opencode:build@x", "agy:default@default", "claude:default@opus"
W = router.DEFAULT_POLICY["cost_weights"]


def setup_agents(conn):
    out = []
    for a, tier in ((CHEAP, 1), (CHEAP2, 1), (STRONG, 3)):
        row = agent(conn, a)
        conn.execute("UPDATE agents SET metadata=? WHERE agent_id=?", (db.dumps({"tier": tier}), a))
        out.append({**row, "isolation": "worktree", "metadata": {"tier": tier}})
    conn.commit()
    return out


def obs(conn, agent_id, accepted, fresh, out, cache=0, fp=FP, failure=None):
    t, iid, mid, tid, rid = db.now(), db.new_id("int"), db.new_id("mis"), db.new_id("tsk"), db.new_id("run")
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES (?,?,?,?,?)", (iid, "x", "x", "low", t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)", (mid, iid, "NEW", t, t))
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, fingerprint, created_at) VALUES (?,?,?,?,?,?)",
                 (tid, mid, fp["bucket"], "x", db.dumps(fp), t))
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, mode, cost, failure_type)
                    VALUES (?,?,?,?,?,?,?,?,?,?,?)""", (rid, mid, tid, agent_id, t, t, "done", int(accepted), "primary",
                    db.dumps({"input_fresh_tokens": fresh, "output_tokens": out, "cache_read_tokens": cache,
                              "total_tokens": fresh + out + cache, "wall_time_s": 10.0}), failure))
    conn.commit()
    return rid


def history(conn, agent_id, wins, losses, fresh, out=0):
    for ok in [True] * wins + [False] * losses:
        obs(conn, agent_id, ok, fresh, out)


def route(conn, cands, fp=FP, **kw):
    _, tid = __import__("tests.helpers", fromlist=["task"]).task(conn, fp["bucket"])
    return router.route(conn, tid, fp, cands, **kw)


def test_prefers_cheaper_competent_executor(conn):
    cands = setup_agents(conn)
    history(conn, CHEAP, 4, 0, 3000)
    history(conn, STRONG, 4, 0, 10000)
    d = route(conn, cands[:1] + cands[2:])
    assert d["selected_agent_id"] == CHEAP and "economic: expected cost per accepted outcome" in d["rationale"]
    assert not d["exploration"]


def test_repeated_failures_make_cheap_executor_uneconomic(conn):
    cands = setup_agents(conn)
    history(conn, CHEAP, 0, 4, 5000)             # same per-attempt cost, but it never lands
    history(conn, STRONG, 4, 0, 10000)
    d = route(conn, cands[:1] + cands[2:])
    assert d["selected_agent_id"] == STRONG
    est = {c["agent_id"]: c["econ"] for c in d["candidates"]}
    assert est[CHEAP]["expected_cost"] > est[STRONG]["expected_cost"] and est[CHEAP]["expected_attempts"] > 5


def test_sparse_cheap_tier_explores_but_strong_similar_history_prevents_it(conn):
    cands = setup_agents(conn)
    history(conn, STRONG, 4, 0, 10000)
    d = route(conn, [cands[1], cands[2]])
    assert d["selected_agent_id"] == CHEAP2 and d["exploration"] and "cheap-tier exploration" in d["rationale"]
    # strong verified similar history (a merit-counted accepted run of the incumbent) yields: no exploration
    from tests.helpers import verified_run
    rid = verified_run(conn, STRONG, FP["bucket"], True, cost={"input_fresh_tokens": 10000, "output_tokens": 0})
    d2 = route(conn, [cands[1], cands[2]], similar=[{"run_id": rid, "agent_id": STRONG, "success": True}])
    assert d2["selected_agent_id"] == STRONG and not d2["exploration"]


def test_exploration_stops_when_candidate_proved_uneconomic(conn):
    cands = setup_agents(conn)
    history(conn, STRONG, 4, 0, 10000)
    history(conn, CHEAP2, 0, 2, 3000)            # two attempts, none accepted: not an exploration surface any more
    d = route(conn, [cands[1], cands[2]])
    assert d["selected_agent_id"] == STRONG and not d["exploration"]


def test_unknown_cost_is_never_imputed_or_ranked_cheap(conn):
    cands = setup_agents(conn)
    history(conn, CHEAP, 4, 0, 3000)
    history(conn, STRONG, 4, 0, 10000)           # CHEAP2 has no evidence at all
    est = economics.estimate(conn, CHEAP2, FP, W)
    assert est["expected_cost"] is None and est["cost_per_attempt"] is None and est["sparse"]
    d = route(conn, cands)
    assert d["selected_agent_id"] in (CHEAP, CHEAP2) and not (d["selected_agent_id"] == CHEAP2 and not d["exploration"])


def test_cache_reads_are_not_fresh_input_and_unverified_cache_semantics_are_excluded(conn):
    setup_agents(conn)
    for a in (STRONG, CHEAP2):
        for _ in range(3):
            obs(conn, a, True, 1000, 100, cache=100000)
    claude, agy = economics.estimate(conn, STRONG, FP, W), economics.estimate(conn, CHEAP2, FP, W)
    assert claude["cost_per_attempt"] == round(0.4 * 1000 + 0.8 * 100 + 0.05 * 100000)
    assert agy["cost_per_attempt"] == round(0.4 * 1000 + 0.8 * 100)


def test_context_ladder_uses_narrowest_supported_level_and_flags_sparse(conn):
    setup_agents(conn)
    for _ in range(3):
        obs(conn, STRONG, True, 1000, 0)
    for _ in range(3):
        obs(conn, STRONG, False, 9000, 0, fp={**FP, "complexity": 3})   # M-sized: must not leak into S estimates
    s = economics.estimate(conn, STRONG, FP, W)
    assert s["level"] == "bucket+risk+size" and s["n"] == 3 and s["p"] > 0.7 and not s["sparse"]
    thin = economics.estimate(conn, CHEAP, FP, W)
    assert thin["n"] == 0 and thin["sparse"] and thin["p_hi"] - thin["p_lo"] > 0.4


def test_scope_is_low_risk_small_implementation_only_and_revocable(conn):
    cands = setup_agents(conn)
    history(conn, CHEAP, 4, 0, 3000)
    history(conn, STRONG, 4, 0, 10000)
    for fp in ({**FP, "risk": "medium"}, {**FP, "complexity": 3}, {**FP, "mutates": False}):
        assert not economics.in_scope(fp, conn)
        assert "econ" not in route(conn, cands[:1] + cands[2:], fp)["candidates"][0]
    db.set_config(conn, "router.economic", False, "revoked")
    assert not economics.in_scope(FP, conn)


def test_no_agent_is_named_in_routing_economics():
    import re
    from pathlib import Path
    for f in ("economics.py", "router.py"):
        src = (Path(router.__file__).parent / f).read_text()
        assert not re.search(r"\b(opus|haiku|sonnet|luna|terra|big-pickle|gemini)\b", src, re.I), f


def test_new_agent_at_incumbents_tier_is_still_explored(conn):
    cands = setup_agents(conn)
    history(conn, CHEAP, 4, 0, 3000)            # proven incumbent, same tier as the newcomer
    d = route(conn, cands[:2])
    assert d["selected_agent_id"] == CHEAP2 and d["exploration"]


MED = {"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": True}


def test_m_shadow_is_recorded_for_medium_risk_and_never_changes_the_pick(conn):
    cands = setup_agents(conn)
    for a, fresh in ((CHEAP, 1000), (STRONG, 9000)):
        for _ in range(5):
            obs(conn, a, True, fresh, 0, fp=MED)
    _, tid = __import__("tests.helpers", fromlist=["task"]).task(conn, MED["bucket"])
    with_shadow = router.route(conn, tid, MED, cands)            # same task id: the same Thompson draw
    db.set_config(conn, "router.economic_shadow", False, "test")
    without = router.route(conn, tid, MED, cands)
    assert with_shadow["selected_agent_id"] == without["selected_agent_id"]
    rep = economics.shadow_report(conn)
    assert rep["decisions"] == 1 and rep["comparable"] == 1 and rep["enforce_ready"] is False


def test_m_shadow_reports_disagreement_and_unknown_cost_is_not_a_pick(conn):
    cands = setup_agents(conn)
    for ok in [True] * 5:
        obs(conn, CHEAP, ok, 500, 0, fp=MED)
    route(conn, cands, MED)                       # CHEAP has cost evidence
    rep = economics.shadow_report(conn)
    assert rep["comparable"] == 1
    conn.execute("DELETE FROM runs"); conn.commit()
    route(conn, cands, MED)                       # no cost evidence anywhere
    assert economics.shadow_report(conn)["no_cost_evidence"] == 1


def test_low_risk_scoped_work_and_high_risk_get_no_shadow(conn):
    cands = setup_agents(conn)
    route(conn, cands, FP)
    route(conn, cands, {**MED, "risk": "high"})
    assert economics.shadow_report(conn)["decisions"] == 0


def test_baseline_report_pairs_keys_without_lookahead_or_imputation(conn):
    setup_agents(conn)
    for i in range(6):                                  # CHEAP wins cheaply, STRONG wins expensively, same keys
        for a, fresh in ((CHEAP, 100), (STRONG, 900)):
            rid = obs(conn, a, True, fresh, 0)
            conn.execute("UPDATE runs SET metadata=? WHERE run_id=?", (db.dumps({"benchmark": f"b{i}"}), rid))
        conn.execute("UPDATE runs SET started_at=? WHERE metadata LIKE ?", (f"2026-01-0{i + 1}T00:00:00Z", f'%"b{i}"%'))
    conn.commit()
    r = economics.baseline_report(conn)
    assert r["paired_keys"] == 6 and r["descriptive_only"] is True
    assert r["static"][CHEAP]["tokens_per_accepted"] < r["static"][STRONG]["tokens_per_accepted"]
    assert r["evidence"]["no_evidence_keys"] >= 3       # first keys have < MIN_N prior runs: no look-ahead
    assert r["evidence"]["keys"] + r["evidence"]["no_evidence_keys"] == 6


def test_cache_writes_are_paid_input_not_free():
    base = {"input_fresh_tokens": 10, "output_tokens": 100, "cache_read_tokens": 0}
    assert economics._attempt_cost({**base, "cache_write_tokens": 8000}, "claude", W) == economics._attempt_cost(base, "claude", W) + W["input_fresh_tokens"] * 8000


def test_budget_cuts_are_not_attempts_and_never_make_an_agent_uneconomic(conn):
    setup_agents(conn)
    for _ in range(3):   # the router ended these runs; the agent did not fail them
        rid = obs(conn, CHEAP, False, 5000, 0, failure="ROUTING")
        conn.execute("UPDATE runs SET metadata=json_set(metadata, '$.budget_cut', 1) WHERE run_id=?", (rid,))
    est = economics.estimate(conn, CHEAP, FP, W)
    assert est["n"] == 0 and economics.uneconomic(est, None) is None
    history(conn, CHEAP, 0, 2, 5000)   # real rejections still count
    assert economics.uneconomic(economics.estimate(conn, CHEAP, FP, W), None)
