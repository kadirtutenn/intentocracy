"""Hidden verdict for c7 (acl groups)."""
import copy
import itertools
import os
import signal
import sys
import time
import traceback


def _timeout(signum, frame):
    print(f"FAIL: timeout after {N} checks (too slow or hanging)")
    sys.stdout.flush()
    os._exit(1)


signal.signal(signal.SIGALRM, _timeout)
signal.alarm(30)
N = 0


def check(cond, msg):
    global N
    N += 1
    if not cond:
        print(f"FAIL [{N}]: {msg}")
        sys.exit(1)


def raises(exc, fn, *a, **kw):
    try:
        fn(*a, **kw)
    except exc:
        return True
    except Exception:
        return False
    return False


# written by the original code
V1 = {'version': 1, 'roles': {'editor': {'perms': ['comment', 'write'], 'inherits': ['viewer']}, 'owner': {'perms': ['delete', 'share'], 'inherits': ['editor']}, 'viewer': {'perms': ['read'], 'inherits': []}}, 'grants': [['ann', 'owner', '/org/acme'], ['bob', 'viewer', '/org'], ['staff', 'editor', '/org/acme/wiki']], 'denies': [['bob', 'read', '/org/acme/secret'], ['staff', 'delete', '/org']]}


def main():
    from acl import dump, load, explain, RoleGraph, Policy

    # --- backward compatibility ---------------------------------------------
    p = load(copy.deepcopy(V1))
    check([p.check(*a) for a in [("ann", "delete", "/org/acme/x"), ("bob", "read", "/org/acme/secret/y"),
                                 ("bob", "read", "/org/acme"), ("staff", "write", "/org/acme/wiki/p")]]
          == [True, False, True, True], "version 1 document decisions")
    want = dict(copy.deepcopy(V1), version=2, members={})
    check(dump(p) == want, f"dump writes version 2 with members: {dump(p)}")
    check(raises(ValueError, load, dict(copy.deepcopy(V1), version=3)) and
          raises(ValueError, load, {k: v for k, v in V1.items() if k != "version"}), "other versions rejected")

    # --- membership API -------------------------------------------------------
    check(p.members("staff") == [] and p.groups_of("carl") == [], "empty membership")
    check(p.check("carl", "write", "/org/acme/wiki/p") is False, "carl has no access yet (cached)")
    p.add_member("staff", "carl")
    check(p.check("carl", "write", "/org/acme/wiki/p") is True, "membership change must not serve a stale decision")
    check(p.groups_of("carl") == ["staff"] and p.members("staff") == ["carl"], "groups_of / members")
    p.add_member("staff", "carl")
    check(p.members("staff") == ["carl"], "adding twice is a no-op")
    p.remove_member("staff", "carl")
    check(p.check("carl", "write", "/org/acme/wiki/p") is False, "removal reflected immediately")
    check(raises(KeyError, p.remove_member, "staff", "carl") and raises(KeyError, p.remove_member, "nope", "x"),
          "removing a non-member -> KeyError")
    p.add_member("staff", "carl")

    # nested groups
    p.add_member("staff", "interns")
    p.add_member("interns", "eve")
    p.add_member("staff", "zoe")
    check(p.members("staff") == ["carl", "interns", "zoe"], f"members sorted: {p.members('staff')}")
    check(p.groups_of("eve") == ["interns", "staff"], f"transitive groups_of: {p.groups_of('eve')}")
    check(p.check("eve", "write", "/org/acme/wiki/x"), "grant reaches a nested member")
    p.deny("interns", "write", "/org/acme/wiki/draft")
    check(not p.check("eve", "write", "/org/acme/wiki/draft/1"), "group deny on a deeper level")
    check(p.check("carl", "write", "/org/acme/wiki/draft/1"), "deny to a subgroup does not hit other members")
    check(not p.check("eve", "delete", "/org/acme/wiki/x"), "staff deny of delete at /org (role lacks it anyway)")
    check(explain(p, "eve", "write", "/org/acme/wiki/draft/1") == (False, "/org/acme/wiki/draft", ("deny", "interns", "write")),
          f"explain reports the group deny: {explain(p, 'eve', 'write', '/org/acme/wiki/draft/1')}")
    check(explain(p, "carl", "write", "/org/acme/wiki/p") == (True, "/org/acme/wiki", ("grant", "staff", "editor")),
          f"explain reports the group grant: {explain(p, 'carl', 'write', '/org/acme/wiki/p')}")

    # most specific level decides; deny beats grant at the same level, whoever holds them
    p.deny("dana", "read", "/org")
    p.grant("readers", "viewer", "/org/pub")
    p.add_member("readers", "dana")
    check(p.check("dana", "read", "/org/pub/x") and not p.check("dana", "read", "/org/x"),
          "group grant at a more specific level beats a user deny above it")
    p.grant("fred", "viewer", "/org/lab")
    p.deny("night", "read", "/org/lab")
    check(p.check("fred", "read", "/org/lab/1"), "sanity before joining")
    p.add_member("night", "fred")
    check(not p.check("fred", "read", "/org/lab/1"), "group deny beats user grant at the same level")
    check(explain(p, "fred", "read", "/org/lab/1") == (False, "/org/lab", ("deny", "night", "read")), "explain same-level deny")
    p.remove_member("night", "fred")
    check(p.check("fred", "read", "/org/lab/1"), "leaving the group restores access")

    # cycles
    p.add_member("a", "b")
    p.add_member("b", "a")
    p.add_member("a", "zed")
    p.grant("b", "viewer", "/cyc")
    check(p.groups_of("zed") == ["a", "b"] and p.groups_of("a") == ["b"], "cycles: groups_of terminates, excludes self")
    check(p.check("zed", "read", "/cyc/1") and p.check("a", "read", "/cyc/1"), "cycle members get the grant")

    # one membership change affects every member, including cached decisions
    users = [f"user{i}" for i in range(30)]
    for u in users:
        p.add_member("team", u)
    p.add_member("dept", "team")
    p.grant("dept", "editor", "/proj")
    check(all(p.check(u, "write", "/proj/plan") for u in users), "all members allowed")
    p.remove_member("dept", "team")
    check(not any(p.check(u, "write", "/proj/plan") for u in users), "removing a group from a group revokes for every member")
    p.add_member("dept", "team")

    # explain always agrees with check
    subjects = ["ann", "bob", "carl", "eve", "zoe", "dana", "fred", "zed", "a", "user3", "nobody", "interns", "staff"]
    perms = ["read", "write", "delete", "comment"]
    resources = ["/", "/org", "/org/acme", "/org/acme/wiki/draft/9", "/org/pub/z", "/org/lab/2", "/cyc", "/proj/x"]
    bad = [(s, pm, r) for s, pm, r in itertools.product(subjects, perms, resources)
           if explain(p, s, pm, r)[0] != p.check(s, pm, r)]
    check(not bad, f"explain disagrees with check for {bad[:3]}")

    # role changes still invalidate
    p.roles.define("viewer", ["read", "list"])
    check(p.check("dana", "list", "/org/pub/q"), "role change still reflected")

    # --- persistence --------------------------------------------------------
    doc = dump(p)
    check(doc["version"] == 2 and doc["members"]["staff"] == ["carl", "interns", "zoe"]
          and doc["members"]["a"] == ["b", "zed"] and "night" not in doc["members"], f"members in dump: {doc['members']}")
    q = load(copy.deepcopy(doc))
    check(dump(q) == doc, "dump(load(doc)) == doc")
    check(all(q.check(s, pm, r) == p.check(s, pm, r)
              for s, pm, r in itertools.product(subjects, perms, resources)), "loaded policy decides the same")

    # --- performance -----------------------------------------------------------
    roles = RoleGraph()
    roles.define("viewer", ["read"])
    roles.define("editor", ["write"], ["viewer"])
    big = Policy(roles)
    for i in range(200):
        big.add_member("g0", f"u{i}")
    for i in range(999):
        big.add_member(f"g{i + 1}", f"g{i}")
    big.grant("g999", "viewer", "/r")
    big.deny("g500", "read", "/r/blocked")
    big.grant("g0", "editor", "/r/blocked/inner")
    t0 = time.perf_counter()
    ok = 0
    for i in range(20000):
        ok += big.check(f"u{i % 200}", "read", f"/r/s{i % 97}/d{i}")
    dt = time.perf_counter() - t0
    check(ok == 20000, f"deep membership grants: {ok}")
    check(dt < 2.0, f"20,000 checks took {dt:.2f}s (limit 2s)")
    check(not big.check("u5", "read", "/r/blocked/x") and big.check("u5", "read", "/r/blocked/inner/x"),
          "deep membership deny / more specific grant")
    check(len(big.groups_of("u7")) == 1000, "1000 transitive groups")
    print(f"OK {N} checks (perf {dt:.2f}s)")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except BaseException:
        traceback.print_exc(limit=3)
        print(f"FAIL after {N} checks: exception")
        sys.exit(1)
