# Bug report: `memo` cache returns stale or wrong values

The repository contains `memo`, a small caching layer (stdlib only): an LRU/TTL key-value store, a `@cached` decorator built on it, and a `UserDirectory` that caches user lookups against a slow backend.

Public API: `from memo import cached, CacheInfo, LRUStore, ManualClock, SystemClock, UserDirectory, make_key`.

- `LRUStore(maxsize=128, ttl=None, clock=None)` with `get(key, default=None)`, `set(key, value)`, `delete(key)`, `clear()`, `keys()`, `len()`.
- `cached(maxsize=128, ttl=None, clock=None)` decorates a function; the wrapper has `invalidate(*args, **kwargs)`, `cache_info()` and `cache_clear()`.
- `UserDirectory(backend, maxsize=64, ttl=300, clock=None)` with `lookup(user_id, fields=("name",))`, `rename(user_id, name)`, `delete(user_id)` and the counter `backend_calls`.

## What users see

1. The store evicts in insertion order, not least-recently-used order: reading a key does not protect it from eviction (`maxsize=2`, set a, set b, get a, set c — `a` is gone, `b` survives).
2. A cached function that returns `None` is recomputed on every call. For `UserDirectory`, looking up an unknown user hits the backend every single time.
3. A cached function called with `1`, `True` and `1.0` returns the result of whichever call came first for all three. Arguments of different types must get separate cache entries even if they compare equal (this applies inside lists, tuples and dicts as well). Also, keyword arguments gathered by `**kwargs` hit different entries depending on the order they were passed in; their order must not matter.
4. After `UserDirectory.rename(user_id, name)`, `lookup(user_id)` keeps returning the old name until the TTL runs out; after `delete(user_id)`, `lookup(user_id)` still returns the old record. More generally, `invalidate(...)` must drop the entry for any call form that the decorator treats as the same call.

## Behaviour that must be preserved

- Calls are normalised against the function signature: `f(1)`, `f(a=1)` and `f(1, b=<the default>)` share one entry (one miss, then hits).
- `invalidate(...)` returns `True` if an entry was dropped and `False` if there was none.
- `cache_info()` returns `CacheInfo(hits, misses, size, maxsize)`: a call answered from the cache is a hit, any other call is a miss. `cache_clear()` empties the cache and resets both counters to 0.
- If the wrapped function raises, nothing is cached.
- TTL: with `ttl=T`, an entry is fresh while its age is strictly below `T` seconds and is gone once its age reaches `T`. `maxsize=None` means unbounded. `LRUStore` raises `ValueError` for `maxsize <= 0` or `ttl <= 0`.
- `LRUStore.get(key, default=None)` returns `default` for a missing or expired key (so `get` of a missing key returns `None` when no default is given). `keys()` lists keys from least to most recently used.
- List, tuple, dict and set arguments remain usable as cache arguments.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
