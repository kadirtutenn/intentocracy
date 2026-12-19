"""A set of named series."""
import re

from .series import Series

_NAME = re.compile(r"[A-Za-z0-9_.:-]+\Z")


def check_name(name):
    if not isinstance(name, str) or not _NAME.match(name):
        raise ValueError(f"bad series name {name!r}")
    return name


class Database:
    def __init__(self):
        self._series = {}
        self._retention = {}    # name -> seconds

    def write(self, name, ts, value):
        series = self._series.get(name)
        if series is None:
            series = self._series[check_name(name)] = Series(name, self._retention.get(name))
        series.add(ts, value)

    def set_retention(self, name, seconds):
        """Keep only points with ts >= newest - seconds (None: keep everything)."""
        check_name(name)
        if seconds is not None and (not isinstance(seconds, int) or isinstance(seconds, bool) or seconds <= 0):
            raise ValueError(f"retention must be an int > 0 or None, got {seconds!r}")
        if seconds is None:
            self._retention.pop(name, None)
        else:
            self._retention[name] = seconds
        if name in self._series:
            self._series[name].set_retention(seconds)

    def retention(self, name):
        return self._retention.get(name)

    def retentions(self):
        """(name, seconds) pairs sorted by name."""
        return sorted(self._retention.items())

    def write_many(self, name, points):
        for ts, value in points:
            self.write(name, ts, value)

    def series(self, name):
        try:
            return self._series[name]
        except KeyError:
            raise KeyError(f"no series {name!r}") from None

    def names(self):
        return sorted(self._series)

    def __contains__(self, name):
        return name in self._series
