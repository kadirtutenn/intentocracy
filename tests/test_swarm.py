import json
import subprocess

import pytest

from intentocracy import db, orchestrator, swarm
from intentocracy.ollaya import OllayaClient
from tests.helpers import agent, git_repo, verified_run
from tests.test_improve import _routed_run


def branch_runner(results: dict, tokens=1000):
    """Reply per runtime: results maps adapter name -> (status, hypothesis, evidence)."""
    def run(cmd, **kw):
        if cmd[0] == "sandbox-exec":  # OS-sandboxed runtimes arrive wrapped
            cmd = cmd[3:]
        status, hyp, ev = results.get(cmd[0], ("DONE", f"{cmd[0]} idea", ["app.py:1"]))
        wr = {"STATUS": status, "RESULT": f"{cmd[0]} result", "HYPOTHESIS": hyp, "EVIDENCE": ev, "RISKS": [f"{cmd[0]} risk"]}
        if cmd[0] == "claude":
            out = {"result": json.dumps(wr), "usage": {"input_tokens": tokens, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0}}
        elif cmd[0] == "agy":
            out = {"status": "SUCCESS", "response": json.dumps(wr),
                   "usage": {"input_tokens": tokens, "output_tokens": 0, "cache_read_tokens": 0, "total_tokens": tokens}}
        else:
            return subprocess.CompletedProcess(cmd, 1, "", "unsupported in test")
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")
    return run


def gate(verdicts: dict):
    def t(url, body, timeout):
        qs = body["questions"]
        if "branch" in qs:
            own = body["state"].split("Branch hypothesis:")[1].split("\n")[0]
            who = next((k for k in verdicts if k in own), None)
            return {"answers": {"branch": {"type": "choice", "choice": verdicts.get(who, "promising"), "confidence": 0.8}}}
        if "spawn" in qs:
            return {"answers": {"spawn": {"type": "noul", "noul": 0.95}}}
        return {"answers": {}}
    return OllayaClient("http://x", "laya", transport=t)


def make_ready(conn):
    agent(conn, "claude:default@haiku")
    agent(conn, "agy:default@default")
    for i in range(12):
        _routed_run(conn, "claude:default@haiku", exploration=False, accepted=True)
    for _ in range(3):
        verified_run(conn, "agy:default@default", "research", True)


def test_swarm_disabled_before_reliable_routing(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku"), agent(conn, "agy:default@default")
    out = orchestrator.run_intent(conn, settings, "find a novel approach to the cache design", git_repo(tmp_path / "p"),
                                  read_only=True, frontier=True, run=branch_runner({}))
    assert any("swarm not used" in d for d in out.degraded) and out.agent_id  # fell back to one executor


def test_swarm_requires_frontier_gate(conn, settings, tmp_path):
    make_ready(conn)
    out = orchestrator.run_intent(conn, settings, "summarize app.py", git_repo(tmp_path / "p"), run=branch_runner({}))
    assert "swarm" not in (out.rationale or "") and out.state == "ARCHIVED"


def test_swarm_prunes_and_synthesizes(conn, settings, tmp_path):
    make_ready(conn)
    run = branch_runner({"claude": ("DONE", "claude idea: use LRU", ["cache.py:10"]),
                         "agy": ("DONE", "agy idea: rewrite everything", [])})
    out = orchestrator.run_intent(conn, settings, "find a novel approach to the cache design", git_repo(tmp_path / "p"),
                                  read_only=True, frontier=True, run=run,
                                  ollaya=gate({"agy idea": "dead_end", "claude idea": "promising"}))
    assert out.state == "VERIFYING" and out.accepted is None  # frontier work awaits the Sovereign
    assert "progressive swarm" in out.rationale
    art = conn.execute("SELECT path FROM artifacts ORDER BY created_at DESC LIMIT 1").fetchone()[0]
    packet = json.loads(open(art).read())
    assert [r["verdict"] for r in packet["rejected_paths"]] == ["dead_end"]
    assert packet["agents_used"] == 3  # two seeds + one expansion of the promising branch
    assert packet["useful_findings"] and packet["open_questions"]
    tasks = conn.execute("SELECT count(*), count(parent_task_id) FROM tasks WHERE mission_id=?", (out.mission_id,)).fetchone()
    assert tuple(tasks) == (4, 3)  # root + 2 seeds (children of root) + expansion (child of best seed)


def test_swarm_budget_bounded(conn, settings, tmp_path):
    make_ready(conn)
    db.set_config(conn, "swarm.max_tokens", 1500, reason="test")
    out = orchestrator.run_intent(conn, settings, "find a novel approach to the cache design", git_repo(tmp_path / "p"),
                                  read_only=True, frontier=True, run=branch_runner({}, tokens=1000), ollaya=gate({}))
    art = conn.execute("SELECT path FROM artifacts ORDER BY created_at DESC LIMIT 1").fetchone()[0]
    packet = json.loads(open(art).read())
    assert packet["agents_used"] == 2 and packet["tokens_spent"] == 2000  # stops expanding once the budget is spent
    assert packet["agents_used"] <= swarm.MAX_AGENTS


def test_unknown_usage_is_not_free(conn, settings, tmp_path):
    make_ready(conn)
    db.set_config(conn, "swarm.max_tokens", 150_000, reason="test")
    def no_usage(cmd, **kw):
        if cmd[0] == "sandbox-exec":
            cmd = cmd[3:]
        wr = {"STATUS": "DONE", "RESULT": "r", "HYPOTHESIS": "h", "EVIDENCE": ["x:1"]}
        body = {"result": json.dumps(wr)} if cmd[0] == "claude" else {"status": "SUCCESS", "response": json.dumps(wr)}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(body), "")
    orchestrator.run_intent(conn, settings, "find a novel approach to the cache design", git_repo(tmp_path / "p"),
                            read_only=True, frontier=True, run=no_usage, ollaya=gate({}))
    packet = json.loads(open(conn.execute("SELECT path FROM artifacts ORDER BY created_at DESC LIMIT 1").fetchone()[0]).read())
    assert packet["agents_used"] == 2  # two unknown-usage seeds already exhaust the budget: no expansion
