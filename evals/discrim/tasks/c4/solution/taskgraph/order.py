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


def _check_acyclic(graph):
    """Raise CycleError(find_cycle(graph)) if the graph has a cycle; O(V + E)."""
    missing = {name: len(deps) for name, deps in graph._deps.items()}
    stack = [name for name, m in missing.items() if m == 0]
    seen = 0
    while stack:
        name = stack.pop()
        seen += 1
        for user in graph._rdeps[name]:
            missing[user] -= 1
            if missing[user] == 0:
                stack.append(user)
    if seen != len(missing):
        raise CycleError(find_cycle(graph))


def levels(graph):
    """Tasks grouped by level (longest dependency chain below them), each level sorted."""
    graph.validate()
    missing = {name: len(deps) for name, deps in graph._deps.items()}
    frontier = sorted(name for name, m in missing.items() if m == 0)
    out = []
    seen = 0
    while frontier:
        out.append(frontier)
        seen += len(frontier)
        nxt = []
        for name in frontier:
            for user in graph._rdeps[name]:
                missing[user] -= 1
                if missing[user] == 0:
                    nxt.append(user)
        nxt.sort()
        frontier = nxt
    if seen != len(missing):
        raise CycleError(find_cycle(graph))
    return out


def affected(graph, changed):
    """`changed` plus all transitive dependents, in topo order of that subgraph."""
    graph.validate()
    changed = list(dict.fromkeys(changed))
    for name in changed:
        if name not in graph:
            raise UnknownTask(name)
    _check_acyclic(graph)
    subset = set(changed)
    todo = list(changed)
    while todo:
        for user in graph._rdeps[todo.pop()]:
            if user not in subset:
                subset.add(user)
                todo.append(user)
    missing = {name: sum(1 for d in graph._deps[name] if d in subset) for name in subset}
    ready = [name for name, m in missing.items() if m == 0]
    heapq.heapify(ready)
    out = []
    while ready:
        name = heapq.heappop(ready)
        out.append(name)
        for user in graph._rdeps[name]:
            if user in subset:
                missing[user] -= 1
                if missing[user] == 0:
                    heapq.heappush(ready, user)
    return out
