from intentocracy import agentrouter as ar, db, evalkit, plane, router
from tests.helpers import ScriptedOllaya, agent, choice_ans, verified_run

SUB = ar.SUBSYSTEM


def cand(agent_id, p=0.7, cost=1.0, tier=1):
    return {"agent_id": agent_id, "p_accept": p, "expected_cost": cost, "tier": tier, "isolation": "worktree"}


AGENTS = {a: {"agent_id": a, "display_name": a, "metadata": {"role": a.split(":")[1].split("@")[0], "tier": 1}}
          for a in ("x:build@m", "x:plan@m", "x:default@m")}


def answer(label, p=0.9):
    return ScriptedOllaya(lambda s, q: {"agent": choice_ans(label, {label: p, "a0": 1 - p})})


def test_tied_set_is_deterministic_and_bounded():
    pick = cand("x:build@m")
    q = [pick, cand("x:plan@m", p=0.72), cand("x:default@m", p=0.9), cand("x:z@m", cost=2.0), cand("x:u@m", cost=None)]
    assert [c["agent_id"] for c in ar.tied_set(q, pick)] == ["x:build@m", "x:plan@m"]      # p within 0.05, cost within 10%
    assert len(ar.tied_set([pick] + [cand(f"x:{i}@m") for i in range(9)], pick)) == ar.MAX_TIED


def tied_scope(conn):
    db.set_config(conn, "agent_router.scope", "tied", reason="t")


def test_decisive_routing_asks_nothing(conn):
    tied_scope(conn)
    c = answer("a1")
    plane.set_mode(conn, SUB, "enforce", "t")
    pick = cand("x:build@m")
    assert ar.make_tiebreak(conn, c, "t")([pick, cand("x:plan@m", p=0.9)], pick, AGENTS) is None
    assert c.calls == []


def test_shadow_never_overrides_and_records_the_finding(conn):
    c = answer("a1")
    pick = cand("x:build@m")
    out = ar.make_tiebreak(conn, c, "plan the rollout", ref=("task", "tsk_1"))([pick, cand("x:plan@m")], pick, AGENTS)
    assert out is None and len(c.calls) == 1
    f = conn.execute("SELECT verdict, would_block, enforced, mode FROM gate_findings WHERE subsystem=?", (SUB,)).fetchone()
    assert (f[0], f[1], f[2], f[3]) == ("differ", 1, 0, "shadow")


def test_enforce_overrides_only_inside_the_tied_set_and_only_with_margin(conn):
    tied_scope(conn)
    plane.set_mode(conn, SUB, "enforce", "t")
    pick = cand("x:build@m")
    q = [pick, cand("x:plan@m"), cand("x:default@m", p=0.95)]       # default is NOT tied, so it can never be chosen
    assert ar.make_tiebreak(conn, answer("a1"), "plan it")(q, pick, AGENTS) == "x:plan@m"
    assert ar.make_tiebreak(conn, answer("a1", p=0.55), "plan it")(q, pick, AGENTS) is None    # no clear margin: abstain keeps the pick
    assert ar.make_tiebreak(conn, answer("a0"), "plan it")(q, pick, AGENTS) is None


def test_unavailable_decision_keeps_the_ranker(conn):
    plane.set_mode(conn, SUB, "enforce", "t")
    pick = cand("x:build@m")
    assert ar.make_tiebreak(conn, None, "t")([pick, cand("x:plan@m")], pick, AGENTS) is None
    assert conn.execute("SELECT verdict FROM gate_findings WHERE subsystem=?", (SUB,)).fetchone()[0] == "no_decision"


def test_off_asks_nothing(conn):
    plane.set_mode(conn, SUB, "off", "t")
    c = answer("a1")
    pick = cand("x:build@m")
    assert ar.make_tiebreak(conn, c, "t")([pick, cand("x:plan@m")], pick, AGENTS) is None and c.calls == []


def test_route_uses_the_tiebreak_inside_ties_only(conn):
    from tests.helpers import task
    plane.set_mode(conn, SUB, "enforce", "t")
    for a in AGENTS:
        agent(conn, a)
    _, tid = task(conn, "code_small_edit")
    cands = [{**AGENTS[a], "isolation": "worktree", "enforces": ["read", "write"]} for a in AGENTS]
    fp = {"bucket": "code_small_edit", "risk": "medium", "complexity": 2}
    base = router.route(conn, tid, fp, cands)
    want = next(a for a in AGENTS if a != base["selected_agent_id"])
    forced = router.route(conn, tid, fp, cands, tiebreak=lambda q, pick, ag: want)
    assert forced["selected_agent_id"] == want and "decision model chose it" in forced["rationale"]
    assert router.route(conn, tid, fp, cands, tiebreak=lambda q, pick, ag: None)["selected_agent_id"] == base["selected_agent_id"]


def test_offline_eval_reports_fixes_and_breakages_honestly():
    def script(state, q):
        crit = q["agent"]["criteria"]
        k = next((k for k, v in crit.items() if "role plan" in v and "plan" in state.lower()), "a0")
        return {"agent": choice_ans(k, {k: 0.9, "a0": 0.1})}
    r = evalkit.run("agentrouter", ScriptedOllaya(script))
    assert r["n_cases"] == 10 and r["decision_calls"] == 10
    assert {"fixed_wrong_pick", "broke_right_pick", "ranker_only_suitable"} <= set(r)


def test_registered_and_shadow_first(conn):
    from intentocracy import patterns
    assert patterns.check() == [] and plane.mode(conn, SUB) == "shadow"
    assert patterns.BY_ID["agent-router"].status == patterns.BY_ID["model-router"].status == "implemented"


def ref_in(arm_control: bool):
    return next(("task", f"tsk_{i}") for i in range(1000) if ar.holdout(("task", f"tsk_{i}")) == arm_control)


def test_pool_scope_lets_the_ai_choose_beyond_ties_by_argmax(conn):
    """Default scope: the decision model sees the measured evidence and its argmax decides, no margin."""
    plane.set_mode(conn, SUB, "enforce", "t")
    pick = cand("x:build@m")
    q = [pick, cand("x:plan@m", p=0.6, cost=3.0), cand("x:default@m", p=0.95)]   # not tied with the pick
    c = answer("a2", p=0.55)
    assert ar.make_tiebreak(conn, c, "do it", ref=ref_in(False))(q, pick, AGENTS) == "x:plan@m"   # pool order: pick, default, plan
    assert "p_accept 0.6" in str(c.calls) and "verified runs" in str(c.calls)


def test_pool_holdout_keeps_the_ranker_and_records_the_arm(conn):
    plane.set_mode(conn, SUB, "enforce", "t")
    pick = cand("x:build@m")
    out = ar.make_tiebreak(conn, answer("a1"), "do it", ref=ref_in(True))([pick, cand("x:plan@m", p=0.6)], pick, AGENTS)
    assert out is None
    det = db.loads(conn.execute("SELECT deterministic FROM gate_findings WHERE subsystem=?", (SUB,)).fetchone()[0])
    assert (det["arm"], det["override"]) == ("ranker", "x:plan@m")   # what the AI wanted is still recorded


def test_holdout_share_is_about_holdout():
    share = sum(ar.holdout(("task", f"t{i}")) for i in range(5000)) / 5000
    assert abs(share - ar.HOLDOUT) < 0.03
