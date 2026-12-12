"""In-memory model.

Notes are value objects: two notes are equal when every field is equal.
to_dict()/from_dict() produce and accept the payload shape of the *current*
file format version (see format.py); older shapes are handled by
migrations.py before from_dict() is called.
"""
from datetime import datetime
import re
import time

ISO_FORMAT = "%Y-%m-%dT%H:%M:%SZ"
_ISO_RE = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z\Z")


def epoch_to_iso(epoch):
    """Epoch seconds -> 'YYYY-MM-DDTHH:MM:SSZ' (UTC)."""
    return datetime.fromtimestamp(epoch).strftime(ISO_FORMAT)


def iso_to_epoch(text):
    if not isinstance(text, str) or not _ISO_RE.match(text):
        raise ValueError(f"created_at must look like YYYY-MM-DDTHH:MM:SSZ, got {text!r}")
    try:
        return int(datetime.strptime(text, ISO_FORMAT).timestamp())
    except ValueError:
        raise ValueError(f"invalid created_at {text!r}") from None


def normalize_tag(tag):
    if not isinstance(tag, str):
        raise TypeError(f"tags must be strings, got {tag!r}")
    tag = tag.strip().lower()
    if not tag:
        raise ValueError("empty tag")
    return tag


def normalize_tags(tags):
    if isinstance(tags, str):
        raise TypeError("tags must be an iterable of strings, not a string")
    return tuple(sorted({normalize_tag(t) for t in tags}))


class Note:
    __slots__ = ("id", "title", "body", "pinned", "created_at", "tags")

    def __init__(self, id, title, body="", pinned=False, created=None, *, created_at=None, tags=()):
        if not isinstance(id, str) or not id:
            raise ValueError("note id must be a non-empty string")
        if created is not None and created_at is not None:
            raise ValueError("pass either created or created_at, not both")
        if created_at is None:
            created = 0 if created is None else created
            if not isinstance(created, int) or isinstance(created, bool) or created < 0:
                raise ValueError("created must be epoch seconds (int >= 0)")
            created_at = epoch_to_iso(created)
        elif iso_to_epoch(created_at) < 0:
            raise ValueError("created_at before 1970")
        self.id = id
        self.title = str(title)
        self.body = str(body)
        self.pinned = bool(pinned)
        self.created_at = created_at
        self.tags = normalize_tags(tags)

    @property
    def created(self):
        """Epoch seconds (read-only view of created_at)."""
        return iso_to_epoch(self.created_at)

    def to_dict(self):
        return {"id": self.id, "title": self.title, "body": self.body,
                "pinned": self.pinned, "created_at": self.created_at,
                "tags": list(self.tags)}

    @classmethod
    def from_dict(cls, d):
        return cls(d["id"], d["title"], d["body"], d["pinned"],
                   created_at=d["created_at"], tags=d["tags"])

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
