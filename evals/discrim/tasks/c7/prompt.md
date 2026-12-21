# `acl`: groups

The repository contains `acl/`, role-based access control over hierarchical
resources: `resources.py`, `roles.py` (`RoleGraph`), `policy.py` (`Policy`
and its decision procedure), `cache.py` (the decision cache and the rule that
keeps it correct), `audit.py` (`explain`) and `store.py` (`dump`/`load`).
Read the docstrings of `policy.py`, `cache.py`, `audit.py` and `store.py`
first: what they promise must keep holding.

Add groups of subjects:

1. `Policy.add_member(group, member)` adds `member` (a user or another group;
   both are plain strings) to `group`. `Policy.remove_member(group, member)`
   removes it and raises `KeyError` if `member` is not a direct member of
   `group`. Adding an existing member is a no-op. Membership is transitive:
   a member of a group that is itself a member of a group belongs to both.
   Membership cycles are allowed and must not make anything hang.
2. `Policy.members(group)` returns the sorted list of direct members of
   `group` (empty list for an unknown group). `Policy.groups_of(subject)`
   returns the sorted list of every group `subject` belongs to directly or
   transitively, excluding `subject` itself.
3. A group is a subject like any other: `grant` and `deny` accept it. In the
   decision procedure of `policy.py`, a rule applies to a subject when the
   rule's subject is the subject itself or any group in
   `groups_of(subject)`. Everything else in the procedure is unchanged: the
   most specific level with an applicable rule decides, and an applicable deny
   beats applicable grants at the same level, whoever they were given to.
4. `audit.explain` keeps its documented contract with groups: it agrees with
   `check()`, and the reported rule carries the rule's own subject (for
   example the group the grant was given to).
5. `check()` must never return a stale decision: every change of membership
   is reflected by the very next `check()`, for every affected subject.
6. `store.dump` writes version 2 documents: the version 1 layout described in
   `store.py` with `"version": 2` and an additional key `"members"` mapping
   each group that has at least one member to the sorted list of its direct
   members. `store.load` accepts version 1 documents (written by the current
   code, no members) and version 2 documents, and raises `ValueError` for
   any other version.
7. Performance: with 200 users who are all members of group `g0`, where
   `g0` is a member of `g1`, `g1` of `g2`, and so on up to `g999`, and a few
   rules given to some of these groups, 20,000 `check()` calls on 20,000
   distinct resources must complete in under 2 seconds in total.

Existing behaviour for users without groups must not change.

A hidden test suite checks every requirement stated above; `python3 smoke.py` is only a smoke test.
