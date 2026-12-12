# `tsdb`: retention, percentiles and storage format v2

The repository contains `tsdb/`, a small in-memory time-series store:
`series.py` (`Series` and its complexity contract), `db.py` (`Database`),
`agg.py` (the aggregator registry), `query.py` (range queries with
downsampling) and `storage.py` (text persistence and its canonical-output
guarantee). Read the module docstrings first: what they promise must keep
holding.

## 1. Retention

1. `Database.set_retention(name, seconds)` sets the retention of series
   `name` to `seconds` (an int > 0), or removes it when `seconds` is `None`.
   Any other value (including `bool`s and floats) raises `ValueError`, and so
   does an invalid series name (same rules as for `write`). It may be called
   before the series has any point; the retention then applies from its
   first write on. `Database.retention(name)` returns the current retention
   in seconds, or `None`.
2. Let `T` be the newest timestamp stored in a series with retention `R`. A
   point with `ts < T - R` is expired (`ts == T - R` is kept). Expired points
   are discarded: no API returns or counts them (`Series.range`, `points`,
   `len`, `first`, `last`, `query`, `dumps`), and they never come back, even
   if the retention is later removed or increased. A write whose timestamp is
   already expired at the time of the write is ignored. A write that makes
   `T` newer expires older points accordingly, and setting or lowering a
   retention expires points immediately. Last-write-wins for an existing
   timestamp keeps working.
3. The complexity contract of `series.py` must keep holding for series with
   retention. Concretely: 300,000 writes with increasing timestamps (one per
   second) into a series with a retention of 50,000 seconds, followed by
   5,000 `query` calls on that series each covering 100 seconds, must take
   under 3 seconds in total.

## 2. Percentile aggregators

Add the aggregators `"p50"`, `"p90"` and `"p99"`: sort the values ascending
and return (as a float) the value at 1-based rank `ceil(p * n / 100)` for `n`
values (nearest-rank method). They are registered in `agg.AGGREGATORS` like
the existing aggregators, so every query path accepts them.

## 3. Storage format v2

`dumps` writes format v2: the header line `#tsdb v2`, then one line
`#retention <name> <seconds>` for every series name that has a retention
(sorted by name, including names that have no points yet), then the point
lines exactly as in v1. `loads` reads v1 files written by the current code
and v2 files (restoring retentions, which keep applying to later writes), and
raises `ValueError` for anything else. The canonical-output guarantee of
`storage.py` must hold for v2.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
