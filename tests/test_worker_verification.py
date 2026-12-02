"""Workers may run the exact verification commands their Mandate declares: nothing wider, claude only, revocable,
and the host's verification stays authoritative."""
import pytest

from intentocracy import db, mandate
from tests.helpers import agent, git_repo
from tests.test_acceptance_policy import GREET, TEXT, go, kinds, scripted


def test_admission_is_exact_and_conservative():
    ok = mandate.admitted_commands(["uv run pytest tests/test_x.py -q", "grep -q foo src/a.py && uv run pytest -q"])
    assert ok == ["uv run pytest tests/test_x.py -q", "grep -q foo src/a.py", "uv run pytest -q"]
    for bad in ["pytest | tail -3", "pytest; rm -rf x", "pytest > out.txt", "curl http://x", "sudo pytest", "pytest $(id)",
                "pytest && rm -rf /", "pytest tests/*.py", "git push", "python3 -c \"import os; os.system('x')\""]:
        assert mandate.admitted_commands([bad]) == [], bad


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


@pytest.fixture(autouse=True)
def claude(conn):
    a = agent(conn, "claude:default@haiku")
    conn.execute("UPDATE agents SET model='haiku' WHERE agent_id=?", (a["agent_id"],))
    conn.commit()


def test_claude_gets_only_the_declared_commands(conn, settings, proj):
    calls = []
    out = go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}), ledger=calls), verify_cmds=["grep -q greet app.py"])
    cmd = calls[0]
    assert "--allowedTools Bash(grep -q greet app.py)" in cmd and "YOU MAY RUN exactly these commands" in cmd
    assert "mandate.worker_verification_admitted" in kinds(conn)
    assert out.accepted is True and out.acceptance_state == "accepted", "host verification still decides"


def test_no_grant_for_read_only_unsafe_checks_or_when_revoked(conn, settings, proj):
    calls = []
    go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}), ledger=calls), verify_cmds=["grep greet app.py | head -1"])
    assert "--allowedTools" not in calls[0]
    calls.clear()
    db.set_config(conn, "worker.verify_permission", False, "revoked by the Sovereign")
    go(conn, settings, proj, scripted(("DONE", {"app.py": GREET}), ledger=calls), verify_cmds=["grep -q greet app.py"])
    assert "--allowedTools" not in calls[0] and "YOU MAY RUN" not in calls[0]


def test_parallel_checks_never_share_tmp_files(tmp_path):
    """Checks of parallel subtasks write the same literal /tmp path (measured: `--e2e /tmp/e2eC.json`)."""
    import uuid
    from intentocracy import verify
    name = f"/tmp/intentocracy-{uuid.uuid4().hex}.json"
    r = verify.run_checks([f"echo ok > {name} && test -f {name} && test -n \"$TMPDIR\""], tmp_path)
    assert r["passed"] and r["results"][0]["cmd"].count(name) == 2   # recorded as written, run in its own dir
    import os
    assert not os.path.exists(name)
