"""Workflow cache: repeated work compiles into a reusable plan and gets cheaper.

A hit skips Ollaya classification, skill selection and routing computation. Invalidation is material,
not cosmetic: files the workflow touched, dependency manifests, project stage, agent or skill versions,
agent availability and routing policy. The git SHA is kept as evidence only — an unrelated commit keeps the cache."""
import hashlib
import re
import subprocess
from pathlib import Path

from . import classify, db, memory, router
from .ollaya import CONTRACT_VERSION

MANIFESTS = ["pyproject.toml", "uv.lock", "requirements.txt", "package.json", "package-lock.json", "pnpm-lock.yaml",
             "yarn.lock", "Cargo.toml", "Cargo.lock", "go.mod", "go.sum", "Package.swift", "Gemfile.lock"]
MIN_SIMILARITY = 0.6     # keyword Jaccard
MIN_COSINE = 0.85        # when an embedder is available
MAX_FAILURE_RATE = 0.4


def _keywords(text: str) -> set[str]:
    return {t for t in re.findall(r"\w+", text.lower()) if len(t) > 2 and t not in memory.STOPWORDS}


def signature(project_id: str, fp: dict, checks: list[str]) -> str:
    core = [project_id, fp["bucket"], fp["risk"], bool(fp.get("mutates")), fp.get("stage"), sorted(checks)]
    return hashlib.sha256(db.dumps(core).encode()).hexdigest()[:24]


def _hash_file(p: Path) -> str | None:
    try:
        return hashlib.sha256(p.read_bytes()).hexdigest()[:16]
    except OSError:
        return None


def _hash_at(project_path: str, ref: str, f: str) -> str | None:
    out = subprocess.run(["git", "show", f"{ref}:{f}"], cwd=project_path, capture_output=True, timeout=60)
    return hashlib.sha256(out.stdout).hexdigest()[:16] if out.returncode == 0 else None


def material_state(project_path: str, touched: list[str], ref: str = "HEAD") -> dict:
    """Hashes of the touched files and manifests in the tree the work starts from: the checkout for HEAD, otherwise
    `ref` (a subtask runs on an integrated branch, not on what the main checkout holds)."""
    root = Path(project_path)
    if ref == "HEAD":
        files = sorted(set(touched) | {m for m in MANIFESTS if (root / m).exists()})
        return {f: _hash_file(root / f) for f in files}
    state = {f: _hash_at(project_path, ref, f) for f in sorted(set(touched) | set(MANIFESTS))}
    return {f: h for f, h in state.items() if h is not None or f in touched}


def environment(conn, agent_id: str, skill_ids: list[str]) -> dict:
    a = conn.execute("SELECT version FROM agents WHERE agent_id=?", (agent_id,)).fetchone()
    digests = {r[0]: r[1] for r in conn.execute(
        f"SELECT skill_id, digest FROM skills WHERE skill_id IN ({','.join('?' * len(skill_ids))})", skill_ids)}
    return {"agent_version": a[0] if a else None, "skills": digests, "policy": router.POLICY_VERSION,
            "contracts": CONTRACT_VERSION}


def invalid_reason(conn, wf, project: dict, ref: str = "HEAD") -> str | None:
    env = db.loads(wf["environment"])
    agent = conn.execute("SELECT version, healthy FROM agents WHERE agent_id=?", (wf["agent_id"],)).fetchone()
    if agent is None or not agent["healthy"]:
        return f"agent {wf['agent_id']} unavailable"
    if agent["version"] != env.get("agent_version"):
        return f"agent version changed ({env.get('agent_version')} -> {agent['version']})"
    for sid, digest in (env.get("skills") or {}).items():
        row = conn.execute("SELECT digest, healthy FROM skills WHERE skill_id=?", (sid,)).fetchone()
        if row is None or not row["healthy"] or row["digest"] != digest:
            return f"skill {sid} changed"
    if env.get("policy") != router.POLICY_VERSION:
        return "routing policy changed"
    fp = db.loads(wf["fingerprint"])
    if fp.get("stage") != project.get("stage"):
        return f"project stage changed ({fp.get('stage')} -> {project.get('stage')})"
    then = db.loads(wf["material"])
    now = material_state(project["path"], [f for f in then if f not in MANIFESTS], ref)
    changed = [f for f in set(then) | set(now) if then.get(f) != now.get(f)]
    if changed:
        return f"material files changed: {', '.join(sorted(changed)[:5])}"
    total = wf["successes"] + wf["failures"]
    if total >= 3 and wf["failures"] / total > MAX_FAILURE_RATE:
        return f"failure rate {wf['failures']}/{total}"
    return None


def _similarity(conn, text: str, exemplar: str, embedder) -> float:
    if embedder is not None:
        try:
            a, b = embedder.embed([text, exemplar])
            return memory._cosine(a, b)
        except memory.EmbeddingUnavailable:
            pass
    ka, kb = _keywords(text), _keywords(exemplar)
    return len(ka & kb) / len(ka | kb) if ka | kb else 0.0


def lookup(conn, text: str, project: dict, *, write: bool, checks: list[str], embedder=None, ref: str = "HEAD") -> dict | None:
    """Best valid cached workflow for a same-shape intent, or None. Invalid entries are retired on sight. `checks` are
    the checks this run will plan anyway: the check set must be identical, so a similar text never lends its checks."""
    threshold = MIN_COSINE if embedder is not None else MIN_SIMILARITY
    floor = classify.rule_risk(text)
    best, best_sim = None, 0.0
    for wf in conn.execute("""SELECT * FROM workflow_cache WHERE project_id=? AND invalidated_at IS NULL
                              AND successes > 0 ORDER BY last_used DESC LIMIT 25""", (project["project_id"],)).fetchall():
        fp = db.loads(wf["fingerprint"])
        if bool(fp.get("mutates")) != write or sorted(checks) != sorted(db.loads(wf["checks"])):
            continue
        if floor and classify.RISK_ORDER.index(floor) > classify.RISK_ORDER.index(fp["risk"]):
            continue  # a hard risk rule outranks any cached plan
        sim = _similarity(conn, text, wf["exemplar"], embedder)
        if sim < threshold or sim <= best_sim:
            continue
        if (why := invalid_reason(conn, wf, project, ref)):
            conn.execute("UPDATE workflow_cache SET invalidated_at=?, invalid_reason=? WHERE signature=?",
                         (db.now(), why, wf["signature"]))
            db.record_event(conn, "workflow.invalidated", {"signature": wf["signature"], "reason": why})
            continue
        best, best_sim = wf, sim
    if best is None:
        return None
    conn.execute("UPDATE workflow_cache SET hits=hits+1, last_used=? WHERE signature=?", (db.now(), best["signature"]))
    conn.commit()
    return {**dict(best), "fingerprint": db.loads(best["fingerprint"]), "skills": db.loads(best["skills"]),
            "checks": db.loads(best["checks"]), "similarity": round(best_sim, 3)}


def record(conn, run_id: str, project: dict, fp: dict, text: str, accepted: bool, ref: str = "HEAD") -> str | None:
    """Verified outcomes compile into (or score) a workflow signature."""
    r = conn.execute("SELECT agent_id, metadata, verified FROM runs WHERE run_id=?", (run_id,)).fetchone()
    meta = db.loads(r["metadata"]) or {}
    checks = meta.get("checks") or []
    if not r["verified"] or not checks:
        return None  # only deterministically verified work becomes a reusable workflow
    fpx = {**fp, "stage": project.get("stage")}
    sig = signature(project["project_id"], fpx, checks)
    wf = conn.execute("SELECT * FROM workflow_cache WHERE signature=?", (sig,)).fetchone()
    if wf is None and not accepted:
        return None
    if wf is None:
        touched = conn.execute("SELECT json_extract(evidence, '$.changed_files') FROM evaluations WHERE run_id=? "
                               "AND evaluator_type='deterministic'", (run_id,)).fetchone()
        skills = meta.get("skills") or []
        cur = conn.execute(
            """INSERT OR IGNORE INTO workflow_cache(signature, project_id, exemplar, fingerprint, agent_id, skills, checks, environment,
                                          material, successes, created_at, last_used) VALUES (?,?,?,?,?,?,?,?,?,1,?,?)""",
            (sig, project["project_id"], text, db.dumps(fpx), r["agent_id"], db.dumps(skills), db.dumps(checks),
             db.dumps(environment(conn, r["agent_id"], skills)),
             db.dumps(material_state(project["path"], db.loads(touched[0]) if touched and touched[0] else [], ref)),
             db.now(), db.now()))
        if cur.rowcount:   # a concurrent mission may have compiled the same signature first: then this is just a success
            db.record_event(conn, "workflow.compiled", {"signature": sig, "agent_id": r["agent_id"]}, run_id=run_id)
        else:
            conn.execute("UPDATE workflow_cache SET successes=successes+1, last_used=? WHERE signature=?", (db.now(), sig))
    else:
        col = "successes" if accepted else "failures"
        conn.execute(f"UPDATE workflow_cache SET {col}={col}+1, last_used=? WHERE signature=?", (db.now(), sig))
    conn.commit()
    return sig
