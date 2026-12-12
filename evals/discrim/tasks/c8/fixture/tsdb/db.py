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

    def write(self, name, ts, value):
        series = self._series.get(name)
        if series is None:
            series = self._series[check_name(name)] = Series(name)
        series.add(ts, value)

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
