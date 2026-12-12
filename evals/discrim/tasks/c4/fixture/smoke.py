"""Smoke test: levels and affected on a tiny graph."""
from taskgraph import Graph
from taskgraph.order import levels, affected

g = Graph()
g.add("app", ["lib", "assets"]).add("lib", ["core"]).add("core").add("assets").add("docs")
assert levels(g) == [["assets", "core", "docs"], ["lib"], ["app"]], levels(g)
assert affected(g, ["core"]) == ["core", "lib", "app"], affected(g, ["core"])
print("smoke ok")
