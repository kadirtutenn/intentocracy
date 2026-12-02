import subprocess

from intentocracy import champions, db, orchestrator, router
from tests.helpers import agent, git_repo, verified_run
from tests.test_spine import claude_runner


def test_promotion_requires_n_samples(conn):
    agent(conn, "a:1")
    verified_run(conn, "a:1", "testing", True)
    assert champions.update(conn, "testing")["after"] is None  # one run never crowns a champion
    for _ in range(5):
        verified_run(conn, "a:1", "testing", True)
    assert champions.update(conn, "testing")["after"] == "a:1"


def test_one_failure_no_demotion(conn):
    agent(conn, "a:1")
    for _ in range(6):
        verified_run(conn, "a:1", "testing", True)
    champions.update(conn, "testing")
    verified_run(conn, "a:1", "testing", False)
    assert champions.update(conn, "testing")["after"] == "a:1"
    for _ in range(2):
        verified_run(conn, "a:1", "testing", False)
    assert champions.update(conn, "testing")["after"] is None
    assert conn.execute("SELECT count(*) FROM events WHERE kind='champion.demoted'").fetchone()[0] == 1


def test_challenger_must_beat_champion_clearly(conn):
    agent(conn, "a:1"), agent(conn, "b:1")
    for _ in range(6):
        verified_run(conn, "a:1", "testing", True)
    champions.update(conn, "testing")
    for _ in range(6):
        verified_run(conn, "b:1", "testing", True)
    assert champions.update(conn, "testing")["after"] == "a:1"  # equal evidence: no churn


def test_shadow_never_applied(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku"), agent(conn, "claude:default@sonnet")
    proj = git_repo(tmp_path / "proj")
    runner = claude_runner(writes={"app.py": "def greet():\n    return 'hi'\n"})
    out = orchestrator.run_intent(conn, settings, "add a greeting function to app.py", proj, run=runner,
                                  allow_write=True, verify_cmds=["grep -q greet app.py"])
    assert out.fingerprint["risk"] == "medium" and out.state == "ARCHIVED"
    q = conn.execute("SELECT replay_id, agent_id FROM night_replay_queue WHERE mode='shadow'").fetchone()
    assert q and q["agent_id"] != out.agent_id
    r = orchestrator.execute_replay(conn, settings, q["replay_id"], run=runner)
    assert r["status"] == "done" and r["passed"] is True
    branches = subprocess.run(["git", "branch", "--list", "intentocracy/*"], cwd=proj, capture_output=True, text=True).stdout
    assert r["run_id"] not in branches and out.run_id in branches  # primary branch exists, shadow never applied
    assert (proj / "app.py").read_text() == "print('hi')\n"
    mode, counted = conn.execute("""SELECT r.mode, e.counts_for_merit FROM runs r JOIN evaluations e ON e.run_id=r.run_id
                                    WHERE r.run_id=? AND e.evaluator_type='deterministic'""", (r["run_id"],)).fetchone()
    assert (mode, counted) == ("shadow", 1)


def test_replay_skips_unverifiable_sources(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku"), agent(conn, "claude:default@sonnet")
    proj = git_repo(tmp_path / "proj")
    out = orchestrator.run_intent(conn, settings, "summarize app.py", proj, run=claude_runner())  # no checks
    rid = champions.enqueue(conn, out.run_id, "claude:default@sonnet", "replay", "test")
    assert orchestrator.execute_replay(conn, settings, rid, run=claude_runner())["status"] == "skipped"


def test_proof4_comparative_learning(conn, settings, tmp_path):
    """PROOF 4: several agents, bounded evaluation (primary + replays), per-bucket leaderboard and roles."""
    for a in ("claude:default@haiku", "claude:default@sonnet", "claude:default@opus"):
        agent(conn, a)
    proj = git_repo(tmp_path / "proj")
    good = claude_runner()
    for i in range(3):
        out = orchestrator.run_intent(conn, settings, f"explain part {i} of app.py", proj, run=good,
                                      verify_cmds=["test -f app.py"])
        assert out.accepted
    queued = champions.enqueue_coverage_replays(conn, limit=20)
    assert queued and len(queued) <= 20
    for rid in queued:
        orchestrator.execute_replay(conn, settings, rid, run=good)
    bucket = out.fingerprint["bucket"]
    board = router.leaderboard(conn, bucket)
    assert len({r["agent_id"] for r in board}) >= 2 and all(r["verified_samples"] >= 1 for r in board)
    roles = {r["role"] for r in champions.table(conn)}
    assert "challenger" in roles  # with < 5 verified samples each, nobody is crowned yet
    assert champions.champion(conn, bucket) is None


def test_replay_claimed_once(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku"), agent(conn, "claude:default@sonnet")
    proj = git_repo(tmp_path / "proj")
    out = orchestrator.run_intent(conn, settings, "explain app.py", proj, run=claude_runner(), verify_cmds=["true"])
    rid = champions.enqueue(conn, out.run_id, "claude:default@sonnet", "replay", "test")
    assert orchestrator.execute_replay(conn, settings, rid, run=claude_runner())["status"] == "done"
    assert orchestrator.execute_replay(conn, settings, rid, run=claude_runner())["status"] == "not_claimed"
