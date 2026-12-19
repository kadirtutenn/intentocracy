# Task: backtracking regular-expression engine

Create the file `minire.py` in the repository root. Put all code in that single file. **It must not import any module at all** (in particular not `re`, `sre_compile`, `sre_parse` or `_sre`) and must not use `eval`, `exec`, `compile` or `__import__`.

It must provide:

- `class RegexError(Exception)` — raised for every invalid pattern.
- `search(pattern: str, text: str)` — returns `None` if there is no match, otherwise a tuple `(start, end, groups)` where `text[start:end]` is the match and `groups` is a tuple with one entry per capturing group (in the order of their opening parentheses): `(gstart, gend)` for a group that captured, `None` for a group that did not take part in the match. The pattern is checked completely before matching, so an invalid pattern raises `RegexError` even when `text` is empty.

The syntax and behaviour closely follow Python's `re.search(pattern, text, re.ASCII)`, but this specification is authoritative wherever the two differ.

## Syntax

- **Literals**: every character except `\ . ^ $ | ? * + ( ) [` matches itself. `]` and `}` outside a character class are literals. `{` is a literal unless it starts a counted quantifier (see below).
- `.` matches any character except `\n`.
- `^` matches only at position 0 of the text. `$` matches at the end of the text, or just before a `\n` that is the last character of the text.
- **Escapes** (outside and inside classes): `\d` = `[0-9]`, `\w` = `[A-Za-z0-9_]`, `\s` = space, `\t`, `\n`, `\r`, `\f`, `\v` (ASCII only; non-ASCII digits and letters do not match), and their negations `\D`, `\W`, `\S`. `\n`, `\t`, `\r`, `\f`, `\v` are those control characters. A backslash followed by any character that is not an ASCII letter or digit is that character literally (`\.`, `\*`, `\\`, `\]`, `\-`, `\{`). Outside a class, `\1` .. `\9` are backreferences (one digit only). Every other backslash use is a `RegexError`: a trailing backslash, `\0`, a digit escape inside a class, and any ASCII letter not listed above (for example `\b`, `\A`, `\q`).
- **Character classes** `[...]`: a `^` directly after `[` negates the class. A `]` directly after `[` or `[^` is a literal member. `a-z` is an inclusive range; a `-` that is the first or last member is literal. Members may be the escapes above, including `\d \w \s \D \W \S`. A range whose start is greater than its end, or whose endpoint is a class escape such as `\d`, is a `RegexError`; so is a class without a closing `]`. A negated class matches any character, including `\n`, that is not a member.
- **Groups**: `(...)` is a capturing group, numbered 1, 2, ... by the position of its `(`. `(?:...)` is non-capturing. `(?` followed by anything other than `:` is a `RegexError`. Unbalanced parentheses are a `RegexError`. Empty groups `()` and empty alternatives (`a|`, `(|b)`) are allowed and match the empty string.
- **Alternation** `|` has the lowest precedence.
- **Quantifiers** follow an atom (a literal, `.`, escape, class, group or backreference): `*` (0 or more), `+` (1 or more), `?` (0 or 1), and the counted forms `{m}`, `{m,}`, `{,n}` (= `{0,n}`) and `{m,n}`, where `m` and `n` are decimal numbers. A `{` that does not begin exactly one of these four forms is a literal `{` (so `a{`, `a{1,2`, `a{x}`, `a{}` contain literal braces). `{m,n}` with `m > n` is a `RegexError`. Any quantifier may be followed by one `?` to make it lazy. A quantifier with nothing to repeat (at the start of the pattern or of a group or alternative) or applied to `^` or `$` is a `RegexError`; so is a quantifier directly after a quantifier (after the optional lazy `?`): `a**`, `a*??`, `a*+`, `a{2}{3}` are errors.
- **Backreference** `\N` matches exactly the text most recently captured by group N. It is a `RegexError` unless group N's closing parenthesis appears in the pattern before the backreference (so `\1` inside group 1 and references to non-existent groups are errors). At match time, a backreference to a group that has not captured anything fails to match.

## Matching semantics

- `search` tries start positions 0, 1, ..., `len(text)` in order and returns the first position at which the pattern matches; at that position the match returned is the first one found by backtracking in priority order.
- Priority order: alternatives are tried left to right; greedy quantifiers try as many iterations as possible first and give them back one at a time; lazy quantifiers try as few iterations as possible first and add them one at a time. (This is not "longest match": `a|ab` on `ab` matches `a`.)
- Captures: a group's value is the span of its most recent successful match along the current path. When the matcher backtracks, captures made on the abandoned path are undone. Entering a new iteration of a repeated group does not reset groups nested inside it: `(?:(a)|b)+` on `ab` returns group 1 as `(0, 1)`.
- Empty iterations: once a quantifier has its minimum number of iterations, an iteration that matches the empty string ends the repetition — that iteration (with its captures) is kept, and no further iteration is attempted after it. So `(a*)+` on `aa` gives group 1 = `(2, 2)`, `(a|)*` on `b` gives `(0, 0, ((0, 0),))`, and patterns like `(a*)*` always terminate.

The hidden tests use patterns of at most 40 characters and texts of at most 60 characters; every call must finish within 2 seconds.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
