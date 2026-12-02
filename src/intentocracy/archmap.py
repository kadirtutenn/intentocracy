"""Project architecture / working diagram (not a mission tree): nodes are a project's real components, edges are what
depends on what. A curated `docs/architecture.json` wins (source "curated"); otherwise it is derived from the code:
Python packages by import graph (top-level modules of the package), other stacks by top-level source directories.
Pure filesystem reads, bounded (MAX_NODES / MAX_EDGES), generated on request."""
import ast
import json
from pathlib import Path

from . import db

MAX_NODES, MAX_EDGES, MAX_FILES = 80, 240, 400
SKIP = {".git", "node_modules", ".venv", "venv", "__pycache__", "build", "dist", ".build", "DerivedData", "Pods", "tests", "test"}
SOURCE_DIRS = ("src", "Sources", "lib", "app", "packages")


def curated(root: Path) -> dict | None:
    f = root / "docs" / "architecture.json"
    try:
        d = json.loads(f.read_text())
        ids = {n["id"] for n in d["nodes"]}
        nodes = [{"id": n["id"], "label": n.get("label", n["id"]), "group": n.get("group", "core"), "kind": n.get("kind", "component")}
                 for n in d["nodes"]][:MAX_NODES]
        edges = [{"from": e["from"], "to": e["to"], "label": e.get("label", "")} for e in d["edges"]
                 if e["from"] in ids and e["to"] in ids][:MAX_EDGES]
        return {"nodes": nodes, "edges": edges}
    except (OSError, ValueError, KeyError, TypeError):
        return None


def _py_package(root: Path) -> Path | None:
    """The main package: the directory under src/ (or the root) with the most .py files that has an __init__.py."""
    best, n = None, 0
    for base in [root / "src", root]:
        for d in sorted(base.glob("*/__init__.py")) if base.is_dir() else []:
            c = len(list(d.parent.glob("*.py")))
            if d.parent.name not in SKIP and c > n:
                best, n = d.parent, c
    return best


def _imports(pkg: Path, mod: Path, names: set[str]) -> set[str]:
    try:
        tree = ast.parse(mod.read_text(errors="replace"))
    except (SyntaxError, OSError):
        return set()
    out = set()
    for n in ast.walk(tree):
        if isinstance(n, ast.ImportFrom) and n.level >= 1:
            if n.module:
                out.add(n.module.split(".")[0])
            out |= {a.name for a in n.names} if not n.module else set()
        elif isinstance(n, ast.ImportFrom) and n.module and n.module.split(".")[0] == pkg.name and "." in n.module:
            out.add(n.module.split(".")[1])
        elif isinstance(n, ast.Import):
            out |= {a.name.split(".")[1] for a in n.names if a.name.startswith(pkg.name + ".")}
    return (out & names) - {mod.stem}


def _derive_python(root: Path, pkg: Path) -> dict:
    mods = sorted(f for f in pkg.glob("*.py") if f.stem != "__init__")[:MAX_FILES]
    subs = sorted(d for d in pkg.iterdir() if d.is_dir() and (d / "__init__.py").exists() and d.name not in SKIP)
    names = {m.stem for m in mods} | {d.name for d in subs}
    entry = {m.stem for m in mods if m.stem in ("cli", "main", "__main__", "app", "daemon", "server")}
    deg = {n: 0 for n in names}
    edges = []
    for m in mods:
        for t in sorted(_imports(pkg, m, names)):
            edges.append({"from": m.stem, "to": t, "label": "imports"})
            deg[t] += 1
            deg[m.stem] += 1
    keep = sorted(names, key=lambda n: (-deg[n], n))[:MAX_NODES]
    nodes = [{"id": n, "label": n, "group": pkg.name, "kind": "entry" if n in entry else "package" if n in {d.name for d in subs} else "module"}
             for n in sorted(keep)]
    return {"nodes": nodes, "edges": [e for e in edges if e["from"] in keep and e["to"] in keep][:MAX_EDGES]}


def _derive_dirs(root: Path) -> dict:
    """Non-Python stacks: each source directory (two levels under Sources/src/...) is a component, grouped by its parent."""
    nodes = []
    for base in (root / d for d in SOURCE_DIRS):
        if base.is_dir():
            for top in sorted(x for x in base.iterdir() if x.is_dir() and x.name not in SKIP):
                subs = sorted(x for x in top.iterdir() if x.is_dir() and x.name not in SKIP)
                nodes += [{"id": f"{top.name}/{s.name}", "label": s.name, "group": top.name, "kind": "directory"} for s in subs] \
                    or [{"id": top.name, "label": top.name, "group": top.name, "kind": "directory"}]
    if not nodes:
        nodes = [{"id": d.name, "label": d.name, "group": "root", "kind": "directory"}
                 for d in sorted(root.iterdir()) if d.is_dir() and not d.name.startswith(".") and d.name not in SKIP]
    return {"nodes": nodes[:MAX_NODES], "edges": []}   # ponytail: no edges for non-Python stacks; add a per-language import scan when needed


def diagram(project: dict) -> dict:
    root = Path(project["path"])
    base = curated(root)
    source = "curated" if base else "derived"
    if base is None:
        pkg = _py_package(root) if root.is_dir() else None
        base = _derive_python(root, pkg) if pkg else _derive_dirs(root) if root.is_dir() else {"nodes": [], "edges": []}
    return {"project_id": project["project_id"], "name": project["name"], **base, "generated_at": db.now(), "source": source}
