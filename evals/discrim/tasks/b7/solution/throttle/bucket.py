"""Token bucket limiter."""

from .clock import MonotonicClock


class TokenBucket:
    """Holds up to `capacity` tokens and gains `refill_tokens` every `refill_ms`.

    Refilling is continuous: half of `refill_ms` gives half of `refill_tokens`.
    The bucket starts full.
    """

    def __init__(self, capacity, refill_tokens, refill_ms, clock=None):
        if capacity <= 0 or refill_tokens <= 0 or refill_ms <= 0:
            raise ValueError("capacity, refill_tokens and refill_ms must be positive")
        self.capacity = capacity
        self.refill_tokens = refill_tokens
        self.refill_ms = refill_ms
        self.clock = clock or MonotonicClock()
        self._units = capacity * refill_ms
        self._last = self.clock.now_ms()

    def clone(self):
        """A fresh, full bucket with the same settings and clock."""
        return TokenBucket(self.capacity, self.refill_tokens, self.refill_ms, self.clock)

    def _refill(self):
        now = self.clock.now_ms()
        elapsed = now - self._last
        if elapsed > 0:
            gained = elapsed * self.refill_tokens
            self._units = min(self.capacity * self.refill_ms, self._units + gained)
            self._last = now

    def allow(self, cost=1):
        """Take `cost` tokens if available. Returns True if the request may proceed."""
        if cost <= 0:
            raise ValueError("cost must be positive")
        if cost > self.capacity:
            return False
        self._refill()
        if self._units >= cost * self.refill_ms:
            self._units -= cost * self.refill_ms
            return True
        return False

    def remaining(self):
        """Whole tokens currently available."""
        self._refill()
        return int(self._units // self.refill_ms)
