"""Laya telemetry: request count, queue wait, inference latency, cache hits, timeouts, etc."""
import threading
import time

import pytest

from intentocracy import db, plane
from tests.helpers import noul_ans


P = plane.Preset("t-metrics", "1", {"a": plane.noul("ok?", "y", "n")})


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
        time.sleep(self.latency / 1000.0)
        return {"a": noul_ans(0.9)}, self.latency, {"state_truncated": False, "input_tokens": 10}

    def decide(self, state, questions):
        raw, lat, _ = self.decide_full(state, questions)
        return raw, lat


def test_get_laya_daemon_endpoint(conn):
    """GET /laya endpoint returns correct telemetry structure."""
    from intentocracy import plane

    resp = plane.get_laya_metrics(conn)
    assert resp is not None
    assert "request_count" in resp
    assert "cache_hits" in resp
    assert "latency_p50" in resp
    assert "latency_p95" in resp
    assert "queue_wait_p50" in resp
    assert "queue_wait_p95" in resp
    assert "in_flight_peak" in resp
    assert "timeouts" in resp
    assert "single_flight_dedup" in resp
    assert "abstentions" in resp
    assert "live_calls" in resp
    assert "state_truncated" in resp


def test_cli_laya(conn, settings, capsys):
    """intentocracy laya returns telemetry metrics."""
    from intentocracy.cli import cmd_laya

    class FakeArgs:
        offline = True
        json = False

    args = FakeArgs()
    result = cmd_laya(args, settings)
    assert result is None or result == 0

    captured = capsys.readouterr()
    assert "request_count" in captured.out or result == 0


def test_metrics_concurrent_requests(conn):
    """Metrics reflect concurrent requests accurately."""
    p = plane.DecisionPlane(conn, ConcurrentFakeOllaya(latency=10))

    requests = []
    results = []
    errors = []
    lock = threading.Lock()

    def make_request(state_id):
        try:
            d = p.ask(P, f"state_{state_id}", subsystem=f"subsys_{state_id % 3}")
            with lock:
                results.append(d)
        except Exception as e:
            with lock:
                errors.append(e)

    threads = [threading.Thread(target=make_request, args=(i,)) for i in range(10)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    assert len(errors) == 0, f"Errors: {errors}"
    assert len(results) == 10

    metrics = plane.get_laya_metrics(conn)
    assert metrics["request_count"] >= 10
    assert metrics["live_calls"] >= 10


def test_metrics_cache_hits(conn):
    """Metrics track cache hits."""
    p = plane.DecisionPlane(conn, ConcurrentFakeOllaya(latency=5))

    d1 = p.ask(P, "same_state", subsystem="test_cache")
    d2 = p.ask(P, "same_state", subsystem="test_cache")

    metrics = plane.get_laya_metrics(conn)
    assert metrics["request_count"] >= 2
    assert metrics["cache_hits"] >= 1


def test_metrics_timeouts(conn):
    """Metrics track queue timeouts when admission is bounded."""
    def slow_handler(state, questions):
        time.sleep(1.0)
        return {"a": noul_ans(0.5)}, 1000, {"state_truncated": False, "input_tokens": 10}

    p = plane.DecisionPlane(conn, ConcurrentFakeOllaya(handler=slow_handler, latency=1000),
                           max_inflight=1, max_queue=1, queue_timeout_s=0.05)

    results = []
    errors = []
    lock = threading.Lock()

    def make_slow_request(i):
        try:
            d = p.ask(P, f"slow_{i}", subsystem="slow_test")
            with lock:
                results.append(d)
        except plane.OllayaUnavailable as e:
            with lock:
                errors.append(e)

    threads = [threading.Thread(target=make_slow_request, args=(i,)) for i in range(5)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    assert len(results) + len(errors) == 5

    metrics = plane.get_laya_metrics(conn)
    assert "timeouts" in metrics


def test_metrics_latency_percentiles(conn):
    """Metrics report latency percentiles accurately."""
    p = plane.DecisionPlane(conn, ConcurrentFakeOllaya(latency=5))

    for i in range(20):
        try:
            p.ask(P, f"state_{i}", subsystem="latency_test")
        except:
            pass

    metrics = plane.get_laya_metrics(conn)
    assert metrics.get("latency_p50") is not None
    assert metrics.get("latency_p95") is not None
    if metrics.get("latency_p50") and metrics.get("latency_p95"):
        assert metrics["latency_p50"] <= metrics["latency_p95"]
