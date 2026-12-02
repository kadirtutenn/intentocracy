"""Agent lanes: per-agent capacity shared by every concurrently running job (ADR-017).

A job claims one slot of exactly the agent routing picked; routing itself is busy-aware (router.route(busy=...)).
When no eligible agent has a free slot the job waits here and is dispatched to whichever eligible agent frees first."""
import threading
from contextlib import contextmanager

from . import db


class JobCancelled(Exception):
    pass


class SlotWait(Exception):
    """Raised by do_route when only agents it will not use are free: the job keeps waiting for a slot."""


RUNTIME_CAPACITY = {"opencode": 4}   # free providers rate-limit bursts; one storm would open the whole runtime's circuit


def capacity(conn, agent_id: str) -> int:
    return int((db.get_config(conn, "plane.agent_capacity") or {}).get(agent_id, 1))


def runtime_capacity(conn, runtime: str) -> int | None:
    """Concurrent jobs per runtime (`plane.runtime_capacity` overrides; None = unlimited)."""
    cap = {**RUNTIME_CAPACITY, **(db.get_config(conn, "plane.runtime_capacity") or {})}.get(runtime)
    return None if cap is None else int(cap)


class Lanes:
    def __init__(self):
        self.cond = threading.Condition()
        self.held: dict[str, str] = {}      # job_id -> agent_id it occupies
        self.waiting: set[str] = set()      # jobs with no free eligible agent

    def counts(self) -> dict[str, int]:
        with self.cond:
            out: dict[str, int] = {}
            for a in self.held.values():
                out[a] = out.get(a, 0) + 1
            return out

    def release(self, job_id: str) -> None:
        with self.cond:
            self.held.pop(job_id, None)
            self.waiting.discard(job_id)
            self.cond.notify_all()

    def job(self, job_id: str, cancelled=lambda: False) -> "JobLane":
        return JobLane(self, job_id, cancelled)

    @contextmanager
    def holding(self, conn, agent_id: str, job_id: str):
        """Background work (replay, benchmark) on one fixed agent: waits for and holds that agent's slot."""
        lane = self.job(job_id)
        lane.route(conn, [{"agent_id": agent_id}], lambda busy: {"selected_agent_id": agent_id})
        try:
            yield
        finally:
            lane.release()


class JobLane:
    def __init__(self, lanes: Lanes, job_id: str, cancelled):
        self.lanes, self.job_id, self.cancelled = lanes, job_id, cancelled

    def route(self, conn, candidates: list[dict], do_route) -> dict:
        """Run `do_route(busy_ids)` once at least one candidate has a free slot, and claim the chosen agent atomically.
        ponytail: routing runs under the lanes lock (ms; a semantic tie-break may take longer) so choose+claim cannot race."""
        ids = [c["agent_id"] for c in candidates]
        L = self.lanes
        if conn is not None and conn.in_transaction:
            conn.commit()   # never wait for a slot while holding sqlite's write lock: other jobs would hit "database is locked"
        with L.cond:
            L.held.pop(self.job_id, None)   # a retry re-routes: its own previous slot is not competition
            while True:
                if self.cancelled():
                    L.waiting.discard(self.job_id)
                    raise JobCancelled(self.job_id)
                load: dict[str, int] = {}
                for a in L.held.values():
                    load[a] = load.get(a, 0) + 1
                rt: dict[str, int] = {}
                for a, n in load.items():
                    rt[a.split(":")[0]] = rt.get(a.split(":")[0], 0) + n
                full = {r for r, n in rt.items() if (c := runtime_capacity(conn, r)) is not None and n >= c}
                busy = {a for a in ids if load.get(a, 0) >= capacity(conn, a) or a.split(":")[0] in full}
                if len(busy) < len(ids):
                    try:
                        d = do_route(busy)
                    except SlotWait:
                        d = None
                    if d is not None:
                        L.held[self.job_id] = d["selected_agent_id"]
                        L.waiting.discard(self.job_id)
                        L.cond.notify_all()
                        return d
                L.waiting.add(self.job_id)
                L.cond.wait(0.5)

    def release(self) -> None:
        self.lanes.release(self.job_id)
