"""Views used by the order pages."""

from .states import STATES


def timeline(order):
    """Lines "event: from -> to (actor)", newest first."""
    entries = order.history()
    entries.reverse()
    return ["%s: %s -> %s (%s)" % (event, src, dst, actor) for src, dst, event, actor in entries]


def summary(orders):
    """{state: count} for every known state, including zero counts."""
    counts = dict.fromkeys(sorted(STATES), 0)
    for order in orders:
        counts[order.state] += 1
    return counts
