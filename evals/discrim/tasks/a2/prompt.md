# Task: calendar arithmetic without the datetime module

Create the file `caldate.py` in the repository root. Put all code in that single file. **It must not import any module at all** (no `datetime`, `time`, `calendar`, or anything else) and must not use `__import__`, `eval` or `exec`.

## Dates

All dates are strings in the form `YYYY-MM-DD` in the proleptic Gregorian calendar (the Gregorian leap-year rule applied to all years: a year is a leap year if it is divisible by 4, except years divisible by 100 that are not divisible by 400; so 2000 is a leap year and 1900 is not). The supported range is `0001-01-01` to `9999-12-31` inclusive. `0001-01-01` is a Monday.

A date string is valid only if it is exactly 10 characters long, characters 1-4, 6-7 and 9-10 are ASCII digits `0`-`9` (other Unicode digits are not accepted), characters 5 and 8 are `-`, the year is 1..9999, the month is 1..12 and the day exists in that month. No surrounding whitespace or sign is allowed.

Every function below raises `ValueError` when any date argument is not a valid date string, and whenever a resulting date would fall outside the supported range. All returned dates use the same `YYYY-MM-DD` format, zero-padded.

## Functions

- `parse(s) -> tuple[int, int, int]` — returns `(year, month, day)` for a valid date string.
- `weekday(s) -> int` — Monday = 0 ... Sunday = 6.
- `add_days(s, n) -> str` — the date `n` days after `s` (`n` may be negative or zero).
- `days_between(a, b) -> int` — the number of days from `a` to `b` (negative if `b` is earlier).
- `add_months(s, n) -> str` — move `n` calendar months (`n` may be negative or zero) keeping the day of month; if that day does not exist in the target month, use the last day of the target month. The result is computed directly from `s` (`add_months('2024-01-31', 1)` is `'2024-02-29'` and `add_months('2024-01-31', 2)` is `'2024-03-31'`).
- `iso_week(s) -> tuple[int, int, int]` — the ISO 8601 week date `(iso_year, week, iso_weekday)`: weeks start on Monday, `iso_weekday` is 1 (Monday) .. 7 (Sunday), week 1 of an ISO year is the week that contains that year's first Thursday, and the ISO year of a date is the calendar year of the Thursday of its week. For example `2021-01-01` is `(2020, 53, 5)` and `2024-12-30` is `(2025, 1, 1)`.
- `nth_weekday(year, month, wd, n) -> str | None` — the `n`-th weekday `wd` (0 = Monday .. 6 = Sunday) of the given month. `n` is 1..5 counting from the start of the month, or -1..-5 counting from the end (-1 is the last one). Return `None` if that occurrence does not exist (for example a 5th Monday in a month that has only four). Raise `ValueError` if `n` is 0 or `|n| > 5`, if `wd` is not in 0..6, if `month` is not in 1..12, or if `year` is not in 1..9999.
- `business_days(a, b, holidays=()) -> int` — the number of dates `d` with `a <= d < b` that fall on Monday..Friday and are not in `holidays` (an iterable of date strings; every entry must be valid, entries may repeat, entries on weekends or outside the range have no effect). If `b` is earlier than `a`, return `-business_days(b, a, holidays)`. This function must not walk the range day by day: a call spanning `0001-01-01` to `9999-12-31` with no holidays must return in well under a second (the cost may grow with the number of holidays).

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
