"""Expression tree.

All nodes are immutable. Rendering goes through compile(ctx) and binds every
value with ctx.param() (see compiler.py) -- never by formatting values or
placeholders into the SQL text directly.

Rendering conventions:
    comparison      "col" = ?          (operators: = <> < <= > >=, LIKE)
    AND / OR        (a AND b)          always parenthesised
    NOT             NOT (a)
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


class Comparable(Node):
    """Mixin giving a value expression the comparison operators."""
    __slots__ = ()

    def __eq__(self, other):
        if other is None:
            return Raw(self, "IS NULL")
        return Compare(self, "=", other)

    def __ne__(self, other):
        if other is None:
            return Raw(self, "IS NOT NULL")
        return Compare(self, "<>", other)

    def is_null(self):
        return self == None  # noqa: E711

    def is_not_null(self):
        return self != None  # noqa: E711

    def in_(self, values):
        return InList(self, values, "IN")

    def not_in(self, values):
        return InList(self, values, "NOT IN")

    def __lt__(self, other):
        if other is None:
            raise TypeError("None")
        return Compare(self, "<", other)

    def __le__(self, other):
        if other is None:
            raise TypeError("None")
        return Compare(self, "<=", other)

    def __gt__(self, other):
        if other is None:
            raise TypeError("None")
        return Compare(self, ">", other)

    def __ge__(self, other):
        if other is None:
            raise TypeError("None")
        return Compare(self, ">=", other)

    def like(self, pattern):
        if pattern is None:
            raise TypeError("None")
        return Compare(self, "LIKE", pattern)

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


class Raw(Cond):
    def __init__(self, expr, suffix):
        self.expr, self.suffix = expr, suffix

    def compile(self, ctx):
        return f"{self.expr.compile(ctx)} {self.suffix}"


class InList(Cond):
    def __init__(self, expr, values, op):
        self.expr, self.values, self.op = expr, values, op

    def compile(self, ctx):
        values = list(self.values)
        if not values:
            return "1 = 0" if self.op == "IN" else "1 = 1"
        ctx.params.extend(values)
        return f"{self.expr.compile(ctx)} {self.op} ({', '.join('?' for _ in values)})"


class Count(Comparable):
    def __init__(self, expr=None):
        self.expr = Col(expr) if isinstance(expr, str) else expr

    def compile(self, ctx):
        return "COUNT(*)" if self.expr is None else f"COUNT({self.expr.compile(ctx)})"


def count(expr=None):
    return Count(expr)
