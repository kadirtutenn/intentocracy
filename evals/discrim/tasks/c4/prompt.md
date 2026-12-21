# `taskgraph`: parallel levels and incremental rebuild sets

The repository contains `taskgraph/`, a build-task dependency graph:
`graph.py` (`Graph`), `errors.py`, `cycles.py` (`find_cycle`), `order.py`
(`topo_order`) and `plan.py` (text rendering). Read the docstrings of
`order.py` and `cycles.py` first: the determinism, error and complexity
contracts written there are requirements of this task.

Add two scheduling functions to `taskgraph/order.py` and export both from the
`taskgraph` package (`from taskgraph import levels, affected`):

1. `levels(graph)` returns a list of lists of task names. A task without
   dependencies is on level 0; any other task is on level
   `1 + max(level of its dependencies)`. Element `k` of the result holds the
   tasks of level `k`, sorted lexicographically. An empty graph gives `[]`.
2. `affected(graph, changed)` takes an iterable of task names and returns the
   tasks that must be rebuilt: every task in `changed` plus every task that
   depends on one of them directly or transitively, each exactly once. They
   are ordered the way `topo_order` would order a graph made of only these
   tasks, i.e. dependencies on tasks outside this set are ignored for
   ordering, and among ready tasks the lexicographically smallest comes first.
   A name in `changed` that is not a defined task raises `UnknownTask`. An
   empty `changed` gives `[]`.
3. Both are scheduling functions in the sense of `order.py`: they follow its
   error contract for the whole graph (missing dependencies raise
   `UnknownTask` via `graph.validate()`; a cyclic graph raises `CycleError`
   carrying exactly the path `topo_order` would report, even when the cycle
   does not involve the changed tasks) and its complexity contract. Concretely,
   on a graph of 50,000 tasks with about 150,000 dependency edges and a
   dependency chain running through all of them, each of `levels(graph)` and
   `affected(graph, [first task of the chain])` must finish in under 2 seconds.
   Neither function may modify the graph.
4. Add `plan.render_levels(graph)`: one line per level,
   `level <k>: <task>, <task>, ...`, lines joined with `"\n"` (no trailing
   newline), using `levels()`.

`topo_order`, `find_cycle`, `Graph` and the existing `plan` functions must
keep their current behaviour.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
