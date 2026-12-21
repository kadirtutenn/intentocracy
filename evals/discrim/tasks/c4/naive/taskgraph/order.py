"""Scheduling.

Determinism contract (every scheduling function in this package follows it):
a task is emitted only after all of its dependencies, and whenever several
tasks are ready, the lexicographically smallest name goes first.

Error contract: scheduling functions first call graph.validate() (raising
UnknownTask), and raise CycleError(find_cycle(graph)) for cyclic graphs.

Complexity: O((V + E) log V) for V tasks and E dependency edges.
"""
import heapq

from .cycles import find_cycle
from .errors import CycleError, UnknownTask


def topo_order(graph):
    """All tasks in dependency order, following the determinism contract."""
    graph.validate()
    names = graph.nodes()
    missing = {name: len(graph.deps(name)) for name in names}
    ready = [name for name in names if missing[name] == 0]
    heapq.heapify(ready)
    out = []
    while ready:
        name = heapq.heappop(ready)
        out.append(name)
        for user in graph._rdeps[name]:
            missing[user] -= 1
            if missing[user] == 0:
                heapq.heappush(ready, user)
    if len(out) != len(names):
        raise CycleError(find_cycle(graph))
    return out


def levels(graph):
    graph.validate()
    done = set()
    remaining = set(graph.nodes())
    out = []
    while remaining:
        level = sorted(n for n in remaining if all(d in done for d in graph.deps(n)))
        if not level:
            raise CycleError(find_cycle(graph))
        done.update(level)
        remaining.difference_update(level)
        out.append(level)
    return out


def affected(graph, changed):
    subset = set()
    todo = list(changed)
    for name in todo:
        if name not in graph:
            raise UnknownTask(name)
    while todo:
        name = todo.pop()
        if name in subset:
            continue
        subset.add(name)
        todo.extend(graph.dependents(name))
    return [name for name in topo_order(graph) if name in subset]
