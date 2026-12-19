"""Smoke test: a grant to a group reaches its member."""
from acl import RoleGraph, Policy

roles = RoleGraph()
roles.define("viewer", ["read"])
p = Policy(roles)
p.grant("staff", "viewer", "/docs")
p.add_member("staff", "ann")
assert p.check("ann", "read", "/docs/a")
assert not p.check("bob", "read", "/docs/a")
assert p.groups_of("ann") == ["staff"], p.groups_of("ann")
print("smoke ok")
