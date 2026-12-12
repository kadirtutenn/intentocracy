"""A single time series.

Points are (ts, value) pairs: integer timestamps in seconds and float values.
They are kept sorted by timestamp in two parallel lists. Writing a timestamp
that already exists replaces its value (last write wins).

Retention: with `retention` R set and newest timestamp T, points with
ts < T - R are expired. Expired points are skipped by moving `_start` past
them; the lists are compacted only when the expired prefix is large, so
expiry costs O(1) amortised per write.

Complexity contract (query.py and storage.py rely on it):
    add()      O(1) amortised when timestamps arrive in increasing order
    range()    O(log n + k) for k returned points (binary search)
    len(), first(), last()   O(1)
"""
import bisect

COMPACT_MIN = 1024


class Series:
    def __init__(self, name, retention=None):
        self.name = name
        self.retention = retention
        self._ts = []
        self._vals = []
        self._start = 0      # live points are _ts[_start:]

    def add(self, ts, value):
        if not isinstance(ts, int) or isinstance(ts, bool):
            raise TypeError(f"timestamps are ints, got {ts!r}")
        value = float(value)
        live = self._start < len(self._ts)
        if live and self.retention is not None and ts < self._ts[-1] - self.retention:
            return                                   # already expired
        if not live or ts > self._ts[-1]:
            self._ts.append(ts)
            self._vals.append(value)
        else:
            i = bisect.bisect_left(self._ts, ts, self._start)
            if self._ts[i] == ts:
                self._vals[i] = value
            else:
                self._ts.insert(i, ts)
                self._vals.insert(i, value)
        self._expire()

    def set_retention(self, seconds):
        self.retention = seconds
        self._expire()
        self._compact()

    def _expire(self):
        if self.retention is None or self._start >= len(self._ts):
            return
        cutoff = self._ts[-1] - self.retention
        if self._ts[self._start] < cutoff:
            self._start = bisect.bisect_left(self._ts, cutoff, self._start)
            if self._start >= COMPACT_MIN and 2 * self._start >= len(self._ts):
                self._compact()

    def _compact(self):
        if self._start:
            del self._ts[:self._start]
            del self._vals[:self._start]
            self._start = 0

    def __len__(self):
        return len(self._ts) - self._start

    def first(self):
        return (self._ts[self._start], self._vals[self._start]) if len(self) else None

    def last(self):
        return (self._ts[-1], self._vals[-1]) if len(self) else None

    def range(self, start, end):
        """Points with start <= ts < end, oldest first."""
        lo = bisect.bisect_left(self._ts, start, self._start)
        hi = bisect.bisect_left(self._ts, end, lo)
        return list(zip(self._ts[lo:hi], self._vals[lo:hi]))

    def points(self):
        return list(zip(self._ts[self._start:], self._vals[self._start:]))
