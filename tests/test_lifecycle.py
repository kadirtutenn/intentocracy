import jsonschema
import pytest

from intentocracy import intent, mandate, router, workspace
from tests.helpers import agent, git_repo, task, verified_run

FP_LOW = {"bucket": "research", "risk": "low", "needs_repository": True}


def test_resolve_project(conn, tmp_path):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    assert p["is_git"] and p["dominant_language"] == "python" and len(p["git_sha"]) == 40
    again = intent.resolve_project(conn, tmp_path / "proj")
    assert again["project_id"] == p["project_id"]


def test_intent_and_mandate_schema_valid(conn, tmp_path):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    i = intent.create_intent(conn, "int_1", "explain app.py", "low", p, ["pytest -q"])
    m = mandate.build_mandate(intent=i, mission_id="mis_1", task_id="tsk_1", fingerprint=FP_LOW, write=False,
                              verify_cmds=["pytest -q"], lessons=["lesson a"], timeout_s=60)
    assert m["permissions"] == ["filesystem_read"] and "Do not modify any files" in m["constraints"]
    assert "MISSION: explain app.py" in mandate.render_prompt(m)
    with pytest.raises(jsonschema.ValidationError):
        mandate.validate({**m, "permissions": "all"}, "mandate")


def test_digest_ignores_ids():
    base = {"mission": "m", "constraints": ["c"], "permissions": ["filesystem_read"]}
    assert mandate.digest({**base, "mandate_id": "a"}) == mandate.digest({**base, "mandate_id": "b"})


@pytest.mark.parametrize("text,status", [
    ('Done.\n```json\n{"STATUS": "done", "RESULT": "ok"}\n```', "DONE"),
    ('{"STATUS": "PARTIAL"} then {"x": {"y": 1}} and finally {"STATUS": "DONE", "EVIDENCE": ["a.py:1"]}', "DONE"),
    ("no json here", None),
    ('{"STATUS": "DONE", broken', None),
])
def test_parse_worker_return(text, status):
    r = mandate.parse_worker_return(text)
    assert (r or {}).get("STATUS") == status


def test_eligibility_by_enforcement():
    agents = [{"agent_id": "claude:default", "enforces": ["read", "write"]},
              {"agent_id": "agy:default", "enforces": []},
              {"agent_id": "x:unf", "enforces": ["read"], "unfiltered": 1}]
    keep, excl = router.eligible(agents, "medium", write=True)
    assert [a["agent_id"] for a in keep] == ["claude:default"] and keep[0]["isolation"] == "worktree"
    assert set(excl) == {"agy:default", "x:unf"}
    keep, _ = router.eligible(agents, "low", write=False)
    iso = {a["agent_id"]: a["isolation"] for a in keep}
    assert iso == {"claude:default": "native", "agy:default": "worktree", "x:unf": "native"}


def test_beta_prior_prevents_single_sample_certainty(conn):
    agent(conn, "a:1")
    verified_run(conn, "a:1", "research", True)
    al, be, n = router.merit(conn, "a:1", "research")
    assert n == 1 and 0.5 < al / (al + be) < 0.7


def test_only_merit_counted_evaluations(conn):
    agent(conn, "a:1")
    verified_run(conn, "a:1", "research", False, counts=0, failure_type="ENVIRONMENT")
    assert router.merit(conn, "a:1", "research")[2] == 0


def test_low_risk_explores_under_measured(conn):
    a, b = agent(conn, "a:1"), agent(conn, "b:1")
    for _ in range(3):
        verified_run(conn, "a:1", "research", True)
    _, tid = task(conn)
    keep, _ = router.eligible([a, b], "low", write=False)
    d = router.route(conn, tid, FP_LOW, keep)
    assert d["selected_agent_id"] == "b:1" and d["exploration"] is True


def test_high_risk_never_explores(conn):
    a, b = agent(conn, "a:1"), agent(conn, "b:1")
    for _ in range(4):
        verified_run(conn, "a:1", "research", True, cost={"wall_time_s": 10})
    _, tid = task(conn)
    keep, _ = router.eligible([a, b], "high", write=False)
    d = router.route(conn, tid, {**FP_LOW, "risk": "high"}, keep)
    assert d["selected_agent_id"] == "a:1" and d["exploration"] is False
    assert conn.execute("SELECT rationale FROM routing_decisions WHERE task_id=?", (tid,)).fetchone()[0].startswith("a:1")


def test_cost_dimensions_normalized_not_summed_raw():
    cands = [{"agent_id": "fast", "p_accept": 0.8, "cost": {"wall_time_s": 10, "tokens": 900_000, "monetary_known_usd": None}},
             {"agent_id": "slow", "p_accept": 0.8, "cost": {"wall_time_s": 300, "tokens": 1_000, "monetary_known_usd": 0.2}}]
    s = router.economic_scores(cands)
    # tokens (weight .5) favor slow, wall time (weight 1) favors fast; monetary unknown for one -> ignored
    assert s["fast"] < s["slow"]


def test_unknown_cost_stays_unknown():
    cands = [{"agent_id": "a", "p_accept": 0.5, "cost": {d: None for d in router.COST_WEIGHTS}}]
    assert router.economic_scores(cands) == {"a": None}


def test_worktree_isolated_from_project_tree(conn, tmp_path):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    wd = workspace.prepare(p, "run_1", write=True, isolation="worktree", root=tmp_path / "wt")
    (wd / "app.py").write_text("print('changed')\n")
    assert workspace.changes(wd) == ["app.py"]
    assert (tmp_path / "proj" / "app.py").read_text() == "print('hi')\n"
    assert workspace.commit_all(wd, "work")
    workspace.release(p, wd)
    assert not wd.exists()


def test_write_on_non_git_blocked(conn, tmp_path):
    (tmp_path / "plain").mkdir()
    p = intent.resolve_project(conn, tmp_path / "plain")
    with pytest.raises(workspace.WorkspaceError):
        workspace.prepare(p, "run_2", write=True, isolation="worktree", root=tmp_path / "wt")


def test_read_native_uses_project(conn, tmp_path):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    assert str(workspace.prepare(p, "r", write=False, isolation="native", root=tmp_path)) == p["path"]


def test_exploration_spreads_by_coverage_debt(conn):
    a, b = agent(conn, "a:1"), agent(conn, "b:1")
    verified_run(conn, "a:1", "testing", True)  # a has evidence elsewhere; b has none
    _, tid = task(conn, "research")
    keep, _ = router.eligible([a, b], "low", write=False)
    assert router.route(conn, tid, FP_LOW, keep)["selected_agent_id"] == "b:1"


def test_generated_files_never_committed(conn, tmp_path):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    wd = workspace.prepare(p, "run_g", write=True, isolation="worktree", root=tmp_path / "wt")
    (wd / "__pycache__").mkdir()
    (wd / "__pycache__" / "app.cpython-311.pyc").write_bytes(b"x")
    (wd / ".pytest_cache").mkdir()
    (wd / ".pytest_cache" / "v").write_text("x")
    assert workspace.changes(wd) == []
    (wd / "app.py").write_text("print('new')\n")
    sha = workspace.commit_all(wd, "work")
    files = __import__("subprocess").run(["git", "show", "--name-only", "--format=", sha], cwd=wd,
                                         capture_output=True, text=True).stdout.split()
    assert files == ["app.py"]


def _mandate(conn, tmp_path, text="bana router katmanlarını getir", write=False, inputs=()):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    i = intent.create_intent(conn, "int_1", text, "low", p, [])
    return mandate.build_mandate(intent=i, mission_id="mis_1", task_id="tsk_1", fingerprint=FP_LOW, write=write,
                                 verify_cmds=[], lessons=[], timeout_s=60, extra_inputs=list(inputs), raw_intent=text)


def test_brief_question_without_project(conn, tmp_path):
    out = mandate.render_prompt(_mandate(conn, tmp_path))
    assert "PROJECT: none" in out and "MISSION: bana router" in out
    assert "Do not modify any files" not in out and "Read-only task" in out and "in the language of the question" in out


def test_brief_change_keeps_contract_and_project(conn, tmp_path):
    out = mandate.render_prompt(_mandate(conn, tmp_path, "fix  bug", write=True,
                                         inputs=[{"type": "project_state", "text": "project x"}]))
    assert "PROJECT: project x" in out and "USER_INTENT_VERBATIM: fix  bug" in out and "Read-only" not in out


def test_brief_memory_bounded_and_prompt_capped(conn, tmp_path):
    m = _mandate(conn, tmp_path)
    m["inputs"] = [{"type": "lesson", "text": "Birinci cümle. " * 60}] * 5 + [{"type": "knowledge", "name": "n", "text": "x " * 9000}]
    out = mandate.render_prompt(m)
    assert out.count("\n- ") == 3 and len(out) < 2500
    assert all(len(l) <= 305 for l in out.splitlines() if l.startswith("- "))
