# Task: arbitrary-precision decimal arithmetic with exact rounding

Create the file `bigdec.py` in the repository root. Put all code in that single file. **It must not import any module at all** (in particular not `decimal`, `fractions` or `math`), and must not use `float`, `eval`, `exec` or `__import__`. Use Python integers.

All numbers are passed in and returned as strings.

## Input syntax

A number string matches `[+-]? ( D+ ( "." D* )? | "." D+ ) ( [eE] [+-]? D+ )?` where `D` is an ASCII digit `0`-`9`. So `5.`, `.5`, `+.5e-3`, `-0`, `007.10` and `1E3` are valid; the empty string, `+`, `.`, `1e`, `e5`, `1.2.3`, `--1`, `1e+-2`, `inf`, `NaN`, `1_000`, `0x10`, strings with any whitespace, and non-ASCII digits are not. The exponent's absolute value must be at most 1000 (`1e1000` is valid, `1e1001` and `1e-1001` are not). Invalid number strings raise `ValueError`.

## Output form (canonical)

Every returned number string is canonical: plain digits with no exponent; a leading `-` only for negative non-zero values (never `-0`); no leading zeros in the integer part (a single `0` when the integer part is zero); a `.` followed by the fractional digits only if there are non-zero fractional digits, without trailing zeros. Examples: `-0.000` -> `0`, `1.2300e2` -> `123`, `1e-3` -> `0.001`, `+007.10` -> `7.1`, `.5` -> `0.5`, `-.5E+1` -> `-5`.

## Functions

- `normalize(a) -> str` — the canonical form of `a`.
- `compare(a, b) -> int` — `-1`, `0` or `1` comparing the numeric values (`compare('1.0', '1')` is 0).
- `add(a, b, prec)`, `sub(a, b, prec)`, `mul(a, b, prec)`, `div(a, b, prec)`, `sqrt(a, prec)` — compute the **exact** mathematical result (`a+b`, `a-b`, `a*b`, `a/b`, the non-negative square root of `a`) and round it **once** to `prec` significant digits using round-half-even: if the discarded part is exactly half a unit of the last kept digit, round so that the last kept digit is even; otherwise round to the nearest. The decision must use the exact result, not a truncated approximation: `div('1', '8', 2)` is `0.12`, `add('0.12500001', '0', 2)` is `0.13`, `sqrt('6.25', 1)` is `2`, `sqrt('6.2500000000000000000000001', 1)` is `3`. Rounding up can add a digit (`add('9.99', '0', 2)` is `10`, `add('99.5', '0', 2)` is `100`). A zero result is `0`. `prec` must be an `int` of at least 1, otherwise `ValueError`. `div` by zero raises `ZeroDivisionError` (also `0/0`). `sqrt` of a negative number raises `ValueError` (`-0` is zero, its root is `0`).
- `quantize(a, places, mode) -> str` — round `a` to `places` digits after the decimal point (`places` may be negative: `-2` rounds to a multiple of 100). `mode` is one of these exact strings, otherwise `ValueError`:
  - `HALF_EVEN`: nearest, exact halves to the even neighbour
  - `HALF_UP`: nearest, exact halves away from zero (`-2.5` -> `-3`)
  - `HALF_DOWN`: nearest, exact halves toward zero (`-2.5` -> `-2`)
  - `UP`: away from zero
  - `DOWN`: toward zero
  - `CEILING`: toward positive infinity (`-2.1` -> `-2`)
  - `FLOOR`: toward negative infinity (`-2.1` -> `-3`)

  If `a` already has at most `places` fractional digits, it is returned unchanged (canonical). A result that rounds to zero is `0`, never `-0` (`quantize('-0.4', 0, 'HALF_EVEN')` and `quantize('-0.1', 0, 'CEILING')` are `0`).

Results may be long (for example `mul('1e1000', '1e1000', 1)` is a 1 followed by 2000 zeros); that is expected.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
