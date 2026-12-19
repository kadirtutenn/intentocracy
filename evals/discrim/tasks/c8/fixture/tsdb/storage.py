"""Text persistence.

Format v1:
    #tsdb v1
    <name>,<ts>,<value>        one line per point, series in name order,
                               points in timestamp order, value as repr(float)

dumps() output is canonical: dumps(loads(text)) == text for any file it wrote.
"""
from .db import Database

HEADER = "#tsdb v1"


def dumps(db):
    lines = [HEADER]
    for name in db.names():
        for ts, value in db.series(name).points():
            lines.append(f"{name},{ts},{value!r}")
    return "\n".join(lines) + "\n"


def loads(text):
    lines = text.splitlines()
    if not lines or lines[0] != HEADER:
        raise ValueError("not a tsdb v1 file")
    db = Database()
    for n, line in enumerate(lines[1:], start=2):
        if not line:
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
