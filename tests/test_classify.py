import urllib.error

import pytest

from intentocracy import classify
from intentocracy.config import load_settings
from intentocracy.ollaya import OllayaClient


def fake_transport(risk=("medium", 0.27), bucket=("code_small_edit", 0.9), mutates=0.8):
    def t(url, body, timeout):
        if body is None:
            return "Ollaya is running"
        qs = body["questions"]
        out = {}
        if "risk" in qs:
            probs = {k: 0.1 for k in qs["risk"]["criteria"]}
            probs[risk[0]] = 0.7
            out["risk"] = {"type": "choice", "choice": risk[0], "confidence": risk[1], "probabilities": probs}
        if "bucket" in qs:
            out["bucket"] = {"type": "choice", "choice": bucket[0], "confidence": bucket[1]}
            out["complexity"] = {"type": "score", "score": 1.4, "confidence": 0.5}
            out["mutates"] = {"type": "noul", "noul": mutates}
            out["needs_repository"] = {"type": "noul", "noul": 0.9}
        return {"answers": out}
    return t


def down(url, body, timeout):
    raise urllib.error.URLError("connection refused")


@pytest.mark.parametrize("text,level", [
    ("deploy the api to production", "high"),
    ("canlıya yayınla", "high"),
    ("şifreleri değiştir", "high"),
    ("drop table users", "critical"),
    ("remove the unused helper", "medium"),
    ("explain the router", None),
])
def test_rule_risk_en_tr(text, level):
    assert classify.rule_risk(text) == level


def test_rule_overrides_low_confidence_ollaya(conn):
    fp = classify.classify(conn, "fix a typo in README", OllayaClient("http://x", "laya", transport=fake_transport()))
    assert fp.risk == "low" and fp.sources["risk"] == "rule"
    assert fp.mutates is True


def test_floor_beats_confident_low_ollaya(conn):
    c = OllayaClient("http://x", "laya", transport=fake_transport(risk=("low", 0.95)))
    assert classify.classify(conn, "deploy to prod", c).risk == "high"


def test_confident_ollaya_used_when_no_rule(conn):
    c = OllayaClient("http://x", "laya", transport=fake_transport(risk=("high", 0.9)))
    fp = classify.classify(conn, "rotate the signing configuration", c)
    assert fp.risk == "high" and fp.sources["risk"] == "ollaya"


def test_unconfident_ollaya_defaults_medium(conn):
    c = OllayaClient("http://x", "laya", transport=fake_transport(risk=("low", 0.2)))
    assert classify.classify(conn, "rework the onboarding flow", c).risk == "medium"


def test_ollaya_down_degrades_visibly(conn):
    fp = classify.classify(conn, "summarize the repository", OllayaClient("http://x", "laya", transport=down))
    assert fp.degraded and fp.risk == "low" and fp.bucket == "research"
    assert conn.execute("SELECT count(*) FROM events WHERE kind='ollaya.unavailable'").fetchone()[0] == 1


def test_decision_persisted(conn):
    classify.classify(conn, "add a flag", OllayaClient("http://x", "laya", transport=fake_transport()), intent_id="i1")
    rows = conn.execute("SELECT contract, contract_version, input_digest FROM ollaya_decisions WHERE intent_id='i1'").fetchall()
    assert {r[0] for r in rows} == {"task-router", "risk-gate"} and all(len(r[2]) == 64 for r in rows)


@pytest.mark.live
def test_ollaya_decide_real(conn):
    s = load_settings()
    c = OllayaClient(s.ollaya_url, s.ollaya_model)
    assert c.health()
    fp = classify.classify(conn, "README dosyasındaki yazım hatasını düzelt", c)
    assert not fp.degraded and fp.risk == "low"
