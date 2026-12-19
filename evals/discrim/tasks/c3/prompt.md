# `sqlb`: IN lists, NULL comparisons, COUNT, GROUP BY and HAVING

The repository contains `sqlb/`, a small dialect-aware SELECT builder:
`expr.py` (expression nodes), `compiler.py` (the compilation context and its
parameter binding), `dialect.py` (SQLite `?` and Postgres `$n` placeholders,
identifier quoting) and `builder.py` (`Select`). Read the module docstrings:
the guarantees written there are part of this task.

Add the following:

1. `Col.in_(values)` and `Col.not_in(values)`. `values` is any iterable; it
   is read exactly once, when `in_`/`not_in` is called, so generators work and
   later changes to a list that was passed in do not change the condition.
   They render as `"age" IN (?, ?, ?)` and `"age" NOT IN (?, ?, ?)` (with the
   dialect's placeholders), every value bound as a parameter. With no values,
   `in_` renders `1 = 0` and `not_in` renders `1 = 1`, binding nothing. The
   result is a condition like any other (`&`, `|`, `~`, `where`, `having`).
2. NULL comparisons: comparing a value expression with `None` using `==`
   renders `"boss" IS NULL` and using `!=` renders `"boss" IS NOT NULL`;
   neither binds a parameter. `<`, `<=`, `>`, `>=` and `like` with `None`
   raise `TypeError`. Also add `is_null()` and `is_not_null()` methods with the
   same rendering.
3. `count(expr=None)`, exported from the `sqlb` package: renders `COUNT(*)`
   without an argument and `COUNT("col")` for a column (a column name string
   is accepted, as elsewhere in the builder). It is a value expression like
   `Col`: it supports the comparison operators, `in_`/`not_in` and NULL
   comparisons, and can be used in `columns()`, `order_by()`, `group_by()` and
   `having()`.
4. `Select.group_by(*cols)` (column names or expressions; repeated calls
   append) and `Select.having(cond)` (repeated calls are combined with AND, in
   call order, like `where`). The clause order becomes SELECT, FROM, WHERE,
   GROUP BY, HAVING, ORDER BY, LIMIT, OFFSET. `compile()` raises `ValueError`
   when a query has a HAVING condition but no GROUP BY.
5. Every guarantee documented in `builder.py`, `expr.py` and `compiler.py`
   must keep holding with the new features, on both dialects. Existing
   rendering must not change.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
