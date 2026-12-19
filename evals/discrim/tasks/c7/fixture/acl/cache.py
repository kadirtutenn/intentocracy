"""Bounded LRU cache for access decisions.

Policy.check() memoises decisions here. The cache never expires entries by
itself, so correctness relies on one rule: the key of a cached decision must
contain a generation counter for every piece of state the decision depends
on, and every mutation of such state must bump its counter. A mutation that
does not bump a counter makes check() serve stale decisions.
"""
from collections import OrderedDict


class DecisionCache:
    def __init__(self, maxsize=4096):
        self.maxsize = maxsize
        self._data = OrderedDict()
        self.hits = 0
        self.misses = 0

    def get(self, key):
        try:
            value = self._data[key]
        except KeyError:
            self.misses += 1
            return None
        self._data.move_to_end(key)
        self.hits += 1
        return value

    def put(self, key, value):
        self._data[key] = value
        self._data.move_to_end(key)
        while len(self._data) > self.maxsize:
            self._data.popitem(last=False)

    def clear(self):
        self._data.clear()

    def __len__(self):
        return len(self._data)
