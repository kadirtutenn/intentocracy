"""Acceptance Authority Router: calibration guarantee, gate-owned bounds, and no self-reward loop."""
import random

from intentocracy import acceptrouter as ar, db, gates, plane
from tests.helpers import agent, task


def test_cp_upper_matches_known_values():
    assert abs(ar.cp_upper(0, 100, 0.05) - 0.0295) < 1e-3   # rule of three: ~3/n
    assert ar.cp_upper(5, 5, 0.1) == 1.0


def test_calibration_controls_false_accepts_on_simulated_audits():
    """Repeated draws: the certified threshold's true false-accept rate exceeds epsilon in at most ~delta of trials."""
    rng, eps, delta, bad, trials = random.Random(0), 0.05, 0.1, 0, 200
    for _ in range(trials):
        s = [rng.random() for _ in range(300)]
        samples = [(x, rng.random() > x) for x in s]           # P(wrong | score) = 1 - score
        tau = ar.calibrate(samples, eps, delta)
        if tau is not None and (1 - (1 + tau) / 2) > eps:       # true FAR above tau for uniform scores
            bad += 1
    assert bad / trials <= delta


def test_no_audits_means_no_auto_accept(conn):
    agent(conn, "claude:default@haiku")
    d = ar.decide(conn, agent_id="claude:default@haiku", fp={"risk": "low", "bucket": "research"}, rng=random.Random(1))
    assert d["tau"] is None and d["action"] != "auto"


def test_high_risk_is_never_routed(conn):
    d = ar.decide(conn, agent_id="x:y", fp={"risk": "high", "bucket": "research"})
    assert (d["action"], d["rule"]) == ("human", "risk")


def test_audit_floor_is_a_rule(conn):
    db.set_config(conn, "acceptance_router.policy", {"audit_rate": 0.0}, reason="test")
    assert ar.policy(conn)["audit_rate"] == gates.AUDIT_FLOOR


def test_auto_and_audit_after_calibration(conn):
    """Enough clean audited verdicts certify a threshold; then would-be auto-accepts are audited at the configured rate."""
    agent(conn, "claude:default@haiku")
    for _ in range(150):
        _, tid = task(conn)
        rid = db.new_id("run")
        conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, mode, started_at, status, metadata)"
                     " SELECT ?, mission_id, task_id, 'claude:default@haiku', 'primary', ?, 'done', '{}' FROM tasks WHERE task_id=?",
                     (rid, db.now(), tid))
        db.record_event(conn, ar.EVENT, {"score": 0.5, "audit": 1}, run_id=rid, commit=False)
        conn.execute("INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, counts_for_merit, created_at)"
                     " VALUES (?,?,'human',1,0,?)", (db.new_id("evl"), rid, db.now()))
    conn.commit()
    assert ar.threshold(conn) == 0.5                            # 0/150 wrong: bound ~1.5% <= 2%
    plane.set_mode(conn, ar.SUBSYSTEM, "enforce", "test")
    rng = random.Random(7)
    ds = [ar.decide(conn, agent_id="claude:default@haiku", fp={"risk": "low", "bucket": "research"}, rng=rng)
          for _ in range(200)]
    audited = sum(d["audit"] for d in ds)
    assert all(d["action"] in ("auto", "human") for d in ds) and 5 <= audited <= 40
    assert all(d["action"] == "human" for d in ds if d["audit"])
    rep = ar.report(conn)
    assert rep["audited"] == 150 and rep["curve"][1]["tau"] == 0.5


def test_auto_accept_casts_no_merit_vote(conn):
    """The score comes from counts_for_merit evaluations only; router-auto-accepted runs record none."""
    from intentocracy import router
    before = router.merit(conn, "claude:default@haiku", "research")
    db.record_event(conn, ar.EVENT, {"score": 0.9, "audit": 0, "action": "auto"})
    assert router.merit(conn, "claude:default@haiku", "research") == before
