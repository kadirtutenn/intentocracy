"""Save and load an EventStore as JSON lines.

Layout (format 1, used when the store has no snapshots):

    line 1:  {"format":1}
    then one line per stored event, in global position order:
             {"data":{...},"position":p,"stream":s,"type":t,"version":v}

Format 2 (store has snapshots): header {"format":2}, the same event lines,
then one line per snapshot ordered by (stream, version):
             {"snapshot":{"state":{...},"stream":s,"version":v}}

Every line is written with sort_keys=True and compact separators, and the
file ends with a newline, so the same store always produces byte-identical
output.
"""
import json

from .events import to_record, from_record
from .store import EventStore, StoredEvent

FORMAT = 1
SNAPSHOT_FORMAT = 2


def _line(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"))


def dumps(store):
    snaps = [(stream, version, state)
             for stream in sorted(store._snapshots)
             for version, state in sorted(store._snapshots[stream].items())]
    lines = [_line({"format": SNAPSHOT_FORMAT if snaps else FORMAT})]
    for se in store.all():
        rec = to_record(se.event)
        lines.append(_line({"position": se.position, "stream": se.stream,
                            "version": se.version, "type": rec["type"],
                            "data": rec["data"]}))
    for stream, version, state in snaps:
        lines.append(_line({"snapshot": {"stream": stream, "version": version, "state": state}}))
    return "\n".join(lines) + "\n"


def loads(text):
    lines = [line for line in text.splitlines() if line.strip()]
    if not lines:
        raise ValueError("empty file")
    fmt = json.loads(lines[0]).get("format")
    if fmt not in (FORMAT, SNAPSHOT_FORMAT):
        raise ValueError(f"unsupported format {fmt!r}")
    store = EventStore()
    snapshots = []
    for line in lines[1:]:
        rec = json.loads(line)
        if "snapshot" in rec:
            if fmt == FORMAT:
                raise ValueError("format 1 files cannot contain snapshots")
            snapshots.append(rec["snapshot"])
            continue
        ev = from_record(rec)
        store._restore(StoredEvent(rec["stream"], rec["version"], rec["position"], ev))
    for snap in snapshots:
        store.save_snapshot(snap["stream"], snap["version"], snap["state"])
    return store


def save(store, path):
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(dumps(store))


def load(path):
    with open(path, encoding="utf-8") as fh:
        return loads(fh.read())
