import re
import sqlite3
from pathlib import Path

from intentocracy import db, patterns

MIG = sorted(db.MIGRATIONS.glob("*.sql"))
LATEST = int(re.match(r"(\d+)_", MIG[-1].name).group(1))


def num(f):
    return int(re.match(r"(\d+)_", f.name).group(1))


def schema(conn):
    return sorted(tuple(r) for r in conn.execute("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'"))


def test_registry_table_comes_only_from_a_versioned_migration():
    assert any(num(f) == 12 and "pattern_registry" in f.read_text() for f in MIG)
    assert "CREATE TABLE" not in Path(patterns.__file__).read_text().upper()   # no runtime schema creation in the module


def test_fresh_db_is_created_by_migrations_and_reopening_changes_nothing(tmp_path):
    p = tmp_path / "fresh.db"
    c = db.connect(p)
    assert c.execute("PRAGMA user_version").fetchone()[0] == LATEST
    first = schema(c)
    assert any(r[1] == "pattern_registry" for r in first)
    c.close()
    c2 = db.connect(p)
    assert schema(c2) == first and c2.execute("PRAGMA user_version").fetchone()[0] == LATEST


def test_existing_db_at_the_previous_version_upgrades_by_exactly_one_table_and_keeps_its_data(tmp_path):
    p = tmp_path / "old.db"
    raw = sqlite3.connect(p)
    for f in MIG:
        if num(f) < 12:
            raw.executescript(f"BEGIN;\n{f.read_text()}\nPRAGMA user_version={num(f)};\nCOMMIT;")
    raw.execute("INSERT INTO events(event_id, ts, kind, payload) VALUES ('evt_keep','2026-01-01T00:00:00Z','x','{}')")
    raw.commit()
    before = {r[0] for r in raw.execute("SELECT name FROM sqlite_master")}
    raw.close()
    c = db.connect(p)
    after = {r[0] for r in c.execute("SELECT name FROM sqlite_master")}
    assert {"pattern_registry", "sqlite_autoindex_pattern_registry_1"} <= after - before and before <= after   # later migrations add more
    assert c.execute("SELECT count(*) FROM events WHERE event_id='evt_keep'").fetchone()[0] == 1
    snap = schema(c)
    c.close()
    assert schema(db.connect(p)) == snap


def test_registry_has_52_patterns_and_rows_are_patterns_times_spec_versions(conn, monkeypatch):
    ids = [p.id for p in patterns.PATTERNS]
    assert len(ids) == len(set(ids)) == 52
    patterns.sync(conn)
    assert patterns.sync(conn) == []                                   # idempotent: same specs, no new rows
    rows = lambda: conn.execute("SELECT count(*) FROM pattern_registry").fetchone()[0]
    assert rows() == 52 == conn.execute("SELECT count(DISTINCT pattern_id) FROM pattern_registry").fetchone()[0]
    orig = patterns.spec                                              # a spec change is a NEW immutable row for that pattern only
    monkeypatch.setattr(patterns, "spec", lambda p, rt=None: {**orig(p, rt), "threshold": "changed"} if p.id == "skill-router" else orig(p, rt))
    assert patterns.sync(conn) == ["skill-router"]
    assert rows() == 53 and conn.execute("SELECT count(DISTINCT pattern_id) FROM pattern_registry").fetchone()[0] == 52
