import pytest

from tests.test_daemon import plane  # noqa: F401
from intentocracy import manager


def test_register_project_is_idempotent(plane, tmp_path):
    from tests.test_daemon import git_repo
    s, pl, c = plane
    proj = git_repo(tmp_path / "proj")
    a = c.post("/projects", {"path": str(proj)})
    b = c.post("/projects", {"path": str(proj)})
    assert a["project_id"] and a["project_id"] == b["project_id"]
    assert a["name"] == "proj"
    assert any(p["project_id"] == a["project_id"] for p in c.get("/projects?origin=all")["projects"])


def test_register_project_needs_existing_path(plane, tmp_path):
    s, pl, c = plane
    with pytest.raises(Exception):
        c.post("/projects", {"path": str(tmp_path / "nope")})
    with pytest.raises(Exception):
        c.post("/projects", {})


def test_multi_part():
    assert manager.multi_part("1) a\n2) b\n3) c")
    assert manager.multi_part("(1) a (2) b (3) c")
    assert manager.multi_part("x" * 1000)
    assert manager.multi_part("Fix the typo in README.") is None


def test_delete_project_removes_db_rows_not_folder(plane, tmp_path):
    from tests.test_daemon import git_repo
    s, pl, c = plane
    proj = git_repo(tmp_path / "gone")
    pid = c.post("/projects", {"path": str(proj)})["project_id"]
    assert c.post(f"/projects/{pid}/delete", {})["deleted"] == pid
    assert proj.exists()
    assert not any(p["project_id"] == pid for p in c.get("/projects?origin=all")["projects"])
    with pytest.raises(Exception):
        c.post(f"/projects/{pid}/delete", {})
