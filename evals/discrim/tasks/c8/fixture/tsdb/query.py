"""Range queries with optional downsampling."""
from .agg import AGGREGATORS


def query(db, name, start, end, step=None, agg="mean"):
    """Points of series `name` with start <= ts < end.

    Without `step`: the raw (ts, value) points. With `step` (int > 0): one
    (bucket_start, aggregate) pair per non-empty bucket, where buckets are
    aligned to multiples of `step` (bucket_start = ts - ts % step), in
    increasing order. Costs O(log n + k) for k points in the range.
    """
    if agg not in AGGREGATORS:
        raise ValueError(f"unknown aggregator {agg!r}")
    if step is not None and (not isinstance(step, int) or step <= 0):
        raise ValueError("step must be a positive int")
    if name not in db:
        return []
    points = db.series(name).range(start, end)
    if step is None:
        return points
    fn = AGGREGATORS[agg]
    out, bucket, values = [], None, []
    for ts, value in points:
        b = ts - ts % step
        if b != bucket:
            if values:
                out.append((bucket, fn(values)))
            bucket, values = b, []
        values.append(value)
    if values:
        out.append((bucket, fn(values)))
    return out
