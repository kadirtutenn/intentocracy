"""Validation B: Laya/DecisionPlane stays responsive under concurrent real project traffic.

Acceptance: critical p95 under bound with background flood; report from /laya metrics.
"""
import threading
import time
import pytest

from intentocracy import db, plane
from tests.helpers import noul_ans


P = plane.Preset("t-load", "1", {"a": plane.noul("ok?", "y", "n")})


class ConcurrentLoadFakeOllaya:
    model = "concurrent-load-fake"

    def __init__(self, latency=5, handler=None):
        self.latency = latency
        self.handler = handler
        self.calls = []
        self._lock = threading.Lock()

    def runtime(self):
        return {"server": "1.0", "models": {"concurrent-load-fake": "hash"}}

    def decide_full(self, state, questions):
        with self._lock:
            self.calls.append((state, questions))
        if self.handler:
            return self.handler(state, questions)
        if self.latency > 0:
            time.sleep(self.latency / 1000.0)
        return {"a": noul_ans(0.9)}, self.latency, {"state_truncated": False, "input_tokens": 10}

    def decide(self, state, questions):
        raw, lat, _ = self.decide_full(state, questions)
        return raw, lat


def _critical_response_time_percentiles(metrics: dict) -> tuple[float | None, float | None]:
    """Extract (p50, p95) critical response time percentiles from metrics dictionary."""
    p50 = metrics.get("critical_response_time_p50")
    p95 = metrics.get("critical_response_time_p95")
    if p50 is None and "by_priority" in metrics:
        p50 = metrics["by_priority"].get("critical", {}).get("response_time_p50")
    if p95 is None and "by_priority" in metrics:
        p95 = metrics["by_priority"].get("critical", {}).get("response_time_p95")
    if p95 is None:
        p95 = metrics.get("critical_queue_wait_p95")
    return p50, p95


def test_critical_p95_bounded_under_background_flood(conn):
    """Laya/DecisionPlane stays responsive under concurrent background flood."""
    client = ConcurrentLoadFakeOllaya(latency=10)
    pl = plane.DecisionPlane(conn, client, max_inflight=2, max_queue=8, queue_timeout_s=3.0, cache=False)

    critical_results = []
    critical_errors = []
    background_results = []
    background_errors = []
    res_lock = threading.Lock()

    bg_started = threading.Event()
    num_bg = 10
    num_crit = 6

    def run_bg(idx):
        bg_started.set()
        try:
            d = pl.ask(P, f"bg_{idx}", subsystem="night", priority="background")
            with res_lock:
                background_results.append(d)
        except Exception as e:
            with res_lock:
                background_errors.append(e)

    def run_crit(idx):
        try:
            d = pl.ask(P, f"crit_{idx}", subsystem="completion_gate", priority="critical")
            with res_lock:
                critical_results.append(d)
        except Exception as e:
            with res_lock:
                critical_errors.append(e)

    # 1. Flood with background requests
    bg_threads = [threading.Thread(target=run_bg, args=(i,), daemon=True) for i in range(num_bg)]
    for t in bg_threads:
        t.start()
    bg_started.wait(timeout=1.0)
    time.sleep(0.005)

    # 2. Concurrently submit critical requests
    crit_threads = [threading.Thread(target=run_crit, args=(i,), daemon=True) for i in range(num_crit)]
    for t in crit_threads:
        t.start()

    # 3. Wait for all requests to finish
    for t in crit_threads:
        t.join(timeout=3.0)
    for t in bg_threads:
        t.join(timeout=3.0)

    # All critical requests succeed without error
    assert len(critical_errors) == 0, f"Critical errors: {critical_errors}"
    assert len(critical_results) == num_crit

    # Background requests finished or received expected backpressure
    assert len(background_results) + len(background_errors) == num_bg

    # 4. Report from /laya metrics
    metrics = plane.get_laya_metrics(conn)
    assert metrics["request_count"] >= num_crit
    assert metrics["critical_latency_p95"] is not None
    assert metrics["critical_queue_wait_p95"] is not None
    assert metrics["critical_response_time_p95"] is not None

    # Acceptance check: critical p95 queue wait and response time are strictly bounded
    assert metrics["critical_queue_wait_p95"] <= 200
    assert metrics["critical_response_time_p95"] <= 250

    # Background queue wait was higher than critical, or backpressured
    if metrics["background_queue_wait_p95"] is not None:
        assert metrics["critical_queue_wait_p95"] <= metrics["background_queue_wait_p95"]


def test_critical_response_time_percentiles(conn):
    """Percentiles for critical response times and latencies are correctly calculated and well-ordered."""
    client = ConcurrentLoadFakeOllaya(latency=8)
    pl = plane.DecisionPlane(conn, client, max_inflight=3, max_queue=10, cache=False)

    threads = []
    for i in range(16):
        pri = "critical" if i % 2 == 0 else "background"
        sub = "risk" if pri == "critical" else "night"
        t = threading.Thread(target=lambda idx=i, p=pri, s=sub: pl.try_ask(P, f"req_{idx}", subsystem=s, priority=p), daemon=True)
        threads.append(t)
        t.start()

    for t in threads:
        t.join(timeout=3.0)

    metrics = plane.get_laya_metrics(conn)
    assert metrics["critical_latency_p50"] is not None
    assert metrics["critical_latency_p95"] is not None
    assert metrics["critical_latency_p50"] <= metrics["critical_latency_p95"]

    assert metrics["critical_queue_wait_p50"] is not None
    assert metrics["critical_queue_wait_p95"] is not None
    assert metrics["critical_queue_wait_p50"] <= metrics["critical_queue_wait_p95"]

    assert metrics["critical_response_time_p50"] is not None
    assert metrics["critical_response_time_p95"] is not None
    assert metrics["critical_response_time_p50"] <= metrics["critical_response_time_p95"]
    assert metrics["critical_response_time_p95"] <= 250

    p50, p95 = _critical_response_time_percentiles(metrics)
    assert p50 is not None and p95 is not None
    assert p50 <= p95


def test_metrics_reflect_load_conditions(conn):
    """_critical_response_time_percentiles and /laya metrics accurately reflect load conditions."""
    client = ConcurrentLoadFakeOllaya(latency=10)
    pl = plane.DecisionPlane(conn, client, max_inflight=1, max_queue=2, cache=False)

    occ_started = threading.Event()
    unblock = threading.Event()

    def occ_handler(state, questions):
        occ_started.set()
        unblock.wait(timeout=2.0)
        return {"a": noul_ans(0.9)}, 10, {"state_truncated": False, "input_tokens": 10}

    client.handler = occ_handler
    t_occ = threading.Thread(target=lambda: pl.ask(P, "occ", subsystem="test"), daemon=True)
    t_occ.start()
    assert occ_started.wait(timeout=2.0)

    # Background flood filling queue beyond capacity
    bg_errors = []
    bg_threads = []
    for i in range(4):
        def make_bg(idx=i):
            try:
                pl.ask(P, f"bg_flood_{idx}", subsystem="night", priority="background")
            except plane.Backpressure as e:
                bg_errors.append(e)
        t = threading.Thread(target=make_bg, daemon=True)
        t.start()
        bg_threads.append(t)

    time.sleep(0.05)
    assert len(bg_errors) >= 1

    unblock.set()
    t_occ.join(timeout=2.0)
    for t in bg_threads:
        t.join(timeout=2.0)

    client.handler = None

    # Critical requests admitted under normal traffic
    for i in range(5):
        pl.ask(P, f"crit_followup_{i}", subsystem="risk", priority="critical")

    metrics = plane.get_laya_metrics(conn)
    assert metrics["request_count"] > 0
    assert metrics["live_calls"] > 0
    assert metrics["backpressures"] >= 1
    assert metrics["critical_latency_p95"] is not None
    assert metrics["critical_queue_wait_p95"] is not None
    assert metrics["critical_queue_wait_p95"] <= 150

    p50, p95 = _critical_response_time_percentiles(metrics)
    assert p95 is not None
    assert p95 <= 200


def test_daemon_laya_endpoint_under_load(conn):
    """GET /laya telemetry structure includes priority breakdown and load conditions."""
    client = ConcurrentLoadFakeOllaya(latency=5)
    pl = plane.DecisionPlane(conn, client, max_inflight=2, max_queue=6, cache=False)

    for i in range(6):
        pl.ask(P, f"state_crit_{i}", subsystem="completion_gate", priority="critical")
    for i in range(4):
        pl.ask(P, f"state_bg_{i}", subsystem="night", priority="background")

    metrics = plane.get_laya_metrics(conn)
    assert "critical_queue_wait_p95" in metrics
    assert "critical_response_time_p95" in metrics
    assert "by_priority" in metrics
    assert "critical" in metrics["by_priority"]
    assert "background" in metrics["by_priority"]
    assert metrics["critical_queue_wait_p95"] <= 100
    assert metrics["by_priority"]["critical"]["request_count"] == 6
    assert metrics["by_priority"]["background"]["request_count"] == 4
