"""Edit commands.

A command is applied once with apply(buffer); afterwards revert() and
apply() alternate any number of times and must restore the exact text.

merge(other) lets the history coalesce small edits into one undo entry:
`other` has already been applied; if merge returns True, `self` now also
covers `other`, so reverting self reverts both. Commands that cannot absorb
`other` return False and stay unchanged.
"""

MAX_MERGED = 64


class Command:
    label = "edit"

    def apply(self, buf):
        raise NotImplementedError

    def revert(self, buf):
        raise NotImplementedError

    def merge(self, other):
        return False


class Insert(Command):
    label = "typing"

    def __init__(self, pos, text):
        if not text:
            raise ValueError("empty insert")
        self.pos, self.text = pos, text

    def apply(self, buf):
        buf.insert(self.pos, self.text)

    def revert(self, buf):
        buf.delete(self.pos, len(self.text))

    def merge(self, other):
        # typing continues right after the previous insert, on the same line
        if (isinstance(other, Insert) and other.pos == self.pos + len(self.text)
                and "\n" not in self.text and "\n" not in other.text
                and len(self.text) + len(other.text) <= MAX_MERGED):
            self.text += other.text
            return True
        return False

    def __repr__(self):
        return f"Insert({self.pos}, {self.text!r})"


class Delete(Command):
    label = "delete"

    def __init__(self, pos, n):
        if n <= 0:
            raise ValueError("empty delete")
        self.pos, self.n = pos, n
        self.removed = None

    def apply(self, buf):
        self.removed = buf.delete(self.pos, self.n)

    def revert(self, buf):
        buf.insert(self.pos, self.removed)

    def merge(self, other):
        # repeated backspace: the new deletion ends where this one starts
        if (isinstance(other, Delete) and other.pos + other.n == self.pos
                and self.n + other.n <= MAX_MERGED):
            self.pos = other.pos
            self.n += other.n
            self.removed = other.removed + self.removed
            return True
        return False

    def __repr__(self):
        return f"Delete({self.pos}, {self.n})"
