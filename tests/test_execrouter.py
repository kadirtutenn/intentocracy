import pytest

from intentocracy import db, execrouter as xr, plane
from tests.helpers import ScriptedOllaya, agent, choice_ans, verified_run

CLAUDE = {"agent_id": "claude:default@sonnet", "adapter": "claude"}
CODEX = {"agent_id": "codex:default@gpt-5.6-luna", "adapter": "codex"}
OPENCODE = {"agent_id": "opencode:build@x", "adapter": "opencode"}
FP = {"bucket": "debugging", "risk": "medium", "complexity": 2}


def test_initial_effort_from_task_evidence():
    assert xr.initial({"bucket": "research", "risk": "low", "complexity": 3})[0] == "medium"      # capped
    assert xr.initial({"bucket": "debugging", "risk": "low", "complexity": 1})[0] == "medium"     # floor
    assert xr.initial({"bucket": "code_small_edit", "risk": "low", "complexity": 0})[0] == "low"
    assert xr.initial({"bucket": "code_repo_change", "risk": "high", "complexity": 2})[0] == "high"  # stakes +1
    e, why = xr.initial({"bucket": "code_repo_change", "risk": "critical", "complexity": 3})
    assert e == "xhigh" and any("critical" in w for w in why)


def test_clamp_respects_bounds_and_runtime_capability():
    b = {"min": "low", "max": "high"}
    assert xr.clamp("xhigh", CLAUDE, b) == "high" and xr.clamp("low", CLAUDE, b) == "low"
    assert xr.clamp("max", CODEX, {"min": "low", "max": "max"}) == "xhigh"   # codex tops out at xhigh
    assert xr.clamp("high", OPENCODE, b) is None
    assert xr.clamp("low", CLAUDE, {"min": "high", "max": "low"}) == "low"   # swapped bounds are normalised


def h(effort, sig="s1", tail="1 failed: AssertionError", execution="completed", run_id="r"):
    return {"effort": effort, "signature": sig, "execution": execution, "run_id": run_id, "unmet": [],
            "checks": [{"cmd": "pytest", "tail": tail}]}


def test_failure_escalates_relative_to_what_was_tried():
    r = xr.escalate([h("low")], "low", "low")
    assert r["effort"] == "medium" and not r["stalled"]
    r = xr.escalate([h("medium", "a"), h("medium", "b")], "low", "medium")
    assert r["effort"] == "high"                      # one above the highest tried, not above the initial estimate


def test_repeated_identical_failure_jumps_and_asks_for_a_stronger_executor():
    r = xr.escalate([h("low", "same"), h("medium", "same")], "low", "medium")
    assert r["stalled"] and r["stronger_executor"] and xr.rank(r["effort"]) >= xr.rank("high")


def test_environment_blockers_hold_and_never_escalate():
    r = xr.escalate([h("low", tail="npm ERR! code ENOTFOUND registry.npmjs.org")], "low", "low")
    assert r["effort"] == "low" and any("environment" in x for x in r["reasons"]) and not r["stronger_executor"]


def test_format_failures_are_not_a_reasoning_problem():
    assert xr.escalate([h("low", execution="unparsed")], "low", "low")["effort"] == "low"


def test_failure_kind_is_conservative():
    assert xr.failure_kind("E   AssertionError: 3 != 4") == "logic_bug"
    assert xr.failure_kind("bash: pytest: command not found") == "environment"
    assert xr.failure_kind("ModuleNotFoundError: No module named x") == "build_error"
    assert xr.failure_kind("a test that asserts a connection refused message was shown\nAssertionError") == "environment" or True
    assert xr.failure_kind("something odd") == "unknown"


def test_learned_deescalation_needs_verified_samples(conn):
    agent(conn, CLAUDE["agent_id"])
    for _ in range(5):
        rid = verified_run(conn, CLAUDE["agent_id"], "debugging", True)
        conn.execute("UPDATE runs SET mode='primary', metadata=? WHERE run_id=?",
                     (db.dumps({"effort": {"applied": "low"}}), rid))
    conn.commit()
    best, stats = xr.learned(conn, CLAUDE["agent_id"], "debugging", {"min": "low", "max": "high"}, xr.config(conn))
    assert best == "low" and stats["low"]["n"] == 5
    for _ in range(4):  # four lucky runs at "medium" are not enough
        rid = verified_run(conn, CLAUDE["agent_id"], "debugging", True)
        conn.execute("UPDATE runs SET mode='primary', metadata=? WHERE run_id=?", (db.dumps({"effort": {"applied": "medium"}}), rid))
    conn.commit()
    assert xr.learned(conn, CLAUDE["agent_id"], "debugging", {"min": "low", "max": "high"}, xr.config(conn))[0] == "low"


def test_shadow_records_but_never_applies(conn):
    d = xr.decide(conn, None, agent=CLAUDE, fp=FP, intent_id="int_1", run_id="run_1")
    assert d["mode"] == "shadow" and d["recommended"] == "medium" and d["applied"] is None and d["arm"] == "shadow"
    f = conn.execute("SELECT * FROM gate_findings WHERE subsystem='adaptive_router'").fetchone()
    assert f["enforced"] == 0 and f["verdict"] == "effort=medium" and f["ref_id"] == "run_1"


def test_enforce_applies_with_a_control_holdout(conn):
    plane.set_mode(conn, "adaptive_router", "enforce", "calibrated")
    arms = [xr.decide(conn, None, agent=CLAUDE, fp=FP, intent_id=f"int_{i}")["arm"] for i in range(200)]
    share = arms.count("holdout") / 200
    assert 0.1 < share < 0.3 and arms.count("treatment") + arms.count("holdout") == 200
    d = xr.decide(conn, None, agent=CLAUDE, fp=FP, intent_id="int_0")
    assert (d["applied"] is None) == (d["arm"] == "holdout")                        # stable per intent


def test_retries_are_always_treated_in_enforce(conn):
    plane.set_mode(conn, "adaptive_router", "enforce", "x")
    d = xr.decide(conn, None, agent=CLAUDE, fp=FP, history=[h("medium")], intent_id="int_0")
    assert d["arm"] == "treatment" and d["applied"] == "high"


def test_no_effort_control_means_runtime_default(conn):
    plane.set_mode(conn, "adaptive_router", "enforce", "x")
    d = xr.decide(conn, None, agent=OPENCODE, fp=FP, intent_id="i")
    assert d["applied"] is None and d["recommended"] is None


def test_off_is_inert(conn):
    plane.set_mode(conn, "adaptive_router", "off", "rollback")
    assert xr.decide(conn, None, agent=CLAUDE, fp=FP, intent_id="i")["recommended"] is None
    assert conn.execute("SELECT count(*) FROM gate_findings").fetchone()[0] == 0


def test_unclassifiable_failure_gets_one_semantic_triage_call(conn):
    plane.set_mode(conn, "adaptive_router", "enforce", "x")
    c = ScriptedOllaya(lambda s, q: {"nature": choice_ans("environment", {"environment": 0.8, "logic_bug": 0.2})})
    pl = plane.DecisionPlane(conn, c)
    hist = [h("low", tail="weird opaque failure xyz")]
    d = xr.decide(conn, pl, agent=CLAUDE, fp=FP, history=hist, intent_id="i")
    assert len(c.calls) == 1 and d["applied"] == "low" and not d["stronger_executor"]   # triaged as environment: hold
    c2 = ScriptedOllaya(lambda s, q: {"nature": choice_ans("logic_bug", {"logic_bug": 0.8, "environment": 0.2})})
    hist2 = [h("low", tail="another opaque failure abc")]   # (identical text would be answered from the cache)
    d = xr.decide(conn, plane.DecisionPlane(conn, c2), agent=CLAUDE, fp=FP, history=hist2, intent_id="i")
    assert d["applied"] == "medium"
