"""Building and rendering expense reports."""

from collections import namedtuple
from decimal import Decimal

from .group import group_rows
from .money import average, fmt

GroupLine = namedtuple("GroupLine", "key count total average")
Report = namedtuple("Report", "by groups count total")


def build_report(rows, by="category"):
    """Summarise rows (any iterable of Row) per group."""
    rows = list(rows)
    total = sum((row.amount for row in rows), Decimal("0"))
    count = 0
    groups = []
    for key, items in group_rows(rows, by):
        group_total = sum((row.amount for row in items), Decimal("0"))
        groups.append(GroupLine(key, len(items), group_total, average(group_total, len(items))))
        count += len(items)
    return Report(by, groups, count, total)


def top(report, n):
    """The `n` groups with the largest totals; equal totals keep key order."""
    return sorted(report.groups, key=lambda g: g.total, reverse=True)[:n]


def render_text(report):
    """Fixed-width table: one line per group, then a TOTAL line."""
    width = max([len(report.by)] + [len(g.key) for g in report.groups] + [5])
    lines = ["%-*s %6s %14s %12s" % (width, report.by.upper(), "COUNT", "TOTAL", "AVERAGE")]
    for g in report.groups:
        lines.append("%-*s %6d %14s %12s" % (width, g.key, g.count, fmt(g.total), fmt(g.average)))
    lines.append("%-*s %6d %14s" % (width, "TOTAL", report.count, fmt(report.total)))
    return "\n".join(lines)


def render_csv(report):
    """key,count,total,average lines with a header; amounts without separators."""
    out = ["%s,count,total,average" % report.by]
    for g in report.groups:
        out.append("%s,%d,%s,%s" % (g.key, g.count, g.total.quantize(Decimal("0.01")), g.average))
    return "\n".join(out)
