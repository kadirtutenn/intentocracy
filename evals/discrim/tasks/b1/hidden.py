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
    except Exception as e:  # a crash is a failed assertion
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
    from stockbook import (Ledger, InsufficientStock, PriceError, format_cents,
                           parse_price, split_evenly, stock_report, load_lines)

    # 1. price parsing
    for text, cents in [("4.35", 435), ("0.29", 29), ("19.99", 1999), ("12", 1200),
                        ("12.5", 1250), (" 3.10 ", 310), ("1000000.01", 100000001), ("0.07", 7)]:
        ck("parse_price(%r) == %d" % (text, cents), lambda t=text, c=cents: parse_price(t) == c)
    for bad in ["", "-1", "+1", "1.234", "abc"]:
        ck("parse_price(%r) raises PriceError" % bad, lambda b=bad: raises(PriceError, parse_price, b))
    ck("PriceError is a ValueError", lambda: issubclass(PriceError, ValueError))

    # 2. SKUs and ledgers are independent
    a = Ledger()
    a.receive("A", 10, "1.00")
    a.receive("B", 5, "2.00")
    ck("on_hand A == 10", lambda: a.on_hand("A") == 10)
    ck("on_hand B == 5", lambda: a.on_hand("B") == 5)
    ck("valuation A == 1000", lambda: a.valuation("A") == 1000)
    ck("valuation() == 2000", lambda: a.valuation() == 2000)
    b = Ledger()
    ck("fresh ledger has no stock", lambda: b.on_hand("A") == 0 and b.valuation() == 0)
    b.receive("C", 1, "4.35")
    ck("fresh ledger valuation 435", lambda: b.valuation() == 435 and a.valuation() == 2000)

    # 3. FIFO, events, insufficient stock
    f = Ledger()
    f.receive("A", 5, "1.00")
    f.receive("A", 5, "2.00")
    ck("FIFO cost of 7 == 900", lambda: f.sell("A", 7, "3.00") == 900)
    ck("on_hand after sale == 3", lambda: f.on_hand("A") == 3)
    ck("valuation after sale == 600", lambda: f.valuation("A") == 600)
    ck("margin == 1200", lambda: f.margin("A") == 1200)
    expected = [("receive", "A", 5, 100), ("receive", "A", 5, 200), ("sell", "A", 7, 300)]
    ck("events keep received quantities", lambda: [tuple(e) for e in f.events()] == expected)
    ck("insufficient stock raises", lambda: raises(InsufficientStock, f.sell, "A", 4, "3.00"))
    ck("failed sale leaves stock", lambda: f.on_hand("A") == 3 and f.valuation("A") == 600)
    ck("failed sale leaves events", lambda: [tuple(e) for e in f.events()] == expected)
    f.sell("A", 3, "1.00")
    ck("events after selling out", lambda: [tuple(e) for e in f.events()][:2] == expected[:2]
       and tuple(f.events()[-1]) == ("sell", "A", 3, 100))
    ck("sold out on_hand 0", lambda: f.on_hand("A") == 0 and f.valuation("A") == 0)

    # 4. formatting
    for cents, text in [(-50, "-0.50"), (-123456, "-1,234.56"), (-5, "-0.05"), (-100, "-1.00"),
                        (0, "0.00"), (5, "0.05"), (123456, "1,234.56")]:
        ck("format_cents(%d) == %r" % (cents, text), lambda c=cents, t=text: format_cents(c) == t)

    r = Ledger()
    r.receive("ZED", 2, "5.00")
    r.sell("ZED", 1, "4.50")
    r.receive("ALPHA", 1, "1.00")
    rep = stock_report(r)
    lines = rep.splitlines()
    ck("report shows -0.50", lambda: "-0.50" in rep and "-1.50" not in rep)
    ck("report layout", lambda: len(lines) == 4 and lines[1].startswith("ALPHA")
       and lines[2].startswith("ZED") and lines[3].startswith("TOTAL"))

    # 5. regressions
    led = Ledger()
    n = load_lines(led, "# stock\nreceive,X,3,0.29\n\nsell,X,1,1.00\n")
    ck("load_lines count", lambda: n == 2)
    ck("load_lines effect", lambda: led.on_hand("X") == 2 and led.valuation("X") == 58)
    ck("split_evenly", lambda: split_evenly(100, 3) == [34, 33, 33])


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
