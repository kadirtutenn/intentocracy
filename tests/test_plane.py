import pytest

from intentocracy import db, plane
from intentocracy.ollaya import OllayaUnavailable
from tests.helpers import ScriptedOllaya, choice_ans, noul_ans, score_ans

P = plane.Preset("t-preset", "1", {"a": plane.noul("q?", "y", "n"), "b": plane.choice("which?", {"x": "x", "y": "y"})})
ANS = lambda s, q: {"a": noul_ans(0.9), "b": choice_ans("x", {"x": 0.7, "y": 0.3})}


def test_ask_persists_everything_needed_for_calibration(conn):
    c = ScriptedOllaya(ANS)
    d = plane.DecisionPlane(conn, c).ask(P, "state one", subsystem="t", ref=("run", "run_1"))
    assert d["a"].value is True and d["b"].value == "x" and d["b"].p == 0.7
    r = conn.execute("SELECT * FROM ollaya_decisions").fetchone()
    assert (r["contract"], r["contract_version"], r["subsystem"], r["ref_type"], r["ref_id"], r["cached"]) == \
           ("t-preset", "1", "t", "run", "run_1", 0)
    assert r["input_digest"] and r["question_hash"] == P.qhash and r["latency_ms"] == 5 and r["state_truncated"] == 0
    assert db.loads(r["answers"])["b"]["probabilities"]["x"] == 0.7
    plane.record_outcome(conn, ("run", "run_1"), {"bad": False})
    assert conn.execute("SELECT verified_outcome FROM ollaya_decisions").fetchone()[0] is not None


def test_identical_ask_is_cached_and_counts_no_call(conn):
    c = ScriptedOllaya(ANS)
    pl = plane.DecisionPlane(conn, c)
    pl.ask(P, "same", subsystem="t")
    d = pl.ask(P, "same", subsystem="t")
    assert d.cached and len(c.calls) == 1
    pl.ask(P, "different", subsystem="t")
    assert len(c.calls) == 2
    assert plane.calls_last_hour(conn, "t") == 2


def test_preset_version_change_misses_cache(conn):
    c = ScriptedOllaya(ANS)
    pl = plane.DecisionPlane(conn, c)
    pl.ask(P, "s", subsystem="t")
    pl.ask(plane.Preset("t-preset", "2", P.questions), "s", subsystem="t")
    assert len(c.calls) == 2


def test_budget_blocks_and_degrades_visibly(conn):
    db.set_config(conn, "plane.budget", {"t": {"calls_per_hour": 2}}, "test")
    pl = plane.DecisionPlane(conn, ScriptedOllaya(ANS))
    pl.ask(P, "1", subsystem="t")
    pl.ask(P, "2", subsystem="t")
    with pytest.raises(plane.BudgetExceeded):
        pl.ask(P, "3", subsystem="t")
    assert isinstance(plane.BudgetExceeded("x"), OllayaUnavailable)
    assert pl.try_ask(P, "4", subsystem="t") is None
    assert conn.execute("SELECT count(*) FROM events WHERE kind='plane.budget_exceeded'").fetchone()[0] >= 1
    assert pl.ask(P, "1", subsystem="t").cached  # cached answers stay free past the budget


def test_unavailable_is_fail_safe(conn):
    def down(*a):
        raise OllayaUnavailable("down")
    c = ScriptedOllaya()
    c.decide_full = down
    assert plane.DecisionPlane(conn, c).try_ask(P, "s", subsystem="t") is None
    assert plane.DecisionPlane(conn, None).try_ask(P, "s", subsystem="t") is None


def test_ask_many_batches_with_cache_and_budget(conn):
    c = ScriptedOllaya(ANS)
    pl = plane.DecisionPlane(conn, c)
    pl.ask(P, "s0", subsystem="t")
    out = pl.ask_many(P, ["s0", "s1", "s2"], subsystem="t", workers=2)
    assert [o.cached for o in out] == [True, False, False] and len(c.calls) == 3
    db.set_config(conn, "plane.budget", {"t": {"calls_per_hour": 4}}, "tight")
    out = pl.ask_many(P, ["n1", "n2", "n3"], subsystem="t")
    assert sum(o is not None for o in out) == 1  # 4 - 3 already spent


def test_modes_are_versioned_and_reversible(conn):
    assert plane.mode(conn, "completion_gate") == "shadow" and plane.mode(conn, "code_security") == "enforce"
    plane.set_mode(conn, "completion_gate", "enforce", "calibrated")
    assert plane.mode(conn, "completion_gate") == "enforce"
    plane.set_mode(conn, "completion_gate", "shadow", "regression")
    assert plane.mode(conn, "completion_gate") == "shadow"
    assert conn.execute("SELECT count(*) FROM config_versions WHERE key='plane.mode.completion_gate'").fetchone()[0] == 2
    with pytest.raises(ValueError):
        plane.set_mode(conn, "completion_gate", "yolo", "x")


def test_findings_report_confusion_matrix(conn):
    for i, (blocked, bad) in enumerate([(1, 1), (1, 0), (0, 1), (0, 0), (0, 0)]):
        plane.record_finding(conn, "g", ("run", f"r{i}"), verdict="v", would_block=bool(blocked), enforced=False)
        plane.record_outcome(conn, ("run", f"r{i}"), {"bad": bool(bad)})
    r = plane.findings_report(conn, "g")
    assert (r["tp"], r["fp"], r["fn"], r["tn"]) == (1, 1, 1, 2)
    assert r["precision"] == 0.5 and r["recall"] == 0.5 and r["false_positive_rate"] == round(1 / 3, 3)


def test_hunch_like_api(conn):
    c = ScriptedOllaya(lambda s, q: {"q": noul_ans(0.8)})
    pl = plane.DecisionPlane(conn, c)
    assert pl.chance("fraud", given={"x": 1}) == 0.8
    assert pl.likely("fraud", given="a") and pl.probably("fraud", given="b") and not pl.almost_certainly("fraud", given="c")
    pl2 = plane.DecisionPlane(conn, ScriptedOllaya(lambda s, q: {"q": choice_ans("spam", {"spam": 0.8, "ham": 0.2})}))
    assert pl2.pick({"spam": "junk", "ham": "fine"}, given="buy now") == "spam"
    pl3 = plane.DecisionPlane(conn, ScriptedOllaya(lambda s, q: {"q": score_ans(2, 3)}))
    r = pl3.rate(["calm", "frustrated", "livid"], given="x")
    assert r.level == "livid" and r.at_least("livid") and r.at_least("frustrated")


def test_batch_decide_one_call_many_questions(conn):
    c = ScriptedOllaya(lambda s, q: {"urgent": noul_ans(0.92), "team": choice_ans("tech", {"tech": 0.85, "bill": 0.15}),
                                     "mood": score_ans(1, 3)})
    with plane.DecisionPlane(conn, c).decide(given="mail") as q:
        q.chance("urgent", "urgent?")
        q.pick("team", {"tech": "bugs", "bill": "payments"})
        q.rate("mood", ["calm", "frustrated", "livid"])
    assert len(c.calls) == 1 and q.urgent == 0.92 and q.team == "tech" and q.mood.level == "frustrated"


def test_status_reports_per_subsystem(conn):
    pl = plane.DecisionPlane(conn, ScriptedOllaya(ANS))
    pl.ask(P, "a", subsystem="completion_gate")
    pl.ask(P, "a", subsystem="completion_gate")
    s = {x["subsystem"]: x for x in plane.status(conn)}["completion_gate"]
    assert s["mode"] == "shadow" and s["decisions"] == 2 and s["cache_hits"] == 1 and s["live_calls"] == 1


def test_truncated_state_is_recorded_never_cached_never_returned(conn):
    c = ScriptedOllaya(ANS)
    orig = c.decide_full
    c.decide_full = lambda s, q: (lambda r: (r[0], r[1], {**r[2], "state_truncated": True}))(orig(s, q))
    pl = plane.DecisionPlane(conn, c)
    with pytest.raises(plane.StateTruncated):
        pl.ask(P, "short state", subsystem="t")
    assert conn.execute("SELECT state_truncated FROM ollaya_decisions").fetchone()[0] == 1
    assert conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0
    assert pl.try_ask(P, "short state", subsystem="t") is None
    assert pl.ask(P, "x" * 100, subsystem="t", allow_truncated=True).truncated
    assert conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0   # even when the caller accepts it
    out = pl.ask_many(P, ["y" * 100], subsystem="t")
    assert out == [None]


def test_fit_and_estimate():
    assert plane.est_tokens("abc") >= 3 and plane.est_tokens({"a": "b" * 30}) > 10
    long = "word " * 3000
    assert plane.est_tokens(plane.fit(long)) <= plane.STATE_TOKENS and plane.fit(long).endswith("…")
    assert plane.fit(long, 10, keep="tail").startswith("…") and "\n…\n" in plane.fit(long, 10, keep="ends")
    assert plane.fit("short") == "short"


def test_promotion_requires_measured_evidence_and_is_reversible(conn):
    with pytest.raises(PermissionError):
        plane.promote(conn, "g", "wishful")
    assert plane.mode(conn, "g") == "shadow"
    for i in range(40):                                  # 40 outcomes: 20 bad / 20 fine; the gate flags 18 bad, 2 fine
        bad = i < 20
        flagged = (i < 18) or (20 <= i < 22)
        plane.record_finding(conn, "g", ("run", f"r{i}"), verdict="v", would_block=flagged, enforced=False)
        plane.record_outcome(conn, ("run", f"r{i}"), {"bad": bad})
    r = plane.promote(conn, "g", "40 outcomes, precision 0.9")
    assert r["ready"] and plane.mode(conn, "g") == "enforce"
    plane.set_mode(conn, "g", "shadow", "regression observed")
    assert plane.mode(conn, "g") == "shadow"
    plane.promote(conn, "completion_gate", "force it", force=True)
    assert plane.mode(conn, "completion_gate") == "enforce"
    assert "FORCED" in conn.execute("SELECT reason FROM config_versions WHERE key='plane.mode.completion_gate'").fetchone()[0]
