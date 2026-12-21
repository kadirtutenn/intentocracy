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
    from throttle import (TokenBucket, SlidingWindow, KeyedLimiter, ManualClock,
                          make_limiter, parse_policy)

    # 1. keyed isolation, window policy
    c = ManualClock()
    lim = make_limiter("2/s", kind="window", clock=c)
    lim.allow("alice")
    lim.allow("alice")
    ck("bob independent (window)", lambda: lim.allow("bob") is True)
    ck("alice throttled (window)", lambda: lim.allow("alice") is False)
    c.advance(1000)
    ck("alice recovers on shared clock (window)", lambda: lim.allow("alice") is True)
    ck("remaining per key (window)", lambda: lim.remaining("alice") == 1 and lim.remaining("carol") == 2)
    ck("keys sorted", lambda: (lim.remaining("carol"), lim.keys())[1] == ["alice", "bob", "carol"])

    # 2. keyed isolation, bucket policy
    c2 = ManualClock()
    b = make_limiter("2/s", clock=c2)
    ck("alice drains bucket", lambda: b.allow("alice") and b.allow("alice") and b.allow("alice") is False)
    ck("bob independent (bucket)", lambda: b.allow("bob") is True)
    c2.advance(500)
    ck("alice refills on shared clock", lambda: b.allow("alice") is True and b.allow("alice") is False)
    b.reset("alice")
    ck("reset gives fresh limiter", lambda: b.remaining("alice") == 2)
    tmpl = TokenBucket(1, 1, 1000, c2)
    k = KeyedLimiter(tmpl)
    k.allow("x")
    ck("template untouched", lambda: tmpl.remaining() == 1)

    # 3. exact bucket accounting
    c3 = ManualClock()
    t = TokenBucket(1, 1, 1000, c3)
    ck("starts full", lambda: t.allow() is True and t.allow() is False)
    early = []
    for _ in range(9):
        c3.advance(100)
        early.append(t.allow())
    ck("refused before 1000ms", lambda: early == [False] * 9)
    c3.advance(100)
    ck("allowed at exactly 1000ms", lambda: t.allow() is True)
    c4 = ManualClock()
    t7 = TokenBucket(7, 7, 700, c4)
    for _ in range(7):
        t7.allow()
    res = []
    for _ in range(10):
        c4.advance(10)
        res.append(t7.allow())
    ck("7 per 700ms polled every 10ms", lambda: res == [False] * 9 + [True])
    c5 = ManualClock()
    t3 = TokenBucket(3, 3, 1000, c5)
    for _ in range(3):
        t3.allow()
    c5.advance(333)
    ck("one third not yet a token", lambda: t3.allow() is False and t3.remaining() == 0)
    c5.advance(1)
    ck("token after 334ms", lambda: t3.allow() is True)
    c5.advance(10_000)
    ck("capacity cap", lambda: t3.remaining() == 3 and [t3.allow() for _ in range(4)] == [True, True, True, False])

    # 4. bucket regressions
    c6 = ManualClock()
    t2 = TokenBucket(2, 1, 1000, c6)
    ck("cost above capacity refused", lambda: t2.allow(3) is False and t2.remaining() == 2)
    ck("cost zero rejected", lambda: raises(ValueError, t2.allow, 0))
    t2.allow(2)
    c6.advance(1500)
    ck("partial tokens not consumed", lambda: t2.allow(2) is False and t2.remaining() == 1)
    c6.advance(500)
    ck("cost 2 after refill", lambda: t2.allow(2) is True)
    ck("bad bucket settings", lambda: raises(ValueError, TokenBucket, 0, 1, 1)
       and raises(ValueError, TokenBucket, 1, 1, 0))

    # 5. window boundary and refused requests
    c7 = ManualClock()
    w = SlidingWindow(2, 1000, c7)
    ck("window allows limit", lambda: w.allow() and w.allow())
    c7.advance(999)
    ck("window full at 999", lambda: w.allow() is False)
    c7.advance(1)
    ck("window boundary at 1000", lambda: w.allow() is True and w.remaining() == 1)
    c8 = ManualClock()
    w2 = SlidingWindow(2, 1000, c8)
    w2.allow()
    w2.allow()
    spam = []
    for _ in range(9):
        c8.advance(100)
        spam.append(w2.allow())
    ck("spam refused", lambda: spam == [False] * 9)
    c8.advance(100)
    ck("refused requests not counted", lambda: w2.allow() is True and w2.allow() is True)
    c9 = ManualClock()
    w3 = SlidingWindow(3, 1000, c9)
    w3.allow(2)
    ck("window cost too big refused", lambda: w3.allow(2) is False and w3.remaining() == 1)
    ck("window cost fits", lambda: w3.allow(1) is True and w3.remaining() == 0)
    ck("window cost zero rejected", lambda: raises(ValueError, w3.allow, 0))
    ck("bad window settings", lambda: raises(ValueError, SlidingWindow, 0, 10))

    # 6. policies
    ck("10/s", lambda: parse_policy("10/s") == (10, 1000))
    ck("5/250ms", lambda: parse_policy("5/250ms") == (5, 250))
    ck("100/2m", lambda: parse_policy("100/2m") == (100, 120000))
    ck("1/h", lambda: parse_policy("1/h") == (1, 3600000))
    ck("bad policies", lambda: all(raises(ValueError, parse_policy, p) for p in ["", "10", "x/s", "0/s", "5/0s", "5/y"]))
    ck("unknown kind", lambda: raises(ValueError, make_limiter, "1/s", "leaky"))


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
