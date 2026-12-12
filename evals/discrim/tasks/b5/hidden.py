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
    from flow import (Order, Inventory, InsufficientStock, GuardError, InvalidTransition,
                      events_from, summary, timeline)

    # 1. isolation and restore
    inv = Inventory({"lamp": 10})
    a = Order("A", {"lamp": 1}, inv)
    a.fire("submit", "ann")
    b = Order("B", {"lamp": 1}, inv)
    ck("new order empty history", lambda: b.history() == [] and b.state == "draft")
    saved = [("draft", "submitted", "submit", "ann")]
    r1 = Order("R1", {"lamp": 1}, inv, history=saved)
    r2 = Order("R2", {"lamp": 1}, inv, history=saved)
    ck("restored state", lambda: r1.state == "submitted" and r2.state == "submitted")
    r1.fire("approve", "bob")
    ck("restore keeps own copy", lambda: len(saved) == 1 and len(r2.history()) == 1 and len(r1.history()) == 2)
    ck("other order unaffected", lambda: a.history() == [("draft", "submitted", "submit", "ann")])

    # 2. four eyes
    o = Order("F", {"lamp": 1}, Inventory({"lamp": 5}))
    o.fire("submit", "ann")
    ck("submitter cannot approve (can)", lambda: o.can("approve", "ann") is False)
    ck("submitter cannot approve (fire)", lambda: raises(GuardError, o.fire, "approve", "ann"))
    ck("failed approve leaves state", lambda: o.state == "submitted" and len(o.history()) == 1)
    o.fire("reject", "bob")
    o.fire("reopen", "ann")
    o.fire("submit", "carl")
    ck("latest submitter refused", lambda: o.can("approve", "carl") is False
       and raises(GuardError, o.fire, "approve", "carl"))
    ck("earlier submitter may approve", lambda: o.can("approve", "ann") is True)
    ck("earlier submitter approves", lambda: o.fire("approve", "ann") == "approved")

    # 3. stock: failed ship
    w = Inventory({"x": 5, "y": 1})
    s = Order("S", {"x": 3, "y": 2}, w, history=[("draft", "submitted", "submit", "ann"),
                                                  ("submitted", "approved", "approve", "bob")])
    ck("can ship false when short", lambda: s.can("ship", "dan") is False)
    ck("can() reserves nothing", lambda: w.reserved("x") == 0 and w.reserved("y") == 0)
    ck("ship short raises GuardError", lambda: raises(GuardError, s.fire, "ship", "dan"))
    ck("failed ship reserves nothing", lambda: w.reserved("x") == 0 and w.available("x") == 5)
    ck("failed ship keeps state", lambda: s.state == "approved" and len(s.history()) == 2)

    # 4. stock: successful ship
    w.restock("y", 1)
    ck("can ship true", lambda: s.can("ship", "dan") is True and s.can("ship", "dan") is True)
    ck("can() still reserves nothing", lambda: w.reserved("x") == 0 and w.reserved("y") == 0)
    ck("ship succeeds", lambda: s.fire("ship", "dan") == "shipped")
    ck("ship reserves once", lambda: w.reserved("x") == 3 and w.reserved("y") == 2)
    ck("available after ship", lambda: w.available("x") == 2 and w.available("y") == 0)
    ck("undo ship", lambda: s.undo() == "approved" and s.state == "approved")
    ck("undo releases", lambda: w.reserved("x") == 0 and w.reserved("y") == 0)
    ck("ship again", lambda: s.fire("ship", "dan") == "shipped")
    ck("deliver", lambda: s.fire("deliver", "eve") == "delivered")
    ck("cannot undo final", lambda: raises(InvalidTransition, s.undo) and s.state == "delivered")
    ck("reservation kept after deliver", lambda: w.reserved("x") == 3)

    # 5. invalid transitions
    d = Order("D", {"lamp": 1}, inv)
    ck("invalid transition raises", lambda: raises(InvalidTransition, d.fire, "ship", "ann"))
    ck("can impossible is False", lambda: d.can("approve", "bob") is False)
    ck("undo empty raises", lambda: raises(InvalidTransition, d.undo))
    d.fire("cancel", "ann")
    ck("cancel final", lambda: raises(InvalidTransition, d.undo) and d.state == "cancelled")

    # 6. timeline is a view
    t = Order("T", {"lamp": 1}, Inventory({"lamp": 3}))
    t.fire("submit", "ann")
    t.fire("approve", "bob")
    want = ["approve: submitted -> approved (bob)", "submit: draft -> submitted (ann)"]
    ck("timeline newest first", lambda: timeline(t) == want)
    ck("timeline twice", lambda: timeline(t) == want)
    ck("history order after timeline", lambda: t.history() == [("draft", "submitted", "submit", "ann"),
                                                              ("submitted", "approved", "approve", "bob")])
    ck("undo after timeline", lambda: t.undo() == "submitted" and t.state == "submitted")
    ck("history after undo", lambda: t.history() == [("draft", "submitted", "submit", "ann")])

    # 7. regressions
    sm = summary([a, b, o, d, t])
    ck("summary counts", lambda: sm["submitted"] == 2 and sm["draft"] == 1 and sm["approved"] == 1
       and sm["cancelled"] == 1 and sm["shipped"] == 0 and sm["delivered"] == 0)
    ck("summary keys", lambda: sorted(sm) == ["approved", "cancelled", "delivered", "draft",
                                              "rejected", "shipped", "submitted"])
    ck("events_from", lambda: events_from("submitted") == ["approve", "cancel", "reject"])
    iv = Inventory({"q": 1})
    ck("reserve short raises", lambda: raises(InsufficientStock, iv.reserve, "q", 2))
    ck("release too much raises", lambda: raises(ValueError, iv.release, "q", 1))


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
