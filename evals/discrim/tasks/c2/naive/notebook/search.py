"""Queries over a Notebook. Results are lists of notes."""
from .model import normalize_tag


def recent(notebook, since_epoch):
    """Notes created at or after `since_epoch`, newest first (ties by id)."""
    hits = [n for n in notebook.notes if n.created >= since_epoch]
    return sorted(hits, key=lambda n: (-n.created, n.id))


def find(notebook, text):
    """Case-insensitive substring search in title and body, sorted by id."""
    needle = text.casefold()
    hits = [n for n in notebook.notes
            if needle in n.title.casefold() or needle in n.body.casefold()]
    return sorted(hits, key=lambda n: n.id)


def pinned(notebook):
    return sorted((n for n in notebook.notes if n.pinned), key=lambda n: n.id)


def tagged(notebook, tag):
    """Notes carrying `tag` (normalised like Note tags), sorted by id."""
    tag = normalize_tag(tag)
    return sorted((n for n in notebook.notes if tag in n.tags), key=lambda n: n.id)
