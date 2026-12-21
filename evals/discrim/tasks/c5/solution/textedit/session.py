"""Editor facade: a buffer, its history and a cursor."""
from .buffer import Buffer
from .commands import Insert, Delete
from .history import History


class Editor:
    def __init__(self, text="", max_depth=100):
        self.buffer = Buffer(text)
        self.history = History(self.buffer, max_depth=max_depth)
        self.cursor = len(self.buffer)
        self.history.on_change(self._clamp)

    @property
    def text(self):
        return self.buffer.text

    def _clamp(self):
        self.cursor = min(self.cursor, len(self.buffer))

    def move(self, pos):
        if not 0 <= pos <= len(self.buffer):
            raise IndexError(pos)
        self.cursor = pos

    def type(self, s):
        if s:
            pos = self.cursor
            self.history.execute(Insert(pos, s))
            self.cursor = pos + len(s)

    def backspace(self, n=1):
        n = min(n, self.cursor)
        if n:
            start = self.cursor - n
            self.history.execute(Delete(start, n))
            self.cursor = start

    def undo(self):
        return self.history.undo()

    def redo(self):
        return self.history.redo()

    def save(self):
        self.history.mark_saved()

    @property
    def dirty(self):
        return self.history.dirty

    def replace_all(self, old, new):
        """Replace every non-overlapping `old` with `new` as one undo entry."""
        if not old:
            raise ValueError("cannot replace an empty string")
        positions = self.buffer.find_all(old)
        if not positions:
            return 0
        delta = len(new) - len(old)
        cursor, shift, inside = self.cursor, 0, None
        for p in positions:
            if p + len(old) <= cursor:
                shift += delta
            elif p < cursor:
                inside = p + shift + len(new)
                break
            else:
                break
        with self.history.group("replace all"):
            for i, p in enumerate(positions):
                at = p + i * delta
                self.history.execute(Delete(at, len(old)))
                if new:
                    self.history.execute(Insert(at, new))
        self.cursor = inside if inside is not None else cursor + shift
        return len(positions)
