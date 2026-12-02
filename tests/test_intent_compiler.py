"""Intent compiler: task type is what was asked, permission is what is allowed; no guessed project; ids at intake."""
import pytest

from intentocracy import db, ingress, intent, memory, orchestrator
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner


@pytest.mark.parametrize("raw,goal", [
    ("  Please   fix the login bug  ", "fix the login bug"),
    ("can you explain the router?", "explain the router"),
    ("Merhaba, lütfen README'yi özetle, teşekkürler", "README'yi özetle"),
    ("fix", "fix"),
])
def test_normalize_goal(raw, goal):
    assert intent.normalize_goal(raw) == goal


def _run(conn, settings, text, project, **kw):
    calls = []
    out = orchestrator.run_intent(conn, settings, text, project, ollaya=None, run=claude_runner(calls=calls), **kw)
    return out, " ".join(map(str, [c for cmd in calls for c in cmd]))


def _compiled(conn, mid):
    row = conn.execute("SELECT payload FROM events WHERE kind='intent.compiled' AND mission_id=?", (mid,)).fetchone()
    return db.loads(row[0])


def test_change_without_write_permission_is_blocked_not_a_question(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    out, sent = _run(conn, settings, "Authentication sistemindeki bug'ı düzelt.", git_repo(tmp_path / "p"))
    c = _compiled(conn, out.mission_id)
    assert out.state == "BLOCKED" and not sent
    assert (c["task_type"], c["requires_write"], c["write_permission"], c["decision"]) == ("change", True, False, "BLOCKED")
    assert "REQUESTED_TASK_TYPE: change" in out.message and "WRITE_PERMISSION: false" in out.message


def test_question_stays_question_even_with_write_permission(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    out, sent = _run(conn, settings, "Router nasıl çalışıyor?", git_repo(tmp_path / "p"), allow_write=True)
    assert _compiled(conn, out.mission_id)["task_type"] == "question" and "TASK_TYPE: question" in sent


def test_projectless_question_has_no_project_and_no_file_refs(conn, settings):
    agent(conn, "claude:default@haiku")
    out, sent = _run(conn, settings, "please explain what an API is", None, allow_write=True)
    assert conn.execute("SELECT project_id FROM missions WHERE mission_id=?", (out.mission_id,)).fetchone()[0] is None
    assert "PROJECT: none" in sent and "cite no files" in sent and "MISSION: explain what an API is" in sent
    assert _compiled(conn, out.mission_id)["write_permission"] is False


def test_projectless_change_is_blocked(conn, settings):
    agent(conn, "claude:default@haiku")
    out, sent = _run(conn, settings, "fix the login bug", None, allow_write=True)
    assert out.state == "BLOCKED" and not sent and "PROJECT: none" in out.message


def test_ingress_never_guesses_a_project_and_allocates_ids(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    _run(conn, settings, "explain app.py", git_repo(tmp_path / "recent"), read_only=True)   # a most-recent project exists
    body = ingress.prepare(conn, settings.home, {"text": "what is an API?", "origin": "dashboard"})
    assert body["project"] is None and body["project_how"] == "unresolved"
    assert body["intent_id"].startswith("int_") and body["mission_id"].startswith("mis_")
    named = ingress.prepare(conn, settings.home, {"text": "explain recent app", "origin": "dashboard"})
    assert named["project"].endswith("/recent") and named["project_how"] == "named"


def test_preallocated_ids_name_the_persisted_rows(conn, settings, tmp_path):
    agent(conn, "claude:default@haiku")
    body = ingress.prepare(conn, settings.home, {"text": "explain app.py", "project": str(git_repo(tmp_path / "p"))})
    out, _ = _run(conn, settings, body["text"], body["project"], read_only=True,
                  intent_id=body["intent_id"], mission_id=body["mission_id"])
    assert (out.intent_id, out.mission_id) == (body["intent_id"], body["mission_id"])
    assert conn.execute("SELECT intent_id FROM missions WHERE mission_id=?", (body["mission_id"],)).fetchone()[0] == body["intent_id"]


def test_lessons_need_more_than_one_shared_word(conn):
    memory.add_memory(conn, "lesson", "a", "Stripe webhook retries need idempotency keys for the router", confidence=0.9)
    memory.add_memory(conn, "lesson", "b", "Router layers: cheap model first, escalate on failed verification", confidence=0.9)
    got = memory.lessons_for(conn, "explain how the router escalates after failed verification")
    assert len(got) == 1 and got[0].startswith("Router layers")


def test_accepted_mission_is_a_row_before_it_runs(conn, settings, tmp_path):
    from intentocracy.daemon import recover
    body = ingress.prepare(conn, settings.home, {"text": "explain app.py", "project": str(git_repo(tmp_path / "p"))})
    q = "SELECT state FROM missions WHERE mission_id=?"
    assert conn.execute(q, (body["mission_id"],)).fetchone()[0] == "NEW"        # queryable while still queued
    assert recover(conn, settings) == [body["mission_id"]]                       # lost queue -> FAILED, not a ghost
    assert conn.execute(q, (body["mission_id"],)).fetchone()[0] == "FAILED"


def test_unclassified_intent_is_pending_not_low(conn, settings, tmp_path):
    body = ingress.prepare(conn, settings.home, {"text": "explain app.py", "project": str(git_repo(tmp_path / "p"))})
    q = "SELECT classification_status FROM intents WHERE intent_id=?"
    assert conn.execute(q, (body["intent_id"],)).fetchone()[0] == "pending"
    from intentocracy import feed
    assert all(i["risk"] is None for i in feed.thread(conn, body["mission_id"])["missions"])   # readers see NULL, never 'low'
    agent(conn, "claude:default@haiku")
    _run(conn, settings, body["text"], body["project"], read_only=True,
         intent_id=body["intent_id"], mission_id=body["mission_id"])
    assert conn.execute(q, (body["intent_id"],)).fetchone()[0] == "classified"


def test_acceptance_is_atomic(conn, settings, monkeypatch):
    def boom(*a, **k):
        raise RuntimeError("disk full")
    monkeypatch.setattr(ingress.db, "record_event", boom)
    with pytest.raises(RuntimeError):
        ingress.accept(conn, {"text": "x", "intent_id": "int_a", "mission_id": "mis_a", "origin": "api"})
    conn.rollback()
    assert conn.execute("SELECT count(*) FROM intents WHERE intent_id='int_a'").fetchone()[0] == 0
    assert conn.execute("SELECT count(*) FROM missions WHERE mission_id='mis_a'").fetchone()[0] == 0


def test_resend_with_idempotency_key_returns_first_mission(conn, settings):
    a = ingress.prepare(conn, settings.home, {"text": "what is an API?", "idempotency_key": "k1"})
    b = ingress.prepare(conn, settings.home, {"text": "what is an API?", "idempotency_key": "k1"})
    assert b["duplicate"] and b["mission_id"] == a["mission_id"] and not a.get("duplicate")
    assert conn.execute("SELECT count(*) FROM missions").fetchone()[0] == 1
