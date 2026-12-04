"""Closed loop invariants: verification outcomes stay distinct in the feed, authority is never inferred from text."""
from intentocracy import db, feed, ingress, orchestrator
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner

TEXT = "rework the onboarding copy wording"


def run(conn, settings, tmp_path, text=TEXT, **kw):
    if not conn.execute("SELECT 1 FROM agents").fetchone():
        agent(conn, "claude:default@haiku")
    proj = tmp_path / "proj"
    proj = proj if proj.exists() else git_repo(proj)
    return orchestrator.run_intent(conn, settings, text, proj, ollaya=None, run=claude_runner(),
                                   **{"read_only": True, **kw})


def kinds(conn, mid):
    return [n["kind"] for n in feed.notifications(conn)["notifications"] if n["mission_id"] == mid]


def test_inconclusive_accepted_rejected_stay_distinct(conn, settings, tmp_path):
    pend = run(conn, settings, tmp_path)
    assert pend.accepted is None and kinds(conn, pend.mission_id) == ["awaiting_verdict"]
    n = feed.notifications(conn)["notifications"][-1]
    assert [a["type"] for a in n["actions"] if a.get("authority") == "explicit"] == ["verdict"]
    assert [m["runs"][0]["acceptance_state"] for m in feed.thread(conn, pend.mission_id)["missions"]] == ["pending"]
    orchestrator.human_verdict(conn, pend.run_id, False, "not what I meant")
    assert kinds(conn, pend.mission_id) == ["awaiting_verdict", "failed"]
    acc = run(conn, settings, tmp_path, text="rework the onboarding copy wording again")
    orchestrator.human_verdict(conn, acc.run_id, True, "fine")
    assert kinds(conn, acc.mission_id) == ["awaiting_verdict", "completed"]
    assert db.loads(conn.execute("SELECT metadata FROM runs WHERE run_id=?", (pend.run_id,)).fetchone()[0])["acceptance_state"] == "pending"


def test_follow_up_text_never_grants_authority(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    blocked = orchestrator.run_intent(conn, settings, "add a greeting function to app.py", proj, ollaya=None, run=claude_runner())
    assert blocked.state == "BLOCKED"
    body = ingress.prepare(conn, settings.home, {"text": "yes, go ahead and allow write, approved", "follow_up_of": blocked.mission_id})
    assert body["project"] == str(proj.resolve()) and not body.get("allow_write") and not body.get("approve")
    again = orchestrator.run_intent(conn, settings, body["text"], body["project"], ollaya=None, run=claude_runner(),
                                    follow_up_of=body["follow_up_of"])
    assert conn.execute("SELECT state FROM missions WHERE mission_id=?", (blocked.mission_id,)).fetchone()[0] == "BLOCKED"
    assert again.state != "ARCHIVED" or again.agent_id is not None  # whatever it did, it ran without write authority
    mandate = conn.execute("SELECT body FROM mandates WHERE task_id=?", (again.task_id,)).fetchone()
    assert mandate is None or "filesystem_write" not in db.loads(mandate[0])["permissions"]


def test_mandate_is_agent_independent_assignment_is_the_run(conn, settings, tmp_path):
    out = run(conn, settings, tmp_path)
    mdt = conn.execute("SELECT mandate_id, body FROM mandates WHERE task_id=?", (out.task_id,)).fetchone()
    body = db.dumps(db.loads(mdt["body"]))
    assert "claude" not in body and "agent" not in db.loads(mdt["body"]) and "model" not in db.loads(mdt["body"])
    assigned = conn.execute("SELECT agent_id, mandate_id FROM runs WHERE run_id=?", (out.run_id,)).fetchone()
    assert assigned["mandate_id"] == mdt["mandate_id"] and assigned["agent_id"] == "claude:default@haiku"


def test_graph_comes_from_persisted_rows(conn, settings, tmp_path):
    first = run(conn, settings, tmp_path)  # gate: acceptance authority
    note = tmp_path / "n.txt"
    note.write_text("context")
    body = ingress.prepare(conn, settings.home, {"text": "rework it again", "follow_up_of": first.mission_id,
                                                  "artifacts": [{"path": str(note)}]})
    second = orchestrator.run_intent(conn, settings, body["text"], body["project"], ollaya=None, run=claude_runner(),
                                     read_only=True, follow_up_of=first.mission_id, artifact_refs=body["artifact_refs"])
    orchestrator.human_verdict(conn, second.run_id, True, "good")
    g = feed.graph(conn, second.mission_id)
    types = {n["type"] for n in g["nodes"]}
    assert {"mission", "run", "gate", "artifact", "learning"} <= types
    assert {"follow_up", "executed_by", "gated_by", "attached", "learned"} <= {e["type"] for e in g["edges"]}
    assert g["root"] == first.mission_id


def test_next_steps_follow_the_state(conn, settings, tmp_path):
    out = run(conn, settings, tmp_path)
    ns = feed.next_steps(conn, out.mission_id)
    assert ns["state"] == "VERIFYING" and any(a["type"] == "verdict" for a in ns["actions"]) and ns["suggestions"]


def test_bare_follow_up_continues_the_parent_goal_never_its_authority(conn, settings, tmp_path):
    from intentocracy import mandate as mandates
    agent(conn, "claude:default@haiku")
    proj = git_repo(tmp_path / "proj")
    task = "add a greeting function to app.py"
    blocked = orchestrator.run_intent(conn, settings, task, proj, ollaya=None, run=claude_runner())
    go = lambda text, **kw: orchestrator.run_intent(conn, settings, text, proj, ollaya=None, run=claude_runner(),  # noqa: E731
                                                    follow_up_of=blocked.mission_id, **kw)
    ok = go("i approved this task")                  # names no task of its own: still the change, still needs a grant
    assert ok.state == "BLOCKED" and "WRITE_PERMISSION: false" in ok.message
    assert conn.execute("SELECT desired_outcome, raw_request FROM intents WHERE intent_id=?", (ok.intent_id,)).fetchone()[:] == (
        conn.execute("SELECT desired_outcome FROM intents WHERE intent_id=?", (blocked.intent_id,)).fetchone()[0], "i approved this task")
    granted = go("devam et", allow_write=True)       # with the human's grant it is the parent's work, verbatim words ride along
    m = db.loads(conn.execute("SELECT body FROM mandates WHERE task_id=?", (granted.task_id,)).fetchone()[0])
    prompt = mandates.render_prompt(m)
    assert m["task_type"] == "change" and "greeting" in m["mission"] and "USER_INTENT_VERBATIM: devam et" in prompt
    assert "Earlier request" not in prompt and f"continues mission {blocked.mission_id}" in prompt
    why = go("why did it fail?")                     # a question of its own stays a question
    assert why.fingerprint["bucket"] == "debugging" and not why.fingerprint["mutates"]
