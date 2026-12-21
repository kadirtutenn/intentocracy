"""Plain text buffer. Positions are 0-based character offsets."""


class Buffer:
    def __init__(self, text=""):
        self._text = str(text)

    @property
    def text(self):
        return self._text

    def __len__(self):
        return len(self._text)

    def insert(self, pos, s):
        if not 0 <= pos <= len(self._text):
            raise IndexError(f"insert position {pos} outside 0..{len(self._text)}")
        self._text = self._text[:pos] + s + self._text[pos:]

    def delete(self, pos, n):
        """Remove n characters starting at pos and return them."""
        if n < 0 or not 0 <= pos <= pos + n <= len(self._text):
            raise IndexError(f"delete {pos}+{n} outside 0..{len(self._text)}")
        removed = self._text[pos:pos + n]
        self._text = self._text[:pos] + self._text[pos + n:]
        return removed

    def find_all(self, needle):
        """Start offsets of non-overlapping occurrences, scanning left to right."""
        if not needle:
            raise ValueError("empty needle")
        out, i = [], self._text.find(needle)
        while i != -1:
            out.append(i)
            i = self._text.find(needle, i + len(needle))
        return out
