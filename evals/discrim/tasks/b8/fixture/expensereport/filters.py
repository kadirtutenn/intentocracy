"""Lazy row filters that can be chained before building a report."""


def between(rows, start=None, end=None):
    """Rows dated from `start` to `end`, both inclusive; None means open-ended."""
    for row in rows:
        if start is not None and row.date < start:
            continue
        if end is not None and row.date > end:
            continue
        yield row


def in_categories(rows, categories):
    """Rows whose category is one of `categories`."""
    wanted = set(categories)
    for row in rows:
        if row.category in wanted:
            yield row


def expenses_only(rows):
    """Drop refunds and zero amounts."""
    for row in rows:
        if row.amount > 0:
            yield row
