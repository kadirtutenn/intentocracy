"""SELECT builder.

Select objects are immutable values: every method returns a new Select and
never modifies the receiver, so a partially built query can be shared and
extended in different directions safely. Compiling the same Select twice
gives the same result.

Clause order: SELECT, FROM, WHERE, GROUP BY, HAVING, ORDER BY, LIMIT, OFFSET.
Several where() (or having()) calls are combined with AND, in call order.
LIMIT and OFFSET values are bound as parameters.
"""
from .compiler import Context
from .dialect import SQLITE
from .expr import Node, Col, Cond


def _column(c):
    if isinstance(c, Node):
        return c
    return Col(c)


class Select:
    __slots__ = ("_table", "_columns", "_where", "_group", "_having", "_order", "_limit", "_offset")

    def __init__(self, table):
        if not isinstance(table, str) or not table:
            raise ValueError(f"bad table name {table!r}")
        self._table = table
        self._columns = ()
        self._where = ()
        self._group = ()
        self._having = ()
        self._order = ()
        self._limit = None
        self._offset = None

    def _replace(self, **changes):
        new = Select.__new__(Select)
        for name in Select.__slots__:
            setattr(new, name, changes.get(name, getattr(self, name)))
        return new

    def columns(self, *cols):
        return self._replace(_columns=self._columns + tuple(_column(c) for c in cols))

    def where(self, cond):
        if not isinstance(cond, Cond):
            raise TypeError(f"where() needs a condition, got {cond!r}")
        return self._replace(_where=self._where + (cond,))

    def group_by(self, *cols):
        return self._replace(_group=self._group + tuple(_column(c) for c in cols))

    def having(self, cond):
        if not isinstance(cond, Cond):
            raise TypeError(f"having() needs a condition, got {cond!r}")
        return self._replace(_having=self._having + (cond,))

    def order_by(self, col, desc=False):
        return self._replace(_order=self._order + ((_column(col), bool(desc)),))

    def limit(self, n, offset=None):
        if not isinstance(n, int) or n < 0:
            raise ValueError("limit must be an int >= 0")
        if offset is not None and (not isinstance(offset, int) or offset < 0):
            raise ValueError("offset must be an int >= 0")
        return self._replace(_limit=n, _offset=offset)

    def compile(self, dialect=SQLITE):
        """Return (sql, params) for `dialect`."""
        if self._having and not self._group:
            raise ValueError("HAVING requires GROUP BY")
        ctx = Context(dialect)
        cols = ", ".join(c.compile(ctx) for c in self._columns) or "*"
        parts = [f"SELECT {cols}", f"FROM {ctx.quote(self._table)}"]
        if self._where:
            parts.append("WHERE " + " AND ".join(c.compile(ctx) for c in self._where))
        if self._group:
            parts.append("GROUP BY " + ", ".join(c.compile(ctx) for c in self._group))
        if self._having:
            parts.append("HAVING " + " AND ".join(c.compile(ctx) for c in self._having))
        if self._order:
            parts.append("ORDER BY " + ", ".join(
                c.compile(ctx) + (" DESC" if desc else "") for c, desc in self._order))
        if self._limit is not None:
            parts.append("LIMIT " + ctx.param(self._limit))
        if self._offset is not None:
            parts.append("OFFSET " + ctx.param(self._offset))
        return " ".join(parts), ctx.params
