"""SQL dialects: identifier quoting and parameter placeholders."""


class Dialect:
    name = "generic"

    def placeholder(self, n):
        """Placeholder for the n-th parameter (1-based) of a statement."""
        raise NotImplementedError

    def quote(self, ident):
        """Quote an identifier; embedded double quotes are doubled."""
        if not isinstance(ident, str) or not ident:
            raise ValueError(f"bad identifier {ident!r}")
        return '"' + ident.replace('"', '""') + '"'


class SQLite(Dialect):
    name = "sqlite"

    def placeholder(self, n):
        return "?"


class Postgres(Dialect):
    name = "postgres"

    def placeholder(self, n):
        return f"${n}"


SQLITE = SQLite()
POSTGRES = Postgres()
