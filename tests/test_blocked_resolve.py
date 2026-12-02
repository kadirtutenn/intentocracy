from tests.helpers import agent
from tests.test_spine import claude_runner
from intentocracy import db


def test_blocked_ack_and_resolve(plane, tmp_path):
    from tests.test_daemon import git_repo
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    out = c.post("/intents", {"text": "fix the bug in app.py", "project": str(proj), "wait": True})
    assert out["state"] == "BLOCKED"
    mid = out["mission_id"]
    ap = c.get("/approvals")
    assert ap and ap[0]["mission_id"] == mid
    r = c.post(f"/missions/{mid}/ack", {})
    assert r.get("ok") or r == {}
    ap2 = c.get("/approvals")
    assert ap2 == []
    r2 = c.post(f"/missions/{mid}/resolve", {})
    assert "job_id" in r2 and "follow_up_mission" in r2
    pl.done[r2["job_id"]].wait(10)

from tests.test_daemon import plane  # noqa: F401


def test_resolve_grants_write_only_for_a_write_authority_gate(plane, tmp_path, monkeypatch):
    from tests.test_daemon import git_repo
    from intentocracy import breakers
    s, pl, c = plane
    budget = {"why": "daily token budget exhausted (test)"}
    monkeypatch.setattr(breakers, "budget_exhausted", lambda conn, mid=None: budget["why"])   # spend gate, not write
    out = c.post("/intents", {"text": "explain app.py", "project": str(git_repo(tmp_path / "p")), "wait": True})
    assert out["state"] == "BLOCKED" and "budget" in out["message"]
    budget["why"] = None
    seen = []
    real = pl.submit
    pl.submit = lambda body: seen.append(body) or real(body)
    r = c.post(f"/missions/{out['mission_id']}/resolve", {})
    pl.done[r["job_id"]].wait(10)
    assert seen and seen[0]["allow_write"] is False


def test_grant_with_capabilities_unblocks_privileged_gate(plane, tmp_path):
    from tests.test_daemon import git_repo
    from intentocracy import security
    s, pl, c = plane
    proj = str(git_repo(tmp_path / "p"))
    out = c.post("/intents", {"text": "deploy to production with the api secrets", "project": proj, "wait": True})
    assert out["state"] == "BLOCKED" and "privileged" in out["message"]
    c.post(f"/missions/{out['mission_id']}/grant", {"approve": True, "capabilities": "required"})
    perms = c.get("/permissions")
    caps = {p["capability"] for p in (perms if isinstance(perms, list) else perms.get("permissions", []))}
    assert {"deployment", "secrets"} <= caps


def test_grant_resubmission_joins_the_retry_chain(plane, tmp_path):
    from tests.test_daemon import git_repo
    s, pl, c = plane
    proj = str(git_repo(tmp_path / "p"))
    out = c.post("/intents", {"text": "deploy to production with the api secrets", "project": proj, "wait": True})
    r = c.post(f"/missions/{out['mission_id']}/grant", {"approve": True, "capabilities": "required"})
    pl.done[r["job_id"]].wait(10)
    new = pl.results[r["job_id"]]["mission_id"]
    ms = {m["mission_id"]: m for m in c.get("/missions?origin=all&limit=500")}
    assert ms[new]["root_mission_id"] == out["mission_id"] and ms[new]["attempt"] == 2


def test_approved_task_without_project_stays_in_the_default_list(plane):
    s, pl, c = plane
    out = c.post("/intents", {"text": "deploy to production with the api secrets", "origin": "dashboard", "wait": True})
    assert out["state"] == "BLOCKED"
    r = c.post(f"/missions/{out['mission_id']}/grant", {"approve": True, "allow_write": True, "capabilities": "required"})
    pl.done[r["job_id"]].wait(10)
    new = pl.results[r["job_id"]]["mission_id"]
    assert new in {m["mission_id"] for m in c.get("/missions")}
