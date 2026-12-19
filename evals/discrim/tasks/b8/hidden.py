import datetime
import os
import signal
import sys
from decimal import Decimal as D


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


EXPORT = """amount,date,category,description
12.00,2026-03-01,food,lunch
"1,234.50",2026-04-02, travel ,flight

(12.00),2026-03-03,food,refund
0.25,2026-03-04,misc,stamp
$30.00,2026-04-05,food,dinner
0.00,2026-04-06,misc,nothing
"($3.00)",2026-05-01,travel,taxi refund
"""


def main():
    from expensereport import (Row, read_rows, to_amount, average, fmt, group_rows, GroupLine,
                               build_report, top, render_text, render_csv, between, in_categories,
                               expenses_only)

    # 1. generators are consumed once
    rep = build_report(read_rows(EXPORT))
    ck("count from generator", lambda: rep.count == 7)
    ck("total from generator", lambda: rep.total == D("1261.75"))
    ck("groups from generator", lambda: [g.key for g in rep.groups] == ["food", "misc", "travel"])
    ck("food group", lambda: rep.groups[0] == GroupLine("food", 3, D("30.00"), D("10.00")))
    ck("misc group", lambda: rep.groups[1] == GroupLine("misc", 2, D("0.25"), D("0.13")))
    ck("travel group", lambda: rep.groups[2] == GroupLine("travel", 2, D("1231.50"), D("615.75")))
    rows = list(read_rows(EXPORT))
    ck("list input same as generator", lambda: build_report(rows) == rep and build_report(rows) == rep)

    # 2. grouping unsorted input
    gr = group_rows(rows)
    ck("group_rows one per key", lambda: [k for k, _ in gr] == ["food", "misc", "travel"])
    ck("group_rows sizes", lambda: [len(v) for _, v in gr] == [3, 2, 2])
    mrep = build_report(iter(rows), by="month")
    ck("by month", lambda: [(g.key, g.count) for g in mrep.groups] == [("2026-03", 3), ("2026-04", 3), ("2026-05", 1)])
    ck("by month totals", lambda: [g.total for g in mrep.groups] == [D("0.25"), D("1264.50"), D("-3.00")])
    ck("by year", lambda: [(g.key, g.count) for g in build_report(rows, by="year").groups] == [("2026", 7)])
    ck("unknown grouping", lambda: raises(ValueError, build_report, rows, "weekday"))

    # 3. amounts
    for text, want in [("(12.00)", D("-12.00")), ("($3.00)", D("-3.00")), ("$1,234.50", D("1234.50")),
                       ("-5.25", D("-5.25")), (" 7 ", D("7")), ("1,000", D("1000"))]:
        ck("to_amount(%r)" % text, lambda t=text, w=want: to_amount(t) == w)
    for bad in ["(12.00", "12.00)", "abc", "", "((1))"]:
        ck("to_amount(%r) raises" % bad, lambda b=bad: raises(ValueError, to_amount, b))
    ck("refund in rows", lambda: rows[2].amount == D("-12.00") and rows[2].description == "refund")

    # 4. averages
    ck("avg 0.25/2", lambda: average(D("0.25"), 2) == D("0.13"))
    ck("avg 2.675/1", lambda: average(D("2.675"), 1) == D("2.68"))
    ck("avg -0.25/2", lambda: average(D("-0.25"), 2) == D("-0.13"))
    ck("avg two decimals", lambda: str(average(D("10"), 1)) == "10.00" and str(average(D("1"), 3)) == "0.33")
    ck("avg 1.005/1", lambda: average(D("1.005"), 1) == D("1.01"))
    ck("avg count 0", lambda: raises(ValueError, average, D("1"), 0))
    csv_lines = render_csv(rep).splitlines()
    ck("render_csv", lambda: csv_lines == ["category,count,total,average", "food,3,30.00,10.00",
                                           "misc,2,0.25,0.13", "travel,2,1231.50,615.75"])

    # 5. regressions
    win = build_report(between(read_rows(EXPORT), datetime.date(2026, 3, 3), datetime.date(2026, 4, 5)))
    ck("between inclusive", lambda: win.count == 4 and [g.key for g in win.groups] == ["food", "misc", "travel"])
    exp = build_report(expenses_only(read_rows(EXPORT)))
    ck("expenses_only chain", lambda: exp.count == 4 and exp.total == D("1276.75")
       and [(g.key, g.count) for g in exp.groups] == [("food", 2), ("misc", 1), ("travel", 1)])
    cat = build_report(in_categories(expenses_only(read_rows(EXPORT)), ["food"]), by="month")
    ck("in_categories chain", lambda: [(g.key, g.total) for g in cat.groups] == [("2026-03", D("12.00")), ("2026-04", D("30.00"))])
    ck("fmt", lambda: fmt(D("-1234.5")) == "-1,234.50" and fmt(D("0")) == "0.00")
    text = render_text(rep).splitlines()
    ck("render_text layout", lambda: len(text) == 5 and text[-1].split()[:3] == ["TOTAL", "7", "1,261.75"])
    ck("render_text group line", lambda: text[3].split() == ["travel", "2", "1,231.50", "615.75"])
    tied = build_report([Row(datetime.date(2026, 1, 1), c, "", D(a))
                         for c, a in [("b", "5"), ("a", "5"), ("c", "9"), ("d", "1")]])
    ck("top ties keep key order", lambda: [g.key for g in top(tied, 3)] == ["c", "a", "b"])
    ck("header any order + trimmed", lambda: rows[1].category == "travel" and rows[1].date == datetime.date(2026, 4, 2))
    ck("missing column", lambda: raises(ValueError, lambda: list(read_rows("date,category,amount\n2026-01-01,a,1\n"))))
    ck("wrong field count", lambda: raises(ValueError, lambda: list(read_rows("date,category,description,amount\n2026-01-01,a,1\n"))))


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
