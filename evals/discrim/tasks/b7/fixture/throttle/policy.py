"""Building limiters from policy strings such as "10/s" or "5/250ms"."""

import re

from .bucket import TokenBucket
from .keyed import KeyedLimiter
from .window import SlidingWindow

_UNITS = {"ms": 1, "s": 1000, "m": 60_000, "h": 3_600_000}
_POLICY = re.compile(r"^\s*(\d+)\s*/\s*(\d*)\s*(ms|s|m|h)\s*$")


def parse_policy(text):
    """"10/s" -> (10, 1000); "5/250ms" -> (5, 250); "100/2m" -> (100, 120000)."""
    match = _POLICY.match(text)
    if not match:
        raise ValueError("bad policy: %r" % text)
    count, amount, unit = match.groups()
    count = int(count)
    span = int(amount or "1") * _UNITS[unit]
    if count <= 0 or span <= 0:
        raise ValueError("policy must be positive: %r" % text)
    return count, span


def make_limiter(text, kind="bucket", clock=None):
    """A KeyedLimiter for a policy. `kind` is "bucket" or "window"."""
    count, span = parse_policy(text)
    if kind == "bucket":
        template = TokenBucket(count, count, span, clock)
    elif kind == "window":
        template = SlidingWindow(count, span, clock)
    else:
        raise ValueError("unknown limiter kind %r" % kind)
    return KeyedLimiter(template)
