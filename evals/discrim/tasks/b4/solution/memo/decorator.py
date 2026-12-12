"""The @cached decorator."""

import functools
import inspect
from collections import namedtuple

from .keys import make_key
from .store import LRUStore

CacheInfo = namedtuple("CacheInfo", "hits misses size maxsize")

_MISS = object()


def cached(maxsize=128, ttl=None, clock=None):
    """Memoise a function.

    Calls are normalised against the function signature, so f(1), f(a=1) and
    f(1, b=<default>) share one cache entry.
    """

    def decorate(func):
        sig = inspect.signature(func)
        store = LRUStore(maxsize=maxsize, ttl=ttl, clock=clock)
        stats = {"hits": 0, "misses": 0}

        def key_for(args, kwargs):
            bound = sig.bind(*args, **kwargs)
            bound.apply_defaults()
            return make_key(bound.args, bound.kwargs)

        @functools.wraps(func)
        def wrapper(*args, **kwargs):
            key = key_for(args, kwargs)
            value = store.get(key, _MISS)
            if value is not _MISS:
                stats["hits"] += 1
                return value
            stats["misses"] += 1
            value = func(*args, **kwargs)
            store.set(key, value)
            return value

        def invalidate(*args, **kwargs):
            """Drop the cached result for these arguments. Returns True if one was cached."""
            return store.delete(key_for(args, kwargs))

        def cache_info():
            return CacheInfo(stats["hits"], stats["misses"], len(store), store.maxsize)

        def cache_clear():
            store.clear()
            stats["hits"] = stats["misses"] = 0

        wrapper.invalidate = invalidate
        wrapper.cache_info = cache_info
        wrapper.cache_clear = cache_clear
        return wrapper

    return decorate
