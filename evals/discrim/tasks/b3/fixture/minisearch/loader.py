"""Bulk loading of documents from a simple text format.

Each record is a line `id<TAB>text`. Lines starting with '#' are comments.
A record whose id is already indexed replaces that document's text.
A record with an empty text removes the document.
"""


def load_records(index, lines):
    """Apply records to the index. Returns (added, updated, removed) counts."""
    added = updated = removed = 0
    for lineno, raw in enumerate(lines, 1):
        line = raw.rstrip("\n")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if "\t" not in line:
            raise ValueError("line %d: expected id<TAB>text" % lineno)
        doc_id, text = line.split("\t", 1)
        doc_id = doc_id.strip()
        if not text.strip():
            if doc_id in index:
                index.remove(doc_id)
                removed += 1
            continue
        if doc_id in index:
            index.update(doc_id, text)
            updated += 1
        else:
            index.add(doc_id, text)
            added += 1
    return added, updated, removed
