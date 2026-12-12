"""Save and load an EventStore as JSON lines.

Layout (format 1):

    line 1:  {"format":1}
    then one line per stored event, in global position order:
             {"data":{...},"position":p,"stream":s,"type":t,"version":v}

Every line is written with sort_keys=True and compact separators, and the
file ends with a newline, so the same store always produces byte-identical
output.
"""
import json

from .events import to_record, from_record
from .store import EventStore, StoredEvent

FORMAT = 1


def _line(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"))


def dumps(store):
    lines = [_line({"format": FORMAT})]
    for se in store.all():
        rec = to_record(se.event)
        lines.append(_line({"position": se.position, "stream": se.stream,
                            "version": se.version, "type": rec["type"],
                            "data": rec["data"]}))
    return "\n".join(lines) + "\n"


def loads(text):
    lines = [line for line in text.splitlines() if line.strip()]
    if not lines:
        raise ValueError("empty file")
    header = json.loads(lines[0])
    if header.get("format") != FORMAT:
        raise ValueError(f"unsupported format {header.get('format')!r}")
    store = EventStore()
    for line in lines[1:]:
        rec = json.loads(line)
        ev = from_record(rec)
        store._restore(StoredEvent(rec["stream"], rec["version"], rec["position"], ev))
    return store


def save(store, path):
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(dumps(store))


def load(path):
    with open(path, encoding="utf-8") as fh:
        return loads(fh.read())
