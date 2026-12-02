"""Tests for Laya Operator over the graph:
- next-task tie-break
- decomposition need
- challenger value
- advisory plane decisions (deterministic first, abstain when unreliable)
- recorded with downstream acceptance
- deterministic order wins when Laya abstains or is unavailable
"""
import pytest

from intentocracy import db, laya_operator, plane
from intentocracy.laya_operator import (
    LayaOperator,
    challenger_value,
    decomposition_need,
    mark_downstream_acceptance,
    next_task_tiebreak,
    record_downstream_acceptance,
)
from tests.helpers import ScriptedOllaya, choice_ans, noul_ans


class TestRecordedAcceptance:
    """Recorded with downstream acceptance verification."""

    def test_downstream_acceptance_marked(self, conn):
        op = LayaOperator(conn)
        task_id = "tsk_acceptance_1"

        # Record an advisory decision
        op.decomposition_need({"task_id": task_id, "description": "break down monolith"}, ref=("task", task_id))

        # Check finding recorded
        row = conn.execute("SELECT verdict, outcome FROM gate_findings WHERE ref_id=?", (task_id,)).fetchone()
        assert row is not None
        assert row["outcome"] is None

        # Mark downstream acceptance
        res = op.mark_downstream_acceptance(("task", task_id), accepted=True, evidence={"passed": True})
        assert res["accepted"] is True
        assert res["ref"] == ("task", task_id)

        # Verify outcome in DB
        row = conn.execute("SELECT outcome FROM gate_findings WHERE ref_id=?", (task_id,)).fetchone()
        assert row is not None
        outcome = db.loads(row["outcome"])
        assert outcome["accepted"] is True
        assert outcome["bad"] is False
        assert outcome["evidence"] == {"passed": True}

    def test_downstream_acceptance_string_ref(self, conn):
        op = LayaOperator(conn)
        task_id = "tsk_acceptance_str"

        op.decomposition_need({"task_id": task_id, "description": "simple step"}, ref=task_id)
        res = op.record_downstream_acceptance(task_id, accepted=False, evidence={"reason": "failed tests"})
        assert res["accepted"] is False

        row = conn.execute("SELECT outcome FROM gate_findings WHERE ref_id=?", (task_id,)).fetchone()
        assert row is not None
        outcome = db.loads(row["outcome"])
        assert outcome["accepted"] is False
        assert outcome["bad"] is True


def test_operator_decision_recorded(conn):
    """Laya operator decision is recorded in gate_findings and ollaya_decisions."""
    script = lambda s, q: {"needs_decomposition": noul_ans(0.85)}
    client = ScriptedOllaya(script)

    task_id = "tsk_rec_1"
    res = decomposition_need(conn, client, {"task_id": task_id, "description": "large feature"}, ref=("task", task_id))

    # Shadow by default, so deterministic (False) is returned, but finding is recorded
    assert res is False

    finding = conn.execute("SELECT verdict, would_block, enforced, mode FROM gate_findings WHERE ref_id=?", (task_id,)).fetchone()
    assert finding is not None
    assert finding["verdict"] == "differ"
    assert finding["would_block"] == 1
    assert finding["enforced"] == 0
    assert finding["mode"] == "shadow"

    decision = conn.execute("SELECT contract, subsystem, ref_id FROM ollaya_decisions WHERE ref_id=?", (task_id,)).fetchone()
    assert decision is not None
    assert decision["subsystem"] == "operator"
    assert decision["contract"] == "operator-decomposition-need"


def test_next_task_tiebreak_deterministic_wins_when_unavailable(conn):
    """Deterministic order wins when Laya is unavailable or client is None."""
    tasks = [
        {"task_id": "t_0", "description": "first task in queue"},
        {"task_id": "t_1", "description": "second task in queue"},
    ]

    # Client is None
    pick = next_task_tiebreak(conn, None, tasks)
    assert pick["task_id"] == "t_0"

    finding = conn.execute("SELECT verdict, would_block FROM gate_findings WHERE subsystem='operator'").fetchone()
    assert finding["verdict"] == "no_decision"
    assert finding["would_block"] == 0


def test_next_task_tiebreak_advisory_shadow_vs_enforce(conn):
    """In shadow mode deterministic pick wins; in enforce mode Laya pick wins if margin holds."""
    tasks = [
        {"task_id": "t_0", "description": "first task"},
        {"task_id": "t_1", "description": "second task with higher urgency"},
    ]

    # Laya strongly prefers t1
    script = lambda s, q: {"task": choice_ans("t1", {"t1": 0.85, "t0": 0.15})}
    client = ScriptedOllaya(script)

    # Shadow mode (default) -> deterministic wins (advisory only)
    pick_shadow = next_task_tiebreak(conn, client, tasks)
    assert pick_shadow["task_id"] == "t_0"

    # Enforce mode -> Laya choice wins
    plane.set_mode(conn, "operator", "enforce", "testing")
    pick_enforce = next_task_tiebreak(conn, client, tasks)
    assert pick_enforce["task_id"] == "t_1"


def test_next_task_tiebreak_abstain_keeps_deterministic(conn):
    """When Laya abstains (margin too small or unreliable), deterministic order wins even in enforce mode."""
    tasks = [
        {"task_id": "t_0", "description": "first task"},
        {"task_id": "t_1", "description": "second task"},
    ]

    # No clear margin: t1=0.52 vs t0=0.48 (< 0.15 margin)
    script = lambda s, q: {"task": choice_ans("t1", {"t1": 0.52, "t0": 0.48})}
    client = ScriptedOllaya(script)

    plane.set_mode(conn, "operator", "enforce", "testing")
    pick = next_task_tiebreak(conn, client, tasks)
    assert pick["task_id"] == "t_0"


def test_decomposition_need_advisory(conn):
    """Decomposition need: deterministic first, abstain when unreliable, advisory only."""
    task = {"task_id": "t_decomp", "description": "refactor entire system", "complexity": 1}

    # 1. Unavailable -> deterministic wins (False)
    assert decomposition_need(conn, None, task) is False

    # 2. Unreliable / Abstain (0.50 probability) -> deterministic wins
    script_abstain = lambda s, q: {"needs_decomposition": noul_ans(0.50)}
    plane.set_mode(conn, "operator", "enforce", "testing")
    assert decomposition_need(conn, ScriptedOllaya(script_abstain), task) is False

    # 3. Confident in enforce mode -> Laya wins
    script_confident = lambda s, q: {"needs_decomposition": noul_ans(0.85)}
    assert decomposition_need(conn, ScriptedOllaya(script_confident), task) is True


def test_challenger_value_advisory(conn):
    """Challenger value: deterministic first, abstain when unreliable, advisory only."""
    task = {"task_id": "t_challenger", "description": "run benchmark"}

    # 1. Unavailable -> deterministic wins (False)
    assert challenger_value(conn, None, task) is False

    # 2. Unreliable / Abstain (0.45 probability) -> deterministic wins
    script_abstain = lambda s, q: {"valuable": noul_ans(0.45)}
    plane.set_mode(conn, "operator", "enforce", "testing")
    assert challenger_value(conn, ScriptedOllaya(script_abstain), task) is False

    # 3. Confident in enforce mode -> Laya wins
    script_confident = lambda s, q: {"valuable": noul_ans(0.90)}
    assert challenger_value(conn, ScriptedOllaya(script_confident), task) is True


def test_class_interface_parity(conn):
    """LayaOperator class exposes identical functionality."""
    op = LayaOperator(conn)
    tasks = [{"task_id": "t_1", "description": "a"}, {"task_id": "t_2", "description": "b"}]
    assert op.next_task_tiebreak(tasks)["task_id"] == "t_1"
    assert op.decomposition_need("simple task") is False
    assert op.challenger_value("simple task") is False
