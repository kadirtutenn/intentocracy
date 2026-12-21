"""Millisecond clocks. Limiters only ever see integer milliseconds."""

import time


class MonotonicClock:
    def now_ms(self):
        return time.monotonic_ns() // 1_000_000


class ManualClock:
    def __init__(self, start_ms=0):
        self._now = int(start_ms)

    def now_ms(self):
        return self._now

    def advance(self, ms):
        if ms < 0:
            raise ValueError("time does not go backwards")
        self._now += int(ms)
