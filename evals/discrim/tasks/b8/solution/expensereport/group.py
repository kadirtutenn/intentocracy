"""Grouping rows."""

from itertools import groupby

KEYS = {
    "category": lambda row: row.category,
    "month": lambda row: row.date.strftime("%Y-%m"),
    "year": lambda row: row.date.strftime("%Y"),
}


def key_function(by):
    try:
        return KEYS[by]
    except KeyError:
        raise ValueError("cannot group by %r" % by) from None


def group_rows(rows, by="category"):
    """[(key, [rows...]), ...] with one entry per distinct key, ordered by key."""
    keyfunc = key_function(by)
    ordered = sorted(rows, key=keyfunc)
    return [(key, list(items)) for key, items in groupby(ordered, key=keyfunc)]
