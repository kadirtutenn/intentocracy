"""Verified prior executions change a later, related task: routing, recalled failure/success lessons, workflow cache.

End-to-end through `run_intent` in an isolated state home (fresh DB, fixture repo, scripted executors that behave
differently per model), compared against a control database that has seen nothing. No operator data is touched."""
import json
import subprocess
from pathlib import Path

import pytest

from intentocracy import db, orchestrator
from tests.helpers import agent, git_repo

HAIKU, SONNET = "claude:default@haiku", "claude:default@sonnet"
CHECK = ["python3 -c \"import app; assert app.greet() == 'hello'\""]
T1 = "add a greeting function named greet to app.py that returns hello"
CHECK2 = CHECK + ["test -f app.py"]     # a different contract: no compiled workflow fits, so history must act through routing
T2 = "add a greeting function named greet to the app.py module returning hello"


def seed(c):
    for a in (HAIKU, SONNET):
        agent(c, a)
        c.execute("UPDATE agents SET model=? WHERE agent_id=?", (a.split("@")[1], a))
    c.commit()


def executor(calls):
    """haiku ships a plausible but wrong greet(); sonnet ships the right one."""
    def run(cmd, **kw):
        model = cmd[cmd.index("--model") + 1]
        calls.append(model)
        body = "return 'howdy'" if model == "haiku" else "return 'hello'"
        (Path(kw["cwd"]) / "app.py").write_text(f"def greet():\n    {body}\n")
        res = json.dumps({"STATUS": "DONE", "RESULT": "added greet", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9})
        out = {"type": "result", "is_error": False, "result": res, "num_turns": 1,
               "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 20},
               "permission_denials": []}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")
    return run


LIVE = {"ollaya": None, "embedder": None}   # the live variant swaps in the real local Ollaya + Ollama embedder


def go(conn, settings, proj, text, calls, checks=CHECK, **kw):
    return orchestrator.run_intent(conn, settings, text, proj, run=executor(calls), allow_write=True, verify_cmds=checks,
                                   **LIVE, **kw)


def routing(conn, mission_id):
    r = conn.execute("""SELECT rd.selected_agent_id, rd.rationale, rd.candidates FROM routing_decisions rd
                        JOIN tasks t ON t.task_id=rd.task_id WHERE t.mission_id=?""", (mission_id,)).fetchone()
    return r["selected_agent_id"], r["rationale"], db.loads(r["candidates"])


def lessons(conn, mission_id):
    body = conn.execute("SELECT m.body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?",
                        (mission_id,)).fetchone()[0]
    return [i["text"] for i in db.loads(body)["inputs"] if i["type"] == "lesson"]


@pytest.fixture
def world(conn, settings, tmp_path):
    seed(conn)
    db.set_config(conn, "router.thompson", False, "deterministic first pick for the learning proof")
    proj = git_repo(tmp_path / "proj")
    ctl = db.connect(tmp_path / "control.db")       # a control world that has seen nothing
    seed(ctl)
    db.set_config(ctl, "router.thompson", False, "deterministic first pick for the learning proof")
    yield conn, ctl, settings, proj
    ctl.close()


@pytest.mark.parametrize("live", [False, pytest.param(True, marks=pytest.mark.live)], ids=["hermetic", "live-local"])
def test_prior_verified_runs_change_routing_lessons_and_workflow(world, live, monkeypatch):
    conn, ctl, settings, proj = world
    if live:   # real Ollaya + real Ollama embeddings, still an isolated home: nothing of the operator's is read or written
        from intentocracy.config import load_settings
        from intentocracy.memory import embedder_from
        from intentocracy.ollaya import OllayaClient
        monkeypatch.delenv("INTENTOCRACY_EMBEDDING_BACKEND")
        settings = load_settings()
        assert str(settings.home).startswith(str(proj.parent)) or "pytest" in str(settings.home)
        monkeypatch.setitem(LIVE, "ollaya", OllayaClient(settings.ollaya_url, settings.ollaya_model))
        monkeypatch.setitem(LIVE, "embedder", embedder_from(settings))
        assert LIVE["embedder"] is not None
    calls = []
    first = go(conn, settings, proj, T1, calls)                 # haiku ships a defect, evidence reroutes the retry
    assert first.accepted is True and first.attempts[0]["agent_id"] == HAIKU and first.agent_id == SONNET
    assert first.attempts[0]["failure_type"] == "MODEL"

    # control: the same later task in a world without that history is routed on priors
    control_pick, _, _ = routing(ctl, go(ctl, settings, proj, T2, [], CHECK2, max_attempts=1).mission_id)
    assert control_pick == HAIKU

    # treatment: related task, same project. Routing cites the verified runs, the mandate carries their lessons.
    later = go(conn, settings, proj, T2, calls, CHECK2)
    pick, rationale, cands = routing(conn, later.mission_id)
    cited = {rid for c in cands for rid in c.get("similar_evidence", [])}
    assert pick == SONNET != control_pick and cited, rationale
    assert first.attempts[0]["run_id"] in cited                  # the failed haiku run is named as evidence
    assert any("failed with" in l and HAIKU in l for l in lessons(conn, later.mission_id)), "failure lesson recalled"
    assert later.accepted is True and later.attempt == 1, "no wasted attempt on the agent history already ruled out"

    # a same-shape repeat is served by the workflow compiled from the accepted run
    third = go(conn, settings, proj, T2, calls)
    kinds = [r[0] for r in conn.execute("SELECT kind FROM events WHERE intent_id=?", (third.intent_id,))]
    assert "workflow.hit" in kinds and "workflow cache hit" in routing(conn, third.mission_id)[1]
    if live:
        assert conn.execute("SELECT count(*) FROM ollaya_decisions WHERE cached=0").fetchone()[0] > 0, "Ollaya was really consulted"
        assert conn.execute("SELECT count(*) FROM memory_documents").fetchone()[0] > 0
