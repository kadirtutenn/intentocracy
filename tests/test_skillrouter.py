from pathlib import Path

from intentocracy import window, db, evalkit, plane, skillrouter as sr, skills
from tests.helpers import ScriptedOllaya, agent, choice_ans

ROOT = Path(__file__).parent.parent / "evals" / "skillrouter" / "skills"
FP = {"bucket": "code_small_edit", "complexity": 2, "risk": "medium"}


def indexed(conn):
    skills.discover_skills(conn, roots={"fixture": ROOT})
    return conn


def pick_by_name(name):
    """A judge that answers with whichever candidate carries `name`."""
    def script(state, q):
        crit = q["skill"]["criteria"]
        key = next((k for k, v in crit.items() if v.startswith(name + ":")), "none")
        return {"skill": choice_ans(key, {key: 0.8, "none": 0.2})}
    return ScriptedOllaya(script)


def test_shortlist_is_deterministic_evidence_and_bounded(conn):
    indexed(conn)
    sl = sr.shortlist(conn, "my pytest fixture leaks state between tests", "testing")
    assert sl and sl[0]["name"] == "python-testing" and len(sl) <= sr.MAX_SHORTLIST
    assert {"retrieval", "score", "evidence"} <= set(sl[0])


def test_verified_record_reorders_the_shortlist(conn):
    indexed(conn)
    base = sr.shortlist(conn, "write tests and an api endpoint", "code_repo_change")
    names = [c["name"] for c in base]
    assert len(names) >= 2
    loser = base[0]
    agent(conn, "a:x")
    for i in range(6):   # the top skill carries a bad record in this bucket: runs with it fail verification
        from tests.helpers import verified_run
        rid = verified_run(conn, "a:x", "code_repo_change", False)
        conn.execute("UPDATE runs SET metadata=? WHERE run_id=?", (db.dumps({"skills": [loser["skill_id"]]}), rid))
    conn.commit()
    after = [c["name"] for c in sr.shortlist(conn, "write tests and an api endpoint", "code_repo_change")]
    assert after.index(loser["name"]) > names.index(loser["name"]) or after[0] != loser["name"]


def test_trivial_read_only_work_never_pays_for_a_skill():
    assert not sr.needs_skill({"complexity": 0, "risk": "low"}, write=False)
    assert sr.needs_skill({"complexity": 0, "risk": "low"}, write=True)
    assert sr.needs_skill({"complexity": 3, "risk": "low"}, write=False)
    assert sr.needs_skill({"complexity": 1, "risk": "high"}, write=False)


def test_window_fits_the_decision(conn):
    indexed(conn)
    cands = sr.shortlist(conn, "write tests", "testing")
    assert plane.est_tokens(plane.fit("x" * 5000, 150)) + plane.est_tokens(sr._preset(cands).questions) < window.FALLBACK


def test_relative_choice_with_none_gate(conn):
    indexed(conn)
    pl = plane.DecisionPlane(conn, pick_by_name("python-testing"))
    got, probs, did, why = sr.judge(conn, pl, "fix flaky pytest fixtures", sr.shortlist(conn, "fix flaky pytest fixtures", "testing"))
    assert [c["name"] for c in got] == ["python-testing"] and did and why is None
    none = ScriptedOllaya(lambda s, q: {"skill": choice_ans("none", {"none": 0.9, "s0": 0.1})})
    assert sr.judge(conn, plane.DecisionPlane(conn, none), "fix typo", sr.shortlist(conn, "write tests", "testing"))[0] == []
    assert sr.judge(conn, None, "x", sr.shortlist(conn, "write tests", "testing"))[3] == "no decision client"


def test_shadow_keeps_legacy_in_charge_and_records_the_comparison(conn):
    indexed(conn)
    c = pick_by_name("python-testing")
    got = sr.select(conn, "fix flaky pytest fixtures", fp=FP, write=True, ollaya=c, run_ref=("run", "r1"))
    assert plane.mode(conn, "skill_router") == "shadow"
    legacy = skills.select_skills(conn, "fix flaky pytest fixtures", ollaya=pick_by_name("python-testing"))
    assert [g["skill_id"] for g in got] == [g["skill_id"] for g in legacy]       # legacy decided
    f = conn.execute("SELECT * FROM gate_findings WHERE subsystem='skill_router'").fetchone()
    assert f["mode"] == "shadow" and f["enforced"] == 0 and f["ref_id"] == "r1" and f["verdict"] in ("agree", "differ")
    assert "python-testing" in db.loads(f["deterministic"])["shadow"]


def test_shadow_errors_never_touch_the_run(conn):
    indexed(conn)
    c = pick_by_name("python-testing")
    orig = sr.shortlist
    sr.shortlist = lambda *a, **k: (_ for _ in ()).throw(RuntimeError("boom"))
    try:
        got = sr.select(conn, "fix flaky pytest fixtures", fp=FP, write=True, ollaya=c)
    finally:
        sr.shortlist = orig
    assert got and conn.execute("SELECT count(*) FROM events WHERE kind='skill_router.shadow_error'").fetchone()[0] == 1


def test_enforce_uses_the_new_router_and_falls_back_visibly(conn):
    indexed(conn)
    plane.set_mode(conn, "skill_router", "enforce", "calibrated")
    got = sr.select(conn, "fix flaky pytest fixtures", fp=FP, write=True, ollaya=pick_by_name("python-testing"))
    assert [g["name"] for g in got] == ["python-testing"]
    assert sr.select(conn, "rename foo", fp={"bucket": "code_small_edit", "complexity": 0, "risk": "low"}, write=False, ollaya=pick_by_name("x")) == []
    assert sr.select(conn, "fix flaky pytest fixtures", fp=FP, write=True, ollaya=None) is not None     # no client: legacy path
    assert conn.execute("SELECT count(*) FROM events WHERE kind='skill_router.fallback'").fetchone()[0] >= 1


def test_run_outcome_labels_shadow_findings(conn):
    indexed(conn)
    sr.select(conn, "fix flaky pytest fixtures", fp=FP, write=True, ollaya=pick_by_name("python-testing"), run_ref=("run", "r9"))
    sr.record_run_outcome(conn, "r9", accepted=False, verified=True)
    f = conn.execute("SELECT outcome FROM gate_findings WHERE ref_id='r9'").fetchone()
    assert db.loads(f[0]) == {"accepted": False, "bad": True, "verified": True}
    sr.record_run_outcome(conn, "r10", accepted=None, verified=True)   # unresolved: nothing recorded


def test_eval_suite_runs_offline():
    c = ScriptedOllaya(lambda s, q: {"skill": choice_ans("none", {"none": 0.9})})
    r = evalkit.run("skillrouter", c)
    assert r["new_router"]["n"] == 30 and r["legacy"]["n"] == 30
