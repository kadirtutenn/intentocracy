"""In-memory model.

Notes are value objects: two notes are equal when every field is equal.
to_dict()/from_dict() produce and accept the payload shape of the *current*
file format version (see format.py); older shapes are handled by
migrations.py before from_dict() is called.
"""


class Note:
    __slots__ = ("id", "title", "body", "pinned", "created")

    def __init__(self, id, title, body="", pinned=False, created=0):
        if not isinstance(id, str) or not id:
            raise ValueError("note id must be a non-empty string")
        if not isinstance(created, int) or isinstance(created, bool) or created < 0:
            raise ValueError("created must be epoch seconds (int >= 0)")
        self.id = id
        self.title = str(title)
        self.body = str(body)
        self.pinned = bool(pinned)
        self.created = created

    def to_dict(self):
        return {"id": self.id, "title": self.title, "body": self.body,
                "pinned": self.pinned, "created": self.created}

    @classmethod
    def from_dict(cls, d):
        return cls(d["id"], d["title"], d["body"], d["pinned"], d["created"])

    def _key(self):
        return tuple(getattr(self, name) for name in self.__slots__)

    def __eq__(self, other):
        if not isinstance(other, Note):
            return NotImplemented
        return self._key() == other._key()

    def __repr__(self):
        return f"Note({self.id!r}, {self.title!r})"


class Notebook:
    def __init__(self, name, notes=()):
        self.name = str(name)
        self.notes = []
        for note in notes:
            self.add(note)

    def add(self, note):
        if any(n.id == note.id for n in self.notes):
            raise ValueError(f"duplicate note id {note.id!r}")
        self.notes.append(note)
        return note

    def get(self, note_id):
        for note in self.notes:
            if note.id == note_id:
                return note
        raise KeyError(note_id)

    def remove(self, note_id):
        self.notes.remove(self.get(note_id))

    def to_dict(self):
        return {"name": self.name, "notes": [n.to_dict() for n in self.notes]}

    @classmethod
    def from_dict(cls, d):
        return cls(d["name"], [Note.from_dict(n) for n in d["notes"]])

    def __eq__(self, other):
        if not isinstance(other, Notebook):
            return NotImplemented
        return self.name == other.name and self.notes == other.notes

    def __repr__(self):
        return f"Notebook({self.name!r}, {len(self.notes)} notes)"
