"""IMARA lambda-rule shadow: argmin c_hat - lambda * p_hat, recorded beside the real decision and never applied."""
import pytest

from intentocracy import db, imara, router
from tests.helpers import agent
from tests.test_economic_routing import CHEAP, MED, STRONG, W, obs, setup_agents

FREE, NOPRICE = "opencode:build@opencode/big-pickle", "agy:default@default"   # free tier | null list price


def cand(agent_id, p):
    return {"agent_id": agent_id, "p_accept": p}


def runs(conn, agent_id, ok, fresh, n=1):
    if not conn.execute("SELECT 1 FROM agents WHERE agent_id=?", (agent_id,)).fetchone():
        agent(conn, agent_id)
    for _ in range(n):
        obs(conn, agent_id, ok, fresh, 0, fp=MED)


def test_shadow_never_changes_the_routed_agent_rationale_or_propensities(conn):
    cands = setup_agents(conn)
    for a, fresh in ((CHEAP, 1000), (STRONG, 9000)):
        runs(conn, a, True, fresh, 5)
    _, tid = __import__("tests.helpers", fromlist=["task"]).task(conn, MED["bucket"])
    on = router.route(conn, tid, MED, cands)                      # same task id: the same Thompson draw
    db.set_config(conn, "router.imara_shadow", False, "test")
    off = router.route(conn, tid, MED, cands)
    assert on["selected_agent_id"] == off["selected_agent_id"] and on["rationale"] == off["rationale"]
    prop = lambda d: [(c["agent_id"], c["propensity"]) for c in d["candidates"]]
    assert prop(on) == prop(off)
    stored = [db.loads(r[0]) for r in conn.execute("SELECT candidates FROM routing_decisions ORDER BY rowid")]
    assert any("imara_shadow" in c for c in stored[0]) and not any("imara_shadow" in c for c in stored[1])
    rep = imara.shadow_report(conn)
    assert rep["decisions"] == 1 and rep["enforce_ready"] is False and set(rep["units"]) == {"tok", "usd"}


def test_flaky_cheap_loses_when_lambda_is_large_and_wins_when_small(conn):
    setup_agents(conn)
    for ok in (True, True, False, False):
        runs(conn, CHEAP, ok, 100)
    runs(conn, STRONG, True, 300, 4)
    cs = [cand(CHEAP, 0.5), cand(STRONG, 0.95)]
    small = imara.shadow_pick(conn, cs, MED, CHEAP, W)["tok"]
    assert small["pick"] == CHEAP and small["agrees"] is True
    runs(conn, "codex:default@x", False, 100_000, 4)   # an expensive, never-accepted agent raises the org's cost per accept
    large = imara.shadow_pick(conn, cs, MED, CHEAP, W)["tok"]
    assert large["lambda"] > small["lambda"] and large["pick"] == STRONG and large["agrees"] is False


def test_free_or_unpriced_model_is_unranked_in_usd_but_ranked_in_tokens(conn):
    for a in (FREE, NOPRICE, STRONG):
        runs(conn, a, True, 1000, 3)
    sh = imara.shadow_pick(conn, [cand(FREE, 0.9), cand(NOPRICE, 0.9), cand(STRONG, 0.9)], MED, STRONG, W)
    assert sh["tok"]["unranked"] == 0 and set(sh["tok"]["c_hat"]) >= {FREE, NOPRICE}
    assert sh["usd"]["unranked"] == 2 and sh["usd"]["pick"] == STRONG
    assert sh["usd"]["c_hat"][FREE] is None and sh["usd"]["c_hat"][NOPRICE] is None   # a free model never wins by costing 0


def test_unknown_cost_below_min_n_is_unranked_and_counted(conn):
    runs(conn, CHEAP, True, 10, 2)               # cheapest, but fewer than MIN_N attempts
    runs(conn, STRONG, True, 5000, 3)
    sh = imara.shadow_pick(conn, [cand(CHEAP, 0.9), cand(STRONG, 0.9)], MED, CHEAP, W)["tok"]
    assert sh["c_hat"][CHEAP] is None and sh["unranked"] == 1 and sh["pick"] == STRONG


def test_no_accepted_outcome_means_no_pick_with_a_reason(conn):
    runs(conn, CHEAP, False, 100, 3)
    sh = imara.shadow_pick(conn, [cand(CHEAP, 0.5)], MED, CHEAP, W)
    assert all(sh[u]["pick"] is None and sh[u]["agrees"] is None and sh[u]["reason"] for u in ("tok", "usd"))
    assert sh["tok"]["lambda"] is None


def test_lambda_is_a_ratio_of_aggregates_not_a_mean_of_ratios(conn):
    for ok, fresh in ((True, 100), (False, 300), (True, 200)):
        runs(conn, CHEAP, ok, fresh)
    atts = imara.attempts(conn, W)
    assert imara.lam(atts, "tok") == pytest.approx(W["input_fresh_tokens"] * 600 / 2)   # (100+300+200) / 2 accepted
    assert imara.c_hat(atts, CHEAP, "tok") == pytest.approx(W["input_fresh_tokens"] * 200)
