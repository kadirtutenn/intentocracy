import subprocess
import sys

import pytest

from intentocracy import db, states


def test_cli_version():
    out = subprocess.run([sys.executable, "-m", "intentocracy.cli", "--version"], capture_output=True, text=True)
    assert out.stdout.strip() == "intentocracy 0.1.0"


def test_db_pragmas(conn):
    assert conn.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
    assert conn.execute("PRAGMA foreign_keys").fetchone()[0] == 1


def test_migrate_idempotent(conn):
    v = conn.execute("PRAGMA user_version").fetchone()[0]
    assert v >= 1
    assert db.migrate(conn) == v


def test_ids_and_time():
    assert db.new_id("run").startswith("run_")
    assert db.now().endswith("Z")


def _mission(conn):
    t = db.now()
    conn.execute("INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, created_at) VALUES ('i1','x','x','low',?)", (t,))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m1','i1','NEW',?,?)", (t, t))
    conn.commit()


def test_state_machine_legal_and_illegal(conn):
    _mission(conn)
    states.transition(conn, "m1", "CLASSIFIED")
    with pytest.raises(states.IllegalTransition):
        states.transition(conn, "m1", "ACCEPTED")
    states.transition(conn, "m1", "BLOCKED")
    states.transition(conn, "m1", "READY")
    states.transition(conn, "m1", "CANCELLED")
    with pytest.raises(states.IllegalTransition):
        states.transition(conn, "m1", "READY")


def test_transition_writes_event(conn):
    _mission(conn)
    states.transition(conn, "m1", "CLASSIFIED", reason="r")
    ev = conn.execute("SELECT payload FROM events WHERE mission_id='m1' AND kind='mission.transition'").fetchone()
    assert db.loads(ev[0]) == {"from": "NEW", "to": "CLASSIFIED", "reason": "r"}


def test_foreign_keys_enforced(conn):
    import sqlite3
    with pytest.raises(sqlite3.IntegrityError):
        conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES ('m9','nope','NEW','t','t')")


def test_backup_restore(conn, tmp_path):
    _mission(conn)
    dest = tmp_path / "b.db"
    db.backup(conn, dest)
    restored = db.connect(dest)
    assert restored.execute("SELECT state FROM missions WHERE mission_id='m1'").fetchone()[0] == "NEW"


def test_session_start_is_compact(conn, settings, tmp_path, monkeypatch):
    from intentocracy import registry, session
    from intentocracy.ollaya import OllayaClient
    from tests.helpers import git_repo
    monkeypatch.setattr(registry, "observe", lambda *a, **k: [])
    out = session.start(conn, settings, git_repo(tmp_path / "p"), ollaya=OllayaClient("http://127.0.0.1:9", "x"))
    assert out["discovery"]["ollaya"] == "unavailable" and out["load_policy"]["full_history"] is False
    assert out["session"]["language"] == "python" and out["pending_missions"] == 0
    assert conn.execute("SELECT count(*) FROM events WHERE kind='session.start'").fetchone()[0] == 1
