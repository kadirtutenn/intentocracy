"""A single time series.

Points are (ts, value) pairs: integer timestamps in seconds and float values.
They are kept sorted by timestamp in two parallel lists. Writing a timestamp
that already exists replaces its value (last write wins).

Complexity contract (query.py and storage.py rely on it):
    add()      O(1) amortised when timestamps arrive in increasing order
    range()    O(log n + k) for k returned points (binary search)
    len(), first(), last()   O(1)
"""
import bisect


class Series:
    def __init__(self, name):
        self.name = name
        self._ts = []
        self._vals = []
        self.retention = None

    def apply_retention(self):
        if self.retention is None or not self._ts:
            return
        cutoff = self._ts[-1] - self.retention
        keep = [(t, v) for t, v in zip(self._ts, self._vals) if t >= cutoff]
        self._ts = [t for t, _ in keep]
        self._vals = [v for _, v in keep]

    def add(self, ts, value):
        self._add(ts, value)
        self.apply_retention()

    def _add(self, ts, value):
        if not isinstance(ts, int) or isinstance(ts, bool):
            raise TypeError(f"timestamps are ints, got {ts!r}")
        value = float(value)
        if not self._ts or ts > self._ts[-1]:
            self._ts.append(ts)
            self._vals.append(value)
            return
        i = bisect.bisect_left(self._ts, ts)
        if self._ts[i] == ts:
            self._vals[i] = value
        else:
            self._ts.insert(i, ts)
            self._vals.insert(i, value)

    def __len__(self):
        return len(self._ts)

    def first(self):
        return (self._ts[0], self._vals[0]) if self._ts else None

    def last(self):
        return (self._ts[-1], self._vals[-1]) if self._ts else None

    def range(self, start, end):
        """Points with start <= ts < end, oldest first."""
        lo = bisect.bisect_left(self._ts, start)
        hi = bisect.bisect_left(self._ts, end, lo)
        return list(zip(self._ts[lo:hi], self._vals[lo:hi]))

    def points(self):
        return list(zip(self._ts, self._vals))
