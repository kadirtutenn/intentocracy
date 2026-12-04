"""Development work as Intentocracy's own task graph: one root mission, tasks keyed by `plan_key`.

Selection is deterministic (dependencies done, not blocked, retry budget left, highest value per scope cost);
Laya may only break ties through the shared plane. STATE.md stays the human checkpoint, this is the source of truth."""
from . import breakers, db, laya_operator, states

ROOT_TEXT = "Complete Intentocracy end-to-end"
SCOPE_COST = {"S": 1, "M": 2, "L": 4}
MAX_ATTEMPTS = 2
OPEN = ("NEW",)


def root(conn, project_id: str | None = None, text: str = ROOT_TEXT) -> str:
    """The graph's mission (created once; kept in READY so the lifecycle never archives it). `text` names the graph."""
    row = conn.execute("""SELECT m.mission_id FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                          WHERE i.raw_request=? ORDER BY m.created_at LIMIT 1""", (text,)).fetchone()
    if row:
        return row[0]
    t, iid, mid = db.now(), db.new_id("int"), db.new_id("mis")
    conn.execute("""INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, created_at)
                    VALUES (?,?,?,?,?,?)""", (iid, text, text, "medium", project_id, t))
    conn.execute("""INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at)
                    VALUES (?,?,?,?,?,?)""", (mid, iid, project_id, "NEW", t, t))
    for s in ("CLASSIFIED", "PLANNED", "BUDGETED", "READY"):
        states.transition(conn, mid, s, "task graph root")
    conn.commit()
    return mid


def add(conn, mid: str, key: str, description: str, *, deps=(), acceptance=(), risk="low", scope="M",
        executor_class="any", verification=(), value=5) -> str:
    """Idempotent on (mission, key): re-adding updates the plan fields, never the execution state."""
    ids = {}
    for d in deps:
        r = conn.execute("SELECT task_id FROM tasks WHERE mission_id=? AND plan_key=?", (mid, d)).fetchone()
        if not r:
            raise ValueError(f"{key}: unknown dependency {d}")
        ids[d] = r[0]
    row = conn.execute("SELECT task_id FROM tasks WHERE mission_id=? AND plan_key=?", (mid, key)).fetchone()
    tid = row[0] if row else db.new_id("tsk")
    if tid in ids.values() or any(_reaches(conn, d, tid) for d in ids.values()):
        raise ValueError(f"{key}: dependency cycle")
    f = (description, db.dumps(list(acceptance)), risk, scope, executor_class, db.dumps(list(verification)), value)
    if row:
        conn.execute("""UPDATE tasks SET description=?, acceptance=?, risk=?, scope=?, executor_class=?, verification=?,
                        value=? WHERE task_id=?""", (*f, tid))
        conn.execute("DELETE FROM task_deps WHERE task_id=?", (tid,))
    else:
        conn.execute("""INSERT INTO tasks(task_id, mission_id, plan_key, description, acceptance, risk, scope,
                        executor_class, verification, value, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)""",
                     (tid, mid, key, *f, db.now()))
    conn.executemany("INSERT INTO task_deps VALUES (?,?)", [(tid, d) for d in ids.values()])
    conn.commit()
    return tid


def _reaches(conn, start: str, target: str) -> bool:
    """True when `target` is a (transitive) dependency of `start`."""
    return conn.execute("""WITH RECURSIVE up(id) AS (SELECT ? UNION SELECT depends_on FROM task_deps JOIN up ON task_id=id)
                           SELECT 1 FROM up WHERE id=?""", (start, target)).fetchone() is not None


def tasks(conn, mid: str) -> list[dict]:
    rows = [dict(r) for r in conn.execute("SELECT * FROM tasks WHERE mission_id=? AND plan_key IS NOT NULL ORDER BY created_at",
                                          (mid,))]
    deps = {}
    for tid, d in conn.execute("""SELECT x.task_id, p.plan_key FROM task_deps x JOIN tasks p ON p.task_id=x.depends_on
                                  WHERE p.mission_id=?""", (mid,)):
        deps.setdefault(tid, []).append(d)
    for r in rows:
        r["deps"] = sorted(deps.get(r["task_id"], []))
        for f in ("acceptance", "verification"):
            r[f] = db.loads(r[f])
    return rows


def ready(conn, mid: str) -> list[dict]:
    """Unblocked, dependency-compatible, retry budget left; best value per scope cost first, key as the stable tie-break."""
    ts = tasks(conn, mid)
    done = {t["plan_key"] for t in ts if t["state"] == "DONE"}
    out = [t for t in ts if t["state"] in OPEN and set(t["deps"]) <= done and t["attempts"] < MAX_ATTEMPTS]
    return sorted(out, key=lambda t: (-t["value"] / SCOPE_COST.get(t["scope"], 2), t["plan_key"]))


def mark(conn, mid: str, key: str, state: str, *, blocker: str | None = None, executed_by: str | None = None, runs=None) -> None:
    if state not in ("NEW", "RUNNING", "DONE", "BLOCKED", "FAILED"):
        raise ValueError(state)
    n = conn.execute("""UPDATE tasks SET state=?, blocker=?, executed_by=COALESCE(?, executed_by),
                        attempts=attempts+? WHERE mission_id=? AND plan_key=?""",
                     (state, blocker, executed_by, int(state == "RUNNING"), mid, key)).rowcount
    if not n:
        raise KeyError(key)
    db.record_event(conn, "taskgraph.mark", {"key": key, "state": state, "blocker": blocker, "executed_by": executed_by, **({"runs": runs} if runs else {})},
                    mission_id=mid)


def summary(conn, mid: str) -> dict:
    ts = tasks(conn, mid)
    by = {}
    for t in ts:
        by[t["state"]] = by.get(t["state"], 0) + 1
    nxt = ready(conn, mid)
    return {"mission_id": mid, "by_state": by, "next": [t["plan_key"] for t in nxt[:5]],
            "blocked": {t["plan_key"]: t["blocker"] for t in ts if t["state"] in ("BLOCKED", "FAILED")}}


def costs(conn, mid: str) -> dict:
    """Per graph task: the runs linked by its taskgraph.mark events and their summed tokens. A run without a recorded
    total_tokens (or missing from `runs`) counts as unknown, never as zero."""
    linked = {}
    for key, rid in conn.execute("""SELECT json_extract(e.payload,'$.key'), r.value FROM events e,
                                    json_each(e.payload,'$.runs') r WHERE e.mission_id=? AND e.kind='taskgraph.mark'
                                    ORDER BY e.ts, e.rowid""", (mid,)):
        if rid not in linked.setdefault(key, []):
            linked[key].append(rid)
    out = {}
    for t in tasks(conn, mid):
        runs = linked.get(t["plan_key"], [])
        tokens = {rid: tok for rid, tok in conn.execute(
            f"SELECT run_id, json_extract(cost,'$.total_tokens') FROM runs WHERE run_id IN ({','.join('?' * len(runs))})",
            runs)} if runs else {}
        known = [tokens[r] for r in runs if tokens.get(r) is not None]
        out[t["plan_key"]] = {"attempts": t["attempts"], "runs": runs, "known_tokens": int(sum(known)),
                              "unknown_attempts": len(runs) - len(known)}
    return out


def intent_body(conn, t: dict, project_path: str) -> dict:
    """The graph task as an ordinary intent: the control plane classifies, routes, mandates and verifies it."""
    # graph tasks are implementation work: say so, or words like "pipeline"/"plan" classify them as planning (read-only)
    text = "Implement this code change in the repository and make the checks pass: " + t["description"] + ("\nAcceptance: " + "; ".join(t["acceptance"]) if t["acceptance"] else "")
    return {"text": text, "project": project_path, "allow_write": True, "read_only": False, "approve": False,
            "verify": t["verification"]}


def step(conn, mid: str, project_path: str, runner, ollaya=None) -> dict | None:
    """Run the best ready task through `runner(body) -> Outcome dict`. Accepted => DONE; otherwise back to NEW until the
    retry budget is spent, then BLOCKED with the blocker recorded, so independent tasks keep flowing."""
    ready_ = ready(conn, mid)
    if not ready_:
        return None
    t = ready_[0]
    ref = ("graph", mid)
    if ollaya is not None and len(ready_) > 1:   # advisory: deterministic order wins unless Laya reliably prefers another

        t = laya_operator.next_task_tiebreak(conn, ollaya, ready_[:3], ref=ref, mission_id=mid) or t
    mark(conn, mid, t["plan_key"], "RUNNING")
    try:
        out = runner(intent_body(conn, t, project_path)) or {}
    except Exception as e:                      # transport failure: counts as an attempt, never crashes the loop
        out = {"accepted": False, "failure_type": "ENVIRONMENT", "message": repr(e)[:200]}
    who = f"{out.get('agent_id')}/{out.get('run_id')}"
    runs = [a["run_id"] for a in out.get("attempts") or [] if a.get("run_id")]   # cost link: graph task -> every attempt
    ok = bool(out.get("accepted") or out.get("acceptance_state") in ("accepted", "already_satisfied"))
    if ollaya is not None and len(ready_) > 1:
        laya_operator.mark_downstream_acceptance(conn, ref, ok, evidence={"task": t["plan_key"], "run": out.get("run_id")})
    if ok:
        mark(conn, mid, t["plan_key"], "DONE", executed_by=who, runs=runs)
    else:
        why = f"{out.get('failure_type') or out.get('state')}: {(out.get('rationale') or out.get('message') or '')[:160]}"
        # the executor already got its bounded repairs inside the run; an origin no executor can fix (unproven, host
        # environment, dependency, contract) does not earn the task a second whole attempt
        spent = t["attempts"] + 1 >= MAX_ATTEMPTS or (out.get("evidence") or {}).get("origin") in breakers.NO_RETRY_ORIGINS
        mark(conn, mid, t["plan_key"], "BLOCKED" if spent else "NEW", blocker=why, executed_by=who, runs=runs)
    return {"key": t["plan_key"], "outcome": out}
