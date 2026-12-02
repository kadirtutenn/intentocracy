"""Parallel mission pool (ADR-017): deterministic fake executor, real daemon, real sqlite."""
import json
import subprocess
import threading
import time

import pytest

from intentocracy import db
from intentocracy.config import load_settings
from intentocracy.daemon import Client, ControlPlane, JobCancelled, serve
from tests.helpers import agent, git_repo
from tests.test_daemon import free_port


class Fake:
    """Records per-agent concurrency; optionally blocks each run on a per-model gate or a barrier."""

    def __init__(self, delay=0.0, barrier=None):
        self.delay, self.barrier, self.lock = delay, barrier, threading.Lock()
        self.now, self.peak, self.peak_by, self.cur_by, self.started = 0, 0, {}, {}, []
        self.gates: dict[str, threading.Event] = {}
        self.entered: dict[str, threading.Event] = {}
        self.killed = lambda model: False   # stands in for Runner.kill on a real child process

    def __call__(self, cmd, **kw):
        model = cmd[cmd.index("--model") + 1]
        with self.lock:
            self.now += 1
            self.cur_by[model] = self.cur_by.get(model, 0) + 1
            self.peak = max(self.peak, self.now)
            self.peak_by[model] = max(self.peak_by.get(model, 0), self.cur_by[model])
            self.started.append(model)
            self.entered.setdefault(model, threading.Event()).set()
        try:
            if self.barrier:
                self.barrier.wait(20)
            if model in self.gates:
                assert self.gates[model].wait(30)
            time.sleep(self.delay)
            if self.killed(model):
                raise JobCancelled(model)
        finally:
            with self.lock:
                self.now -= 1
                self.cur_by[model] -= 1
        out = {"type": "result", "is_error": False, "total_cost_usd": 0.01, "num_turns": 1, "permission_denials": [],
               "result": json.dumps({"STATUS": "DONE", "RESULT": "ok", "EVIDENCE": ["app.py:1"], "CONFIDENCE": 0.9}),
               "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 20}}
        return subprocess.CompletedProcess(cmd, 0, json.dumps(out), "")


@pytest.fixture
def mk(tmp_path, monkeypatch, conn):
    made = []

    def make(fake, n_agents):
        monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))
        monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
        s = load_settings()
        for i in range(n_agents):
            agent(conn, f"claude:default@m{i:02d}")
            conn.execute("UPDATE agents SET model=? WHERE agent_id=?", (f"m{i:02d}", f"claude:default@m{i:02d}"))
        conn.commit()
        httpd, pl = serve(s, ControlPlane(s, run=fake), block=False)
        made.append((pl, httpd))
        return pl, Client(s), git_repo(tmp_path / "proj")
    yield make
    for pl, httpd in made:
        pl.stopping.set()
        httpd.shutdown()


def submit(c, proj, i):
    return c.post("/intents", {"text": f"summarize app.py take {i}", "project": str(proj), "verify": ["test -f app.py"]})["job_id"]



def started(fake, n, t=20):
    end = time.monotonic() + t
    while len(fake.started) < n and time.monotonic() < end:
        time.sleep(0.02)
    assert len(fake.started) >= n, fake.started


def finish(pl, jobs, t=60):
    for j in jobs:
        assert pl.done[j].wait(t), j
    return [pl.results[j] for j in jobs]


def test_ten_missions_run_concurrently(mk):
    fake = Fake(delay=0.3, barrier=threading.Barrier(10))   # all ten must be inside the executor at once
    pl, c, proj = mk(fake, 10)
    t0 = time.monotonic()
    jobs = [submit(c, proj, i) for i in range(10)]
    res = finish(pl, jobs)
    assert time.monotonic() - t0 < 10 * 0.3 + 5 and fake.peak == 10
    assert [r["state"] for r in res] == ["ARCHIVED"] * 10          # also: no "database is locked" ERROR results
    assert len({r["agent_id"] for r in res}) == 10 and all(m == 1 for m in fake.peak_by.values())
    h = c.get("/health")
    assert h["max_concurrent"] == 10 and h["active_jobs"] == [] and h["active_job"] is None and h["agent_busy"] == {}


def test_capacity_respected_and_configurable(mk):
    fake = Fake(delay=0.15)
    pl, c, proj = mk(fake, 2)
    res = finish(pl, [submit(c, proj, i) for i in range(6)])
    assert all(r["state"] == "ARCHIVED" for r in res) and max(fake.peak_by.values()) == 1 and fake.peak == 2
    assert c.post("/plane/concurrency", {"agent_capacity": {"claude:default@m00": 2}})["agent_capacity"] == {"claude:default@m00": 2}
    fake.peak_by.clear()
    finish(pl, [submit(c, proj, i) for i in range(20, 26)])
    assert max(fake.peak_by.values()) <= 2 and fake.peak_by.get("m01", 0) <= 1


def test_busy_best_falls_back_to_next_best_with_rationale(mk):
    fake = Fake()
    fake.gates = {"m00": threading.Event(), "m01": threading.Event()}
    pl, c, proj = mk(fake, 2)
    j1 = submit(c, proj, 1)
    started(fake, 1)
    j2 = submit(c, proj, 2)
    started(fake, 2)
    h = c.get("/health")
    assert sorted(h["agent_busy"].values()) == [1, 1] and len(h["active_jobs"]) == 2 and h["active_job"] == h["active_jobs"][0]["job_id"]
    assert {a["agent_id"] for a in h["active_jobs"]} == {"claude:default@m00", "claude:default@m01"}
    for g in fake.gates.values():
        g.set()
    finish(pl, [j1, j2])
    conn = pl.conn()
    rows = conn.execute("SELECT rd.rationale, rd.exploration FROM routing_decisions rd ORDER BY rd.created_at").fetchall()
    fallback = [r for r in rows if " busy -> chose " in r["rationale"]]
    assert len(fallback) == 1 and "(2nd)" in fallback[0]["rationale"] and fallback[0]["exploration"] == 0
    assert fallback[0]["rationale"].startswith(rows[1]["rationale"].split(":")[0])


def test_queued_job_goes_to_the_agent_that_frees_first(mk):
    fake = Fake()
    fake.gates = {"m00": threading.Event(), "m01": threading.Event()}
    pl, c, proj = mk(fake, 2)
    j1, j2 = submit(c, proj, 1), submit(c, proj, 2)
    started(fake, 2)
    agent_of = {j: pl.lanes.held[j] for j in (j1, j2)}
    j3 = submit(c, proj, 3)
    time.sleep(1.0)
    assert pl.results[j3]["state"] == "QUEUED" and j3 in pl.lanes.waiting
    fake.gates["m01"].set()
    first_free = j1 if agent_of[j1].endswith("m01") else j2
    assert pl.done[first_free].wait(20) and pl.done[j3].wait(20)
    assert pl.results[j3]["agent_id"] == "claude:default@m01"
    assert not pl.done[j1 if first_free == j2 else j2].is_set()
    fake.gates["m00"].set()
    finish(pl, [j1, j2])


def test_cancel_one_of_several_and_a_queued_one(mk):
    fake = Fake()
    fake.gates = {"m00": threading.Event(), "m01": threading.Event()}
    pl, c, proj = mk(fake, 2)
    j1, j2 = submit(c, proj, 1), submit(c, proj, 2)
    started(fake, 2)
    j3 = submit(c, proj, 3)
    time.sleep(0.8)
    assert j3 in pl.lanes.waiting
    c.post(f"/jobs/{j3}/cancel")                        # cancelled while waiting for a free agent
    assert pl.done[j3].wait(10) and pl.results[j3]["state"] == "CANCELLED" and not pl.done[j1].is_set()
    fake.killed = lambda m: any(j in pl.runner.cancelled and a.endswith(m) for j, a in list(pl.lanes.held.items()))
    c.post(f"/jobs/{j2}/cancel")                        # one of the running ones
    for g in fake.gates.values():
        g.set()
    r1, r2 = finish(pl, [j1, j2])
    assert r1["state"] == "ARCHIVED" and r2["state"] == "CANCELLED"
    st = {r[0] for r in pl.conn().execute("SELECT state FROM missions WHERE mission_id=?", (pl.job_missions[j3],))} \
        if j3 in pl.job_missions else {"CANCELLED"}
    assert st <= {"CANCELLED"}


def test_max_concurrent_one_is_sequential(mk):
    fake = Fake(delay=0.15)
    pl, c, proj = mk(fake, 3)
    assert c.post("/plane/concurrency", {"max_concurrent": 1})["max_concurrent"] == 1
    for bad in (0, 11, "3", True):
        with pytest.raises(RuntimeError):
            c.post("/plane/concurrency", {"max_concurrent": bad})
    jobs = [submit(c, proj, i) for i in range(3)]
    assert all(r["state"] == "ARCHIVED" for r in finish(pl, jobs)) and fake.peak == 1
    assert c.get("/plane/concurrency")["max_concurrent"] == 1 and c.get("/health")["max_concurrent"] == 1


def test_background_work_holds_the_agent_slot(conn):
    from intentocracy import lanes as lanesmod
    L, got = lanesmod.Lanes(), []
    a = {"agent_id": "claude:default@haiku"}
    with L.holding(conn, a["agent_id"], "replay-1"):
        t = threading.Thread(target=lambda: got.append(L.job("fg").route(conn, [a], lambda busy: {"selected_agent_id": a["agent_id"]})))
        t.start()
        t.join(0.8)
        assert t.is_alive() and not got   # a foreground job waits while a replay holds the only slot
    t.join(2)
    assert got and L.counts() == {a["agent_id"]: 1}


def test_waiting_for_a_slot_releases_the_write_lock(conn):
    """A job that wrote rows and then waits for a busy agent must not hold sqlite's write lock meanwhile (live:
    a decomposition planner waited on its lane with the plan task uncommitted; another job died 'database is locked')."""
    import sqlite3
    from intentocracy import lanes as lanesmod
    L, a = lanesmod.Lanes(), {"agent_id": "claude:default@opus"}
    path = conn.execute("PRAGMA database_list").fetchone()[2]
    with L.holding(conn, a["agent_id"], "planner-1"):
        w = sqlite3.connect(path, check_same_thread=False)
        w.execute("INSERT INTO events(event_id, ts, kind, payload) VALUES ('evt_wait', 'x', 'test', '{}')")
        t = threading.Thread(target=lambda: L.job("planner-2").route(w, [a], lambda busy: {"selected_agent_id": a["agent_id"]}),
                             daemon=True)
        t.start()
        t.join(0.5)
        assert t.is_alive()   # still waiting for the slot
        other = sqlite3.connect(path, timeout=0.5)
        other.execute("INSERT INTO events(event_id, ts, kind, payload) VALUES ('evt_other', 'x', 'test', '{}')")
        other.commit()
    t.join(2)


def test_runtime_capacity_caps_a_free_provider(conn):
    """Free providers rate-limit bursts: at most `plane.runtime_capacity[runtime]` jobs per runtime, others go elsewhere."""
    from intentocracy import lanes as lanesmod
    db.set_config(conn, "plane.runtime_capacity", {"opencode": 1}, reason="t")
    L = lanesmod.Lanes()
    a, b, c = ({"agent_id": x} for x in ("opencode:build@a", "opencode:build@b", "claude:default@haiku"))
    pick = lambda busy, cands: {"selected_agent_id": next(x["agent_id"] for x in cands if x["agent_id"] not in busy)}
    L.job("j1").route(conn, [a], lambda busy: pick(busy, [a]))
    assert L.job("j2").route(conn, [b, c], lambda busy: pick(busy, [b, c]))["selected_agent_id"] == c["agent_id"]
    got = []
    t = threading.Thread(target=lambda: got.append(L.job("j3").route(conn, [b], lambda busy: pick(busy, [b]))), daemon=True)
    t.start()
    t.join(0.6)
    assert t.is_alive() and not got   # opencode is at its runtime cap although agent b itself is free
    L.release("j1")
    t.join(2)
    assert got and got[0]["selected_agent_id"] == b["agent_id"]
