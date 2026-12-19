"""Roles: named permission sets with inheritance."""


class UnknownRole(KeyError):
    pass


class RoleCycleError(ValueError):
    pass


class RoleGraph:
    def __init__(self):
        self._perms = {}        # role -> frozenset of permissions
        self._inherits = {}     # role -> tuple of parent roles
        self._effective = {}    # memo: role -> frozenset
        self.generation = 0     # bumped on every change (see cache.py)

    def define(self, role, perms=(), inherits=()):
        """Create or replace `role`. Parents must already exist; cycles are rejected."""
        inherits = tuple(inherits)
        for parent in inherits:
            if parent not in self._perms:
                raise UnknownRole(parent)
        old = (self._perms.get(role), self._inherits.get(role))
        self._perms[role] = frozenset(perms)
        self._inherits[role] = inherits
        if self._reaches(role, role):
            self._perms[role], self._inherits[role] = old
            if old[0] is None:
                del self._perms[role], self._inherits[role]
            raise RoleCycleError(role)
        self._effective.clear()
        self.generation += 1

    def _reaches(self, start, target):
        stack, seen = list(self._inherits.get(start, ())), set()
        while stack:
            role = stack.pop()
            if role == target:
                return True
            if role not in seen:
                seen.add(role)
                stack.extend(self._inherits.get(role, ()))
        return False

    def __contains__(self, role):
        return role in self._perms

    def roles(self):
        return sorted(self._perms)

    def inherits(self, role):
        return self._inherits[role]

    def own_perms(self, role):
        return self._perms[role]

    def effective(self, role):
        """All permissions of `role`, including inherited ones."""
        if role not in self._perms:
            raise UnknownRole(role)
        if role not in self._effective:
            perms, stack, seen = set(), [role], set()
            while stack:
                r = stack.pop()
                if r in seen:
                    continue
                seen.add(r)
                perms |= self._perms[r]
                stack.extend(self._inherits[r])
            self._effective[role] = frozenset(perms)
        return self._effective[role]
