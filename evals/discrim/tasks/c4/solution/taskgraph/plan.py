"""Human-readable build plans."""
from .order import topo_order, levels


def roots(graph):
    """Tasks without dependencies, sorted."""
    return [n for n in graph.nodes() if not graph.deps(n)]


def leaves(graph):
    """Tasks nothing depends on, sorted."""
    return [n for n in graph.nodes() if not graph.dependents(n)]


def render(graph):
    """One line per task in topo_order: '<n>. <task> <- dep, dep'."""
    lines = []
    for i, name in enumerate(topo_order(graph), start=1):
        deps = ", ".join(sorted(graph.deps(name)))
        lines.append(f"{i}. {name}" + (f" <- {deps}" if deps else ""))
    return "\n".join(lines)


def render_levels(graph):
    """One line per level: 'level <k>: a, b'."""
    return "\n".join(f"level {k}: " + ", ".join(names) for k, names in enumerate(levels(graph)))
