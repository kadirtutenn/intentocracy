"""Access policy.

Rules:
    grant(subject, role, resource)   subject holds `role` on resource and below
    deny(subject, perm, resource)    subject lacks `perm` on resource and below

Decision procedure for check(subject, perm, resource) -- audit.explain()
implements the same procedure and must always agree with check():

    Walk the resource and its ancestors, most specific first (resources.ancestors).
    At each level collect the rules that apply to the subject at exactly that
    level: denies of `perm`, and grants of a role whose effective permissions
    contain `perm`. The first level with at least one applicable rule decides:
    if any applicable deny exists there the answer is False (deny beats grant
    at the same level), otherwise True. If no level has an applicable rule,
    the answer is False.
"""
from .cache import DecisionCache
from .resources import normalize, ancestors
from .roles import UnknownRole


class Policy:
    def __init__(self, roles, cache_size=4096):
        self.roles = roles
        self._grants = {}      # resource -> set of (subject, role)
        self._denies = {}      # resource -> set of (subject, perm)
        self.generation = 0    # bumped on every rule change (see cache.py)
        self._members = {}
        self.cache = DecisionCache(cache_size)

    # ---- mutation ----------------------------------------------------------
    def grant(self, subject, role, resource):
        if role not in self.roles:
            raise UnknownRole(role)
        self._grants.setdefault(normalize(resource), set()).add((subject, role))
        self.generation += 1

    def revoke(self, subject, role, resource):
        self._grants.get(normalize(resource), set()).discard((subject, role))
        self.generation += 1

    def deny(self, subject, perm, resource):
        self._denies.setdefault(normalize(resource), set()).add((subject, perm))
        self.generation += 1

    def undeny(self, subject, perm, resource):
        self._denies.get(normalize(resource), set()).discard((subject, perm))
        self.generation += 1

    def add_member(self, group, member):
        self._members.setdefault(group, set()).add(member)

    def remove_member(self, group, member):
        self._members[group].remove(member)

    def members(self, group):
        return sorted(self._members.get(group, ()))

    def groups_of(self, subject):
        return sorted(self.subjects_of(subject) - {subject})

    # ---- queries -------------------------------------------------------------
    def grants(self):
        """All grants as sorted (subject, role, resource) triples."""
        return sorted((s, r, res) for res, rules in self._grants.items() for s, r in rules)

    def denies(self):
        """All denies as sorted (subject, perm, resource) triples."""
        return sorted((s, p, res) for res, rules in self._denies.items() for s, p in rules)

    def subjects_of(self, subject):
        seen = {subject}
        changed = True
        while changed:
            changed = False
            for group, members in self._members.items():
                if group not in seen and members & seen:
                    seen.add(group)
                    changed = True
        return seen

    def rules_at(self, subjects, perm, level):
        """(denies, grants) applicable at exactly `level`, as sorted lists of
        (subject, perm) and (subject, role)."""
        denies = sorted((s, p) for s, p in self._denies.get(level, ()) if p == perm and s in subjects)
        grants = sorted((s, r) for s, r in self._grants.get(level, ())
                        if s in subjects and perm in self.roles.effective(r))
        return denies, grants

    def check(self, subject, perm, resource):
        resource = normalize(resource)
        key = (self.generation, self.roles.generation, subject, perm, resource)
        cached = self.cache.get(key)
        if cached is not None:
            return cached
        subjects = self.subjects_of(subject)
        decision = False
        for level in ancestors(resource):
            denies, grants = self.rules_at(subjects, perm, level)
            if denies or grants:
                decision = not denies
                break
        self.cache.put(key, decision)
        return decision
