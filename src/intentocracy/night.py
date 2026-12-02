"""Night Ministry: bounded background evaluation and maintenance. Foreground work always wins.

Runs only when the control plane is idle, not paused and not under backpressure. There is no token or job budget
(Sovereign decision 2026-10-15); usage is reported, never capped."""
import subprocess
import time

from . import benchmarks, breakers, champions, db, improve, memory, orchestrator

MAINTENANCE_EVERY_S = 6 * 3600


def budget_usage(conn) -> dict:
    return {
        "jobs_last_hour": conn.execute("SELECT count(*) FROM events WHERE kind='night.job' AND ts >= ?",
                                       (breakers._ago(60),)).fetchone()[0],
        **{f"background_tokens_24h{'' if k == 'total' else '_' + k}": v
           for k, v in breakers.tokens_spent(conn, breakers._ago(24 * 60), "mode != 'primary'").items()},
    }


def maintenance(conn, settings, embedder=None) -> dict:
    out = {}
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


class NightMinistry:
    def __init__(self, plane, interval_s: float = 60.0, run=subprocess.run):
        self.plane, self.interval_s, self.run = plane, interval_s, run
        self.last_maintenance = 0.0
        self.last = None

    def idle_reason(self) -> str | None:
        if self.plane.busy():
            return "foreground work active"
        if self.plane.paused.is_set():
            return "paused"
        return self.plane.backpressure()

    def tick(self, conn) -> dict | None:
        if (why := self.idle_reason()):
            return None
        out = {"tuning": improve.evaluate_observing(conn) + [{"applied": i} for i in improve.tune(conn)]}
        if time.monotonic() - self.last_maintenance > MAINTENANCE_EVERY_S:
            out["maintenance"] = maintenance(conn, self.plane.settings, self.plane.embedder)
            self.last_maintenance = time.monotonic()
        pick = "SELECT replay_id, agent_id FROM night_replay_queue WHERE status='queued' ORDER BY created_at LIMIT 1"
        queued = conn.execute(pick).fetchone()
        if queued is None and champions.enqueue_coverage_replays(conn, limit=2):
            queued = conn.execute(pick).fetchone()
        if self.idle_reason():  # re-check right before spending: foreground may have arrived
            return out
        run = self.run if self.run is not subprocess.run else self.plane.runner.bound("night")  # cancellable
        if queued:
            with self.plane.lanes.holding(conn, queued[1], f"night-{queued[0]}"):   # agent capacity is shared (ADR-017)
                job = orchestrator.execute_replay(conn, self.plane.settings, queued[0], run=run)
        elif (nb := benchmarks.next_benchmark(conn)):
            with self.plane.lanes.holding(conn, nb[0], f"night-bench-{nb[1]}"):
                job = benchmarks.run(conn, self.plane.settings, *nb, run=run)
        else:
            job = {"idle": "nothing to evaluate"}
        db.record_event(conn, "night.job", job)
        out["job"] = job
        self.last = out
        return out

    def loop(self):
        while not self.plane.stopping.wait(self.interval_s):
            conn = self.plane.conn()
            try:
                self.tick(conn)
            except Exception as e:  # noqa: BLE001 - background work never takes the plane down
                db.record_event(conn, "night.error", {"error": f"{type(e).__name__}: {e}"})
            finally:
                conn.close()
