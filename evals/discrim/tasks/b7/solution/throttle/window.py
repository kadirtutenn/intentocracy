"""Sliding window log limiter."""

from collections import deque

from .clock import MonotonicClock


class SlidingWindow:
    """At most `limit` requests in any window of `window_ms` milliseconds."""

    def __init__(self, limit, window_ms, clock=None):
        if limit <= 0 or window_ms <= 0:
            raise ValueError("limit and window_ms must be positive")
        self.limit = limit
        self.window_ms = window_ms
        self.clock = clock or MonotonicClock()
        self._log = deque()

    def clone(self):
        return SlidingWindow(self.limit, self.window_ms, self.clock)

    def _prune(self, now):
        cutoff = now - self.window_ms
        while self._log and self._log[0] <= cutoff:
            self._log.popleft()

    def allow(self, cost=1):
        if cost <= 0:
            raise ValueError("cost must be positive")
        now = self.clock.now_ms()
        self._prune(now)
        if len(self._log) + cost > self.limit:
            return False
        for _ in range(cost):
            self._log.append(now)
        return True

    def remaining(self):
        self._prune(self.clock.now_ms())
        return max(0, self.limit - len(self._log))
