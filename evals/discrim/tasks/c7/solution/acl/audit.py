"""Explaining access decisions."""
from .resources import normalize, ancestors


def explain(policy, subject, perm, resource):
    """Return (allowed, level, rule).

    `level` is the deciding resource level (None if nothing applied) and `rule`
    the deciding rule: ("deny", rule_subject, perm) for the smallest applicable
    deny at that level, else ("grant", rule_subject, role) for the smallest
    applicable grant (smallest = first in sorted order); None if nothing
    applied. `allowed` always equals policy.check(subject, perm, resource).
    """
    resource = normalize(resource)
    subjects = policy.subjects_of(subject)
    for level in ancestors(resource):
        denies, grants = policy.rules_at(subjects, perm, level)
        if denies:
            return False, level, ("deny",) + denies[0]
        if grants:
            return True, level, ("grant",) + grants[0]
    return False, None, None
