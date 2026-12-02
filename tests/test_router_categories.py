"""ADR-025: stale pins and bottom-of-board exploration (the nemotron incident), category exclusions/pins, writing rules,
health reasons, temp-project filtering."""
import pytest

from intentocracy import classify, db, registry, router, routerpolicy
from tests.helpers import agent, task, verified_run

CL, CX, OC, AG = "claude:default@sonnet", "codex:default@gpt-x", "opencode:build@opencode/nemo-free", "agy:default@gem"
FP = {"bucket": "debugging", "risk": "low", "complexity": 1, "mutates": False}


def pool(conn, ids):
    for i in ids:
        agent(conn, i)
    return router.eligible([{"agent_id": i, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}} for i in ids], "low", False)


def route(conn, c, ex, fp=FP, tid=None):
    _, t = task(conn, fp["bucket"], tid)
    return router.route(conn, t, fp, c, ex)


def test_stale_pin_below_leaders_is_ignored_with_rationale_and_lock_forces_it(conn):
    c, ex = pool(conn, [CL, OC])
    for _ in range(8):
        verified_run(conn, CL, "debugging", True)
        verified_run(conn, OC, "debugging", False)
    routerpolicy.set_policy(conn, {"pinned": {"debugging": OC}})
    d = route(conn, c, ex)
    assert d["selected_agent_id"] == CL and f"stale pin {OC} ignored" in d["rationale"]
    st = next(s for s in routerpolicy.pin_status(conn) if s["agent_id"] == OC)
    assert st["state"] == "stale"
    routerpolicy.set_policy(conn, {"locked_pins": ["debugging"]})
    d = route(conn, c, ex)
    assert d["selected_agent_id"] == OC and "pinned by Sovereign policy" in d["rationale"]


def test_unhealthy_pin_is_surfaced(conn):
    pool(conn, [CL, OC])
    registry.set_status(conn, OC, "quota_unavailable", "This API key has expired")
    routerpolicy.set_policy(conn, {"pinned": {"debugging": OC}})
    assert next(s for s in routerpolicy.pin_status(conn) if s["agent_id"] == OC)["state"] == "unhealthy"


@pytest.mark.parametrize("econ", [False, True])
def test_exploration_never_picks_the_bottom(conn, monkeypatch, econ):
    c, ex = pool(conn, [CL, OC])
    for _ in range(10):
        verified_run(conn, CL, "debugging", True)
    for _ in range(2):                       # under-measured (<3 runs) AND clearly worse
        verified_run(conn, OC, "debugging", False)
    routerpolicy.set_policy(conn, {"exploration_rate": 0.5})
    fp = {**FP, "mutates": True}
    if econ:
        monkeypatch.setattr("intentocracy.economics.in_scope", lambda *a, **k: True)
    picks = {route(conn, c, ex, fp)["selected_agent_id"] for _ in range(25)}
    assert picks == {CL}


def test_thompson_ignores_candidates_far_below_best(conn):
    c, ex = pool(conn, [CL, OC])
    for _ in range(10):
        verified_run(conn, CL, "debugging", True)
        verified_run(conn, OC, "debugging", False)
    assert {route(conn, c, ex)["selected_agent_id"] for _ in range(40)} == {CL}


def test_category_table_is_complete_and_unique():
    from intentocracy import ollaya
    seen = [t for _, (_, tt) in routerpolicy.CATEGORIES.items() for t in tt]
    assert len(seen) == len(set(seen))
    assert set(ollaya.BUCKETS) <= set(seen)
    assert routerpolicy.category_of("writing") == "writing" and routerpolicy.category_of("debugging") == "coding"
    assert routerpolicy.category_of("planning") == "architecture" and routerpolicy.category_of("mystery") == "reasoning"


@pytest.mark.parametrize("econ", [False, True])
def test_excluded_family_never_chosen_for_any_task_type_in_category(conn, monkeypatch, econ):
    c, ex = pool(conn, [CL, CX, OC, AG])
    routerpolicy.set_policy(conn, {"category_exclusions": {"writing": {"families": ["claude", "codex"], "agents": [AG]}},
                                   "exploration_rate": 0.5})
    if econ:
        monkeypatch.setattr("intentocracy.economics.in_scope", lambda *a, **k: True)
    for bucket in routerpolicy.CATEGORIES["writing"][1]:
        for _ in range(12):
            d = route(conn, c, ex, {**FP, "bucket": bucket, "mutates": True})
            assert d["selected_agent_id"] == OC
    assert route(conn, c, {}, {**FP, "bucket": "debugging"})["selected_agent_id"] in {CL, CX, OC, AG}   # other categories untouched


def test_category_exclusion_empty_pool_fails_visibly(conn):
    c, ex = pool(conn, [CL, CX])
    routerpolicy.set_policy(conn, {"category_exclusions": {"writing": {"families": ["claude", "codex"]}}})
    with pytest.raises(routerpolicy.NoEligible, match="writing"):
        route(conn, c, ex, {**FP, "bucket": "writing"})


def test_category_pin_and_bucket_pin_precedence(conn):
    c, ex = pool(conn, [CL, OC])
    routerpolicy.set_policy(conn, {"category_pins": {"coding": OC}})
    assert route(conn, c, ex)["selected_agent_id"] == OC
    routerpolicy.set_policy(conn, {"pinned": {"debugging": CL}})
    assert route(conn, c, ex)["selected_agent_id"] == CL


def test_policy_validation_and_backward_compat(conn):
    pool(conn, [CL])
    for bad in ({"category_exclusions": {"nope": {}}}, {"category_exclusions": {"writing": {"families": ["gpt"]}}},
                {"category_exclusions": {"writing": {"agents": ["ghost"]}}}, {"category_pins": {"writing": "ghost"}},
                {"locked_pins": ["nope"]}):
        with pytest.raises(ValueError):
            routerpolicy.validate(conn, bad)
    assert routerpolicy.get(conn)["pinned"] == {}      # old-shape stored policy still loads
    db.set_config(conn, routerpolicy.KEY, {"pinned": {"debugging": CL}, "excluded_agents": []}, reason="old")
    assert routerpolicy.get(conn)["category_exclusions"] == {}


def test_categories_and_overview_report_real_pins(conn):
    pool(conn, [CL, OC])
    routerpolicy.set_policy(conn, {"pinned": {"debugging": CL, "testing": CL}, "category_pins": {"writing": OC},
                                   "category_exclusions": {"writing": {"families": ["claude"]}}})
    o = routerpolicy.overview(conn)
    assert o["pins"]["count"] == 3 and o["pins"]["bucket_pins"] == 2
    w = next(x for x in o["categories"] if x["id"] == "writing")
    assert w["exclude"] == {"families": ["claude"], "agents": []} and w["pin"] == OC and w["task_types"] == ["writing"]
    assert {f["id"]: (f["agents"], f["healthy"]) for f in o["families"]}["claude"] == (1, 1)


@pytest.mark.parametrize("text,bucket", [
    ("write a blog post about the launch", "writing"), ("translate this paragraph to Turkish", "writing"),
    ("draft an email to the team", "writing"), ("update the README with install steps", "writing"),
    ("write unit tests for the parser", "testing"), ("fix the crash on startup", "debugging"),
    ("analyze the csv data for outliers", "data_analysis"), ("do the thing", None)])
def test_writing_and_data_rules(text, bucket):
    assert classify.rule_bucket(text) == bucket


def test_agent_health_reasons(conn):
    agent(conn, CL)
    registry.set_status(conn, CL, "unhealthy", "Failed to authenticate: OAuth session expired and could not be refreshed")
    h = registry.health(next(a for a in registry.all_agents(conn) if a["agent_id"] == CL))
    assert "login expired" in h["status_reason"] and h["status_at"] and "probe_age_s" in h
    for status, raw, word in (("quota_unavailable", "This API key has expired", "API key"), ("unsupported", "opencode no longer offers this variant", "not offered"),
                              ("temporarily_failed", "probe timed out after 240s", "timed out"), ("unhealthy", "weird failure xyz", "unhealthy: weird")):
        assert word in registry.health({"status": status, "status_reason": raw, "status_at": None, "metadata": {}})["status_reason"]
    assert registry.health({"status": "healthy", "status_reason": "ok", "status_at": None, "metadata": {}})["status_reason"] is None


def test_tree_hides_temp_projects_unless_asked(tmp_path, conn):
    from intentocracy import uiapi
    assert uiapi.is_temp("/private/tmp/x/scratchpad/d1") and uiapi.is_temp("/var/folders/ab/T/x")
    assert not uiapi.is_temp("/Users/me/code/app")
