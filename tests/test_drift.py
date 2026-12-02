from intentocracy import drift, evalkit, plane
from tests.helpers import ScriptedOllaya, noul_ans

SUB = drift.SUBSYSTEM


def judge(p):
    return ScriptedOllaya(lambda s, q: {"drift": noul_ans(p)})


def test_rules_explain_named_mechanical_and_sole_paths_without_a_call(conn):
    c = judge(0.99)
    pl = plane.DecisionPlane(conn, c)
    assert drift.explain("fix the typo in README.md", ["README.md"]) == (["README.md"], [])
    assert drift.explain("bump the version", ["pyproject.toml", "uv.lock"])[1] == ["pyproject.toml"]   # lockfile explained, the manifest is not named
    r = drift.evaluate(conn, pl, "rename parse_date in lib/dates.py", ["lib/dates.py", "tests/test_dates.py"])
    assert r["residual"] == [] and c.calls == []


def test_only_the_residual_reaches_the_decision(conn):
    c = judge(0.5)
    drift.evaluate(conn, plane.DecisionPlane(conn, c), "fix the typo in README.md", ["README.md", "src/payments/charge.py"])
    assert len(c.calls) == 1 and "src/payments/charge.py" in str(c.calls[0][0]) and "README.md" not in c.calls[0][0]["extra"]


def test_uncalibrated_gate_abstains_in_every_mode_but_records_the_probability(conn, monkeypatch):
    assert drift.CALIBRATED is False
    plane.set_mode(conn, SUB, "enforce", "t")
    r = drift.evaluate(conn, plane.DecisionPlane(conn, judge(0.99)), "fix README.md", ["README.md", "src/x.py"], ref=("run", "run_1"))
    assert r["verdict"] == "unverified:residual" and not r["enforced"] and r["p_drift"] > 0.9
    f = conn.execute("SELECT would_block, enforced, semantic FROM gate_findings WHERE subsystem=?", (SUB,)).fetchone()
    assert (f[0], f[1]) == (0, 0)
    monkeypatch.setattr(drift, "CALIBRATED", True)          # only a calibrated checkpoint may act
    assert drift.evaluate(conn, plane.DecisionPlane(conn, judge(0.99)), "fix README.md", ["README.md", "src/y.py"])["enforced"]
    assert not drift.evaluate(conn, plane.DecisionPlane(conn, judge(0.2)), "fix README.md", ["README.md", "src/z.py"])["enforced"]


def test_off_and_unavailable_are_safe(conn):
    plane.set_mode(conn, SUB, "off", "t")
    assert drift.evaluate(conn, plane.DecisionPlane(conn, judge(0.9)), "t", ["a", "b"])["verdict"] == "skipped"
    plane.set_mode(conn, SUB, "shadow", "t")
    assert drift.evaluate(conn, None, "fix README.md", ["README.md", "x.py"])["p_drift"] is None


def test_offline_eval_reports_the_separation_not_just_accuracy():
    r = evalkit.run("drift", judge(0.5))
    assert r["n_cases"] == 12 and r["rule_resolved"] == 4 and r["calibrated"] is False
    assert r["separation_auc"] == 0.5 and r["tp"] == 0            # a constant judge separates nothing; the suite says so
