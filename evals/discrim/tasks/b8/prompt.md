# Bug report: `expensereport` produces empty and wrong expense reports

The repository contains `expensereport`, which turns a CSV expense export from the bank into per-category / per-month summaries (stdlib only, amounts are `decimal.Decimal`).

Public API: `from expensereport import Row, read_rows, to_amount, average, fmt, group_rows, GroupLine, Report, build_report, top, render_text, render_csv, between, in_categories, expenses_only`.

- `read_rows(text)` yields `Row(date, category, description, amount)` for each data line of the export.
- `build_report(rows, by="category")` accepts any iterable of `Row` (a list or the generator returned by `read_rows`) and returns `Report(by, groups, count, total)`, where `groups` is a list of `GroupLine(key, count, total, average)`. `by` is `"category"`, `"month"` (`YYYY-MM`) or `"year"`.
- `group_rows(rows, by="category")` returns `[(key, [rows...]), ...]`.
- `top(report, n)`, `render_text(report)`, `render_csv(report)` present a report.

## Intended behaviour

- A report has exactly one group per distinct key, ordered by key ascending, whatever order the rows come in. `group_rows` follows the same rule. `count` and `total` of the report cover all rows.
- Amounts in the export may use thousands separators (`"1,234.50"`), a `$` sign, a leading minus (`"-5.25"`) or accounting parentheses for negatives: `"(12.00)"` and `"($3.00)"` are -12.00 and -3.00 (refunds). An amount with an unbalanced parenthesis such as `"(12.00"` or `"12.00)"`, or that is not a number, raises `ValueError` from `to_amount`.
- `average(total, count)` is the exact quotient rounded to cents, half away from zero, returned as a `Decimal` with exactly two decimals: `average(Decimal("0.25"), 2) == Decimal("0.13")`, `average(Decimal("2.675"), 1) == Decimal("2.68")`, `average(Decimal("-0.25"), 2) == Decimal("-0.13")`, `str(average(Decimal("10"), 1)) == "10.00"`. A count of 0 or less raises `ValueError`. Each `GroupLine.average` is `average(group total, group count)`.
- `render_csv` prints the header `"<by>,count,total,average"` and one line per group with both amounts written with exactly two decimals and no separators, e.g. `food,2,0.25,0.13`.

## What users see

1. Reports built straight from `read_rows(...)` have no groups and a count of 0, although the total is right.
2. When the export is not sorted by category, a category shows up several times in the report.
3. Refunds written as `(12.00)` are added to the expenses instead of subtracted.
4. Averages are off by a cent for some groups (`0.125` becomes `0.12`), and `render_csv` sometimes prints averages such as `10.0`.

## Behaviour that must be preserved

- `read_rows`: the header names the columns `date`, `category`, `description`, `amount` in any order (missing columns raise `ValueError`), blank lines are skipped, a line with the wrong number of fields raises `ValueError`, dates are ISO, categories and descriptions are trimmed.
- `fmt(amount)` formats with two decimals and thousands separators (`fmt(Decimal("-1234.5")) == "-1,234.50"`).
- The lazy filters `between(rows, start=None, end=None)` (dates inclusive), `in_categories(rows, categories)` and `expenses_only(rows)` (amount > 0) keep yielding the matching rows; they can be chained and passed straight to `build_report`.
- `top(report, n)` returns the `n` groups with the largest totals; equal totals keep key order.
- `render_text` prints a header, one line per group and a final `TOTAL` line with the report count and total.
- Grouping by an unknown key raises `ValueError`.

Do not rename public functions, methods or parameters, and do not change their order. Keep the package stdlib only.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
