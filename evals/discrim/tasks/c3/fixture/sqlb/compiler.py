"""Compilation context.

Nodes never format values into SQL text. Every value goes through
Context.param(), which records it and returns the dialect's placeholder for
its position. Because nodes are rendered left to right, the parameter list
always matches the placeholders in the order they appear in the final SQL
text -- Postgres placeholders are numbered $1, $2, ... in that order.
"""


class Context:
    def __init__(self, dialect):
        self.dialect = dialect
        self.params = []

    def param(self, value):
        self.params.append(value)
        return self.dialect.placeholder(len(self.params))

    def quote(self, ident):
        return self.dialect.quote(ident)

    def render(self, node_or_value):
        """Render a Node, or bind a plain value as a parameter."""
        from .expr import Node
        if isinstance(node_or_value, Node):
            return node_or_value.compile(self)
        return self.param(node_or_value)
