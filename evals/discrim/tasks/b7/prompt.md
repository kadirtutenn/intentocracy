# Bug report: `throttle` rate limiter blocks the wrong clients

The repository contains `throttle`, a rate-limiting library (stdlib only) with a token bucket, a sliding-window log, a per-client wrapper and policy strings. Time is always read from a clock object in integer milliseconds; tests use `ManualClock`.

Public API: `from throttle import TokenBucket, SlidingWindow, KeyedLimiter, ManualClock, MonotonicClock, make_limiter, parse_policy`.

- `TokenBucket(capacity, refill_tokens, refill_ms, clock=None)` and `SlidingWindow(limit, window_ms, clock=None)` both have `allow(cost=1)`, `remaining()` and `clone()`.
- `KeyedLimiter(template)` keeps one independent limiter per client key, each configured like `template` and sharing its clock: `allow(key, cost=1)`, `remaining(key)`, `keys()`, `reset(key)`.
- `make_limiter(text, kind="bucket", clock=None)` builds a `KeyedLimiter` from a policy such as `"10/s"`; `parse_policy(text)` returns `(count, span_ms)`.

## Intended behaviour

- Token bucket: starts full with `capacity` tokens and gains `refill_tokens` every `refill_ms`, continuously (a fraction of the period gives the same fraction of tokens), never above `capacity`. `allow(cost)` takes `cost` tokens if at least that many are available and returns `True`, otherwise returns `False` and takes nothing. Token accounting must be exact (no rounding drift), whatever the polling pattern: with 1 token per 1000 ms, a client that drains the bucket at t=0 and then polls every 100 ms is refused up to 900 ms and allowed at exactly 1000 ms. `remaining()` is the number of whole tokens available.
- Sliding window: `allow(cost)` succeeds if the requests counted in the last `window_ms` plus `cost` do not exceed `limit`; a request made exactly `window_ms` ago no longer counts. A refused request is not counted at all. `remaining()` is `limit` minus the requests currently counted.
- Per-client limiters are completely independent of each other and of the template, and they see time passing on the shared clock.

## What users see

1. With a window policy, one busy client throttles every other client (`make_limiter("2/s", kind="window")`: after two requests by alice, bob is refused).
2. A bucket that should have refilled sometimes refuses a request at the exact moment a token is due.
3. With a window of 1000 ms, a request at t=1000 is refused although the earlier requests were made at t=0.
4. A client that keeps retrying while it is throttled stays throttled long after the window has passed.

## Behaviour that must be preserved

- `allow` with `cost <= 0` raises `ValueError`. A bucket request with `cost > capacity` returns `False` and does not change the bucket.
- `parse_policy`: `"10/s" -> (10, 1000)`, `"5/250ms" -> (5, 250)`, `"100/2m" -> (100, 120000)`, `"1/h" -> (1, 3600000)`; malformed text or a zero count raises `ValueError`. `make_limiter` uses `count` as both capacity and refill amount per span for buckets, and as the limit for windows; an unknown `kind` raises `ValueError`.
- `KeyedLimiter.keys()` returns the sorted keys seen so far; `reset(key)` forgets a client so its next request starts with a fresh limiter.
- Constructors keep rejecting non-positive settings with `ValueError`.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
