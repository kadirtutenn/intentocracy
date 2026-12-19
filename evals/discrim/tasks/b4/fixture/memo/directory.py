"""A user directory that caches lookups against a slow backend."""

from .decorator import cached


class UserDirectory:
    """Wraps a backend mapping user_id -> {"name": ..., "email": ...}.

    `lookup` results are cached for `ttl` seconds; `backend_calls` counts how
    often the backend was actually consulted.
    """

    def __init__(self, backend, maxsize=64, ttl=300, clock=None):
        self.backend = backend
        self.backend_calls = 0

        @cached(maxsize=maxsize, ttl=ttl, clock=clock)
        def lookup(user_id, fields=("name",)):
            self.backend_calls += 1
            record = self.backend.get(user_id)
            if record is None:
                return None
            return tuple(record[f] for f in fields)

        self.lookup = lookup

    def rename(self, user_id, name):
        """Change a user's name; the next lookup must see the new name."""
        self.backend[user_id]["name"] = name
        self.lookup.invalidate(user_id)

    def delete(self, user_id):
        """Remove a user; the next lookup must return None."""
        del self.backend[user_id]
        self.lookup.invalidate(user_id)
