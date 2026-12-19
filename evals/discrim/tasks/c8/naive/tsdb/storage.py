"""Text persistence.

Format v1:
    #tsdb v1
    <name>,<ts>,<value>        one line per point, series in name order,
                               points in timestamp order, value as repr(float)

Format v2 (written by dumps):
    #tsdb v2
    #retention <name> <seconds>   one line per retention, in name order
    <name>,<ts>,<value>           as in v1 (expired points are never written)

dumps() output is canonical: dumps(loads(text)) == text for any file it wrote.
"""
from .db import Database

HEADER = "#tsdb v2"
HEADERS = ("#tsdb v1", "#tsdb v2")
RETENTION = "#retention "


def dumps(db):
    lines = [HEADER]
    lines.extend(f"{RETENTION}{name} {seconds}" for name, seconds in db.retentions())
    for name in db.names():
        for ts, value in db.series(name).points():
            lines.append(f"{name},{ts},{value!r}")
    return "\n".join(lines) + "\n"


def loads(text):
    lines = text.splitlines()
    if not lines or lines[0] not in HEADERS:
        raise ValueError("not a tsdb v1/v2 file")
    v2 = lines[0] == HEADER
    db = Database()
    for n, line in enumerate(lines[1:], start=2):
        if not line:
            continue
        if v2 and line.startswith(RETENTION):
            try:
                name, seconds = line[len(RETENTION):].split(" ")
                db.set_retention(name, int(seconds))
            except ValueError as exc:
                raise ValueError(f"line {n}: {exc}") from None
            continue
        try:
            name, ts, value = line.split(",")
            db.write(name, int(ts), float(value))
        except ValueError as exc:
            raise ValueError(f"line {n}: {exc}") from None
    return db


def save(db, path):
    with open(path, "w", encoding="ascii") as fh:
        fh.write(dumps(db))


def load(path):
    with open(path, encoding="ascii") as fh:
        return loads(fh.read())
