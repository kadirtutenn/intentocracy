"""Read-only ledger browser: allowlisted tables, parameterised SQL, read-only connection, redaction."""
import re
import sqlite3

MAX_LIMIT, MAX_CELL = 200, 2048
_MISSIONS = f"(SELECT mission_id FROM missions WHERE project_id IN (@@))"
_INTENTS = f"(SELECT intent_id FROM intents WHERE project_id IN (@@))"
_TASKS = f"(SELECT task_id FROM tasks WHERE mission_id IN {_MISSIONS})"
_RUNS = f"(SELECT run_id FROM runs WHERE mission_id IN {_MISSIONS})"
# table -> project filter SQL (one `@@` per use), or None = global. Scope reaches tables that only link through
# mission / task / run / intent joins; a table with no project link stays global and says why (GLOBAL).
TABLES: dict[str, str | None] = {
    "missions": "project_id IN (@@)",
    "tasks": f"mission_id IN {_MISSIONS}",
    "task_deps": f"task_id IN {_TASKS}",
    "mandates": f"task_id IN {_TASKS}",
    "runs": f"mission_id IN {_MISSIONS}",
    "events": f"mission_id IN {_MISSIONS}",
    "evaluations": f"run_id IN {_RUNS}",
    "failures": f"run_id IN {_RUNS}",
    "routing_decisions": f"task_id IN {_TASKS}",
    "context_samples": f"run_id IN {_RUNS}",
    "artifacts": f"run_id IN {_RUNS}",
    "intents": "project_id IN (@@)",
    "intent_artifacts": f"intent_id IN {_INTENTS}",
    "projects": "project_id IN (@@)",
    "memory_documents": "project_id IN (@@)",
    "lessons": f"source_run_id IN {_RUNS}",
    "workflow_cache": "project_id IN (@@)",
    "night_replay_queue": f"source_run_id IN {_RUNS}",
    "ollaya_decisions": f"task_id IN {_TASKS} OR intent_id IN {_INTENTS}",
    "gate_findings": f"(ref_type='run' AND ref_id IN {_RUNS}) OR (ref_type='task' AND ref_id IN {_TASKS}) "
                     f"OR (ref_type='intent' AND ref_id IN {_INTENTS})",
    "agents": None, "champions": None, "skills": None, "tools": None, "models": None, "permissions": None,
    "config_versions": None, "improvements": None, "pattern_registry": None, "decision_cache": None, "eval_results": None,
}
GLOBAL = {  # why a table is not narrowed by project
    "agents": "agent registry: shared by every project", "champions": "per-bucket champion agents: cross-project",
    "skills": "skill commons: machine-wide", "tools": "tool/MCP registry: machine-wide", "models": "model catalogue: machine-wide",
    "permissions": "capability grants are subject-scoped, not project-scoped", "config_versions": "system configuration history",
    "improvements": "self-improvement ledger: system-wide", "pattern_registry": "pattern registry: system-wide",
    "decision_cache": "Ollaya decision cache is keyed by question, not project",
    "eval_results": "evaluation-suite cache is keyed by suite/case, not project",
}
SECRETISH = re.compile(r"env|token|secret|credential|password|passwd|prompt|api_?key|(?<!plan)_key$|^key$", re.I)


class UnknownTable(KeyError):
    pass


def ro(db_path) -> sqlite3.Connection:
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    conn.execute("PRAGMA query_only=1")
    return conn


def _cols(conn, table: str) -> tuple[list[tuple[str, str]], list[str]]:
    allc = [(r[1], r[2] or "") for r in conn.execute(f"PRAGMA table_info({table})")]  # table is allowlisted
    return ([c for c in allc if not SECRETISH.search(c[0])], [c[0] for c in allc if SECRETISH.search(c[0])])


def resolve(conn, project: str) -> list[str]:
    """Project ids a `project` argument stands for: an id, a name (every project of that name) or a path."""
    return [r[0] for r in conn.execute("SELECT project_id FROM projects WHERE project_id=? OR name=? OR path=?",
                                       (project, project, project))] or ["\0unknown"]


def _where(conn, table: str, project: str | None) -> tuple[str, list]:
    f = TABLES[table]
    if not project or f is None:
        return "", []
    ids = resolve(conn, project)
    return " WHERE " + f.replace("@@", ",".join("?" * len(ids))), ids * f.count("@@")


def _cell(v):
    if isinstance(v, bytes):
        return f"<blob {len(v)} bytes>"
    if isinstance(v, str) and len(v) > MAX_CELL:
        return v[:MAX_CELL] + "…"
    return v


def tables(db_path, project: str | None = None) -> dict:
    conn = ro(db_path)
    try:
        out = []
        for t in TABLES:
            cols, _ = _cols(conn, t)
            if not cols:
                continue  # table absent from this schema version
            w, p = _where(conn, t, project)
            n = conn.execute(f"SELECT count(*) FROM {t}{w}", p).fetchone()[0]
            out.append({"name": t, "columns": [{"name": c, "type": ty} for c, ty in cols], "row_count": n,
                        "project_scoped": TABLES[t] is not None,
                        "scope": "project" if TABLES[t] is not None else "global", "global_reason": GLOBAL.get(t)})
        return {"tables": out}
    finally:
        conn.close()


def rows(db_path, table: str, project: str | None = None, limit: int = 50, offset: int = 0) -> dict:
    if table not in TABLES:
        raise UnknownTable(table)
    limit, offset = max(1, min(int(limit), MAX_LIMIT)), max(0, int(offset))
    conn = ro(db_path)
    try:
        cols, redacted = _cols(conn, table)
        w, p = _where(conn, table, project)
        total = conn.execute(f"SELECT count(*) FROM {table}{w}", p).fetchone()[0]
        sel = ", ".join(f'"{c}"' for c, _ in cols)
        data = conn.execute(f"SELECT {sel} FROM {table}{w} ORDER BY rowid DESC LIMIT ? OFFSET ?", [*p, limit, offset])
        return {"table": table, "columns": [c for c, _ in cols], "rows": [[_cell(v) for v in r] for r in data],
                "total": total, "redacted": redacted, "project_scoped": TABLES[table] is not None,
                "scope": "project" if TABLES[table] is not None else "global", "global_reason": GLOBAL.get(table)}
    finally:
        conn.close()
