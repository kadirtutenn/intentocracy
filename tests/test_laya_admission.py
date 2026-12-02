import threading
import time
import pytest

from intentocracy import db, plane
from intentocracy.ollaya import OllayaUnavailable
from tests.helpers import noul_ans

P = plane.Preset("t-admission", "1", {"a": plane.noul("ok?", "y", "n")})


class ConcurrentFakeOllaya:
    model = "concurrent-fake"

    def __init__(self, handler=None, latency=5):
        self.handler = handler
        self.calls = []
        self.latency = latency
        self._lock = threading.Lock()

    def runtime(self):
        return {"server": "1.0", "models": {"concurrent-fake": "hash"}}

    def decide_full(self, state, questions):
        with self._lock:
            self.calls.append((state, questions))
        if self.handler:
            return self.handler(state, questions)
        return {"a": noul_ans(0.9)}, self.latency, {"state_truncated": False, "input_tokens": 10}

    def decide(self, state, questions):
        raw, lat, _ = self.decide_full(state, questions)
        return raw, lat


def test_critical_overtakes_queued_background(conn):
    slot_occupied = threading.Event()
    unblock_live = threading.Event()
    admitted_order = []
    order_lock = threading.Lock()

    def handler(state, questions):
        if state == "occupier":
            slot_occupied.set()
            unblock_live.wait(timeout=5.0)
            return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}
        with order_lock:
            admitted_order.append(state)
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    client = ConcurrentFakeOllaya(handler=handler)
    pl = plane.DecisionPlane(conn, client, max_inflight=1, max_queue=4, cache=False)

    t_occ = threading.Thread(target=lambda: pl.ask(P, "occupier", subsystem="t", priority="critical"), daemon=True)
    t_occ.start()
    assert slot_occupied.wait(timeout=5.0)

    # 1. Enqueue background request first
    bg_started = threading.Event()
    def run_bg():
        bg_started.set()
        pl.ask(P, "bg_req", subsystem="t", priority="background")
    t_bg = threading.Thread(target=run_bg, daemon=True)
    t_bg.start()
    assert bg_started.wait(timeout=5.0)
    for _ in range(50):
        with pl._gate.lock:
            if len(pl._gate.background) == 1:
                break
        time.sleep(0.01)

    # 2. Enqueue critical request second
    crit_started = threading.Event()
    def run_crit():
        crit_started.set()
        pl.ask(P, "crit_req", subsystem="t", priority="critical")
    t_crit = threading.Thread(target=run_crit, daemon=True)
    t_crit.start()
    assert crit_started.wait(timeout=5.0)
    for _ in range(50):
        with pl._gate.lock:
            if len(pl._gate.critical) == 1:
                break
        time.sleep(0.01)

    with pl._gate.lock:
        assert len(pl._gate.background) == 1
        assert len(pl._gate.critical) == 1

    # 3. Free the in-flight slot
    unblock_live.set()
    t_occ.join(timeout=2.0)
    t_crit.join(timeout=2.0)
    t_bg.join(timeout=2.0)

    # Critical request must have been admitted before background request
    assert admitted_order == ["crit_req", "bg_req"]


def test_slow_request_blocks_only_its_caller(conn):
    slow_started = threading.Event()
    unblock_slow = threading.Event()

    def handler(state, questions):
        if state == "slow":
            slow_started.set()
            unblock_slow.wait(timeout=5.0)
            return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    client = ConcurrentFakeOllaya(handler=handler)
    pl = plane.DecisionPlane(conn, client, max_inflight=2, max_queue=4, cache=False)

    slow_done = threading.Event()
    def run_slow():
        pl.ask(P, "slow", subsystem="t")
        slow_done.set()

    t_slow = threading.Thread(target=run_slow, daemon=True)
    t_slow.start()
    assert slow_started.wait(timeout=5.0)

    # Fast request on the second slot executes immediately while slow request is still running
    d_fast = pl.ask(P, "fast", subsystem="t")
    assert d_fast["a"].value is True
    assert not slow_done.is_set()

    unblock_slow.set()
    t_slow.join(timeout=2.0)
    assert slow_done.is_set()


def test_queue_bound_refuses_background(conn):
    slot_occupied = threading.Event()
    unblock_all = threading.Event()

    def handler(state, questions):
        slot_occupied.set()
        unblock_all.wait(timeout=5.0)
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    client = ConcurrentFakeOllaya(handler=handler)
    pl = plane.DecisionPlane(conn, client, max_inflight=1, max_queue=2, cache=False)

    t_occ = threading.Thread(target=lambda: pl.ask(P, "occ", subsystem="t"), daemon=True)
    t_occ.start()
    assert slot_occupied.wait(timeout=5.0)

    # Fill queue to max_queue (2 background requests)
    threads = []
    for i in range(2):
        t = threading.Thread(target=lambda idx=i: pl.ask(P, f"bg_{idx}", subsystem="t", priority="background"), daemon=True)
        t.start()
        threads.append(t)

    for _ in range(50):
        with pl._gate.lock:
            if len(pl._gate.background) == 2:
                break
        time.sleep(0.01)

    # 3rd background request is refused with Backpressure
    with pytest.raises(plane.Backpressure) as exc_info:
        pl.ask(P, "bg_overflow", subsystem="t", priority="background")
    assert isinstance(exc_info.value, OllayaUnavailable)
    assert exc_info.value.recorded is True

    # try_ask returns None fail-safe path
    assert pl.try_ask(P, "bg_overflow2", subsystem="t", priority="background") is None

    # plane.backpressure event recorded
    ev = conn.execute("SELECT count(*) FROM events WHERE kind='plane.backpressure'").fetchone()[0]
    assert ev >= 1

    # Critical request may still queue up to 2x (up to 4 items in queue)
    t_crit = threading.Thread(target=lambda: pl.ask(P, "crit_1", subsystem="t", priority="critical"), daemon=True)
    t_crit.start()
    threads.append(t_crit)

    for _ in range(50):
        with pl._gate.lock:
            if len(pl._gate.critical) == 1:
                break
        time.sleep(0.01)

    with pl._gate.lock:
        assert len(pl._gate.critical) + len(pl._gate.background) == 3

    # At 2x max_queue (4 items), critical is also refused
    t_crit2 = threading.Thread(target=lambda: pl.ask(P, "crit_2", subsystem="t", priority="critical"), daemon=True)
    t_crit2.start()
    threads.append(t_crit2)

    for _ in range(50):
        with pl._gate.lock:
            if len(pl._gate.critical) + len(pl._gate.background) == 4:
                break
        time.sleep(0.01)

    with pytest.raises(plane.Backpressure):
        pl.ask(P, "crit_overflow", subsystem="t", priority="critical")

    unblock_all.set()
    t_occ.join(timeout=2.0)
    for t in threads:
        t.join(timeout=2.0)


def test_timeout_raises(conn):
    slot_occupied = threading.Event()
    unblock_occ = threading.Event()

    def handler(state, questions):
        slot_occupied.set()
        unblock_occ.wait(timeout=5.0)
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    client = ConcurrentFakeOllaya(handler=handler)
    pl = plane.DecisionPlane(conn, client, max_inflight=1, max_queue=4, queue_timeout_s=0.1, cache=False)

    t_occ = threading.Thread(target=lambda: pl.ask(P, "occ", subsystem="t"), daemon=True)
    t_occ.start()
    assert slot_occupied.wait(timeout=5.0)

    # Queued request times out
    t0 = time.monotonic()
    with pytest.raises(plane.QueueTimeout) as exc_info:
        pl.ask(P, "waiting_req", subsystem="t", priority="background")
    assert time.monotonic() - t0 >= 0.08
    assert isinstance(exc_info.value, OllayaUnavailable)
    assert exc_info.value.recorded is True

    # try_ask returns None fail-safe on timeout
    assert pl.try_ask(P, "waiting_req2", subsystem="t", priority="background") is None

    # Event recorded
    ev = conn.execute("SELECT count(*) FROM events WHERE kind='plane.queue_timeout'").fetchone()[0]
    assert ev >= 1

    unblock_occ.set()
    t_occ.join(timeout=2.0)


def test_cache_hit_and_coalesced_follower_take_no_slot(conn):
    live_started = threading.Event()
    unblock_live = threading.Event()

    def handler(state, questions):
        if state == "blocking":
            live_started.set()
            unblock_live.wait(timeout=5.0)
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    client = ConcurrentFakeOllaya(handler=handler)
    pl = plane.DecisionPlane(conn, client, max_inflight=1, max_queue=4, cache=True)

    # 1. Warm cache for "state_cached"
    d_prime = pl.ask(P, "state_cached", subsystem="t")
    assert not d_prime.cached

    # 2. Occupy the only in-flight slot
    t_block = threading.Thread(target=lambda: pl.ask(P, "blocking", subsystem="t"), daemon=True)
    t_block.start()
    assert live_started.wait(timeout=5.0)

    with pl._gate.lock:
        assert pl._gate.active == 1

    # 3. Cache hit returns immediately while slots are 100% full
    d_hit = pl.ask(P, "state_cached", subsystem="t")
    assert d_hit.cached
    assert d_hit["a"].value is True
    with pl._gate.lock:
        assert pl._gate.active == 1
        assert len(pl._gate.critical) == 0
        assert len(pl._gate.background) == 0

    unblock_live.set()
    t_block.join(timeout=2.0)

    # 4. Single-flight follower takes no slot
    leader_inside = threading.Event()
    unblock_leader = threading.Event()

    def flight_handler(state, questions):
        leader_inside.set()
        unblock_leader.wait(timeout=5.0)
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    client2 = ConcurrentFakeOllaya(handler=flight_handler)
    pl2 = plane.DecisionPlane(conn, client2, max_inflight=1, max_queue=4, cache=True)

    t_leader = threading.Thread(target=lambda: pl2.ask(P, "shared_state", subsystem="t"), daemon=True)
    t_leader.start()
    assert leader_inside.wait(timeout=5.0)

    with pl2._gate.lock:
        assert pl2._gate.active == 1

    follower_done = threading.Event()
    follower_res = []
    def run_follower():
        res = pl2.ask(P, "shared_state", subsystem="t")
        follower_res.append(res)
        follower_done.set()

    t_follower = threading.Thread(target=run_follower, daemon=True)
    t_follower.start()
    time.sleep(0.05)

    # Follower did not occupy a slot and did not enter admission queue
    with pl2._gate.lock:
        assert pl2._gate.active == 1
        assert len(pl2._gate.critical) == 0
        assert len(pl2._gate.background) == 0

    unblock_leader.set()
    t_leader.join(timeout=2.0)
    t_follower.join(timeout=2.0)
    assert follower_done.is_set()
    assert len(follower_res) == 1
    assert follower_res[0]["a"].value is True


def test_persistence_of_queue_wait_and_priority(conn):
    client = ConcurrentFakeOllaya()
    pl = plane.DecisionPlane(conn, client)

    # Subsystem mapping default check: completion_gate -> critical
    d1 = pl.ask(P, "persisted_test1", subsystem="completion_gate")
    assert d1.decision_id
    r1 = conn.execute("SELECT priority, queue_wait_ms FROM ollaya_decisions WHERE decision_id=?", (d1.decision_id,)).fetchone()
    assert r1["priority"] == "critical"
    assert r1["queue_wait_ms"] is not None and r1["queue_wait_ms"] >= 0

    # Subsystem mapping default check: night -> background
    d2 = pl.ask(P, "persisted_test2", subsystem="night")
    assert d2.decision_id
    r2 = conn.execute("SELECT priority, queue_wait_ms FROM ollaya_decisions WHERE decision_id=?", (d2.decision_id,)).fetchone()
    assert r2["priority"] == "background"
    assert r2["queue_wait_ms"] is not None and r2["queue_wait_ms"] >= 0

    # Unknown subsystem -> critical-safe default
    d3 = pl.ask(P, "persisted_test3", subsystem="unknown_subsystem")
    r3 = conn.execute("SELECT priority, queue_wait_ms FROM ollaya_decisions WHERE decision_id=?", (d3.decision_id,)).fetchone()
    assert r3["priority"] == "critical"

    # Queued request records measured queue_wait_ms > 0
    slot_occ = threading.Event()
    unblock = threading.Event()
    def handler(state, questions):
        if state == "blocker":
            slot_occ.set()
            unblock.wait(timeout=5.0)
        return {"a": noul_ans(0.9)}, 5, {"state_truncated": False, "input_tokens": 10}

    pl_q = plane.DecisionPlane(conn, ConcurrentFakeOllaya(handler=handler), max_inflight=1, cache=False)
    t_b = threading.Thread(target=lambda: pl_q.ask(P, "blocker", subsystem="t"), daemon=True)
    t_b.start()
    assert slot_occ.wait(timeout=5.0)

    queued_d = []
    def run_queued():
        queued_d.append(pl_q.ask(P, "waited_state", subsystem="t"))

    t_w = threading.Thread(target=run_queued, daemon=True)
    t_w.start()
    time.sleep(0.06)
    unblock.set()
    t_b.join(timeout=2.0)
    t_w.join(timeout=2.0)

    r4 = conn.execute("SELECT queue_wait_ms FROM ollaya_decisions WHERE decision_id=?", (queued_d[0].decision_id,)).fetchone()
    assert r4["queue_wait_ms"] >= 40


def test_priority_mapping_rules(conn):
    client = ConcurrentFakeOllaya()
    pl = plane.DecisionPlane(conn, client)
    assert pl._priority_for("risk") == "critical"
    assert pl._priority_for("completion_gate") == "critical"
    assert pl._priority_for("spawn_controller") == "critical"
    assert pl._priority_for("agent_router") == "critical"
    assert pl._priority_for("night") == "background"
    assert pl._priority_for("evaluation") == "background"
    assert pl._priority_for("replay") == "background"
    assert pl._priority_for("unknown_custom") == "critical"


def test_admission_gate_is_shared_by_planes_on_the_same_client():
    from intentocracy import plane
    class C: ...
    c = C()
    assert plane._gate_for(c) is plane._gate_for(c) and plane._gate_for(c) is not plane._gate_for(C())
