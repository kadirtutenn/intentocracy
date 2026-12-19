"""Expression tree.

All nodes are immutable. Rendering goes through compile(ctx) and binds every
value with ctx.param() (see compiler.py) -- never by formatting values or
placeholders into the SQL text directly.

Rendering conventions:
    comparison      "col" = ?          (operators: = <> < <= > >=, LIKE)
    AND / OR        (a AND b)          always parenthesised
    NOT             NOT (a)
    IN              "col" IN (?, ?)    empty: 1 = 0 (NOT IN: 1 = 1)
    NULL            "col" IS NULL / "col" IS NOT NULL
    COUNT           COUNT(*) / COUNT("col")
"""


class Node:
    __slots__ = ()

    def compile(self, ctx):
        raise NotImplementedError


class Cond(Node):
    """A boolean expression; combine with &, | and ~."""
    __slots__ = ()

    def __and__(self, other):
        return BoolOp("AND", (self, _cond(other)))

    def __or__(self, other):
        return BoolOp("OR", (self, _cond(other)))

    def __invert__(self):
        return Not(self)


def _cond(value):
    if not isinstance(value, Cond):
        raise TypeError(f"expected a condition, got {value!r}")
    return value


class Compare(Cond):
    __slots__ = ("left", "op", "right")

    def __init__(self, left, op, right):
        self.left, self.op, self.right = left, op, right

    def compile(self, ctx):
        return f"{ctx.render(self.left)} {self.op} {ctx.render(self.right)}"


class BoolOp(Cond):
    __slots__ = ("op", "parts")

    def __init__(self, op, parts):
        self.op, self.parts = op, tuple(parts)

    def compile(self, ctx):
        inner = f" {self.op} ".join(p.compile(ctx) for p in self.parts)
        return f"({inner})"


class Not(Cond):
    __slots__ = ("cond",)

    def __init__(self, cond):
        self.cond = cond

    def compile(self, ctx):
        return f"NOT ({self.cond.compile(ctx)})"


class IsNull(Cond):
    __slots__ = ("expr", "negate")

    def __init__(self, expr, negate=False):
        self.expr, self.negate = expr, negate

    def compile(self, ctx):
        return f"{self.expr.compile(ctx)} IS {'NOT ' if self.negate else ''}NULL"


class InList(Cond):
    __slots__ = ("expr", "values", "negate")

    def __init__(self, expr, values, negate=False):
        self.expr, self.values, self.negate = expr, tuple(values), negate

    def compile(self, ctx):
        if not self.values:
            return "1 = 1" if self.negate else "1 = 0"
        left = self.expr.compile(ctx)
        items = ", ".join(ctx.render(v) for v in self.values)
        return f"{left} {'NOT IN' if self.negate else 'IN'} ({items})"


class Comparable(Node):
    """Mixin giving a value expression the comparison operators."""
    __slots__ = ()

    def _compare(self, op, other):
        if other is None:
            raise TypeError(f"cannot compare with None using {op}; use == / != or is_null()")
        return Compare(self, op, other)

    def __eq__(self, other):
        return IsNull(self) if other is None else Compare(self, "=", other)

    def __ne__(self, other):
        return IsNull(self, negate=True) if other is None else Compare(self, "<>", other)

    def __lt__(self, other):
        return self._compare("<", other)

    def __le__(self, other):
        return self._compare("<=", other)

    def __gt__(self, other):
        return self._compare(">", other)

    def __ge__(self, other):
        return self._compare(">=", other)

    def like(self, pattern):
        return self._compare("LIKE", pattern)

    def is_null(self):
        return IsNull(self)

    def is_not_null(self):
        return IsNull(self, negate=True)

    def in_(self, values):
        return InList(self, values)

    def not_in(self, values):
        return InList(self, values, negate=True)

    __hash__ = object.__hash__


class Col(Comparable):
    __slots__ = ("name",)

    def __init__(self, name):
        if not isinstance(name, str) or not name:
            raise ValueError(f"bad column name {name!r}")
        self.name = name

    def compile(self, ctx):
        return ctx.quote(self.name)

    def __repr__(self):
        return f"Col({self.name!r})"


class Count(Comparable):
    __slots__ = ("expr",)

    def __init__(self, expr=None):
        self.expr = Col(expr) if isinstance(expr, str) else expr

    def compile(self, ctx):
        return f"COUNT({'*' if self.expr is None else self.expr.compile(ctx)})"


def count(expr=None):
    """COUNT(*) or COUNT(expr); a column name string is accepted."""
    return Count(expr)
