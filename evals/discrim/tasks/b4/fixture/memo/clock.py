"""Clocks. The cache never reads time directly so tests can control it."""

import time


class SystemClock:
    def now(self):
        return time.monotonic()


class ManualClock:
    """A clock that only moves when told to."""

    def __init__(self, start=0.0):
        self._now = float(start)

    def now(self):
        return self._now

    def advance(self, seconds):
        if seconds < 0:
            raise ValueError("time does not go backwards")
        self._now += seconds
