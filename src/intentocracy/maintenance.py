"""Hourly upkeep: self-tuning, permission expiry, worktree prune, memory TTL and reindex. Never spends agent tokens."""
import subprocess

from . import db, improve, memory


def run(conn, embedder=None) -> dict:
    out = {"tuning": improve.evaluate_observing(conn) + [{"applied": i} for i in improve.tune(conn)]}
    if embedder is not None:
        try:
            out["reindexed"] = memory.reindex(conn, embedder)
        except memory.EmbeddingUnavailable as e:
            out["reindex"] = f"skipped: {e}"
    expired = conn.execute("""SELECT permission_id FROM permissions WHERE revoked_at IS NULL AND expires_at IS NOT NULL
                              AND expires_at <= ? AND permission_id NOT IN
                              (SELECT json_extract(payload, '$.permission_id') FROM events WHERE kind='security.expired')""",
                           (db.now(),)).fetchall()
    for (pid,) in expired:
        db.record_event(conn, "security.expired", {"permission_id": pid})
    out["expired_permissions"] = len(expired)
    for (path,) in conn.execute("SELECT DISTINCT path FROM projects"):
        try:   # one hung repo (network mount, lock) must not stall the rest of maintenance
            subprocess.run(["git", "-C", path, "worktree", "prune"], capture_output=True, timeout=60)
        except subprocess.TimeoutExpired:
            continue
    out["stale_memories"] = conn.execute("""UPDATE memory_documents SET superseded_by='expired' WHERE superseded_by IS NULL
                                            AND ttl_days IS NOT NULL AND julianday('now') - julianday(created_at) > ttl_days""").rowcount
    conn.commit()
    return out


def loop(plane) -> None:
    """Daemon thread: first pass shortly after start, then hourly. A failed pass is an event, never a crash."""
    delay = 60
    while not plane.stopping.wait(delay):
        delay = 3600
        conn = plane.conn()
        try:
            db.record_event(conn, "maintenance.run", run(conn, plane.embedder))
        except Exception as e:  # noqa: BLE001 - background work never takes the plane down
            db.record_event(conn, "maintenance.error", {"error": f"{type(e).__name__}: {e}"})
        finally:
            conn.close()
