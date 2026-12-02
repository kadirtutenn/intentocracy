from intentocracy import db, titles
from intentocracy.adapters import ExecResult
from intentocracy.daemon import ControlPlane
from tests.helpers import agent


def intent(conn, text, title=None, ago=0):
    iid, t = db.new_id("int"), db.now()
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at, title) VALUES (?,?,?,?,?,?)",
                 (iid, text, text, "low", t[:-8] + f"{ago:02d}.000000Z", title))
    conn.commit()
    return iid


def mission(conn, iid, state="FAILED", parent=None, created="2026-01-01T00:00:00.000000Z"):
    mid = db.new_id("mis")
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, parent_mission_id, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 (mid, iid, state, parent, created, created))
    tid = db.new_id("tsk")
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)",
                 (tid, mid, "debugging", "x", created))
    conn.commit()
    return mid, tid


def run(conn, mid, tid, aid, accepted, wr=None, failure=None, verification=None):
    rid = db.new_id("run")
    conn.execute("""INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, ended_at, status, accepted, failure_type,
                    worker_return, verification_status) VALUES (?,?,?,?,?,?,?,?,?,?,?)""",
                 (rid, mid, tid, aid, db.now(), db.now(), "done", accepted, failure, db.dumps(wr) if wr else None, verification))
    conn.commit()
    return rid


def test_migration_adds_columns(conn):
    cols = {r[1] for r in conn.execute("PRAGMA table_info(intents)")}
    assert {"title", "summary", "title_source"} <= cols


def test_heuristic():
    assert titles.heuristic("Fix the login bug: users get 500 on submit. Check logs.") == ("Fix the login bug", "users get 500 on submit.")
    assert titles.heuristic("Do X. Then Y happens. Z.") == ("Do X", "Then Y happens.")
    t, s = titles.heuristic("word " * 40)
    assert len(t) <= 70 and s is None
    assert titles.heuristic("Satır bir\nikinci satır") == ("Satır bir", "ikinci satır")


class FakeExec:
    def __init__(self, text='{"title": "Fix login bug", "summary": "Users get a 500."}', error=None, tokens=100):
        self.calls, self.text, self.error, self.tokens = [], text, error, tokens

    def __call__(self, ag, prompt, workdir, *, write, timeout_s, **kw):
        self.calls.append((ag["agent_id"], write, timeout_s))
        return ExecResult(0, "", "", 0.1, final_text=self.text, usage={"total_tokens": self.tokens}, error=self.error)


def test_agent_pick_and_titles(conn, settings):
    agent(conn, "claude:default@sonnet")
    agent(conn, "claude:default@haiku")
    agent(conn, "opencode:plan@x", enforces=())          # cannot guarantee read-only: never picked
    a = intent(conn, "fix login")
    ex = FakeExec()
    out = titles.run_batch(conn, settings, execute=ex)
    assert out["agent"] == 1 and ex.calls == [("claude:default@haiku", False, titles.TIMEOUT_S)]
    row = conn.execute("SELECT title, summary, title_source FROM intents WHERE intent_id=?", (a,)).fetchone()
    assert tuple(row) == ("Fix login bug", "Users get a 500.", "agent:claude:default@haiku")
    assert titles.run_batch(conn, settings, execute=ex)["agent"] == 0   # already titled: no second call


def test_caller_title_never_overwritten_and_newest_first(conn, settings):
    agent(conn, "claude:default@haiku")
    keep = intent(conn, "a", title="Mine")
    old, new = intent(conn, "old", ago=1), intent(conn, "new", ago=5)
    ex = FakeExec()
    titles.run_batch(conn, settings, limit=1, execute=ex)
    assert conn.execute("SELECT title FROM intents WHERE intent_id=?", (keep,)).fetchone()[0] == "Mine"
    assert conn.execute("SELECT title IS NOT NULL FROM intents WHERE intent_id=?", (new,)).fetchone()[0] == 1
    assert conn.execute("SELECT title IS NULL FROM intents WHERE intent_id=?", (old,)).fetchone()[0] == 1


def test_failure_and_no_agent_fall_back(conn, settings):
    i = intent(conn, "Do thing: details here.")
    out = titles.run_batch(conn, settings, execute=FakeExec())            # no agent registered
    assert out == {"agent": 0, "heuristic": 1, "skipped": "no healthy read-only agent"}
    assert conn.execute("SELECT title_source FROM intents WHERE intent_id=?", (i,)).fetchone()[0] == "heuristic"
    agent(conn, "claude:default@haiku")
    j = intent(conn, "Other. More.")
    assert titles.run_batch(conn, settings, execute=FakeExec(error="boom"))["heuristic"] == 1
    k = intent(conn, "Third. Bits.")
    assert titles.run_batch(conn, settings, execute=FakeExec(text="no json"))["heuristic"] == 1
    assert conn.execute("SELECT title_source FROM intents WHERE intent_id=?", (k,)).fetchone()[0] == "heuristic"
    ex = FakeExec()
    intent(conn, "Fourth")
    assert titles.run_batch(conn, settings, heuristic_only=True, execute=ex)["heuristic"] == 1 and not ex.calls


def test_hourly_and_daily_caps(conn, settings, monkeypatch):
    agent(conn, "claude:default@haiku")
    monkeypatch.setattr(titles, "MAX_PER_HOUR", 2)
    for n in range(4):
        intent(conn, f"task {n}")
    ex = FakeExec()
    out = titles.run_batch(conn, settings, limit=4, execute=ex)
    assert len(ex.calls) == 2 and out["agent"] == 2 and out["heuristic"] == 2 and "hourly" in out["skipped"]
    monkeypatch.setattr(titles, "MAX_PER_HOUR", 99)
    monkeypatch.setattr(titles, "DAILY_TOKENS", 150)  # 2 calls x 100 tokens already spent
    intent(conn, "more")
    ex2 = FakeExec()
    assert "daily" in titles.run_batch(conn, settings, execute=ex2)["skipped"] and not ex2.calls


def test_loop_skips_when_paused(conn, settings, monkeypatch):
    import threading
    intent(conn, "later")
    plane = ControlPlane(settings, run=lambda *a, **k: None)
    plane.paused.set()
    calls = []
    monkeypatch.setattr(titles, "run_batch", lambda *a, **k: calls.append(1))
    ticks = iter([False, True])
    monkeypatch.setattr(plane.stopping, "wait", lambda d: next(ticks), raising=False)
    t = threading.Thread(target=titles.loop, args=(plane,), daemon=True)
    t.start()
    t.join(2)
    assert not calls


def test_mission_keys_chain_and_outcome(conn, settings):
    plane = ControlPlane(settings, run=lambda *a, **k: None)
    agent(conn, "claude:default@haiku")
    iid = intent(conn, "Fix it", title="Fix it now")
    conn.execute("UPDATE intents SET summary='One line.' WHERE intent_id=?", (iid,))
    m1, t1 = mission(conn, iid, "FAILED", None, "2026-01-01T00:00:01.000000Z")
    m2, t2 = mission(conn, iid, "ARCHIVED", m1, "2026-01-01T00:00:02.000000Z")
    chk = {"checks": {"passed": False, "results": [{"cmd": "pytest -q", "exit_code": 1, "tail": "1 failed", "seconds": 1}]}}
    r1 = run(conn, m1, t1, "claude:default@haiku", 0, {"STATUS": "DONE", "RESULT": "tried"}, "VERIFICATION", "failed")
    conn.execute("INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, evidence, created_at) VALUES (?,?,?,?,?,?)",
                 ("e1", r1, "deterministic", 0, db.dumps(chk), db.now()))
    r2 = run(conn, m2, t2, "claude:default@haiku", 1,
             {"STATUS": "DONE", "RESULT": "x" * 5000, "EVIDENCE": ["a.py:1"], "TESTS": ["pytest ok"], "RISKS": ["r"]},
             None, "passed")
    conn.commit()

    ml = {m["mission_id"]: m for m in plane.missions(conn, origin="all")}
    assert (ml[m1]["attempt"], ml[m2]["attempt"]) == (1, 2) and ml[m2]["root_mission_id"] == m1
    assert ml[m1]["title"] == "Fix it now" and ml[m1]["summary"] == "One line."
    tree = plane.tree(conn)
    tm = {m["mission_id"]: m for p in tree["projects"] for m in p["missions"]}
    assert tm[m2]["attempt"] == 2 and tm[m2]["root_mission_id"] == m1 and tm[m1]["title"] == "Fix it now"

    d1 = plane.mission(conn, m1)
    assert d1["title"] == "Fix it now" and d1["raw_request"] == "Fix it" and d1["attempt"] == 1
    assert [a["mission_id"] for a in d1["attempts"]] == [m1, m2]
    assert d1["attempts"][0] == {"mission_id": m1, "state": "FAILED", "agent_id": "claude:default@haiku",
                                 "failure_type": "VERIFICATION", "accepted": False}
    assert d1["outcome"]["rejection_reason"].startswith("check failed: pytest -q (exit 1)")
    assert d1["outcome"]["verification"] == {"status": "failed", "detail": "failed: pytest -q (exit 1)"}
    assert d1["runs"][0]["rejection_reason"] == d1["outcome"]["rejection_reason"] and d1["runs"][0]["result"] == "tried"

    d2 = plane.mission(conn, m2)
    o = d2["outcome"]
    assert len(o["result"]) == 2048 and o["evidence"] == ["a.py:1"] and o["tests"] == ["pytest ok"] and o["risks"] == ["r"]
    assert o["rejection_reason"] is None and d2["attempt"] == 2 and d2["root_mission_id"] == m1


def test_human_rejection_reason_and_unknowns(conn, settings):
    plane = ControlPlane(settings, run=lambda *a, **k: None)
    agent(conn, "claude:default@haiku")
    m, t = mission(conn, intent(conn, "x"), "FAILED")
    r = run(conn, m, t, "claude:default@haiku", 0)
    conn.execute("INSERT INTO evaluations(eval_id, run_id, evaluator_type, passed, evidence, created_at) VALUES (?,?,?,?,?,?)",
                 ("h1", r, "human", 0, db.dumps({"reason": "wrong approach"}), db.now()))
    conn.commit()
    d = plane.mission(conn, m)
    assert d["outcome"]["rejection_reason"] == "rejected by the Sovereign: wrong approach"
    assert d["outcome"]["result"] is None and d["title"] is None
    m2, _ = mission(conn, intent(conn, "y"))
    assert plane.mission(conn, m2)["outcome"]["verification"] == {"status": None, "detail": None}
