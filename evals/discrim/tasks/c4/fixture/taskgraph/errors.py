class TaskGraphError(Exception):
    pass


class UnknownTask(TaskGraphError):
    """A task name that is not defined in the graph (or a dependency on one)."""

    def __init__(self, name, needed_by=None):
        self.name = name
        self.needed_by = needed_by
        where = f" (dependency of {needed_by!r})" if needed_by is not None else ""
        super().__init__(f"unknown task {name!r}{where}")


class DuplicateTask(TaskGraphError):
    pass


class CycleError(TaskGraphError):
    """The graph has a dependency cycle.

    `path` lists the tasks of one cycle in dependency direction and repeats
    the first task at the end, e.g. ["a", "b", "a"] means a needs b, b needs a.
    """

    def __init__(self, path):
        self.path = list(path)
        super().__init__("cycle: " + " -> ".join(self.path))
