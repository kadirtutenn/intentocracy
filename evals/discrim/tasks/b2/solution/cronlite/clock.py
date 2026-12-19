"""Time helpers shared by the scheduler and the agenda view."""

from datetime import timedelta, timezone

UNITS = {"m": 60, "h": 3600, "d": 86400}


def parse_every(text):
    """Parse an interval such as "15m", "2h" or "1d" into a timedelta."""
    if not isinstance(text, str):
        raise ValueError("interval must be a string like '15m'")
    s = text.strip().lower()
    if len(s) < 2 or s[-1] not in UNITS or not s[:-1].isdigit():
        raise ValueError("bad interval: %r" % text)
    n = int(s[:-1])
    if n <= 0:
        raise ValueError("interval must be positive: %r" % text)
    return timedelta(seconds=n * UNITS[s[-1]])


def to_utc(dt):
    """Normalise a datetime to a naive datetime expressed in UTC.

    Naive datetimes are already taken to be UTC.
    """
    if dt.tzinfo is not None:
        return dt.astimezone(timezone.utc).replace(tzinfo=None)
    return dt


def next_slot(start, every, t):
    """The first grid time start + k * every (k >= 0) that is not before `t`."""
    if t <= start:
        return start
    k, rest = divmod(t - start, every)
    if rest:
        k += 1
    return start + k * every


def slot_after(start, every, t):
    """The first grid time start + k * every (k >= 0) strictly after `t`."""
    if t < start:
        return start
    return start + ((t - start) // every + 1) * every


def utc_label(dt):
    return to_utc(dt).strftime("%Y-%m-%d %H:%M UTC")


ZERO = timedelta(0)
UTC = timezone.utc
