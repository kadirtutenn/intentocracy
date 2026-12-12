"""Undo/redo history.

Rules (callers and tests rely on all of them):

1. execute() applies a command and records it as one undo entry, unless it
   merges into the newest entry (Command.merge). Merging is only attempted
   when the redo stack is empty. Recording a new entry clears the redo stack.
2. undo()/redo() move exactly one entry between the stacks and return True,
   or return False when there is nothing to move.
3. At most max_depth entries are kept on the undo stack; the oldest entries
   are dropped first.
4. `dirty` is False exactly when the buffer is in the state recorded by the
   last mark_saved(), reached through undo/redo or never left. Once that state
   can no longer be reached (its entry was discarded from the redo stack by a
   new entry, or the base state was dropped by max_depth), `dirty` stays True
   until the next mark_saved().
5. Merging never changes the entry that was newest at mark_saved() time (it
   is sealed), so the saved state stays reachable.
6. Listeners registered with on_change(fn) are called with no arguments once
   after every recorded execute(), and after every successful undo()/redo().
"""

import contextlib

from .commands import Command

_BASE = object()   # saved state = undo stack empty
_LOST = object()   # saved state no longer reachable


class Group(Command):
    """Several commands recorded as one undo entry; never merges."""

    def __init__(self, label):
        self.label = label
        self.commands = []

    def apply(self, buf):
        for cmd in self.commands:
            cmd.apply(buf)

    def revert(self, buf):
        for cmd in reversed(self.commands):
            cmd.revert(buf)


class History:
    def __init__(self, buffer, max_depth=100):
        if max_depth < 1:
            raise ValueError("max_depth must be >= 1")
        self.buffer = buffer
        self.max_depth = max_depth
        self._undo = []
        self._redo = []
        self._saved = _BASE
        self._sealed = None
        self._listeners = []
        self._group = None      # open outermost Group, if any

    # ---- recording -----------------------------------------------------
    def execute(self, cmd):
        cmd.apply(self.buffer)
        if self._group is not None:
            self._group.commands.append(cmd)
            return
        self._record(cmd, can_merge=not self._redo)

    def _record(self, entry, can_merge):
        self._discard_redo()
        top = self._undo[-1] if self._undo else None
        if not (can_merge and top is not None and top is not self._sealed and top.merge(entry)):
            self._undo.append(entry)
            self._trim()
        self._notify()

    @contextlib.contextmanager
    def group(self, label="group"):
        """Record every command executed in the block as one undo entry."""
        if self._group is not None:          # nested: part of the outer group
            yield
            return
        grp = self._group = Group(label)
        try:
            yield
        except BaseException:
            self._group = None
            grp.revert(self.buffer)
            raise
        self._group = None
        if grp.commands:
            self._record(grp, can_merge=False)

    def _discard_redo(self):
        if any(entry is self._saved for entry in self._redo):
            self._saved = _LOST
        self._redo.clear()

    def _trim(self):
        while len(self._undo) > self.max_depth:
            dropped = self._undo.pop(0)
            if self._saved is _BASE:
                self._saved = _LOST
            elif self._saved is dropped:
                self._saved = _BASE

    # ---- moving --------------------------------------------------------
    def undo(self):
        if not self._undo:
            return False
        entry = self._undo.pop()
        entry.revert(self.buffer)
        self._redo.append(entry)
        self._notify()
        return True

    def redo(self):
        if not self._redo:
            return False
        entry = self._redo.pop()
        entry.apply(self.buffer)
        self._undo.append(entry)
        self._notify()
        return True

    # ---- state -----------------------------------------------------------
    @property
    def can_undo(self):
        return bool(self._undo)

    @property
    def can_redo(self):
        return bool(self._redo)

    def undo_label(self):
        return self._undo[-1].label if self._undo else None

    def redo_label(self):
        return self._redo[-1].label if self._redo else None

    def __len__(self):
        """Number of entries on the undo stack."""
        return len(self._undo)

    def mark_saved(self):
        self._saved = self._undo[-1] if self._undo else _BASE
        self._sealed = self._undo[-1] if self._undo else None

    @property
    def dirty(self):
        top = self._undo[-1] if self._undo else _BASE
        return top is not self._saved

    def on_change(self, fn):
        self._listeners.append(fn)

    def _notify(self):
        for fn in list(self._listeners):
            fn()
