import sys
from decimal import Decimal

from expensereport import build_report, read_rows

EXPORT = """date,category,description,amount
2026-03-01,food,lunch,12.00
2026-03-02,food,dinner,30.00
2026-03-02,travel,taxi,25.00
"""

report = build_report(read_rows(EXPORT))
keys = [g.key for g in report.groups]
if keys != ["food", "travel"] or report.total != Decimal("67.00") or report.count != 3:
    print("FAIL: report has groups %r, count %r, total %r" % (keys, report.count, report.total))
    sys.exit(1)
print("ok")
