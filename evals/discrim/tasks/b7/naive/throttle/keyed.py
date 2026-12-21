"""One limiter per client key, all configured like a template."""

import copy


class KeyedLimiter:
    def __init__(self, template):
        self._template = template
        self._by_key = {}

    def _for(self, key):
        limiter = self._by_key.get(key)
        if limiter is None:
            limiter = copy.deepcopy(self._template)
            self._by_key[key] = limiter
        return limiter

    def allow(self, key, cost=1):
        return self._for(key).allow(cost)

    def remaining(self, key):
        return self._for(key).remaining()

    def keys(self):
        return sorted(self._by_key)

    def reset(self, key):
        """Forget a client; its next request starts with a fresh limiter."""
        self._by_key.pop(key, None)
