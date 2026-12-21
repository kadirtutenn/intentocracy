import os
import signal
import sys
from datetime import datetime, timedelta, timezone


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


def T(h, m, day=5):
    return datetime(2026, 1, day, h, m)


def main():
    from cronlite import Scheduler, agenda, render_agenda, parse_every, dump, load

    # parse_every regressions
    ck("15m", lambda: parse_every("15m") == timedelta(minutes=15))
    ck("2h", lambda: parse_every("2h") == timedelta(hours=2))
    ck("1d", lambda: parse_every("1d") == timedelta(days=1))
    for bad in ["0m", "15", "m", "15x", "-5m"]:
        ck("parse_every(%r) raises" % bad, lambda b=bad: raises(ValueError, parse_every, b))

    # due boundary
    s = Scheduler()
    s.add("a", "15m", T(10, 0))
    ck("due at exact start", lambda: s.due(T(10, 0)) == ["a"])
    ck("not due just before", lambda: s.due(T(10, 0) - timedelta(microseconds=1)) == [])

    # time zones
    plus3 = timezone(timedelta(hours=3))
    minus5 = timezone(timedelta(hours=-5))
    z = Scheduler()
    z.add("tz", "1h", datetime(2026, 1, 5, 13, 0, tzinfo=plus3))
    ck("aware start converted", lambda: z.next_run("tz") == T(10, 0))
    ck("aware now -05:00 is due", lambda: z.due(datetime(2026, 1, 5, 5, 0, tzinfo=minus5)) == ["tz"])
    ck("naive 09:59 not due", lambda: z.due(T(9, 59)) == [])
    ck("aware UTC now is due", lambda: z.due(datetime(2026, 1, 5, 10, 0, tzinfo=timezone.utc)) == ["tz"])
    ck("aware run_pending", lambda: z.run_pending(datetime(2026, 1, 5, 13, 30, tzinfo=plus3)) == ["tz"])
    ck("history stored as naive UTC", lambda: z.history("tz") == [T(10, 30)] and z.next_run("tz") == T(11, 0))

    # ordering
    o = Scheduler()
    o.add("low", "1h", T(9, 0))
    o.add("high", "1h", T(9, 0), priority=5)
    o.add("low2", "1h", T(9, 0))
    o.add("early", "1h", T(8, 0))
    ck("due ordering", lambda: o.due(T(9, 0)) == ["early", "high", "low", "low2"])

    # run_pending: grid alignment, no double run
    r = Scheduler()
    r.add("a", "15m", T(10, 0))
    ck("run late returns name", lambda: r.run_pending(T(10, 7)) == ["a"])
    ck("next run stays on grid", lambda: r.next_run("a") == T(10, 15))
    ck("not due before next grid", lambda: r.run_pending(T(10, 14)) == [])
    ck("runs on grid time", lambda: r.run_pending(T(10, 15)) == ["a"])
    ck("next after on-grid run", lambda: r.next_run("a") == T(10, 30))
    ck("no double run at same instant", lambda: r.due(T(10, 15)) == [] and r.run_pending(T(10, 15)) == [])
    ck("missed runs collapse", lambda: r.run_pending(T(11, 5)) == ["a"] and r.next_run("a") == T(11, 15))
    ck("history", lambda: r.history("a") == [T(10, 7), T(10, 15), T(11, 5)])
    h = r.history("a")
    h.append(T(23, 0))
    ck("history is a copy", lambda: len(r.history("a")) == 3)

    # pause / resume
    p = Scheduler()
    p.add("p", "15m", T(10, 0))
    p.pause("p")
    ck("paused not due", lambda: p.due(T(10, 30)) == [])
    ck("paused next_run None", lambda: p.next_run("p") is None)
    p.resume("p", T(11, 0))
    ck("resume on grid keeps slot", lambda: p.next_run("p") == T(11, 0))
    ck("resumed due on grid", lambda: p.due(T(11, 0)) == ["p"])
    p.pause("p")
    p.resume("p", T(11, 1))
    ck("resume off grid", lambda: p.next_run("p") == T(11, 15))
    p.pause("p")
    p.resume("p", T(8, 0))
    ck("resume before start", lambda: p.next_run("p") == T(10, 0))
    p.pause("p")
    p.resume("p", datetime(2026, 1, 5, 14, 0, tzinfo=plus3))
    ck("resume with aware now", lambda: p.next_run("p") == T(11, 0))

    # agenda is read-only and ordered
    g = Scheduler()
    g.add("a", "15m", T(10, 0))
    g.add("b", "1h", T(10, 0), priority=5)
    g.add("c", "15m", T(10, 0))
    g.pause("c")
    want = [(T(10, 0), "b"), (T(10, 0), "a"), (T(10, 15), "a"), (T(10, 30), "a"), (T(10, 45), "a")]
    ck("agenda contents", lambda: agenda(g, T(10, 0), T(11, 0)) == want)
    ck("agenda repeatable", lambda: agenda(g, T(10, 0), T(11, 0)) == want)
    ck("agenda leaves next_run", lambda: g.next_run("a") == T(10, 0) and g.next_run("b") == T(10, 0))
    ck("due after agenda", lambda: g.due(T(10, 0)) == ["b", "a"])
    ck("agenda window start", lambda: agenda(g, T(10, 20), T(10, 50)) == [(T(10, 30), "a"), (T(10, 45), "a")])
    text = render_agenda(g, T(10, 0), T(10, 30))
    ck("render_agenda lines", lambda: len(text.splitlines()) == 3)
    ck("render after render", lambda: g.due(T(10, 0)) == ["b", "a"])
    ck("render empty", lambda: render_agenda(Scheduler(), T(10, 0), T(11, 0)) == "(nothing scheduled)")

    # regressions
    d = Scheduler()
    d.add("x", "1h", T(10, 0))
    ck("duplicate name", lambda: raises(ValueError, d.add, "x", "1h", T(10, 0)))
    d.add("y", "2h", T(9, 0), priority=2)
    d.run_pending(T(10, 0))
    d.pause("x")
    d2 = load(dump(d))
    ck("dump/load order", lambda: [j.name for j in d2.jobs()] == ["x", "y"])
    ck("dump/load state", lambda: d2.next_run("x") is None and d2.next_run("y") == T(11, 0)
       and d2.history("y") == [T(10, 0)] and d2.history("x") == [T(10, 0)])
    d2.resume("x", T(12, 0))
    ck("dump/load priority", lambda: d2.due(T(13, 0)) == ["y", "x"])
    d.remove("x")
    ck("remove", lambda: [j.name for j in d.jobs()] == ["y"])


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
