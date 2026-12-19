"""Serialising a Policy (with its roles) to plain JSON-compatible data.

Version 1 document:
    {"version": 1,
     "roles":  {role: {"perms": [sorted], "inherits": [as defined]}},
     "grants": [[subject, role, resource], ...]   sorted
     "denies": [[subject, perm, resource], ...]   sorted}

Version 2 adds "members": {group: [sorted direct members]} for every group
with at least one member. load() reads versions 1 and 2.
"""
from .policy import Policy
from .roles import RoleGraph

VERSION = 2
READABLE = (1, 2)


def dump(policy):
    roles = policy.roles
    return {
        "version": VERSION,
        "roles": {r: {"perms": sorted(roles.own_perms(r)), "inherits": list(roles.inherits(r))}
                  for r in roles.roles()},
        "grants": [list(g) for g in policy.grants()],
        "denies": [list(d) for d in policy.denies()],
        "members": {g: policy.members(g) for g in sorted(policy._members)},
    }


def _define_all(graph, spec):
    pending = dict(spec)
    while pending:
        ready = [r for r, s in pending.items() if all(p in graph for p in s["inherits"])]
        if not ready:
            raise ValueError(f"unresolvable role inheritance: {sorted(pending)}")
        for r in sorted(ready):
            role = pending.pop(r)
            graph.define(r, role["perms"], role["inherits"])


def load(doc):
    if doc.get("version") not in READABLE:
        raise ValueError(f"unsupported policy version {doc.get('version')!r}")
    graph = RoleGraph()
    _define_all(graph, doc["roles"])
    policy = Policy(graph)
    for subject, role, resource in doc["grants"]:
        policy.grant(subject, role, resource)
    for subject, perm, resource in doc["denies"]:
        policy.deny(subject, perm, resource)
    for group, members in doc.get("members", {}).items():
        for member in members:
            policy.add_member(group, member)
    return policy
