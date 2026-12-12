# Task: exact arithmetic expression evaluator

Create the file `exprcalc.py` in the repository root. Put all code in that single file.

It must provide:

- `class ExprError(Exception)` — every error raised by the evaluator is an `ExprError` with an integer attribute `pos`.
- `evaluate(src: str) -> fractions.Fraction` — parses and evaluates `src` and returns the exact result as a `fractions.Fraction` (always a `Fraction`, also for integer results).

The only module `exprcalc.py` may import is `fractions`. It must not use `eval`, `exec`, `compile` or `__import__`.

## Tokens

- Spaces and tabs between tokens are ignored.
- A **number** is one or more ASCII digits `0-9`, optionally followed by a `.` and one or more ASCII digits. Its value is the exact decimal value (`0.1` is exactly 1/10, `007.50` is 15/2). A number never starts with `.`.
- A **name** is one or more lowercase ASCII letters `a-z`.
- The operator and punctuation tokens are `+ - * / ^ ( ) ,`.
- Any other character (including uppercase letters, and a `.` that is not inside a number) is an invalid character.

## Syntax and meaning

Precedence, from loosest to tightest binding:

1. binary `+` and `-`, left-associative (`10-4-3` is 3)
2. binary `*` and `/`, left-associative (`64/4/2` is 8)
3. prefix (unary) `+` and `-`, which may be repeated (`--3` is 3, `+-+1` is -1) and may follow a binary operator (`2*-3` is -6)
4. `^` (power), right-associative (`2^3^2` is 512)

Unary minus binds less tightly than `^`: `-2^2` is -4 and `(-2)^2` is 4. The right operand of `^` may itself start with unary signs, and that sign applies to the whole power on its right: `2^-2` is 1/4, `2^-2^2` is 2^(-(2^2)) = 1/16, `-2^-2` is -1/4.

Parentheses group as usual. A function call is a name, optionally followed by whitespace, then `(`, one or more comma-separated argument expressions, and `)`. An empty argument list (`min()`) is a syntax error. There is no implicit multiplication (`2(3)` and `2 3` are errors).

Functions (exactly these names):

| call | result |
|---|---|
| `abs(x)` | absolute value |
| `floor(x)` | greatest integer <= x |
| `ceil(x)` | smallest integer >= x |
| `round(x)` | x rounded to the nearest integer; exact halves round away from zero (`round(2.5)` = 3, `round(-2.5)` = -3) |
| `round(x, n)` | x rounded to `n` decimal places with the same half-away-from-zero rule, computed exactly (`round(2.675, 2)` = 2.68); `n` may be negative (`round(1250, -2)` = 1300); `n` must have an integer value |
| `min(x1, ..., xk)` / `max(x1, ..., xk)` | smallest / largest argument, k >= 1 |

Power `a ^ b`: `b` must have an integer value (`2^(4/2)` is fine and equals 4), `|b|` must be at most 1000, and `0 ^ b` with `b < 0` is an error. `0^0` is 1.

## Errors and the `pos` attribute

The whole input is parsed before anything is evaluated, so a syntax error anywhere in the input always wins over any evaluation error.

**Syntax errors** are reported for the first problem found when reading left to right:

- In general `pos` is the index of the start of the first token that cannot continue a valid expression, or `len(src)` if the input ends too early (so `""` gives 0, `"   "` gives 3, `"(1+2"` gives 4, `"1+"` gives 2, `"2(3)"` gives 1, `"2 3"` gives 2, `"1+2)"` gives 3).
- An invalid character counts as a token at its own index (`"1 # 2"` gives 2, `".5"` gives 0, `"1.2.3"` gives 3).
- A number whose `.` is not followed by a digit is an error at the index just after the `.` (`"1."` gives 2, `"1.x"` gives 2).
- A name that is not followed by `(` is an error at the next token (`"pi*2"` gives 2, `"pi"` gives 2).
- A name followed by `(` that is not one of the functions above is an error at the start of the name; this is detected when the name is read, before its arguments.
- A call with the wrong number of arguments is an error at the start of the function name; this is detected when the call's closing `)` is read.

**Evaluation errors** happen only for inputs that parsed successfully. Evaluation computes the left operand completely before the right operand, and function arguments from left to right; the first evaluation error raised wins.

- division by zero: `pos` is the index of the `/`
- a forbidden power (non-integer exponent, `|exponent| > 1000`, or zero to a negative power): `pos` is the index of the `^`
- `round(x, n)` with a non-integer `n`: `pos` is the start of the name `round`

No other exception type may escape from `evaluate`.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
