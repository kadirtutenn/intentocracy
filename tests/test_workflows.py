import subprocess

from intentocracy import db, orchestrator
from intentocracy.ollaya import OllayaClient
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


def counting_ollaya(calls):
    def t(url, body, timeout):
        qs = body["questions"]
        calls.extend(qs)
        out = {}
        if "risk" in qs:
            out["risk"] = {"type": "choice", "choice": "low", "confidence": 0.9}
        if "bucket" in qs:
            out.update(bucket={"type": "choice", "choice": "code_small_edit", "confidence": 0.9},
                       complexity={"type": "score", "score": 1, "confidence": 0.5},
                       mutates={"type": "noul", "noul": 0.9}, needs_repository={"type": "noul", "noul": 0.9})
        if "complete" in qs:
            out["complete"] = {"type": "noul", "noul": 0.9}
        if "skill" in qs:
            out["skill"] = {"type": "choice", "choice": "none", "confidence": 0.9, "probabilities": {"none": 1.0}}
        return {"answers": out}
    return OllayaClient("http://x", "laya", transport=t)


def git(proj, *a):
    subprocess.run(["git", *a], cwd=proj, check=True, capture_output=True)


def commit_file(proj, name, content):
    (proj / name).write_text(content)
    git(proj, "add", "-A")
    git(proj, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", f"edit {name}")


def run_edit(conn, settings, proj, text, calls):
    return orchestrator.run_intent(conn, settings, text, proj, allow_write=True, verify_cmds=["grep -q greet app.py"],
                                   ollaya=counting_ollaya(calls),
                                   run=claude_runner(writes={"app.py": "def greet():\n    return 'hi'\n"}))


def test_cache_hit_skips_decisions(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    calls = []
    a = run_edit(conn, settings, proj, "add a greet function to app.py", calls)
    assert a.state == "ARCHIVED" and {"bucket", "risk"} <= set(calls)
    calls.clear()
    b = run_edit(conn, settings, proj, "add a greet function in app.py", calls)
    assert b.state == "ARCHIVED" and "bucket" not in calls and "risk" not in calls
    assert "workflow cache hit" in b.rationale
    assert conn.execute("SELECT hits, successes FROM workflow_cache").fetchone()[:] == (1, 2)


def test_unrelated_commit_keeps_cache_material_change_invalidates(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    run_edit(conn, settings, proj, "add a greet function to app.py", [])
    commit_file(proj, "NOTES.md", "unrelated\n")
    assert "workflow cache hit" in run_edit(conn, settings, proj, "add a greet function to app.py", []).rationale
    commit_file(proj, "app.py", "print('changed by a human')\n")
    out = run_edit(conn, settings, proj, "add a greet function to app.py", [])
    assert "workflow cache hit" not in out.rationale
    reason = conn.execute("SELECT invalid_reason FROM workflow_cache WHERE invalidated_at IS NOT NULL").fetchone()[0]
    assert "app.py" in reason


def test_invalidation_on_skill_change(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    run_edit(conn, settings, proj, "add a greet function to app.py", [])
    t = db.now()
    conn.execute("INSERT INTO skills(skill_id, name, source, path, digest, description, last_seen, created_at) "
                 "VALUES ('s1','s','t','/nope','d1','x',?,?)", (t, t))
    conn.execute("UPDATE workflow_cache SET skills='[\"s1\"]', environment=json_set(environment, '$.skills', json('{\"s1\": \"d1\"}'))")
    conn.commit()
    assert "workflow cache hit" in run_edit(conn, settings, proj, "add a greet function to app.py", []).rationale
    conn.execute("UPDATE skills SET digest='d2' WHERE skill_id='s1'")
    conn.commit()
    assert "workflow cache hit" not in run_edit(conn, settings, proj, "add a greet function to app.py", []).rationale
    assert "skill s1 changed" in conn.execute("SELECT invalid_reason FROM workflow_cache").fetchone()[0]


def test_rule_floor_beats_cached_plan(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    run_edit(conn, settings, proj, "add a greet function to app.py", [])
    out = run_edit(conn, settings, proj, "add a greet function to app.py and deploy to production", [])
    assert out.state == "BLOCKED" and "privileged capabilities" in out.message  # a cached plan never skips a gate


def test_similar_text_never_lends_its_checks(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    run_edit(conn, settings, proj, "add a greet function to app.py", [])
    project = orchestrator.intents.resolve_project(conn, proj)
    # same shape, but this run plans no checks: the compiled `grep -q greet app.py` must not become its contract
    assert orchestrator.workflows.lookup(conn, "add a greet function in app.py", project, write=True, checks=[]) is None
    assert orchestrator.workflows.lookup(conn, "add a greet function in app.py", project, write=True,
                                         checks=["grep -q greet app.py"]) is not None


def test_material_is_read_at_the_base_ref(tmp_path):
    proj = git_repo(tmp_path / "proj")
    git(proj, "branch", "old")
    commit_file(proj, "app.py", "print('new')\n")
    m = orchestrator.workflows.material_state
    assert m(str(proj), ["app.py"], "old") != m(str(proj), ["app.py"]) == m(str(proj), ["app.py"], "HEAD")
