"""Cycle detection.

find_cycle() is the single source of truth for which cycle is reported:
every function that rejects a cyclic graph raises CycleError(find_cycle(g)),
so all of them report the same path for the same graph.
"""


def find_cycle(graph):
    """Return one cycle as a path [a, ..., a], or None if the graph is acyclic.

    Depth-first search, iterative (graphs can be deep), visiting start nodes
    and dependencies in sorted order. The reported path is rotated to start at
    its lexicographically smallest task. Assumes graph.validate() passed.
    """
    WHITE, GREY, BLACK = 0, 1, 2
    color = {}
    for start in graph.nodes():
        if color.get(start, WHITE) != WHITE:
            continue
        stack = [(start, iter(sorted(graph.deps(start))))]
        on_path = [start]
        color[start] = GREY
        while stack:
            node, it = stack[-1]
            for dep in it:
                state = color.get(dep, WHITE)
                if state == GREY:
                    cycle = on_path[on_path.index(dep):]
                    i = cycle.index(min(cycle))
                    cycle = cycle[i:] + cycle[:i]
                    return cycle + [cycle[0]]
                if state == WHITE:
                    color[dep] = GREY
                    stack.append((dep, iter(sorted(graph.deps(dep)))))
                    on_path.append(dep)
                    break
            else:
                color[node] = BLACK
                stack.pop()
                on_path.pop()
    return None
