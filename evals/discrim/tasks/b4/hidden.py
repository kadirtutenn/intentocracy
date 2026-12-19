import os
import signal
import sys


def _timeout(*_):
    print("FAIL: timeout")
    os._exit(2)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(20)

FAILS = []
COUNT = [0]


def ck(name, fn):
    COUNT[0] += 1
    try:
        ok = fn()
    except Exception as e:
        ok = False
        name += " (raised %s: %s)" % (type(e).__name__, e)
    if ok is not True:
        FAILS.append(name)


def raises(exc, fn, *a, **k):
    try:
        fn(*a, **k)
    except exc:
        return True
    except Exception:
        return False
    return False


def main():
    from memo import cached, CacheInfo, LRUStore, ManualClock, UserDirectory

    # 1. LRU order
    s = LRUStore(maxsize=2)
    s.set("a", 1)
    s.set("b", 2)
    s.get("a")
    s.set("c", 3)
    ck("get protects from eviction", lambda: s.keys() == ["a", "c"])
    s3 = LRUStore(maxsize=3)
    for k in "abc":
        s3.set(k, k)
    s3.get("a")
    s3.get("b")
    s3.set("d", "d")
    ck("LRU evicts least recent", lambda: s3.keys() == ["a", "b", "d"])
    s3.set("a", "A")
    ck("set refreshes recency", lambda: s3.keys() == ["b", "d", "a"] and s3.get("a") == "A")

    # 2. store regressions
    clk = ManualClock()
    t = LRUStore(maxsize=None, ttl=10, clock=clk)
    t.set("k", 0)
    clk.advance(9.5)
    ck("fresh below ttl", lambda: t.get("k") == 0)
    clk.advance(0.5)
    ck("expired at ttl (default None)", lambda: t.get("k") is None)
    t.set("k2", 5)
    clk.advance(10)
    ck("expired returns given default", lambda: t.get("k2", "dflt") == "dflt")
    ck("missing returns None", lambda: LRUStore().get("nope") is None)
    ck("missing returns default", lambda: LRUStore().get("nope", 7) == 7)
    ck("stored None readable", lambda: (lambda st: (st.set("n", None), st.get("n", "x"))[1])(LRUStore()) is None)
    ck("maxsize 0 rejected", lambda: raises(ValueError, LRUStore, 0))
    ck("ttl 0 rejected", lambda: raises(ValueError, LRUStore, 5, 0))
    big = LRUStore(maxsize=None)
    for k in range(500):
        big.set(k, k)
    ck("maxsize None unbounded", lambda: len(big) == 500)

    # 3. signature normalisation and stats
    calls = []

    @cached(maxsize=8)
    def f(a, b=2):
        calls.append((a, b))
        return (type(a).__name__, a + b)

    f(1)
    f(a=1)
    f(1, b=2)
    f(1, 2)
    ck("normalised calls share entry", lambda: len(calls) == 1)
    ck("cache_info after normalised calls", lambda: f.cache_info() == CacheInfo(3, 1, 1, 8))

    # 4. type-distinct keys
    ck("int result", lambda: f(5) == ("int", 7))
    ck("bool distinct from int", lambda: f(True, 0) == ("bool", 1))
    ck("int distinct from bool", lambda: f(1, 0) == ("int", 1))
    ck("float distinct", lambda: f(1.0, 0) == ("float", 1.0))

    seen = []

    @cached()
    def g(items, **opts):
        seen.append(1)
        return [type(x).__name__ for x in items], sorted(opts)

    ck("nested bool vs int", lambda: g([1])[0] == ["int"] and g([True])[0] == ["bool"])
    ck("nested in dict", lambda: g([{"k": 1}]) is not None and len(seen) == 3
       and g([{"k": True}]) is not None and len(seen) == 4)
    g((1, 2), x=1, y=2)
    n = len(seen)
    g((1, 2), y=2, x=1)
    ck("kwargs order irrelevant", lambda: len(seen) == n)
    ck("set argument usable", lambda: g([frozenset({1, 2})]) is not None and g([{3}]) is not None)

    # 5. None results are cached
    hits = []

    @cached()
    def h(x):
        hits.append(x)
        return None

    h(1)
    h(1)
    h(x=1)
    ck("None result cached", lambda: hits == [1])
    ck("None result stats", lambda: h.cache_info().hits == 2 and h.cache_info().misses == 1)

    # 6. invalidate
    @cached()
    def p(a, b=10):
        calls.append("p")
        return a + b

    p(a=1)
    ck("invalidate positional after keyword call", lambda: p.invalidate(1) is True)
    ck("invalidate again is False", lambda: p.invalidate(1) is False)
    p(1)
    ck("invalidate keyword after positional call", lambda: p.invalidate(a=1, b=10) is True)
    ck("invalidate never cached", lambda: p.invalidate(99) is False)
    before = calls.count("p")
    p(1)
    ck("recomputed after invalidate", lambda: calls.count("p") == before + 1)

    # 7. exceptions, clear, ttl through decorator
    attempts = []

    @cached()
    def flaky(x):
        attempts.append(x)
        if len(attempts) == 1:
            raise RuntimeError("boom")
        return x

    ck("first call raises", lambda: raises(RuntimeError, flaky, 3))
    ck("exception not cached", lambda: flaky(3) == 3 and flaky(3) == 3 and len(attempts) == 2)
    flaky.cache_clear()
    ck("cache_clear resets", lambda: flaky.cache_info() == CacheInfo(0, 0, 0, 128))

    c2 = ManualClock()
    runs = []

    @cached(ttl=5, clock=c2)
    def q(x):
        runs.append(x)
        return x * 2

    q(2)
    c2.advance(4.9)
    q(2)
    c2.advance(0.1)
    q(2)
    ck("decorator ttl", lambda: runs == [2, 2])

    # 8. UserDirectory
    backend = {"u1": {"name": "Ann", "email": "ann@example.test"}}
    clk3 = ManualClock()
    d = UserDirectory(backend, ttl=300, clock=clk3)
    ck("lookup", lambda: d.lookup("u1") == ("Ann",) and d.lookup(user_id="u1") == ("Ann",))
    ck("lookup cached", lambda: d.backend_calls == 1)
    d.rename("u1", "Bea")
    ck("rename visible", lambda: d.lookup("u1") == ("Bea",))
    ck("rename visible keyword form", lambda: d.lookup(user_id="u1") == ("Bea",))
    ck("lookup fields", lambda: d.lookup("u1", ("name", "email")) == ("Bea", "ann@example.test"))
    calls_before = d.backend_calls
    d.lookup("ghost")
    d.lookup("ghost")
    d.lookup(user_id="ghost")
    ck("unknown user cached", lambda: d.backend_calls == calls_before + 1)
    d.delete("u1")
    ck("delete visible", lambda: d.lookup("u1") is None)


try:
    main()
except Exception as e:
    print("FAIL: crashed: %s: %s" % (type(e).__name__, e))
    sys.exit(1)
if FAILS:
    print("FAIL: %d of %d checks failed" % (len(FAILS), COUNT[0]))
    for f in FAILS:
        print("  -", f)
    sys.exit(1)
print("PASS: %d checks" % COUNT[0])
