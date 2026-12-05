"""The persistent control plane: loopback-only HTTP API, a bounded pool of concurrent mission workers, restart recovery.

The daemon owns mutation. The CLI and the Mac app are clients."""
import collections
import json
import os
import subprocess
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from . import __version__, archmap, autocompact, uiapi, lanes as lanesmod, titles, verify, backfill, breakers, champions, improve, night, security, session, classify, db, memory, orchestrator, registry, router, skills, states, workspace, taskgraph, ingress, feed, priors, dbview, agentalerts, agentusage, keys, sysrouter
from .config import Settings
from .ollaya import OllayaClient

LOOPBACK = {"127.0.0.1", "::1", "localhost"}
TOKEN_HEADER = "X-Intentocracy-Token"
MAX_PAGE = 1000   # rows per API page


def token_path(settings: Settings) -> Path:
    return settings.home / "control.token"


def ensure_token(settings: Settings) -> str:
    """A random secret only local processes of this user can read (0600). Browsers cannot attach it."""
    import os
    import secrets
    p = token_path(settings)
    if not p.exists():
        p.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(secrets.token_urlsafe(32))
    os.chmod(p, 0o600)
    return p.read_text().strip()


def read_token(settings: Settings) -> str | None:
    try:
        return token_path(settings).read_text().strip()
    except OSError:
        return None
DISCOVERY_INTERVAL_S = 15 * 60
IN_FLIGHT = ("NEW", "CLASSIFIED", "PLANNED", "BUDGETED", "READY", "RUNNING")


JobCancelled = lanesmod.JobCancelled
MAX_CONCURRENT_DEFAULT, MAX_CONCURRENT_LIMIT = 10, 10


def close_mission(conn, settings: Settings, mission_id: str, to: str, reason: str) -> None:
    """Interrupt a mission's live runs, free their worktrees and close it (never silently resumed)."""
    for r in conn.execute("SELECT run_id, workdir FROM runs WHERE mission_id=? AND status='running'", (mission_id,)).fetchall():
        conn.execute("""UPDATE runs SET status='interrupted', execution_status='interrupted', ended_at=?, failure_type=?,
                        accepted=0, acceptance_source='runtime' WHERE run_id=?""",
                     (db.now(), "ENVIRONMENT" if to == "FAILED" else None, r["run_id"]))
        if r["workdir"] and Path(r["workdir"]).is_relative_to(settings.worktrees):
            proj = conn.execute("SELECT p.path FROM missions m JOIN projects p ON p.project_id=m.project_id "
                                "WHERE m.mission_id=?", (mission_id,)).fetchone()
            if proj:
                workspace.release({"path": proj[0]}, Path(r["workdir"]))
    conn.commit()
    state = conn.execute("SELECT state FROM missions WHERE mission_id=?", (mission_id,)).fetchone()
    if state and to in states.TRANSITIONS.get(state[0], set()):
        states.transition(conn, mission_id, to, reason)


class Runner:
    """subprocess.run look-alike whose children can be killed from another thread."""

    def __init__(self):
        self.lock, self.procs, self.cancelled = threading.Lock(), {}, set()

    def bound(self, job_id: str):
        def run(cmd, *, cwd=None, timeout=None, stdin=None, capture_output=True, text=True, **_):
            with self.lock:  # a cancelled job may not start anything new
                if job_id in self.cancelled:
                    raise JobCancelled(job_id)
                p = subprocess.Popen(cmd, cwd=cwd, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                self.procs.setdefault(job_id, set()).add(p)
            try:
                out, err = p.communicate(timeout=timeout)
            except subprocess.TimeoutExpired:
                p.kill()
                out, err = p.communicate()
                raise subprocess.TimeoutExpired(cmd, timeout, out, err)
            finally:
                with self.lock:
                    self.procs.get(job_id, set()).discard(p)
            return subprocess.CompletedProcess(cmd, p.returncode, out, err)
        return run

    def kill(self, job_id: str) -> int:
        with self.lock:
            self.cancelled.add(job_id)
            procs = list(self.procs.get(job_id, ()))
        for p in procs:
            p.kill()
        return len(procs)


def recover(conn, settings: Settings) -> list[str]:
    """Missions interrupted by a crash are closed as FAILED/ENVIRONMENT, never silently resumed."""
    recovered = []
    for r in conn.execute("SELECT run_id, mission_id, workdir FROM runs WHERE status='running'").fetchall():
        conn.execute("UPDATE runs SET status='interrupted', execution_status='interrupted', ended_at=?, failure_type='ENVIRONMENT', accepted=0, acceptance_source='runtime' WHERE run_id=?",
                     (db.now(), r["run_id"]))
        if r["workdir"] and Path(r["workdir"]).is_relative_to(settings.worktrees):
            proj = conn.execute("SELECT p.path FROM missions m JOIN projects p ON p.project_id=m.project_id "
                                "WHERE m.mission_id=?", (r["mission_id"],)).fetchone()
            if proj:
                workspace.release({"path": proj[0]}, Path(r["workdir"]))
    conn.commit()
    # attribution must be complete: every interrupted run carries a failure row (also heals pre-fix recoveries)
    for r in conn.execute("""SELECT run_id FROM runs r WHERE status='interrupted' AND NOT EXISTS
                            (SELECT 1 FROM failures f WHERE f.run_id=r.run_id)""").fetchall():
        conn.execute("UPDATE runs SET failure_type='ENVIRONMENT', accepted=0, acceptance_source='runtime' "
                     "WHERE run_id=? AND failure_type IS NULL", (r["run_id"],))
        verify.record_evaluation(conn, r["run_id"], "runtime", False, failure_type="ENVIRONMENT",
                                 evidence={"reason": "control plane restarted while the run was in flight"})
    stuck = conn.execute("""SELECT DISTINCT m.mission_id FROM missions m JOIN runs r ON r.mission_id=m.mission_id
                            WHERE m.state='VERIFYING' AND r.status='interrupted'""").fetchall()
    for m in conn.execute(f"SELECT mission_id FROM missions WHERE state IN ({','.join('?' * len(IN_FLIGHT))})",
                          IN_FLIGHT).fetchall() + stuck:
        states.transition(conn, m[0], "FAILED", "control plane restarted while the mission was in flight")
        recovered.append(m[0])
    if recovered:
        db.record_event(conn, "daemon.recovery", {"missions": recovered})
    return recovered


def chains(conn) -> dict[str, tuple[int, str]]:
    """mission_id -> (1-based attempt, root mission id) over parent_mission_id links; one query, ordered by creation."""
    rows = conn.execute("SELECT mission_id, parent_mission_id FROM missions ORDER BY created_at, rowid").fetchall()
    parent = {r[0]: r[1] for r in rows}
    seen: dict[str, int] = {}
    out = {}
    for mid, _ in rows:
        root = mid
        while parent.get(root) in parent:
            root = parent[root]
        seen[root] = seen.get(root, 0) + 1
        out[mid] = (seen[root], root)
    return out


def _strs(v) -> list[str]:
    return [str(x)[:500] for x in v] if isinstance(v, list) else []


def run_rejection(conn, run_id: str) -> str | None:
    """Plain-text reason a run was not accepted, from stored facts only: human verdict note, failed check command and
    exit code, independent verifier note, autonomous_reject unmet items, else the failure type. None if not rejected."""
    r = conn.execute("SELECT accepted, failure_type, worker_return FROM runs WHERE run_id=?", (run_id,)).fetchone()
    if r is None or r["accepted"] != 0:
        return None
    ev = {}
    for e in conn.execute("SELECT evaluator_type, passed, evidence FROM evaluations WHERE run_id=? ORDER BY created_at, rowid", (run_id,)):
        ev[e["evaluator_type"]] = (e["passed"], db.loads(e["evidence"]) or {})
    parts = []
    if "human" in ev and not ev["human"][0] and ev["human"][1].get("reason"):
        parts.append(f"rejected by the Sovereign: {ev['human'][1]['reason']}")
    for kind in ("deterministic", "runtime"):
        for c in ((ev.get(kind, (0, {}))[1].get("checks") or {}).get("results") or []):
            if c.get("exit_code") != 0:
                tail = " ".join(str(c.get("brief") or c.get("tail") or "").split())[-300:]
                parts.append(f"check failed: {c['cmd']} (exit {c.get('exit_code') if c.get('exit_code') is not None else 'timeout'})"
                             + (f": {tail}" if tail else ""))
    if "independent_verifier" in ev and not ev["independent_verifier"][0]:
        parts.append(f"verifier: {ev['independent_verifier'][1].get('reason') or 'rejected'}")
    if "grounding" in ev and not ev["grounding"][0]:
        parts.append("cited evidence does not resolve: " + ", ".join(map(str, ev["grounding"][1].get("unresolved") or [])))
    if not parts:
        rej = conn.execute("SELECT payload FROM events WHERE run_id=? AND kind='run.autonomous_reject' ORDER BY ts DESC LIMIT 1",
                           (run_id,)).fetchone()
        parts += _strs((db.loads(rej[0]) or {}).get("unmet")) if rej else []
    if not parts:
        wr = db.loads(r["worker_return"]) or {}
        if wr.get("STATUS") not in (None, "DONE"):
            parts.append(f"worker reported {wr['STATUS']}" + (f": {wr['NEXT_ACTION']}" if wr.get("NEXT_ACTION") else ""))
    if not parts and r["failure_type"]:
        parts.append(f"failed: {r['failure_type']}")
    return "; ".join(parts)[:1500] or None


def run_outcome(conn, run_id: str | None) -> dict:
    """What the final run reported and what verification found, assembled from runs/evaluations; null when unknown."""
    out = {"result": None, "evidence": [], "tests": [], "risks": [], "verification": {"status": None, "detail": None},
           "rejection_reason": None}
    r = conn.execute("SELECT worker_return, verification_status FROM runs WHERE run_id=?", (run_id,)).fetchone() if run_id else None
    if r is None:
        return out
    wr = db.loads(r["worker_return"]) or {}
    out.update(result=str(wr["RESULT"])[:2048] if wr.get("RESULT") is not None else None, evidence=_strs(wr.get("EVIDENCE")),
               tests=_strs(wr.get("TESTS")), risks=_strs(wr.get("RISKS")), rejection_reason=run_rejection(conn, run_id))
    detail = None
    for (e,) in conn.execute("SELECT evidence FROM evaluations WHERE run_id=? ORDER BY created_at DESC, rowid DESC", (run_id,)):
        res = ((db.loads(e) or {}).get("checks") or {}).get("results")
        if res:
            bad = [f"{c['cmd']} (exit {c.get('exit_code')})" for c in res if c.get("exit_code") != 0]
            detail = ("failed: " + "; ".join(bad)) if bad else f"{len(res)} check(s) passed"
            break
    out["verification"] = {"status": r["verification_status"], "detail": detail}
    return out


class ControlPlane:
    def __init__(self, settings: Settings, ollaya: OllayaClient | None = None, run=None, embedder=None):
        if settings.host not in LOOPBACK:
            raise ValueError(f"refusing to bind {settings.host}: the control plane is loopback-only")
        # Intents, agent output, memory and backups are private to this user, not to every account on the Mac.
        os.umask(0o077)
        settings.home.mkdir(parents=True, exist_ok=True)
        os.chmod(settings.home, 0o700)
        self.settings = settings
        self.token = ensure_token(settings)
        self.ollaya = ollaya or OllayaClient(settings.ollaya_url, settings.ollaya_model)
        if embedder is None:
            from .memory import embedder_from
            embedder = embedder_from(settings)
        self.embedder = embedder
        self.pending: collections.deque = collections.deque()   # submitted, not yet given a pool slot (in memory)
        self.cv = threading.Condition()
        self.dispatched: set[str] = set()                       # jobs holding a pool slot
        self.active: dict[str, str] = {}                        # job_id -> started_at
        self.lanes = lanesmod.Lanes()                           # per-agent capacity
        self.results: dict[str, dict] = {}
        self.done: dict[str, threading.Event] = {}
        self.job_missions: dict[str, str] = {}
        self.paused = threading.Event()
        self.stopping = threading.Event()
        self.runner = Runner()
        self._run_override = run
        self.backpressure = breakers.backpressure
        self.backpressure_poll_s = 5.0
        self.heartbeat_s = 15.0
        self.cancel_reason: dict[str, str] = {}
        from .night import NightMinistry
        self.night = NightMinistry(self, run=run or subprocess.run)
        conn = self.conn()
        self.recovered = recover(conn, settings)
        self.max_concurrent(conn)
        self.backfill = backfill.all_(conn)  # idempotent historical corrections
        conn.close()

    def conn(self):
        return db.connect(self.settings.db_path)

    # --- work ---
    @property
    def current(self) -> str | None:   # first active job: what old clients see as "active_job"
        return next(iter(self.active), None)

    @current.setter
    def current(self, job_id: str | None):
        self.active.clear() if job_id is None else self.active.setdefault(job_id, db.now())

    def max_concurrent(self, conn) -> int:
        self.max_concurrent_cached = max(1, min(MAX_CONCURRENT_LIMIT, int(db.get_config(conn, "plane.max_concurrent", MAX_CONCURRENT_DEFAULT))))
        return self.max_concurrent_cached

    def set_concurrency(self, conn, body: dict) -> dict:
        if "max_concurrent" in body:
            n = body["max_concurrent"]
            if isinstance(n, bool) or not isinstance(n, int) or not 1 <= n <= MAX_CONCURRENT_LIMIT:
                raise ValueError(f"max_concurrent must be an integer in 1..{MAX_CONCURRENT_LIMIT}")
            db.set_config(conn, "plane.max_concurrent", n, "set by the Sovereign")
        if "agent_capacity" in body:
            cap = body["agent_capacity"]
            if not isinstance(cap, dict) or any(isinstance(v, bool) or not isinstance(v, int) or not 1 <= v <= MAX_CONCURRENT_LIMIT
                                                for v in cap.values()):
                raise ValueError(f"agent_capacity must map agent ids to integers in 1..{MAX_CONCURRENT_LIMIT}")
            db.set_config(conn, "plane.agent_capacity", {**(db.get_config(conn, "plane.agent_capacity") or {}), **cap},
                          "set by the Sovereign")
        with self.cv:
            self.cv.notify_all()
        return self.concurrency(conn)

    def concurrency(self, conn) -> dict:
        return {"max_concurrent": self.max_concurrent(conn), "agent_capacity": db.get_config(conn, "plane.agent_capacity") or {},
                "default_agent_capacity": 1}

    def submit(self, body: dict) -> str:
        job_id = db.new_id("job")
        self.done[job_id] = threading.Event()
        self.results[job_id] = {"job_id": job_id, "state": "QUEUED",
                                **{k: body[k] for k in ("intent_id", "mission_id") if body.get(k)}}
        with self.cv:
            self.pending.append((job_id, body))
            self.cv.notify_all()
        return job_id

    def worker(self):
        """Dispatcher: hands each pending job its own thread (and sqlite connection) while a pool slot is free."""
        conn = self.conn()
        while not self.stopping.is_set():
            with self.cv:
                if self.paused.is_set() or not self.pending or len(self.dispatched) >= self.max_concurrent(conn):
                    self.cv.wait(0.3)
                    continue
                job_id, body = self.pending.popleft()
                self.dispatched.add(job_id)
            threading.Thread(target=self._job, args=(job_id, body), daemon=True, name=f"job-{job_id}").start()

    def _job(self, job_id: str, body: dict):
        conn = self.conn()
        lane = self.lanes.job(job_id, lambda: job_id in self.runner.cancelled)
        try:
            self._run_job(conn, job_id, body, lane)
        finally:
            lane.release()
            self.active.pop(job_id, None)
            with self.cv:
                self.dispatched.discard(job_id)
                self.cv.notify_all()
            conn.close()
            self.done[job_id].set()

    def _run_job(self, conn, job_id: str, body: dict, lane):
        noted = False
        while (why := self.backpressure()) and not self.stopping.is_set():  # finish before starting more
            if not noted:
                db.record_event(conn, "daemon.backpressure", {"job_id": job_id, "reason": why})
                self.results[job_id] = {"job_id": job_id, "state": "DEFERRED", "message": why}
                noted = True
            time.sleep(self.backpressure_poll_s)
        if job_id in self.runner.cancelled:
            self.results[job_id] = {"job_id": job_id, "state": "CANCELLED"}
            if body.get("mission_id"):
                close_mission(conn, self.settings, body["mission_id"], "CANCELLED", self.cancel_reason.get(job_id, "cancelled before start"))
            return
        self.active[job_id] = db.now()
        try:
            if job_id in self.runner.cancelled:
                raise JobCancelled(job_id)
            out = orchestrator.run_intent(
                conn, self.settings, body["text"], body.get("project"),
                intent_id=body.get("intent_id"), mission_id=body.get("mission_id"),
                allow_write=bool(body.get("allow_write")), read_only=bool(body.get("read_only")),
                approve=bool(body.get("approve")), verify_cmds=body.get("verify") or [],
                re_target=body.get("re_target"), re_basis=body.get("re_basis"), re_purpose=body.get("re_purpose"),
                frontier=bool(body.get("frontier")), decompose=bool(body.get("decompose")),
                follow_up_of=body.get("follow_up_of"), parent_mission_id=body.get("parent_mission_id"), artifact_refs=body.get("artifact_refs"), origin=body.get("origin"), project_how=body.get("project_how"),
                title=body.get("title"), summary=body.get("summary"), agent=body.get("agent"),
                ollaya=self.ollaya, embedder=self.embedder, lanes=lane,
                run=self._run_override or self.runner.bound(job_id),
                observe=lambda mid, j=job_id: self.job_missions.__setitem__(j, mid))
            res = out.to_dict()
            if job_id in self.runner.cancelled and out.state not in ("ARCHIVED", "CANCELLED"):
                states.transition(conn, out.mission_id, "CANCELLED", self.cancel_reason.get(job_id, "cancelled by the Sovereign"))
                res["state"] = "CANCELLED"
        except Exception as e:  # the control plane must survive a bad job, and leave no mission dangling
            cancelled = isinstance(e, JobCancelled) or job_id in self.runner.cancelled
            res = {"job_id": job_id, "state": "CANCELLED" if cancelled else "ERROR",
                   "message": self.cancel_reason.get(job_id, "cancelled by the Sovereign") if cancelled else f"{type(e).__name__}: {e}"}
            if (mid := self.job_missions.get(job_id) or body.get("mission_id")):
                res["mission_id"] = mid
                close_mission(conn, self.settings, mid, "CANCELLED" if cancelled else "FAILED", res["message"])
            db.record_event(conn, "daemon.job_error" if not cancelled else "daemon.job_cancelled", res)
        self.results[job_id] = {"job_id": job_id, **res}

    def discovery_loop(self):
        first = True
        while first or not self.stopping.wait(DISCOVERY_INTERVAL_S):
            conn = self.conn()
            try:
                if first:
                    session.start(conn, self.settings, ollaya=self.ollaya)  # registry reconcile + constitution + health
                else:
                    registry.discover(conn)
                registry.prune(conn)
                if (pending := registry.needs_probe(conn)) and not self.busy():
                    orchestrator.probe(conn, pending, run=self.runner.bound("probe"))  # unverified / cooled-down agents
                skills.discover_skills(conn, embedder=self.embedder)
                skills.discover_tools(conn)
            except Exception as e:  # noqa: BLE001 - discovery must never take the plane down
                db.record_event(conn, "daemon.discovery_error", {"error": f"{type(e).__name__}: {e}"})
            finally:
                conn.close()
            first = False

    def busy(self) -> bool:
        return bool(self.active or self.pending or self.dispatched)

    def run_replays(self, conn, limit: int) -> list[dict]:
        """Background evaluation work yields to foreground missions: it never starts while one is active."""
        out = []
        for row in conn.execute("SELECT replay_id, agent_id FROM night_replay_queue WHERE status='queued' ORDER BY created_at LIMIT ?",
                                (limit,)).fetchall():
            if self.busy() or self.paused.is_set() or self.backpressure():
                out.append({"replay_id": row[0], "status": "deferred", "reason": "foreground work has priority"})
                break
            with self.lanes.holding(conn, row[1], f"replay-{row[0]}"):
                out.append(orchestrator.execute_replay(conn, self.settings, row[0],
                                                       run=self._run_override or self.runner.bound(row[0])))
        return out

    # --- reads ---
    def health(self) -> dict:
        return {"ok": True, "version": __version__, "ollaya": self.ollaya.health(), "paused": self.paused.is_set(),
                "queue": len(self.pending) + len(self.lanes.waiting), "active_job": self.current,
                "active_jobs": self.active_jobs(), "max_concurrent": self.max_concurrent_cached,
                "agent_busy": self.lanes.counts(), "recovered": self.recovered}

    def active_jobs(self) -> list[dict]:
        held, waiting = dict(self.lanes.held), set(self.lanes.waiting)
        return [{"job_id": j, "mission_id": self.job_missions.get(j), "agent_id": held.get(j), "started_at": t}
                for j, t in list(self.active.items()) if j not in waiting]

    def status(self, conn) -> dict:
        agents = registry.all_agents(conn)
        return {
            **self.health(),
            "agents": {"healthy": sum(a["healthy"] for a in agents), "known": len(agents)},
            "missions": {r[0]: r[1] for r in conn.execute("SELECT state, count(*) FROM missions GROUP BY state")},
            "approvals": len(self.approvals(conn)),
        }

    def approvals(self, conn) -> list[dict]:
        out = []
        for m in conn.execute("""SELECT m.mission_id, i.raw_request, m.updated_at FROM missions m
                                 JOIN intents i ON i.intent_id=m.intent_id WHERE m.state='BLOCKED'
                                 ORDER BY m.updated_at DESC""").fetchall():
            acked = conn.execute("""SELECT 1 FROM events WHERE mission_id=? AND kind='approval.ack' LIMIT 1""", (m[0],)).fetchone()
            if acked:
                continue
            ev = conn.execute("""SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition'
                                 ORDER BY ts DESC LIMIT 1""", (m[0],)).fetchone()
            out.append({"kind": "blocked_mission", "mission_id": m[0], "intent": m[1],
                        "reason": db.loads(ev[0]).get("reason") if ev else None, "since": m[2]})
        for r in conn.execute("""SELECT r.run_id, r.agent_id, i.raw_request, r.ended_at FROM runs r
                                 JOIN missions m ON m.mission_id=r.mission_id JOIN intents i ON i.intent_id=m.intent_id
                                 WHERE r.accepted IS NULL AND r.ended_at IS NOT NULL AND r.mode='primary'
                                   AND (m.state='VERIFYING' OR json_extract(r.metadata, '$.acceptance_correction') IS NOT NULL)
                                   AND NOT EXISTS (SELECT 1 FROM evaluations e WHERE e.run_id=r.run_id
                                                   AND e.evaluator_type='human')""").fetchall():
            out.append({"kind": "awaiting_verdict", "run_id": r[0], "agent_id": r[1], "intent": r[2], "since": r[3]})
        return out

    def missions(self, conn, state=None, limit=50, origin="user", active=False, offset=0) -> list[dict]:
        """Supervision summary: intent, state, selected agent, verification, duration, CostVector summary, why."""
        rows = conn.execute(f"""SELECT m.mission_id, m.state, m.updated_at, m.created_at, m.parent_mission_id, i.raw_request,
                                      CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk, i.title, i.summary, p.name AS project
                               FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                               LEFT JOIN projects p ON p.project_id=m.project_id
                               WHERE (? IS NULL OR m.state=?) AND {uiapi.origin_sql(origin)}
                                 AND {uiapi.active_sql() if active else '1'} ORDER BY m.updated_at DESC LIMIT ? OFFSET ?""",
                            (state, state, max(1, min(int(limit), 500)), max(0, int(offset)))).fetchall()
        out, ch = [], chains(conn)
        wf = uiapi.workflows(conn, [m["mission_id"] for m in rows])
        for m in rows:
            r = conn.execute("""SELECT r.run_id, r.agent_id, r.mode, r.execution_status, r.verification_status, r.accepted,
                                       r.acceptance_source, r.failure_type, r.started_at, r.ended_at, r.cost, t.bucket,
                                       rd.rationale, rd.exploration
                                FROM runs r JOIN tasks t ON t.task_id=r.task_id
                                LEFT JOIN routing_decisions rd ON rd.routing_id=json_extract(r.metadata, '$.routing_id')
                                WHERE r.mission_id=? AND r.mode='primary' ORDER BY r.started_at DESC LIMIT 1""",
                             (m["mission_id"],)).fetchone()
            item = {**dict(m), "attempt": ch[m["mission_id"]][0], "root_mission_id": ch[m["mission_id"]][1],
                    "workflow": {"stage": m["state"].lower(), **wf[m["mission_id"]]}}
            if r:
                c = db.loads(r["cost"]) or {}
                item.update({
                    "run_id": r["run_id"], "agent_id": r["agent_id"], "bucket": r["bucket"],
                    "execution": r["execution_status"], "verification": r["verification_status"],
                    "accepted": r["accepted"], "acceptance_source": r["acceptance_source"], "failure_type": r["failure_type"],
                    "duration_s": c.get("wall_time_s"),
                    "cost": {k: c.get(k) for k in ("total_tokens", "input_fresh_tokens", "cache_read_tokens", "output_tokens",
                                                   "reasoning_tokens", "monetary_known_usd", "monetary_estimated_usd",
                                                   "verification_cost_s", "human_attention", "telemetry")},
                    "why": r["rationale"], "exploration": bool(r["exploration"])})
            out.append(item)
        return out

    def mission(self, conn, mission_id: str) -> dict | None:
        m = conn.execute("""SELECT m.*, i.title, i.summary, i.raw_request, p.name AS project FROM missions m
                            JOIN intents i ON i.intent_id=m.intent_id LEFT JOIN projects p ON p.project_id=m.project_id
                            WHERE m.mission_id=?""", (mission_id,)).fetchone()
        if m is None:
            return None
        tasks = [dict(t) for t in conn.execute("SELECT task_id, bucket, description, state FROM tasks WHERE mission_id=?",
                                               (mission_id,))]
        runs = []
        for r in conn.execute("""SELECT run_id, agent_id, status, accepted, failure_type, started_at,
                                 ended_at, cost, worker_return, mode FROM runs WHERE mission_id=? ORDER BY started_at""", (mission_id,)):
            d = dict(r)
            wr = db.loads(d.pop("worker_return")) or {}
            d.pop("mode")
            runs.append({**d, "result": str(wr["RESULT"])[:2048] if wr.get("RESULT") is not None else None,
                         "rejection_reason": run_rejection(conn, d["run_id"])})
        events = [{"ts": e[0], "kind": e[1], **db.loads(e[2])} for e in conn.execute(
            "SELECT ts, kind, payload FROM events WHERE mission_id=? ORDER BY ts", (mission_id,))]
        ch = chains(conn)
        attempt, root = ch[mission_id]
        attempts = []
        for mid in (k for k, v in ch.items() if v[1] == root):
            a = conn.execute("""SELECT m.state, r.agent_id, r.failure_type, r.accepted FROM missions m LEFT JOIN runs r
                                ON r.run_id=(SELECT run_id FROM runs WHERE mission_id=m.mission_id AND mode='primary'
                                             ORDER BY started_at DESC LIMIT 1) WHERE m.mission_id=?""", (mid,)).fetchone()
            attempts.append({"mission_id": mid, "state": a["state"], "agent_id": a["agent_id"],
                             "failure_type": a["failure_type"], "accepted": None if a["accepted"] is None else bool(a["accepted"])})
        final = next((r["run_id"] for r in reversed(runs)), None)
        prim = conn.execute("SELECT run_id FROM runs WHERE mission_id=? AND mode='primary' ORDER BY started_at DESC LIMIT 1",
                            (mission_id,)).fetchone()
        # one brief per run: the latest run.brief event for that run
        _briefs_by_run = {}
        for e in events:
            if e.get("kind") != "run.brief":
                continue
            rid = e.get("run_id")
            if rid is None:
                rid = e.get("run_id")
            _briefs_by_run[rid] = e
        briefs = list(_briefs_by_run.values())
        return {**dict(m), "tasks": tasks, "runs": runs, "events": events, "attempt": attempt, "root_mission_id": root,
                "attempts": attempts, "outcome": run_outcome(conn, prim[0] if prim else final), "briefs": briefs}

    def runs(self, conn, limit=20) -> list[dict]:
        rows = conn.execute("""SELECT r.run_id, r.mission_id, r.agent_id, r.status, r.accepted, r.failure_type,
                                      r.started_at, r.ended_at, r.cost, t.bucket FROM runs r JOIN tasks t ON t.task_id=r.task_id
                               ORDER BY r.started_at DESC LIMIT ?""", (limit,)).fetchall()
        return [{**dict(r), "cost": db.loads(r["cost"])} for r in rows]

    def routing(self, conn, limit=20) -> list[dict]:
        rows = conn.execute("""SELECT routing_id, task_id, selected_agent_id, exploration, rationale, created_at
                               FROM routing_decisions ORDER BY created_at DESC LIMIT ?""", (limit,)).fetchall()
        return [dict(r) for r in rows]

    def tree(self, conn, project: str | None = None, limit: int | None = None, include_temp: bool = False) -> dict:
        """Project > mission > task > run hierarchy with state, agent, duration, normalized tokens."""
        from datetime import datetime

        def _calc_duration(started_at, ended_at, cost_dict):
            if cost_dict and cost_dict.get("wall_time_s") is not None:
                try:
                    return float(cost_dict["wall_time_s"])
                except (ValueError, TypeError):
                    pass
            if started_at and ended_at:
                try:
                    s = datetime.fromisoformat(started_at.replace("Z", "+00:00"))
                    e = datetime.fromisoformat(ended_at.replace("Z", "+00:00"))
                    return max(0.0, (e - s).total_seconds())
                except Exception:
                    pass
            return None

        # Fixed 4 SELECT queries (no per-row queries)
        if project:
            proj_rows = conn.execute(
                "SELECT project_id, name, path, stage, dominant_language, git_sha, created_at, updated_at "
                "FROM projects WHERE project_id=? OR name=? ORDER BY name ASC", (project, project)
            ).fetchall()
            missions_query = (
                "SELECT m.mission_id, m.project_id, m.state, m.parent_mission_id, m.created_at, m.updated_at, "
                "i.intent_id, i.raw_request, CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk, i.title, i.summary FROM missions m JOIN intents i ON i.intent_id=m.intent_id "
                "WHERE m.project_id=? OR m.project_id IN (SELECT project_id FROM projects WHERE name=?) "
                "ORDER BY m.created_at DESC"
            )
            missions_rows = conn.execute(
                missions_query + (f" LIMIT {int(limit)}" if limit is not None else ""), (project, project)
            ).fetchall()
            tasks_rows = conn.execute(
                "SELECT t.task_id, t.mission_id, t.parent_task_id, t.bucket, t.description, t.state, t.created_at "
                "FROM tasks t JOIN missions m ON m.mission_id=t.mission_id "
                "WHERE m.project_id=? OR m.project_id IN (SELECT project_id FROM projects WHERE name=?) "
                "ORDER BY t.created_at ASC", (project, project)
            ).fetchall()
            runs_rows = conn.execute(
                "SELECT r.run_id, r.mission_id, r.task_id, r.agent_id, r.status, r.started_at, r.ended_at, r.cost, r.usage "
                "FROM runs r JOIN missions m ON m.mission_id=r.mission_id "
                "WHERE m.project_id=? OR m.project_id IN (SELECT project_id FROM projects WHERE name=?) "
                "ORDER BY r.started_at ASC", (project, project)
            ).fetchall()
        else:
            proj_rows = conn.execute(
                "SELECT project_id, name, path, stage, dominant_language, git_sha, created_at, updated_at "
                "FROM projects ORDER BY name ASC"
            ).fetchall()
            missions_query = (
                "SELECT m.mission_id, m.project_id, m.state, m.parent_mission_id, m.created_at, m.updated_at, "
                "i.intent_id, i.raw_request, CASE WHEN i.classification_status='pending' THEN NULL ELSE i.risk END AS risk, i.title, i.summary FROM missions m JOIN intents i ON i.intent_id=m.intent_id "
                "ORDER BY m.created_at DESC"
            )
            missions_rows = conn.execute(
                missions_query + (f" LIMIT {int(limit)}" if limit is not None else "")
            ).fetchall()
            tasks_rows = conn.execute(
                "SELECT task_id, mission_id, parent_task_id, bucket, description, state, created_at "
                "FROM tasks ORDER BY created_at ASC"
            ).fetchall()
            runs_rows = conn.execute(
                "SELECT run_id, mission_id, task_id, agent_id, status, started_at, ended_at, cost, usage "
                "FROM runs ORDER BY started_at ASC"
            ).fetchall()

        ch = chains(conn)
        runs_by_task: dict[str, list[dict]] = {}
        for r in runs_rows:
            c = db.loads(r["cost"]) or {}
            u = db.loads(r["usage"]) or {}
            dur = _calc_duration(r["started_at"], r["ended_at"], c)
            tok = c.get("total_tokens")
            runs_by_task.setdefault(r["task_id"], []).append({
                "run_id": r["run_id"],
                "task_id": r["task_id"],
                "mission_id": r["mission_id"],
                "agent_id": r["agent_id"],
                "agent": r["agent_id"],
                "status": r["status"],
                "state": r["status"],
                "started_at": r["started_at"],
                "ended_at": r["ended_at"],
                "duration_s": dur,
                "duration": dur,
                "tokens": tok,
                "normalized_tokens": tok,
                "cost": c,
                "usage": u,
            })

        tasks_by_mission: dict[str, list[dict]] = {}
        for t in tasks_rows:
            tid = t["task_id"]
            truns = runs_by_task.get(tid, [])
            tdur = sum(x["duration_s"] for x in truns if x["duration_s"] is not None)
            ttok = sum(x["tokens"] for x in truns if x["tokens"] is not None)
            tagent = truns[-1]["agent_id"] if truns else None
            tasks_by_mission.setdefault(t["mission_id"], []).append({
                "task_id": tid,
                "mission_id": t["mission_id"],
                "parent_task_id": t["parent_task_id"],
                "bucket": t["bucket"],
                "description": t["description"],
                "state": t["state"],
                "status": t["state"],
                "created_at": t["created_at"],
                "agent_id": tagent,
                "agent": tagent,
                "duration_s": tdur,
                "duration": tdur,
                "tokens": ttok,
                "normalized_tokens": ttok,
                "runs": truns,
            })

        missions_by_proj: dict[str | None, list[dict]] = {}
        for m in missions_rows:
            mid = m["mission_id"]
            mtasks = tasks_by_mission.get(mid, [])
            mdur = sum(x["duration_s"] for x in mtasks)
            mtok = sum(x["tokens"] for x in mtasks)
            magent = next((x["agent_id"] for x in reversed(mtasks) if x["agent_id"]), None)
            missions_by_proj.setdefault(m["project_id"], []).append({
                "mission_id": mid,
                "project_id": m["project_id"],
                "parent_mission_id": m["parent_mission_id"],
                "intent_id": m["intent_id"],
                "raw_request": m["raw_request"],
                "title": m["title"],
                "summary": m["summary"],
                "attempt": ch[mid][0],
                "root_mission_id": ch[mid][1],
                "risk": m["risk"],
                "state": m["state"],
                "status": m["state"],
                "created_at": m["created_at"],
                "updated_at": m["updated_at"],
                "agent_id": magent,
                "agent": magent,
                "duration_s": mdur,
                "duration": mdur,
                "tokens": mtok,
                "normalized_tokens": mtok,
                "tasks": mtasks,
            })

        hidden = set()
        if not project and not include_temp:   # same default as GET /projects: scratch/test dirs are not the Sovereign's projects
            hidden = {p["project_id"] for p in proj_rows if uiapi.is_temp(p["path"])}
            proj_rows = [p for p in proj_rows if p["project_id"] not in hidden]
        out_projects = []
        for p in proj_rows:
            pid = p["project_id"]
            pmissions = missions_by_proj.get(pid, [])
            pdur = sum(x["duration_s"] for x in pmissions)
            ptok = sum(x["tokens"] for x in pmissions)
            pagent = next((x["agent_id"] for x in reversed(pmissions) if x["agent_id"]), None)
            out_projects.append({
                "project_id": pid,
                "name": p["name"],
                "path": p["path"],
                "stage": p["stage"],
                "state": p["stage"] or "active",
                "status": p["stage"] or "active",
                "dominant_language": p["dominant_language"],
                "git_sha": p["git_sha"],
                "created_at": p["created_at"],
                "updated_at": p["updated_at"],
                "agent_id": pagent,
                "agent": pagent,
                "duration_s": pdur,
                "duration": pdur,
                "tokens": ptok,
                "normalized_tokens": ptok,
                "missions": pmissions,
            })

        known_pids = {p["project_id"] for p in proj_rows}
        for opid in missions_by_proj:
            if opid not in known_pids and opid not in hidden:
                omissions = missions_by_proj[opid]
                odur = sum(x["duration_s"] for x in omissions)
                otok = sum(x["tokens"] for x in omissions)
                oagent = next((x["agent_id"] for x in reversed(omissions) if x["agent_id"]), None)
                out_projects.append({
                    "project_id": opid or "unassigned",
                    "name": "unassigned",
                    "path": "",
                    "stage": None,
                    "state": "active",
                    "status": "active",
                    "dominant_language": None,
                    "git_sha": None,
                    "created_at": None,
                    "updated_at": None,
                    "agent_id": oagent,
                    "agent": oagent,
                    "duration_s": odur,
                    "duration": odur,
                    "tokens": otok,
                    "normalized_tokens": otok,
                    "missions": omissions,
                })

        return {"projects": out_projects}

    def tokens(self, conn, since: str | None = None) -> dict:
        """Token spend accounting: today total, per project, per agent; unknown usage estimated, never zero."""
        from datetime import datetime, timezone
        today_start = datetime.now(timezone.utc).strftime("%Y-%m-%dT00:00:00.000000Z")
        since_ts = since or today_start
        today = breakers.tokens_spent(conn, since_ts)

        projects_map: dict[str, dict] = {
            row["project_id"]: {
                "project_id": row["project_id"],
                "name": row["name"],
                "known": 0,
                "estimated_unknown": 0,
                "unknown_runs": 0,
                "total": 0,
            }
            for row in conn.execute("SELECT project_id, name FROM projects").fetchall()
        }
        agents_map: dict[str, dict] = {
            row["agent_id"]: {
                "agent_id": row["agent_id"],
                "known": 0,
                "estimated_unknown": 0,
                "unknown_runs": 0,
                "total": 0,
            }
            for row in conn.execute("SELECT agent_id FROM agents").fetchall()
        }

        rows = conn.execute("""
            SELECT r.agent_id, r.cost, m.project_id, COALESCE(p.name, m.project_id, 'unassigned') AS project_name
            FROM runs r
            LEFT JOIN missions m ON m.mission_id=r.mission_id
            LEFT JOIN projects p ON p.project_id=m.project_id
            WHERE r.started_at >= ? AND r.ended_at IS NOT NULL
        """, (since_ts,)).fetchall()

        for r in rows:
            c = db.loads(r["cost"]) or {}
            if c.get("total_tokens") is not None:
                k = c["total_tokens"]
                eu = 0
                ur = 0
            else:
                k = 0
                ur = 1
                eu = ((c.get("legacy_tokens") or {}).get("tokens") or breakers.UNKNOWN_USAGE_ESTIMATE)

            pid = r["project_id"] or "unassigned"
            pname = r["project_name"]
            if pid not in projects_map:
                projects_map[pid] = {
                    "project_id": pid,
                    "name": pname,
                    "known": 0,
                    "estimated_unknown": 0,
                    "unknown_runs": 0,
                    "total": 0,
                }
            projects_map[pid]["known"] += k
            projects_map[pid]["estimated_unknown"] += eu
            projects_map[pid]["unknown_runs"] += ur
            projects_map[pid]["total"] += k + eu

            aid = r["agent_id"]
            if aid not in agents_map:
                agents_map[aid] = {
                    "agent_id": aid,
                    "known": 0,
                    "estimated_unknown": 0,
                    "unknown_runs": 0,
                    "total": 0,
                }
            agents_map[aid]["known"] += k
            agents_map[aid]["estimated_unknown"] += eu
            agents_map[aid]["unknown_runs"] += ur
            agents_map[aid]["total"] += k + eu

        return {
            "today": today,
            "by_project": sorted(projects_map.values(), key=lambda x: x["total"], reverse=True),
            "by_agent": sorted(agents_map.values(), key=lambda x: x["total"], reverse=True),
            "by_mode": {m: breakers.tokens_spent(conn, since_ts, f"mode='{m}'")
                        for m in ("primary", "shadow", "replay", "verification")},
        }

    # --- mutations ---
    def cancel(self, conn, mission_or_job: str) -> dict:
        if mission_or_job.startswith("job_"):
            return {"killed": self.runner.kill(mission_or_job)}
        row = conn.execute("SELECT state FROM missions WHERE mission_id=?", (mission_or_job,)).fetchone()
        if row is None:
            raise KeyError(mission_or_job)
        owner = next((j for j, m in self.job_missions.items() if m == mission_or_job and j in self.active), None)
        if owner:  # only the job that owns this mission is stopped
            return {"killed": self.runner.kill(owner), "job_id": owner}
        close_mission(conn, self.settings, mission_or_job, "CANCELLED", "cancelled by the Sovereign")
        return {"state": conn.execute("SELECT state FROM missions WHERE mission_id=?", (mission_or_job,)).fetchone()[0]}

    def revoke(self, conn, permission_id: str) -> dict:
        """Revoke a grant and stop any live run that is exercising it: a revoked authority does not finish its work."""
        security.revoke(conn, permission_id)
        stopped = []
        for job in list(self.active):
            mid = self.job_missions.get(job)
            if not mid:
                continue
            for r in conn.execute("SELECT run_id, metadata FROM runs WHERE mission_id=? AND status='running'", (mid,)).fetchall():
                if permission_id in (db.loads(r["metadata"]).get("grants") or []):
                    self.cancel_reason[job] = f"grant {permission_id} revoked by the Sovereign"
                    db.record_event(conn, "security.revoke_propagated", {"permission_id": permission_id, "job_id": job},
                                    run_id=r["run_id"], mission_id=mid)
                    self.runner.kill(job)
                    stopped.append(r["run_id"])
        return {"revoked": permission_id, "stopped_runs": stopped}

    def grant(self, conn, mission_id: str, body: dict) -> str:
        """Human grants a blocked mission what it lacked; a fresh mission carries the new authority."""
        row = conn.execute("""SELECT m.state, i.raw_request, p.path, i.origin FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                              LEFT JOIN projects p ON p.project_id=m.project_id WHERE m.mission_id=?""",
                           (mission_id,)).fetchone()
        if row is None or row[0] != "BLOCKED":
            raise ValueError(f"{mission_id} is not blocked")
        # privileged gates read the permissions table, not the approve flag: an explicit grant must write it
        need = security.required_capabilities(row[1])
        asked = body.get("capabilities")
        caps = need if asked == "required" else [c for c in (asked or []) if c in need]
        for cap in caps:
            if security.missing(conn, [cap], row[2] or "*"):
                security.grant(conn, "*", cap, scope=row[2] or "*", ttl_hours=body.get("ttl_hours", 24))
        states.transition(conn, mission_id, "CANCELLED", "superseded by a human grant", grant=body)
        return self.submit({"text": row[1], "project": row[2], "approve": body.get("approve"), "parent_mission_id": mission_id, "origin": row[3],
                            "allow_write": body.get("allow_write"), "read_only": body.get("read_only"),
                            "verify": body.get("verify") or []})

    def graph_summary(self, conn) -> dict:
        mid = taskgraph.root(conn)
        return taskgraph.summary(conn, mid)

    def graph_tasks(self, conn) -> list[dict]:
        mid = taskgraph.root(conn)
        return taskgraph.tasks(conn, mid)

    def graph_next(self, conn, n: int = 5) -> list[dict]:
        mid = taskgraph.root(conn)
        ready_tasks = taskgraph.ready(conn, mid)
        return ready_tasks[:n] if n else ready_tasks

    def graph_add(self, conn, body: dict) -> dict:
        mid = body.get("mission_id") or taskgraph.root(conn)
        key = body.get("key") or body.get("plan_key")
        if not key:
            raise ValueError("key is required")
        desc = body.get("description") or body.get("desc") or key
        deps = tuple(body.get("deps") or ())
        acceptance = tuple(body.get("acceptance") or ())
        risk = body.get("risk", "low")
        scope = body.get("scope", "M")
        executor_class = body.get("executor_class", "any")
        verification = tuple(body.get("verification") or body.get("verify") or ())
        value = int(body.get("value", 5))
        tid = taskgraph.add(conn, mid, key, desc, deps=deps, acceptance=acceptance,
                            risk=risk, scope=scope, executor_class=executor_class,
                            verification=verification, value=value)
        return {"task_id": tid, "key": key, "plan_key": key, "mission_id": mid}

    def graph_mark(self, conn, body: dict) -> dict:
        mid = body.get("mission_id") or taskgraph.root(conn)
        key = body.get("key") or body.get("plan_key")
        if not key:
            raise ValueError("key is required")
        state = body.get("state")
        if not state:
            raise ValueError("state is required")
        blocker = body.get("blocker")
        executed_by = body.get("executed_by") or body.get("by")
        taskgraph.mark(conn, mid, key, state, blocker=blocker, executed_by=executed_by)
        return {"key": key, "plan_key": key, "state": state, "blocker": blocker, "executed_by": executed_by}

    def _intent_runner(self, conn, proj_path: str):
        """`runner(body) -> Outcome dict` for graph-style work: queued behind the foreground worker when it runs."""
        def runner(intent_body_data):
            kw = dict(allow_write=bool(intent_body_data.get("allow_write", True)),
                      read_only=bool(intent_body_data.get("read_only", False)),
                      approve=bool(intent_body_data.get("approve", False)),
                      verify_cmds=intent_body_data.get("verify") or [], agent=intent_body_data.get("agent"),
                      ollaya=self.ollaya, embedder=self.embedder)
            if self._run_override is None and any(t.name == "foreground-worker" and t.is_alive() for t in threading.enumerate()):
                jid = self.submit({**intent_body_data, "project": proj_path, "wait": True})
                self.done[jid].wait(timeout=3 * self.settings.run_timeout_s + 1200)
                return self.results.get(jid) or {}
            return orchestrator.run_intent(conn, self.settings, intent_body_data["text"],
                                           intent_body_data.get("project") or proj_path,
                                           run=self._run_override or self.runner.bound("step"), **kw).to_dict()
        return runner

    def graph_step(self, conn, body: dict) -> dict:
        mid = body.get("mission_id") or taskgraph.root(conn)
        proj_path = str(Path(body.get("project") or ".").expanduser().resolve())
        runner = self._intent_runner(conn, proj_path)

        res = taskgraph.step(conn, mid, proj_path, runner, ollaya=self.ollaya)
        if res is None:
            return {"key": None, "outcome": None, "message": "no runnable task"}
        return res


class Handler(BaseHTTPRequestHandler):
    plane: ControlPlane = None  # set by serve()

    def log_message(self, *a):
        pass

    def _send(self, code: int, obj):
        data = json.dumps(obj, default=str, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    MAX_BODY = 2_000_000   # attachments travel as paths (ingress caps them), so a request body is only JSON fields

    def _body(self) -> dict:
        """A JSON object, bounded: a bad length or non-object body is a 400, never a hang, an OOM or a 500."""
        n = int(self.headers.get("Content-Length") or 0)
        if not 0 <= n <= self.MAX_BODY:
            raise ValueError(f"Content-Length must be 0..{self.MAX_BODY}")
        body = json.loads(self.rfile.read(n) or b"{}") if n else {}
        if not isinstance(body, dict):
            raise ValueError("request body must be a JSON object")
        return body

    def do_GET(self):
        self._dispatch("GET")

    def do_POST(self):
        self._dispatch("POST")

    def _authorized(self, method: str, path: str) -> str | None:
        """Defends the loopback API against browsers (CSRF, DNS rebinding) and other local users."""
        import hmac
        host = (self.headers.get("Host") or "").rsplit(":", 1)[0].strip("[]")
        if host not in LOOPBACK:
            return f"host {host!r} refused"
        if method == "POST" and not (self.headers.get("Content-Type") or "").startswith("application/json"):
            return "POST requires application/json"
        if path == "/health":
            return None  # liveness only; carries no organizational data
        if not hmac.compare_digest(self.headers.get(TOKEN_HEADER) or "", self.plane.token):
            return "missing or wrong control token"
        return None

    def _stream(self, conn, cursor: int, mission_id: str | None) -> None:
        """Server-sent events over the persisted feed. `id:` is the cursor, so a reconnecting client resumes with
        Last-Event-ID and the replay is exactly the events it missed; heartbeats keep idle connections honest."""
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        idle = 0.0
        try:
            while not self.plane.stopping.is_set():
                batch = feed.read(conn, cursor, 100, mission_id)["events"]
                for e in batch:
                    cursor = e["cursor"]
                    self.wfile.write(f"id: {cursor}\nevent: {e['kind']}\ndata: {json.dumps(e, default=str, ensure_ascii=False)}\n\n".encode())
                if batch:
                    idle = 0.0
                elif idle >= self.plane.heartbeat_s:
                    self.wfile.write(b": heartbeat\n\n")
                    idle = 0.0
                self.wfile.flush()
                if not batch:
                    time.sleep(0.25)
                    idle += 0.25
        except (BrokenPipeError, ConnectionResetError):
            pass  # the client went away; it resumes from its last cursor

    def _stream_logs(self, conn, cursor: int) -> None:
        """SSE of the human-readable log feed (uiapi.tail lines); `id:` = events cursor, resumable with Last-Event-ID."""
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        idle = 0.0
        try:
            while not self.plane.stopping.is_set():
                got = uiapi.tail(conn, 100, cursor)
                for line in got["lines"]:
                    self.wfile.write(uiapi.sse_line(line))
                if got["lines"]:
                    cursor, idle = got["cursor"], 0.0
                elif idle >= self.plane.heartbeat_s:
                    self.wfile.write(b": heartbeat\n\n")
                    idle = 0.0
                self.wfile.flush()
                if not got["lines"]:
                    time.sleep(0.5)
                    idle += 0.5
        except (BrokenPipeError, ConnectionResetError):
            pass

    def _dispatch(self, method: str):
        u = urlparse(self.path)
        if (why := self._authorized(method, u.path)):
            self._send(403, {"error": why})
            return
        parts, q = [p for p in u.path.split("/") if p], {k: v[0] for k, v in parse_qs(u.query).items()}
        # paging params are clamped where they are parsed: SQLite reads LIMIT -1 as "everything"
        def num(key, default, hi=MAX_PAGE):   # hi=None: a cursor/offset, only floored at 0
            v = int(q.get(key, default))
            return max(0, v) if hi is None else max(1, min(v, hi))
        pl = self.plane
        conn = pl.conn()
        try:
            code, obj = 200, None
            if method == "GET" and parts == ["events", "stream"]:
                self._stream(conn, int(self.headers.get("Last-Event-ID") or q.get("after") or 0), q.get("mission"))
                return
            if method == "GET" and parts == ["logs", "stream"]:
                self._stream_logs(conn, int(self.headers.get("Last-Event-ID") or q.get("after") or 0))
                return
            if method == "GET":
                match parts:
                    case ["health"]: obj = pl.health()
                    case ["status"]: obj = {**pl.status(conn), "context": autocompact.status(conn, 3)}
                    case ["context"]: obj = autocompact.status(conn, num("n", 20))
                    case ["approvals"]: obj = pl.approvals(conn)
                    case ["missions"]:
                        obj = pl.missions(conn, q.get("state"), num("limit", 50), origin=q.get("origin", "user"),
                                          active=q.get("active") in ("1", "true"), offset=num("offset", 0, None))
                    case ["active"]: obj = uiapi.active(conn, [j["mission_id"] for j in pl.active_jobs()])
                    case ["projects"]: obj = uiapi.projects(conn, q.get("origin") == "all" or q.get("include_temp") in ("1", "true"), num("limit", 100))
                    case ["projects", pid, "diagram"]:
                        proj = uiapi.project_row(conn, pid)
                        code, obj = (200, archmap.diagram(proj)) if proj else (404, {"error": f"unknown project {pid!r}"})
                    case ["logs", "tail"]: obj = uiapi.tail(conn, num("n", 50), num("after", 0, None), q.get("all") == "1")
                    case ["missions", mid]: obj = pl.mission(conn, mid)
                    case ["events", "latest"]: obj = {"cursor": feed.latest_cursor(conn)}
                    case ["events"]:
                        obj = feed.read(conn, num("after", 0, None), num("limit", 100), q.get("mission"), q.get("kind"))
                    case ["notifications"]: obj = feed.notifications(conn, num("after", 0, None), num("limit", 50))
                    case ["agent-alerts"]: obj = {"alerts": agentalerts.due(conn)}
                    case ["system"]: obj = {"open": sysrouter.open_problems(conn)}
                    case ["missions", mid, "thread"]: obj = feed.thread(conn, mid)
                    case ["missions", mid, "graph"]: obj = feed.graph(conn, mid)
                    case ["missions", mid, "next"]: obj = feed.next_steps(conn, mid)
                    case ["runs"]: obj = pl.runs(conn, num("limit", 20))
                    case ["runs", rid, "why"] | ["missions", rid, "why"]: obj = {"why": orchestrator.explain(conn, rid)}
                    case ["tree"]: obj = pl.tree(conn, q.get("project"), int(q["limit"]) if "limit" in q else None, q.get("include_temp") in ("1", "true"))
                    case ["tokens"]: obj = pl.tokens(conn, q.get("since"))
                    case ["agents", "usage"]: obj = agentusage.view(conn, num("days", 30, 366))
                    case ["agents"]:
                        board = router.leaderboard(conn)
                        obj = [{**a, **registry.health(a), "evidence": [b for b in board if b["agent_id"] == a["agent_id"]]}
                               for a in registry.all_agents(conn)]
                    case ["leaderboard"]:
                        obj = uiapi.leaderboard(conn, q.get("bucket"), num("limit", 200), num("offset", 0, None))
                    case ["leaderboard", "buckets"]: obj = uiapi.leaderboard_buckets(conn, q.get("bucket"), num("limit", 10))
                    case ["leaderboard", "model"]:
                        obj = uiapi.model_history(conn, q.get("agent", ""), q.get("model"), num("limit", 50), num("offset", 0, None))
                    case ["routing"]: obj = pl.routing(conn, num("limit", 20))
                    case ["calibration"]: obj = classify.calibration(conn)
                    case ["champions"]: obj = champions.table(conn)
                    case ["priors"]: obj = priors.view(registry.all_agents(conn))
                    case ["db", "tables"]: obj = dbview.tables(pl.settings.db_path, q.get("project"))
                    case ["db", "rows"]:
                        try:
                            obj = dbview.rows(pl.settings.db_path, q.get("table", ""), q.get("project"),
                                              num("limit", 50), num("offset", 0, None))
                        except dbview.UnknownTable:
                            code, obj = 404, {"error": f"unknown table {q.get('table')!r}"}
                    case ["runs", rid, "audit"]: obj = security.audit(conn, rid)
                    case ["permissions"]:
                        obj = [dict(r) for r in conn.execute("SELECT * FROM permissions ORDER BY created_at DESC LIMIT 100")]
                    case ["session"]:
                        obj = session.start(conn, pl.settings, q.get("project"), ollaya=pl.ollaya)
                    case ["night"]:
                        obj = {"idle_reason": pl.night.idle_reason(),
                               "enabled": db.get_config(conn, "night.enabled", False), "last": pl.night.last,
                               "queue": conn.execute("SELECT count(*) FROM night_replay_queue WHERE status='queued'").fetchone()[0],
                               "budgets": night.budget_usage(conn),
                               "recent_jobs": [{"ts": e[0], **db.loads(e[1])} for e in conn.execute(
                                   "SELECT ts, payload FROM events WHERE kind='night.job' ORDER BY ts DESC LIMIT 10")]}
                    case ["router", "categories"]:
                        from . import routerpolicy
                        obj = routerpolicy.categories(conn)
                    case ["router", "overview"]:
                        from . import routerpolicy
                        obj = routerpolicy.overview(conn)
                    case ["policy"]:
                        obj = {"router": router.policy(conn), "router_version": router.POLICY_VERSION,
                               "night": night.budget_usage(conn), "calibration": classify.calibration(conn)}
                    case ["economics", "shadow"]:
                        from . import economics
                        obj = economics.shadow_report(conn)
                    case ["economics", "baseline"]:
                        from . import economics
                        obj = economics.baseline_report(conn)
                    case ["models"]: obj = registry.model_inventory()
                    case ["keys"]: obj = keys.listing(pl.settings.home)
                    case ["ollaya", "overview"]:
                        obj = {"patterns": [{**{k: db.loads(r["spec"]).get(k) for k in ("id", "kind", "family", "default_mode", "advisory", "fallback")}}
                                            for r in conn.execute("""SELECT spec FROM pattern_registry p WHERE created_at =
                                               (SELECT max(created_at) FROM pattern_registry WHERE pattern_id = p.pattern_id)""")],
                               "layers": [dict(r) for r in conn.execute("""SELECT subsystem, contract, mode, count(*) n, sum(cached) cached,
                                          round(avg(latency_ms)) avg_ms, max(created_at) last FROM ollaya_decisions
                                          GROUP BY subsystem, contract, mode ORDER BY n DESC""")],
                               "decisions": [dict(r) for r in conn.execute("""SELECT decision_id, contract, subsystem, mode, decision, cached,
                                          latency_ms, verified_outcome, ref_type, ref_id, task_id, created_at FROM ollaya_decisions
                                          ORDER BY created_at DESC LIMIT 80""")]}
                    case ["laya"]:
                        from . import plane
                        obj = plane.get_laya_metrics(conn)
                    case ["improvements"]:
                        obj = [dict(r) for r in conn.execute("SELECT * FROM improvements ORDER BY started_at DESC LIMIT 50")]
                    case ["workflows"]:
                        obj = [dict(r) for r in conn.execute("""SELECT signature, exemplar, agent_id, hits, successes, failures,
                               invalidated_at, invalid_reason, last_used FROM workflow_cache ORDER BY last_used DESC LIMIT 50""")]
                    case ["replay"]:
                        obj = [dict(r) for r in conn.execute(
                            "SELECT * FROM night_replay_queue ORDER BY created_at DESC LIMIT 50")]
                    case ["skills"]:
                        obj = [dict(r) for r in conn.execute(
                            "SELECT skill_id, name, source, description, skill_lift, healthy FROM skills ORDER BY name")]
                    case ["memory", "health"]: obj = memory.health(conn, pl.embedder)
                    case ["memory", "search"]:
                        pid = None
                        if q.get("project"):  # name (or id) -> project_id; unknown -> matches only unscoped memories
                            row = conn.execute("SELECT project_id FROM projects WHERE name=? OR project_id=?",
                                               (q["project"], q["project"])).fetchone()
                            pid = row[0] if row else "\0unknown"
                        hits = memory.search(conn, q.get("q", ""), embedder=pl.embedder, k=num("k", 5, 50),
                                             project_id=pid)
                        obj = {"items": list(hits), "degraded": hits.degraded}
                    case ["graph"]: obj = pl.graph_summary(conn)
                    case ["graph", "summary"]: obj = pl.graph_summary(conn)
                    case ["graph", "next"]: obj = pl.graph_next(conn, num("n", int(q.get("limit") or 5)))
                    case ["graph", "tasks"] | ["graph", "show"]: obj = pl.graph_tasks(conn)
                    case ["graph", key]:
                        mid = taskgraph.root(conn)
                        ts = [t for t in taskgraph.tasks(conn, mid) if t["plan_key"] == key]
                        if ts:
                            obj = ts[0]
                        else:
                            code = 404
                            obj = {"error": f"task {key} not found"}
                    case ["jobs", jid]:
                        obj = pl.results.get(jid)
                        if obj and not obj.get("mission_id") and jid in pl.job_missions:  # visible while still running
                            obj = {**obj, "mission_id": pl.job_missions[jid]}
                    case ["plane", "concurrency"]: obj = pl.concurrency(conn)
                    case _: code = 404
            else:
                body = self._body()
                match parts:
                    case ["projects"]:   # register a local folder as a project (idempotent per path); creates no intent
                        if not body.get("path"):
                            raise ValueError("path is required")
                        from . import intent as intentmod
                        proj = intentmod.resolve_project(conn, body["path"])
                        obj = uiapi.project_row(conn, proj["project_id"]) or proj
                    case ["projects", pid, "delete"]:   # DB rows only; the repo folder is never touched
                        row = uiapi.project_row(conn, pid)
                        mids = {r[0] for r in conn.execute("SELECT mission_id FROM missions WHERE project_id=?",
                                                           (row["project_id"],))} if row else set()
                        if any(m in mids and j in pl.active for j, m in pl.job_missions.items()):
                            code, obj = 409, {"error": "project has a running task"}
                        else:
                            obj = uiapi.delete_project(conn, pid)
                    case ["intents"]:
                        if not body.get("text"):
                            raise ValueError("text is required")
                        body = ingress.prepare(conn, pl.settings.home, body)
                        if "allow_write" not in body and not body.get("read_only") and ingress.granted_write(conn, body.get("follow_up_of")):
                            body["allow_write"] = True   # continuing work a human already let write
                        if body.get("duplicate"):   # idempotent resend: the first mission, no second job
                            obj = {"intent_id": body["intent_id"], "mission_id": body["mission_id"], "duplicate": True}
                        else:
                            jid = pl.submit(body)
                            if body.get("wait"):
                                pl.done[jid].wait(timeout=body.get("timeout") or None)
                            obj = pl.results[jid]
                            code = 200 if body.get("wait") else 202
                    case ["runs", rid, "verdict"]:
                        obj = {"mission_state": orchestrator.human_verdict(
                            conn, rid, bool(body.get("accepted")), body.get("reason", ""),
                            body.get("failure_type", "MODEL"), embedder=pl.embedder)}
                    case ["missions", mid, "ack"]:
                        row = conn.execute("SELECT mission_id FROM missions WHERE mission_id=? AND state='BLOCKED'", (mid,)).fetchone()
                        if row is None:
                            raise KeyError(mid)
                        db.record_event(conn, "approval.ack", {}, mission_id=mid)
                        obj = {"ok": True}
                    case ["missions", mid, "resolve"]:
                        row = conn.execute("""SELECT m.mission_id, m.state, i.raw_request FROM missions m
                                              JOIN intents i ON i.intent_id=m.intent_id
                                              WHERE m.mission_id=?""", (mid,)).fetchone()
                        if row is None:
                            raise KeyError(mid)
                        if row["state"] != "BLOCKED":
                            raise ValueError(f"{mid} is not blocked")
                        ev = conn.execute("""SELECT payload FROM events WHERE mission_id=? AND kind='mission.transition'
                                             ORDER BY ts DESC LIMIT 1""", (mid,)).fetchone()
                        reason = None
                        if ev and ev[0]:
                            p = db.loads(ev[0]) or {}
                            reason = p.get("reason")
                        db.record_event(conn, "approval.ack", {}, mission_id=mid)
                        follow_text = row["raw_request"] or ""
                        if reason:
                            follow_text = f"{follow_text}\n\n[blocked_reason]\n{reason}"
                        body_follow = {"text": follow_text, "follow_up_of": mid, "origin": "dashboard"}
                        body_follow = ingress.prepare(conn, pl.settings.home, body_follow)
                        # resolving answers the gate that stopped it: write authority only when THAT gate was write
                        # authority (a read-only question blocked on budget/category must not come back able to edit)
                        gate = conn.execute("""SELECT json_extract(payload, '$.gate') FROM events WHERE mission_id=?
                                               AND kind='gate.raised' ORDER BY ts DESC LIMIT 1""", (mid,)).fetchone()
                        body_follow["allow_write"] = bool(gate and gate[0] == "write_authority")
                        jid = pl.submit(body_follow)
                        follow_mid = body_follow["mission_id"]
                        obj = {"job_id": jid, "follow_up_mission": follow_mid}
                        code = 202
                    case ["missions", mid, "grant"]:
                        obj = {"job_id": pl.grant(conn, mid, body)}
                        code = 202
                    case ["missions", mid, "cancel"] | ["jobs", mid, "cancel"]: obj = pl.cancel(conn, mid)
                    case ["memory", "reindex"]:
                        if pl.embedder is None:
                            raise ValueError("no embedding provider configured")
                        obj = {"reindexed": memory.reindex(conn, pl.embedder)}
                    case ["replay", "enqueue"]:
                        obj = {"queued": champions.enqueue_coverage_replays(conn, int(body.get("limit", 5)))}
                    case ["replay", "run"]:
                        obj = pl.run_replays(conn, int(body.get("limit", 1)))
                    case ["permissions", "grant"]:
                        obj = {"permission_id": security.grant(conn, body["subject"], body["capability"],
                                                               scope=body.get("scope", "*"),
                                                               ttl_hours=body.get("ttl_hours", 24))}
                    case ["permissions", pid, "revoke"]:
                        obj = pl.revoke(conn, pid)
                    case ["agents", aid, "unfiltered"]:
                        conn.execute("UPDATE agents SET unfiltered=? WHERE agent_id=?", (int(bool(body.get("on"))), aid))
                        db.record_event(conn, "security.unfiltered", {"agent_id": aid, "on": bool(body.get("on"))})
                        obj = {"agent_id": aid, "unfiltered": bool(body.get("on"))}
                    case ["improvements", iid, "rollback"]:
                        improve.rollback(conn, iid, body.get("reason") or "rolled back by the Sovereign")
                        obj = {"rolled_back": iid}
                    case ["improvements", iid, ("approve" | "reject") as verdict]:
                        conn.execute("UPDATE improvements SET status=?, decided_at=? WHERE improvement_id=? AND kind='proposal'",
                                     ("approved" if verdict == "approve" else "rejected", db.now(), iid))
                        db.record_event(conn, f"improve.proposal_{verdict}d", {"improvement_id": iid})
                        obj = {iid: verdict}
                    case ["router", "policy"]:
                        from . import routerpolicy
                        try:
                            pol = routerpolicy.set_policy(conn, body)
                            obj = {"policy": pol, **pol}   # top-level copy: clients that parse the reply like the overview's policy keep working
                        except ValueError as e:
                            code, obj = 400, {"error": str(e)}
                    case ["plane", "concurrency"]:
                        try:
                            obj = pl.set_concurrency(conn, body)
                        except ValueError as e:
                            code, obj = 400, {"error": str(e)}
                    case ["night", "tick"]:
                        obj = pl.night.tick(conn) or {"idle_reason": pl.night.idle_reason()}
                    case ["night", ("enable" | "disable") as onoff]:
                        db.set_config(conn, "night.enabled", onoff == "enable", reason="set by the Sovereign")
                        obj = {"night.enabled": onoff == "enable", "note": "takes effect at next daemon start"}
                    case ["pause"]:
                        pl.paused.set()
                        obj = {"paused": True}
                    case ["resume"]:
                        pl.paused.clear()
                        obj = {"paused": False}
                    case ["agent-alerts", group, "ack"]: obj = agentalerts.ack(conn, group, body.get("action", ""))
                    case ["agent-alerts", group, "recheck"]:
                        ids = agentalerts.agents_to_recheck(conn, group)
                        if ids:
                            orchestrator.probe(conn, ids)
                        obj = {"group": group, "rechecked": ids, "down": group in agentalerts.down_groups(conn)}
                    case ["agents", aid, "reprobe"]:
                        if not any(a["agent_id"] == aid for a in registry.all_agents(conn)):
                            code, obj = 404, {"error": f"unknown agent {aid!r}"}
                        else:
                            orchestrator.probe(conn, [aid])
                            obj = next({**a, **registry.health(a)} for a in registry.all_agents(conn) if a["agent_id"] == aid)
                    case ["keys", provider]: obj = keys.put(provider, body.get("key", ""), pl.settings.home)
                    case ["keys", provider, "delete"]: obj = keys.remove(provider, pl.settings.home)
                    case ["discover"]:
                        rows = registry.discover(conn)
                        if body.get("probe"):
                            orchestrator.probe(conn, body.get("agents"))
                            rows = registry.all_agents(conn)
                        obj = rows
                    case ["graph", "add"]:
                        obj = pl.graph_add(conn, body)
                    case ["graph", "mark"]:
                        obj = pl.graph_mark(conn, body)
                    case ["graph", "next"]:
                        obj = pl.graph_next(conn, int(body.get("n") or body.get("limit") or 5))
                    case ["graph", "step"]:
                        obj = pl.graph_step(conn, body)
                    case ["system", "scan"]: obj = sysrouter.scan(conn, stuck_s=3 * pl.settings.run_timeout_s)
                    case ["system", "fix"]:
                        proj = str(Path(body.get("project") or ".").expanduser().resolve())
                        obj = sysrouter.fix(conn, body["key"], agent=body.get("agent"), use_agent=bool(body.get("use_agent")),
                                            project=proj, runner=pl._intent_runner(conn, proj))
                    case ["graph"]:
                        act = body.get("action")
                        if act == "add":
                            obj = pl.graph_add(conn, body)
                        elif act == "mark":
                            obj = pl.graph_mark(conn, body)
                        elif act == "next":
                            obj = pl.graph_next(conn, int(body.get("n") or body.get("limit") or 5))
                        elif act == "step":
                            obj = pl.graph_step(conn, body)
                        else:
                            obj = pl.graph_summary(conn)
                    case _: code = 404
            if code == 404 or (obj is None and code == 200):
                self._send(404, {"error": "not found"})
            else:
                self._send(code, obj)
        except (KeyError, ValueError) as e:
            self._send(400, {"error": str(e)})
        except Exception as e:  # noqa: BLE001 - surface, never crash the plane
            self._send(500, {"error": f"{type(e).__name__}: {e}"})
        finally:
            conn.close()


def serve(settings: Settings, plane: ControlPlane | None = None, block: bool = True):
    plane = plane or ControlPlane(settings)
    handler = type("BoundHandler", (Handler,), {"plane": plane})
    httpd = ThreadingHTTPServer((settings.host, settings.port), handler)
    threading.Thread(target=plane.worker, daemon=True, name="foreground-worker").start()
    if plane._run_override is None:  # an injected runner means a test harness: never touch real runtimes
        threading.Thread(target=plane.discovery_loop, daemon=True, name="discovery").start()
        threading.Thread(target=priors.loop, args=(plane,), daemon=True, name="priors-refresh").start()
        threading.Thread(target=titles.loop, args=(plane,), daemon=True, name="titler").start()
        threading.Thread(target=sysrouter.loop, args=(plane,), daemon=True, name="system-router").start()
    conn0 = plane.conn()
    if db.get_config(conn0, "night.enabled", False):
        threading.Thread(target=plane.night.loop, daemon=True, name="night-ministry").start()
    conn0.close()
    conn = plane.conn()
    db.record_event(conn, "daemon.start", {"host": settings.host, "port": settings.port, "recovered": plane.recovered})
    conn.close()
    if block:
        try:
            httpd.serve_forever()
        finally:
            plane.stopping.set()
    else:
        threading.Thread(target=httpd.serve_forever, daemon=True, name="http").start()
    return httpd, plane


class Client:
    def __init__(self, settings: Settings):
        if settings.host not in LOOPBACK:
            raise ValueError(f"refusing to send the control token to {settings.host}: it is loopback-only")
        self.base = f"http://{settings.host}:{settings.port}"
        self.token = read_token(settings) or ""

    def _req(self, method, path, body=None, timeout=5):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method,
                                     headers={"Content-Type": "application/json", TOKEN_HEADER: self.token})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                return json.loads(r.read() or b"null")
        except urllib.error.HTTPError as e:
            raise RuntimeError(json.loads(e.read() or b"{}").get("error", str(e))) from e

    def available(self) -> bool:
        try:
            return bool(self._req("GET", "/health", timeout=1).get("ok"))
        except (OSError, RuntimeError, ValueError):
            return False

    def get(self, path, timeout=10):
        return self._req("GET", path, timeout=timeout)

    def post(self, path, body=None, timeout=30):
        return self._req("POST", path, body or {}, timeout=timeout)

    def graph(self):
        return self.get("/graph")

    def graph_add(self, key: str, description: str, **kw):
        return self.post("/graph/add", {"key": key, "description": description, **kw})

    def graph_mark(self, key: str, state: str, **kw):
        return self.post("/graph/mark", {"key": key, "state": state, **kw})

    def graph_next(self, n: int = 5):
        return self.get(f"/graph/next?n={n}")

    def graph_step(self, project: str = "."):
        return self.post("/graph/step", {"project": project})
