import pytest

from intentocracy import manager


def test_missing_files_rejected():
    plan = manager.parse_plan({"TASKS": [
        {"key": "t1", "description": "d", "instructions": "i", "files": [], "check": "pytest -q tests/test_x.py"},
        {"key": "t2", "description": "e", "instructions": "j", "files": ["b.py"], "check": "pytest -q tests/test_y.py"},
    ]})
    errs = manager.validate(plan)
    assert errs
    assert any("missing files" in e for e in errs)


def test_missing_instructions_rejected():
    plan = manager.parse_plan({"TASKS": [
        {"key": "t1", "description": "d", "files": ["a.py"], "check": "pytest -q tests/test_x.py"},
        {"key": "t2", "description": "e", "files": ["b.py"], "check": "pytest -q tests/test_y.py"},
    ]})
    errs = manager.validate(plan)
    assert errs
    assert any("missing instructions" in e for e in errs)


def test_complete_plan_passes():
    plan = manager.parse_plan({"TASKS": [
        {"key": "t1", "description": "d", "instructions": "i", "files": ["a.py"], "size": "S", "check": "pytest -q tests/test_x.py"},
        {"key": "t2", "description": "e", "instructions": "j", "files": ["b.py"], "size": "S", "check": "pytest -q tests/test_y.py"},
    ]})
    assert manager.validate(plan) == []


def test_scoped_text_includes_instructions():
    t = {"description": "x", "instructions": "do y", "files": ["a.py"]}
    assert "do y" in manager.scoped_text(t)
    assert "ONLY these files: a.py" in manager.scoped_text(t)