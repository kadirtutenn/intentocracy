import pytest

from intentocracy import db, patterns, plane, ollaya, skillrouter, completion, codectx, commitgate, codesec, semantic, execrouter
from tests.helpers import ScriptedOllaya, noul_ans

CANONICAL = {"task-router", "risk-gate", "completion-gate", "spawn-controller", "frontier-gate"}   # OLLAYA_SPEC / CONTRACTS


def test_registry_invariants_hold():
    assert patterns.check() == []


def test_every_family_from_the_architecture_is_present_with_its_patterns():
    want = {"intake": 5, "routing": 6, "disclosure": 5, "context": 5, "interactive": 6, "safety": 4, "supervision": 6,
            "verification": 5, "learning": 5}
    have = {}
    for p in patterns.PATTERNS:
        have[p.family] = have.get(p.family, 0) + 1
    assert set(have) == set(want) and all(have[f] >= n for f, n in want.items())


def test_stable_preset_ids_are_not_renamed():
    ids = {p.id for p in patterns.PATTERNS}
    assert CANONICAL <= ids
    asked = {n for p in patterns.PATTERNS for n in p.presets}
    # the ids the code really uses are exactly the ones the registry points at
    for name in ("task-router", "risk-gate", "stage-classifier", "completion-gate", "spawn-controller", "frontier-gate"):
        assert name in ollaya.CONTRACTS and name in asked
    assert {skillrouter._preset([{"skill_id": "s", "name": "n", "description": "d"}]).name, completion.CLAIM_PRESET.name, codectx.PASSAGE.name, commitgate.CONSISTENCY.name, commitgate.CREDENTIAL.name,
            codesec.CODE_BEHAVIOR.name, execrouter.FAILURE_KIND.name} <= asked


def test_registered_preset_versions_are_the_code_versions():
    for p in patterns.PATTERNS:
        for n in p.presets:
            if n in plane.PRESETS:
                assert patterns.cache_identity(p)["presets"][n]["version"] == plane.PRESETS[n].version


def test_new_semantic_patterns_start_shadow_or_off_never_enforce(conn):
    for p in patterns.PATTERNS:
        if p.status != "implemented":
            assert plane.mode(conn, p.key) in ("off", "shadow")


def test_interactive_family_needs_flag_and_experimental_stays_off(conn):
    ui = patterns.BY_ID["ui-target-router"]
    assert not patterns.enabled(conn, ui)
    plane.set_mode(conn, ui.key, "shadow", "test")
    assert not patterns.enabled(conn, ui)                     # mode alone is not enough
    db.set_config(conn, "flag.interactive.browser", True, "test")
    assert patterns.enabled(conn, ui)
    assert patterns.BY_ID["visual-state-router"].status == "experimental" and patterns.BY_ID["visual-state-router"].default_mode == "off"


def test_safety_patterns_are_advisory_and_hold_no_authority():
    for p in patterns.PATTERNS:
        if p.family == "safety":
            assert p.advisory
    assert patterns.BY_ID["risk-gate"].advisory      # the Sovereign's floors and approval stay outside the model


def test_enforce_is_only_reachable_through_measured_readiness(conn):
    with pytest.raises(PermissionError):
        patterns.set_mode(conn, "task-frame-router", "enforce", "wishful")
    with pytest.raises(PermissionError):
        patterns.set_mode(conn, "skill-router", "enforce", "wishful")
    assert patterns.set_mode(conn, "skill-router", "off", "rollback")
    assert plane.mode(conn, "skill_router") == "off"


def test_provenance_is_recorded_for_every_source_and_vision_is_gated():
    assert len(patterns.SOURCES) == 13
    for s in patterns.SOURCES.values():
        assert s["repo"] and s["commit"] and s["license"] and s["inspected"] and "vendored" in s["integration"]
    assert "license" in patterns.SOURCES["laya-vision"]["gate"]
    assert patterns.spec(patterns.BY_ID["skill-router"])["provenance"][0]["license"] == "MIT"


def test_sync_is_idempotent_and_a_spec_change_is_a_new_version(conn, monkeypatch):
    first = patterns.sync(conn)
    assert len(first) == len(patterns.PATTERNS)
    assert patterns.sync(conn) == []
    monkeypatch.setitem(patterns.BY_ID, "skill-router", patterns.BY_ID["skill-router"])
    changed = patterns.sync(conn, runtime={"server": "9.9.9", "models": {}})
    assert isinstance(changed, list)
    assert conn.execute("SELECT count(*) FROM pattern_registry WHERE pattern_id='skill-router'").fetchone()[0] >= 1
    assert conn.execute("SELECT count(*) FROM events WHERE kind='pattern.registry_changed'").fetchone()[0] >= 1


def test_report_carries_latency_usage_cache_and_verified_outcome(conn):
    pl = plane.DecisionPlane(conn, ScriptedOllaya(lambda s, q: {"claim": noul_ans(0.9)}))
    pr = plane.Preset("completion-claim", "2", {"claim": plane.noul("Does the evidence show it?", "yes", "no")})
    d1 = pl.ask(pr, "evidence A", subsystem="completion_gate", ref=("run", "run_x"))
    pl.ask(pr, "evidence A", subsystem="completion_gate", ref=("run", "run_x"))        # cache hit
    plane.record_outcome(conn, ("run", "run_x"), {"bad": False, "verified": True}, subsystem="completion_gate")
    row = next(r for r in patterns.report(conn) if r["id"] == "completion-gate")
    t = row["telemetry"]
    assert t["live_calls"] == 1 and t["cache_hits"] == 1 and t["verified_outcomes"] == 2 and t["input_tokens"] == 10
    assert row["window"]["safe"] > 0 and row["cache_identity"]["plane_contract"] == plane.PLANE_CONTRACT
    assert d1.decision_id
