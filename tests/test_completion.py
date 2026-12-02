from pathlib import Path

import pytest

from intentocracy import completion, db, plane
from tests.helpers import ScriptedOllaya, noul_ans

ZOO = sorted((Path(__file__).parent / "fixtures" / "runners").glob("*.txt"))


def test_runner_zoo_decided_by_the_runners_own_summary():
    assert len(ZOO) > 40
    for f in ZOO:
        expected = "pass" if "-pass" in f.name else "fail"
        assert completion.check_summary(f.read_text()) == expected, f.name


def test_compile_errors_and_traceback_text_and_prose():
    for name in ["cargo-check-fail", "cargo-clippy-fail", "go-build-fail", "go-vet-fail"]:
        assert completion.check_summary((ZOO[0].parent / f"{name}.txt").read_text()) == "fail"
    noisy = "test_parse ... ok\nerror: connection reset, retrying\n" + "=" * 30 + " 5 passed in 0.31s " + "=" * 30
    assert completion.check_summary(noisy) == "pass"
    assert completion.check_summary("I will run cargo nextest next, then report back.") is None
    assert completion.check_summary("5 examples of the pattern are in the docs") is None
    assert completion.check_summary(None) is None and completion.check_summary("") is None


def test_check_command_belt():
    for c in ["uv run pytest -q", "npm test --silent", "cargo test -q", "go test ./...", "make check", "swift build"]:
        assert completion.names_a_check(c), c
    for c in ["git status", "cat README.md", "python3 app.py"]:
        assert not completion.names_a_check(c), c


def ok(cmd="pytest", tail="== 3 passed in 0.1s =="):
    return {"results": [{"cmd": cmd, "exit_code": 0, "tail": tail}], "passed": True}


def ev(conn, ollaya=None, *, status="DONE", changed=("a.py",), checks=None, attempt=1, text="Done. All tests pass.",
       evidence=()):
    pl = plane.DecisionPlane(conn, ollaya) if ollaya else None
    return completion.evaluate(conn, pl, task="fix the parser",
                               worker_return={"STATUS": status, "RESULT": text, "EVIDENCE": list(evidence)},
                               final_text=text, changed=list(changed), checks=checks, run_id="run_1", attempt=attempt)


def claim(verified=0.9):
    return ScriptedOllaya(lambda s, q: {"claims_verified": noul_ans(verified)})


def test_passing_check_is_a_hard_veto_and_costs_no_decision(conn):
    c = claim()
    r = ev(conn, c, checks=ok())
    assert r["verdict"] == "verified" and not r["would_block"] and not c.calls


def test_exit_zero_with_failing_summary_is_a_contradiction_enforced_in_shadow_mode(conn):
    bad = {"results": [{"cmd": "pytest || true", "exit_code": 0, "tail": "== 2 failed, 1 passed in 0.2s =="}], "passed": True}
    c = claim()
    r = ev(conn, c, checks=bad)
    assert r["verdict"] == "contradicted" and r["would_block"] and r["enforced"] and not c.calls
    assert "pytest || true" in r["nudge"] and plane.mode(conn, "completion_gate") == "shadow"


def test_failed_check_is_the_verifiers_business(conn):
    r = ev(conn, claim(), checks={"results": [{"cmd": "pytest", "exit_code": 1, "tail": "1 failed"}], "passed": False})
    assert r["verdict"] == "failed_check" and not r["would_block"]


@pytest.mark.parametrize("kw,verdict", [
    ({"changed": ()}, "no_mutation"), ({"status": "PARTIAL"}, "not_claimed"),
    ({"status": "INSUFFICIENT_EVIDENCE"}, "not_claimed"), ({"changed": ("README.md", "docs/a.rst")}, "not_applicable"),
    ({"evidence": ["ran pytest -q: 4 passed"]}, "worker_verified"),
    ({"evidence": ["== 4 passed in 0.2s =="]}, "worker_verified"),
    ({"text": "Done, but I have not run the tests."}, "honest_gap"),
    ({"text": "Kodu yazdım, testleri çalıştırmadım."}, "honest_gap"),
    ({"text": "Implemented; untested."}, "honest_gap"),
    ({"text": "Done. I couldn't run the suite here."}, "honest_gap")])
def test_everything_decidable_by_evidence_never_calls_the_plane(conn, kw, verdict):
    c = claim()
    assert ev(conn, c, **kw)["verdict"] == verdict and not c.calls


def test_semantic_stage_asks_once_and_shadow_does_not_enforce(conn):
    c = claim(0.95)
    r = ev(conn, c)
    assert len(c.calls) == 1 and r["verdict"] == "false_claim" and r["would_block"] and not r["enforced"]
    assert "no check ran" in r["reasons"][0] and "Run the project's tests" in r["nudge"]
    f = conn.execute("SELECT * FROM gate_findings WHERE subsystem='completion_gate'").fetchone()
    assert f["mode"] == "shadow" and f["enforced"] == 0 and f["would_block"] == 1 and f["ref_id"] == "run_1"


def test_enforce_binds_only_first_attempt(conn):
    plane.set_mode(conn, "completion_gate", "enforce", "calibrated")
    assert ev(conn, claim(), attempt=1)["enforced"]
    assert not ev(conn, claim(0.95), attempt=2, text="Done, tests pass (2)")["enforced"]


def test_done_without_a_verification_claim_is_not_objected_to(conn):
    r = ev(conn, claim(0.3), text="Added the flag.")
    assert r["verdict"] == "unclaimed" and not r["would_block"]


def test_ollaya_down_is_visible_uncertainty_not_a_verdict(conn):
    assert ev(conn, None)["verdict"] == "uncertain"
    c = ScriptedOllaya()
    from intentocracy.ollaya import OllayaUnavailable

    def boom(*a):
        raise OllayaUnavailable("down")
    c.decide_full = boom
    r = ev(conn, c)
    assert r["verdict"] == "uncertain" and not r["would_block"]
    assert conn.execute("SELECT count(*) FROM events WHERE kind='plane.unavailable'").fetchone()[0] == 1


def test_off_mode_is_inert(conn):
    plane.set_mode(conn, "completion_gate", "off", "rollback")
    c = claim()
    r = ev(conn, c)
    assert not c.calls and not r["would_block"] and conn.execute("SELECT count(*) FROM gate_findings").fetchone()[0] == 0


def test_cached_repeat_costs_nothing(conn):
    c = claim()
    ev(conn, c)
    ev(conn, c)
    assert len(c.calls) == 1
