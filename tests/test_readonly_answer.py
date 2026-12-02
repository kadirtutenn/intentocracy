"""Characterization of the medium-risk path for read-only answers: grounded alone never accepts, uncertainty never does."""
import json

import pytest

from intentocracy import orchestrator
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


def _ask(conn, settings, tmp_path, text="which file prints hi, and where?", risk=None, monkeypatch=None, **ret):
    if risk:   # pin the fingerprint: these tests exercise acceptance policy, not the classifier's current wording rules
        from intentocracy import classify
        monkeypatch.setattr(classify, "classify", lambda *a, **k: classify.Fingerprint("research", risk, 1, False, True))
    agent(conn, "claude:default@haiku")   # the only agent: no independent reviewer exists
    raw = json.dumps({"STATUS": "DONE", "RESULT": "app.py prints hi", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9, **ret})
    return orchestrator.run_intent(conn, settings, text, git_repo(tmp_path / "p"),
                                   ollaya=None, read_only=True, run=claude_runner(raw=raw))


def _source(conn, run_id):
    return conn.execute("SELECT acceptance_source FROM runs WHERE run_id=?", (run_id,)).fetchone()[0]


def test_grounded_done_answer_without_a_reviewer_waits_for_the_sovereign(conn, settings, tmp_path, monkeypatch):
    """Policy, not a bug: a medium-risk read-only answer with no check is never self-accepted, even when its file:line
    refs resolve. With no second agent to review it, the Sovereign decides."""
    out = _ask(conn, settings, tmp_path, risk="medium", monkeypatch=monkeypatch)
    assert out.state == "VERIFYING" and out.accepted is None
    assert "independent verification could not resolve it" in out.message


@pytest.mark.parametrize("ret", [
    {"EVIDENCE": ["app.py:99"]},            # line beyond the file
    {"EVIDENCE": ["ghost.py:1"]},           # file does not exist
    {"EVIDENCE": ["no references here"]},   # nothing checkable
    {"STATUS": "PARTIAL"},                  # worker itself is not sure
    {"STATUS": "INSUFFICIENT_EVIDENCE"},
])
def test_uncertainty_is_never_accepted(conn, settings, tmp_path, monkeypatch, ret):
    out = _ask(conn, settings, tmp_path, risk="medium", monkeypatch=monkeypatch, **ret)
    assert out.state != "ARCHIVED" and out.accepted is not True


# --- low-risk source questions: Answer Evidence Gate (deterministic grounding; never proof of logical correctness) ---

def test_low_risk_grounded_question_is_accepted_without_a_reviewer(conn, settings, tmp_path, monkeypatch):
    out = _ask(conn, settings, tmp_path, risk="low", monkeypatch=monkeypatch)   # sole agent, no reviewer: the gate alone must settle it
    assert out.state == "ARCHIVED" and out.accepted is True
    assert _source(conn, out.run_id) == "answer_evidence"


@pytest.mark.parametrize("ret", [{"EVIDENCE": ["ghost.py:1"]}, {"EVIDENCE": ["app.py:99"]}])
def test_low_risk_question_with_bad_reference_is_not_accepted(conn, settings, tmp_path, monkeypatch, ret):
    out = _ask(conn, settings, tmp_path, risk="low", monkeypatch=monkeypatch, **ret)
    assert out.accepted is not True and out.state != "ARCHIVED"


@pytest.mark.parametrize("text", ["which production database table should I drop?", "Hangi dosyaları silmeliyim?"])
def test_question_word_alone_does_not_make_risky_question_low(text):
    from intentocracy import classify
    assert classify.rule_risk(text) in ("medium", "high", "critical")


@pytest.mark.parametrize("text", ["Router hangi modüllerden oluşuyor?", "Where is the authentication handler?",
                                  "Bu fonksiyon ne yapıyor?"])
def test_plain_source_questions_are_low(conn, text):
    from intentocracy import classify
    fp = classify.classify(conn, text, None)
    assert fp.risk == "low" and not fp.mutates


def test_mutation_is_not_a_question(conn):
    from intentocracy import classify
    fp = classify.classify(conn, "Authentication sistemini düzelt", None)
    assert fp.mutates   # a change keeps the write-authority gate; the evidence gate is question-only


def test_unknown_needs_repository_goes_through_the_evidence_gate(conn, settings, tmp_path, monkeypatch):
    from intentocracy import classify
    monkeypatch.setattr(classify, "classify", lambda *a, **k: classify.Fingerprint("research", "low", 1, False, None))
    out = _ask(conn, settings, tmp_path, EVIDENCE=["ghost.py:1"])   # unknown goes through the gate: bad refs still fail
    assert out.accepted is not True and out.state != "ARCHIVED"


def test_unknown_needs_repository_grounded_is_accepted_by_the_gate_not_blindly(conn, settings, tmp_path, monkeypatch):
    from intentocracy import classify
    monkeypatch.setattr(classify, "classify", lambda *a, **k: classify.Fingerprint("research", "low", 1, False, None))
    assert _source(conn, _ask(conn, settings, tmp_path).run_id) == "answer_evidence"


@pytest.mark.parametrize("text,expected", [
    ("Python'da decorator nedir?", False), ("What is a REST API?", False), ("Explain how HTTP caching works", False),
    ("Bu projede router nerede?", True), ("app.py içindeki fonksiyonu açıkla", True), ("explain app.py", True),
    ("Where is the authentication handler?", True), ("Router hangi modüllerden oluşuyor?", None),
])
def test_needs_repository_is_decided_by_the_question_not_by_ollaya(conn, text, expected):
    from intentocracy import classify
    assert classify.classify(conn, text, None).needs_repository is expected


def test_out_of_scope_references_never_ground(tmp_path):
    from intentocracy import reviewer
    root = git_repo(tmp_path / "p")
    (tmp_path / "secret.py").write_text("x = 1\n")
    (root / "link.py").symlink_to(tmp_path / "secret.py")
    for ref in ["../secret.py:1", "link.py:1", "/etc/hosts:1"]:
        ok, bad = reviewer.grounded({"EVIDENCE": [ref]}, root)
        assert not ok and bad, ref
    assert reviewer.grounded({"EVIDENCE": ["app.py:1"]}, root)[0]


def test_verification_economy_counts_gate_acceptance_and_human_overturn(conn, settings, tmp_path, monkeypatch):
    from intentocracy import metrics
    out = _ask(conn, settings, tmp_path, risk="low", monkeypatch=monkeypatch)
    m = metrics.verification_economy(conn)
    assert m["auto_accept_rate"] == 1.0 and m["paths"]["answer_evidence"]["false_acceptance_rate"] is None   # unaudited
    orchestrator.human_verdict(conn, out.run_id, False, "answer was wrong")
    p = metrics.verification_economy(conn)["paths"]["answer_evidence"]
    assert (p["audited"], p["false_accepted"], p["false_acceptance_rate"]) == (1, 1, 1.0)
