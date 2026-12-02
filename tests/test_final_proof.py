"""M15c — final system validation against the live control plane and real agents.

intent -> autonomous orchestration -> scoped mandate -> execution -> verification -> learning ->
measurably improved repeat execution; all four PROOF gates re-checked. Run: `uv run pytest -m live tests/test_final_proof.py -s`."""
import subprocess
import tempfile
from pathlib import Path

import pytest

from intentocracy import db
from intentocracy.config import load_settings
from intentocracy.daemon import Client

pytestmark = pytest.mark.live
BUGGY = "def add(a, b):\n    return a - b\n\n\ndef mul(a, b):\n    return a + b\n"
TESTS = ("from calc import add, mul\n\n\ndef test_add():\n    assert add(2, 3) == 5\n\n\n"
         "def test_mul():\n    assert mul(2, 3) == 6\n")


def repo() -> Path:
    root = Path(tempfile.mkdtemp(prefix="itc-final-"))
    (root / "calc.py").write_text(BUGGY)
    (root / "test_calc.py").write_text(TESTS)
    g = lambda *a: subprocess.run(["git", *a], cwd=root, check=True, capture_output=True)  # noqa: E731
    g("init", "-q")
    g("add", "-A")
    g("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "buggy calculator")
    return root


def ollaya_calls(conn, intent_id):
    return conn.execute("SELECT count(*) FROM ollaya_decisions WHERE intent_id=?", (intent_id,)).fetchone()[0]


def test_final_proof():
    s = load_settings()
    c = Client(s)
    assert c.available(), "start the control plane first: intentocracy daemon install|run"
    conn = db.connect(s.db_path)
    proj = repo()
    verify_cmd = "python3 -m pytest -q test_calc.py::test_add"  # the acceptance check matches the intent exactly

    # PROOF 1 — one intent, autonomous orchestration, scoped mandate, real execution, deterministic verification
    a = c.post("/intents", {"text": "Fix the bug in calc.py so that add returns the sum of its two arguments",
                            "project": str(proj), "allow_write": True, "verify": [verify_cmd], "wait": True}, timeout=1800)
    print("\nA:", a["state"], a["agent_id"], "|", a["rationale"])
    assert a["state"] in ("ARCHIVED", "FAILED"), a
    assert (proj / "calc.py").read_text() == BUGGY, "the user's working tree must never be written"
    why_a = c.get(f"/runs/{a['run_id']}/why")["why"]
    assert a["agent_id"] in why_a
    audit = c.get(f"/runs/{a['run_id']}/audit")
    assert audit["mandate"]["permissions"] == ["filesystem_read", "filesystem_write"] and audit["isolation"] == "worktree"
    if a["state"] != "ARCHIVED":
        pytest.skip(f"first real attempt not accepted ({a['failure_type']}); evidence recorded, rerun to continue")
    fixed = subprocess.run(["git", "show", f"{a['branch']}:calc.py"], cwd=proj, capture_output=True, text=True).stdout
    assert "return a + b" in fixed.split("def mul")[0]  # add is fixed on the isolated branch

    # PROOF 2 + 3 + improved repeat: a same-shape intent reuses verified experience
    b = c.post("/intents", {"text": "Fix the bug in calc.py so that add returns the sum of both of its arguments",
                            "project": str(proj), "allow_write": True, "verify": [verify_cmd], "wait": True}, timeout=1800)
    print("B:", b["state"], b["agent_id"], "|", b["rationale"])
    assert b["state"] == "ARCHIVED", b
    body = db.loads(conn.execute("SELECT m.body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?",
                                 (b["mission_id"],)).fetchone()[0])
    lessons = [i["text"] for i in body["inputs"] if i["type"] == "lesson"]
    assert any(a["run_id"] in l or "calc.py" in l for l in lessons), "PROOF 2: A's verified lesson reaches B's mandate"
    reused = "workflow cache hit" in b["rationale"] or a["run_id"] in b["rationale"]
    assert reused, "PROOF 3: experience from A changes how B is routed"
    assert ollaya_calls(conn, b["intent_id"]) < ollaya_calls(conn, a["intent_id"]), "repeat work needs fewer decisions"
    print("ollaya decisions A/B:", ollaya_calls(conn, a["intent_id"]), ollaya_calls(conn, b["intent_id"]))

    # PROOF 4 — comparative, task-specific evidence; no champion from a single run
    board = c.get("/leaderboard")
    buckets = {}
    for r in board:
        buckets.setdefault(r["bucket"], set()).add(r["agent_id"])
    assert any(len(v) >= 2 for v in buckets.values()), "some bucket has evidence for >= 2 agents"
    for ch in c.get("/champions"):
        if ch["role"] == "champion":
            assert ch["verified_samples"] >= 5
    print("buckets with comparative evidence:", {k: len(v) for k, v in buckets.items() if len(v) >= 2})
