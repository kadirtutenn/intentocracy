# Task: cron expression "next fire time"

Create the file `cronnext.py` in the repository root. Put all code in that single file. The only module it may import is `datetime` (no third-party packages, no `calendar`, `time`, `re`, ...).

It must provide `next_fire(expr: str, after: datetime.datetime) -> datetime.datetime | None`. `after` is a naive datetime (no tzinfo). The function returns the earliest datetime `t` such that `t > after`, `t.second == 0`, `t.microsecond == 0`, and `t` matches the cron expression `expr`; it returns `None` if no such `t` exists before January 1 of year `after.year + 9`, or if the next match would be after `9999-12-31 23:59`. Any malformed expression raises `ValueError` (also when it would never match).

## Expression syntax

After removing leading and trailing whitespace, `expr` is either one of these macros (exact, lowercase) or exactly five fields separated by runs of spaces and/or tabs:

| macro | equivalent |
|---|---|
| `@yearly`, `@annually` | `0 0 1 1 *` |
| `@monthly` | `0 0 1 * *` |
| `@weekly` | `0 0 * * 0` |
| `@daily`, `@midnight` | `0 0 * * *` |
| `@hourly` | `0 * * * *` |

Any other text starting with `@` is malformed.

The fields, in order, with their allowed values:

| field | values |
|---|---|
| minute | 0-59 |
| hour | 0-23 |
| day of month | 1-31 |
| month | 1-12, or the names `JAN`..`DEC` |
| day of week | 0-7 where both 0 and 7 mean Sunday, 1 = Monday, ..., 6 = Saturday; or the names `SUN`..`SAT` |

A field is a comma-separated list of one or more items (no empty items). An item is one of:

- `*` — every value from the field minimum to the field maximum (for day of week that is 0-7).
- `V` — the single value V.
- `A-B` — every value from A to B inclusive. A must not be greater than B (`5-1` and `SAT-SUN` are malformed; `5-7` in day of week means Friday, Saturday and Sunday). There is no wrap-around.
- Any of the three forms above followed by `/S`: `*/S` and `A-B/S` take every S-th value starting at the first value of the range (`5-55/20` is 5, 25, 45; `*/15` in minutes is 0, 15, 30, 45). `V/S` means the range from V to the field maximum with step S (`1/10` in day of month is 1, 11, 21, 31; `1/3` in day of week is 1, 4, 7, that is Monday, Thursday and Sunday).

Values (V, A, B) are written as decimal numbers using ASCII digits only, or — only in the month and day-of-week fields — as the three-letter names, case-insensitively (`jan`, `Mon`, `FRI` all work, also inside ranges such as `MON-FRI` and before a step such as `MON/2`). Each value must lie within the field's allowed range. The step S is a decimal number of at least 1 (ASCII digits, no names); it may be larger than the range (`0-5/10` in minutes is just 0). Signs, decimals, spaces inside a field, and any other characters are malformed.

## Matching

A minute `t` matches when its minute, hour and month are in the respective sets and its day matches according to this rule:

- The day-of-month field is *restricted* if its text does not start with `*`; the same applies to the day-of-week field. So `*` and `*/2` are both unrestricted for this rule, while `1-31` is restricted.
- If **both** fields are restricted, the day matches if it is in the day-of-month set **or** its weekday is in the day-of-week set.
- Otherwise the day matches only if it is in the day-of-month set **and** its weekday is in the day-of-week set.

Examples: `0 0 13 * FRI` fires on every 13th and on every Friday; `0 0 */2 * MON` fires only on Mondays that fall on an odd day of the month.

Expressions that can never fire, such as `0 0 30 2 *`, are valid and return `None`; `0 0 29 2 *` fires only in leap years (Gregorian rule: 2100 is not a leap year).

## Performance

Every call, including ones that return `None`, must return within 0.5 seconds; searching minute by minute through nine years is too slow.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
