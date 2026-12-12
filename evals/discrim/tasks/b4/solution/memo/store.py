"""A bounded, optionally expiring key/value store."""

from collections import OrderedDict

from .clock import SystemClock


class LRUStore:
    """Keeps at most `maxsize` entries; the least recently used entry is evicted first.

    With a `ttl` (seconds), an entry is fresh while its age is below `ttl`.
    """

    def __init__(self, maxsize=128, ttl=None, clock=None):
        if maxsize is not None and maxsize <= 0:
            raise ValueError("maxsize must be positive or None")
        if ttl is not None and ttl <= 0:
            raise ValueError("ttl must be positive or None")
        self.maxsize = maxsize
        self.ttl = ttl
        self.clock = clock or SystemClock()
        self._data = OrderedDict()

    def _expired(self, stamp):
        return self.ttl is not None and self.clock.now() - stamp >= self.ttl

    def get(self, key, default=None):
        item = self._data.get(key)
        if item is None:
            return default
        value, stamp = item
        if self._expired(stamp):
            del self._data[key]
            return default
        self._data.move_to_end(key)
        return value

    def set(self, key, value):
        self._data[key] = (value, self.clock.now())
        self._data.move_to_end(key)
        while self.maxsize is not None and len(self._data) > self.maxsize:
            self._data.popitem(last=False)

    def delete(self, key):
        """Remove `key`. Returns True if it was present."""
        return self._data.pop(key, None) is not None

    def clear(self):
        self._data.clear()

    def keys(self):
        """Keys from least to most recently used."""
        return list(self._data)

    def __len__(self):
        return len(self._data)
