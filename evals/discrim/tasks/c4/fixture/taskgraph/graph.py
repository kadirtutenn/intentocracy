"""The task graph.

Tasks are named by strings. A task may name dependencies that are defined
later (forward references); validate() checks that every dependency exists.
Adding a task is O(number of its dependencies).
"""
from .errors import UnknownTask, DuplicateTask


class Graph:
    def __init__(self):
        self._deps = {}       # task -> tuple of dependency names, as given
        self._rdeps = {}      # task -> set of tasks that depend on it

    def add(self, name, deps=()):
        if not isinstance(name, str) or not name:
            raise ValueError(f"bad task name {name!r}")
        if name in self._deps:
            raise DuplicateTask(name)
        deps = tuple(dict.fromkeys(deps))          # drop duplicates, keep order
        if name in deps:
            raise ValueError(f"task {name!r} depends on itself")
        self._deps[name] = deps
        self._rdeps.setdefault(name, set())
        for dep in deps:
            self._rdeps.setdefault(dep, set()).add(name)
        return self

    def __contains__(self, name):
        return name in self._deps

    def __len__(self):
        return len(self._deps)

    def nodes(self):
        """All defined tasks, sorted."""
        return sorted(self._deps)

    def deps(self, name):
        """Direct dependencies of `name`, in the order they were given."""
        try:
            return self._deps[name]
        except KeyError:
            raise UnknownTask(name) from None

    def dependents(self, name):
        """Tasks that directly depend on `name`, sorted."""
        if name not in self._deps:
            raise UnknownTask(name)
        return sorted(self._rdeps.get(name, ()))

    def edge_count(self):
        return sum(len(d) for d in self._deps.values())

    def validate(self):
        """Raise UnknownTask for the first missing dependency (tasks in sorted order)."""
        for name in sorted(self._deps):
            for dep in self._deps[name]:
                if dep not in self._deps:
                    raise UnknownTask(dep, needed_by=name)
