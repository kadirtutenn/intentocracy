"""SQLite: the authoritative operational state."""
import json
import re
import sqlite3
import uuid
from datetime import datetime, timezone
from pathlib import Path

MIGRATIONS = Path(__file__).parent / "migrations"


def now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def new_id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex[:12]}"


def dumps(obj) -> str:
    return json.dumps(obj, sort_keys=True, ensure_ascii=False, default=str)


def loads(text):
    return None if text is None else json.loads(text)


def connect(path) -> sqlite3.Connection:
    if str(path) != ":memory:":
        Path(path).parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(path), timeout=30, check_same_thread=False)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA foreign_keys=ON")
    conn.execute("PRAGMA busy_timeout=30000")
    migrate(conn)
    return conn


def migrate(conn: sqlite3.Connection) -> int:
    current = conn.execute("PRAGMA user_version").fetchone()[0]
    for f in sorted(MIGRATIONS.glob("*.sql")):
        n = int(re.match(r"(\d+)_", f.name).group(1))
        if n > current:
            conn.executescript(f"BEGIN;\n{f.read_text()}\nPRAGMA user_version={n};\nCOMMIT;")
            current = n
    return current


def record_event(conn, kind: str, payload: dict | None = None, *, intent_id=None, mission_id=None,
                 task_id=None, run_id=None, agent_id=None, commit: bool = True) -> str:
    eid = new_id("evt")
    conn.execute(
        "INSERT INTO events(event_id, ts, kind, intent_id, mission_id, task_id, run_id, agent_id, payload)"
        " VALUES (?,?,?,?,?,?,?,?,?)",
        (eid, now(), kind, intent_id, mission_id, task_id, run_id, agent_id, dumps(payload or {})),
    )
    if commit:
        conn.commit()
    return eid


def backup(conn: sqlite3.Connection, dest) -> None:
    target = sqlite3.connect(str(dest))
    with target:
        conn.backup(target)
    target.close()


def get_config(conn, key: str, default=None):
    """Latest active value of a versioned, tunable setting."""
    row = conn.execute("""SELECT value FROM config_versions WHERE key=? AND status='active'
                          ORDER BY created_at DESC LIMIT 1""", (key,)).fetchone()
    return loads(row[0]) if row else default


def set_config(conn, key: str, value, reason: str, status: str = "active") -> str:
    vid = new_id("cfg")
    prev = get_config(conn, key)
    if status == "active":
        conn.execute("UPDATE config_versions SET status='superseded' WHERE key=? AND status='active'", (key,))
    conn.execute("""INSERT INTO config_versions(version_id, key, value, previous, reason, status, created_at)
                    VALUES (?,?,?,?,?,?,?)""", (vid, key, dumps(value), dumps(prev), reason, status, now()))
    record_event(conn, "config.change", {"key": key, "version_id": vid, "value": value, "previous": prev,
                                         "reason": reason, "status": status})
    return vid
