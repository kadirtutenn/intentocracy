"""Organizational memory: SQL facts + FTS5 lexical + rebuildable local vectors, fused by RRF.

Lessons, not transcripts: only verified outcomes are promoted, and only compact text is indexed."""
import hashlib
import json
import math
import re
import urllib.error
import urllib.request
from array import array
from pathlib import Path

from . import db

ENTITY_TYPES = {"task_signature", "lesson", "failure_summary", "skill_manifest", "decision_summary",
                "artifact_summary", "project_knowledge", "vault_note"}
RRF_K = 60
CANDIDATES = 20
FAILURES_WORTH_REMEMBERING = {"MODEL", "VERIFICATION", "PERMISSION", "PROMPT", "CONTEXT", "SKILL"}
STOPWORDS = set("the a an and or of to in on for with is are be this that it what how do does from by as at "
                "bir ve ile bu şu da de mi ne için gibi olan".split())


class EmbeddingUnavailable(Exception):
    pass


class OllamaEmbedder:
    """Any Ollama-compatible /api/embed endpoint. Replaceable: anything with .model and .embed() works."""

    def __init__(self, base_url: str, model: str, timeout: float = 30.0):
        self.base_url, self.model, self.timeout = base_url.rstrip("/"), model, timeout

    def embed(self, texts: list[str]) -> list[list[float]]:
        req = urllib.request.Request(self.base_url + "/api/embed", data=json.dumps({"model": self.model, "input": texts}).encode(),
                                     headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as r:
                vecs = json.loads(r.read())["embeddings"]
        except (OSError, urllib.error.URLError, ValueError, KeyError) as e:
            raise EmbeddingUnavailable(str(e)) from e
        if len(vecs) != len(texts):
            raise EmbeddingUnavailable("embedding count mismatch")
        return vecs


def embedder_from(settings):
    return OllamaEmbedder(settings.embed_url, settings.embed_model, settings.embed_timeout) \
        if settings.embed_backend == "ollama" else None


class Recall(list):
    """Retrieved items plus visible degradation notes."""

    def __init__(self, items=(), degraded=()):
        super().__init__(items)
        self.degraded = list(degraded)


def content_hash(text: str) -> str:
    return hashlib.sha256(" ".join(text.lower().split()).encode()).hexdigest()


def _pack(vec) -> bytes:
    return array("f", vec).tobytes()


def _unpack(blob: bytes) -> array:
    a = array("f")
    a.frombytes(blob)
    return a


_dot = getattr(math, "sumprod", None) or (lambda a, b: sum(x * y for x, y in zip(a, b)))   # C speed on Python >= 3.12


def _cosine(a, b) -> float:
    if len(a) != len(b):   # vectors of different models are not comparable
        return 0.0
    dot, na, nb = _dot(a, b), math.sqrt(_dot(a, a)), math.sqrt(_dot(b, b))
    return dot / (na * nb) if na and nb else 0.0


def _store_vector(conn, memory_id: str, text_hash: str, model: str, vec) -> None:
    conn.execute("""INSERT OR REPLACE INTO memory_embeddings(memory_id, model, dim, content_hash, vector, created_at)
                    VALUES (?,?,?,?,?,?)""", (memory_id, model, len(vec), text_hash, _pack(vec), db.now()))


def add_memory(conn, entity_type: str, entity_id: str, text: str, *, project_id=None, confidence: float = 0.5,
               source_run_id=None, embedder=None, metadata: dict | None = None) -> tuple[str, bool]:
    if entity_type not in ENTITY_TYPES:
        raise ValueError(f"not an embeddable entity type: {entity_type}")
    from .security import redact
    text = redact(text)
    h = content_hash(text)
    row = conn.execute("SELECT memory_id FROM memory_documents WHERE content_hash=?", (h,)).fetchone()
    if row:  # dedupe: same knowledge seen again is re-verification, not a new memory
        conn.execute("UPDATE memory_documents SET last_verified_at=?, confidence=MAX(confidence, ?) WHERE memory_id=?",
                     (db.now(), confidence, row[0]))
        conn.commit()
        return row[0], False
    mid = db.new_id("mem")
    conn.execute(
        """INSERT INTO memory_documents(memory_id, entity_type, entity_id, project_id, text, content_hash, confidence,
                                        source_run_id, created_at, last_verified_at, metadata) VALUES (?,?,?,?,?,?,?,?,?,?,?)""",
        (mid, entity_type, entity_id, project_id, text, h, confidence, source_run_id, db.now(), db.now(),
         db.dumps(metadata or {})))
    if embedder is not None:
        try:
            _store_vector(conn, mid, h, embedder.model, embedder.embed([text])[0])
        except EmbeddingUnavailable as e:
            db.record_event(conn, "memory.embedding_deferred", {"memory_id": mid, "error": str(e)}, commit=False)
    conn.commit()
    return mid, True


def fts_query(text: str) -> str | None:
    """User text never reaches FTS5 syntax: tokens are quoted and OR-ed."""
    toks = []
    for t in re.findall(r"\w+", text.lower()):
        if len(t) > 1 and t not in STOPWORDS and t not in toks:
            toks.append(t)
    return " OR ".join(f'"{t}"' for t in toks[:16]) or None


GLOBAL_ONLY = "-"


def relevant(query: str, hit: dict) -> bool:
    """FTS ORs the query tokens, so one shared word retrieves anything. A hit is relevant if the vector search found it, or
    it shares enough distinctive words (>3 chars; 2, or 1 when the query is tiny) with the query."""
    if "vector" in hit["sources"]:
        return True
    qt = set(re.findall(r"\w{4,}", query.lower())) - STOPWORDS
    shared = qt & set(re.findall(r"\w{4,}", hit["text"].lower()))
    return len(shared) >= (1 if len(qt) <= 2 else 2)


def _filters(entity_types, project_id):
    sql = " AND m.superseded_by IS NULL AND (m.ttl_days IS NULL OR julianday('now') - julianday(m.created_at) <= m.ttl_days)"
    args = []
    if entity_types:
        sql += f" AND m.entity_type IN ({','.join('?' * len(entity_types))})"
        args += list(entity_types)
    if project_id == GLOBAL_ONLY:   # a project-less intent sees no project's memory
        sql += " AND m.project_id IS NULL"
    elif project_id:
        sql += " AND (m.project_id = ? OR m.project_id IS NULL)"
        args.append(project_id)
    return sql, args


def rrf(*rankings: list[str]) -> dict[str, float]:
    scores: dict[str, float] = {}
    for ranking in rankings:
        for rank, mid in enumerate(ranking):
            scores[mid] = scores.get(mid, 0.0) + 1.0 / (RRF_K + rank + 1)
    return scores


def search(conn, query: str, *, embedder=None, k: int = 5, max_chars: int = 1500, entity_types=None,
           project_id=None) -> Recall:
    where, args = _filters(entity_types, project_id)
    lexical, semantic, degraded = [], [], []
    q = fts_query(query)
    if q:
        lexical = [r[0] for r in conn.execute(
            f"""SELECT m.memory_id FROM memory_fts JOIN memory_documents m ON m.rowid = memory_fts.rowid
                WHERE memory_fts MATCH ? {where} ORDER BY bm25(memory_fts) LIMIT {CANDIDATES}""", [q, *args])]
    if embedder is None:
        degraded.append("vector: no embedding provider configured (FTS5 only)")
    else:
        try:
            qv = embedder.embed([query])[0]
            rows = conn.execute(f"""SELECT m.memory_id, e.vector FROM memory_embeddings e
                                    JOIN memory_documents m ON m.memory_id=e.memory_id
                                    WHERE e.model=? AND e.content_hash=m.content_hash {where}""",
                                [embedder.model, *args]).fetchall()
            # ponytail: brute-force cosine over the promoted corpus; add sqlite-vec when it exceeds ~50k documents
            sims = sorted(((_cosine(qv, _unpack(r[1])), r[0]) for r in rows), reverse=True)[:CANDIDATES]
            semantic = [mid for s, mid in sims if s > 0.3]
        except EmbeddingUnavailable as e:
            degraded.append(f"vector: unavailable ({str(e)[:80]}); FTS5 only")
    fused = rrf(lexical, semantic)
    if not fused:
        return Recall([], degraded)
    rows = {r["memory_id"]: r for r in conn.execute(
        f"SELECT * FROM memory_documents WHERE memory_id IN ({','.join('?' * len(fused))})", list(fused))}
    ranked = sorted(fused, key=lambda mid: fused[mid] * (0.5 + 0.5 * rows[mid]["confidence"]), reverse=True)
    out, used = [], 0
    for mid in ranked[:k]:
        r = rows[mid]
        if used + len(r["text"]) > max_chars and out:
            break
        used += len(r["text"])
        out.append({"memory_id": mid, "entity_type": r["entity_type"], "text": r["text"], "entity_id": r["entity_id"],
                    "metadata": db.loads(r["metadata"]),
                    "score": round(fused[mid], 5), "sources": [s for s, lst in (("fts", lexical), ("vector", semantic))
                                                                if mid in lst]})
    if out:
        conn.execute(f"UPDATE memory_documents SET uses = uses + 1 WHERE memory_id IN ({','.join('?' * len(out))})",
                     [o["memory_id"] for o in out])
        conn.commit()
    return Recall(out, degraded)


def lessons_for(conn, text: str, *, project_id=None, embedder=None, k: int = 3, max_chars: int = 1200) -> Recall:
    hits = search(conn, text, embedder=embedder, k=k, max_chars=max_chars, project_id=project_id,
                  entity_types=["task_signature", "lesson", "failure_summary", "decision_summary", "project_knowledge"])
    return Recall([h["text"] for h in hits if relevant(text, h)], hits.degraded)


def _run_context(conn, run_id: str):
    return conn.execute(
        """SELECT r.*, t.bucket, t.fingerprint, i.raw_request, i.risk, m.project_id FROM runs r
           JOIN tasks t ON t.task_id=r.task_id JOIN missions m ON m.mission_id=r.mission_id
           JOIN intents i ON i.intent_id=m.intent_id WHERE r.run_id=?""", (run_id,)).fetchone()


def learn_from_run(conn, run_id: str, embedder=None) -> list[str]:
    """Promotion pipeline: candidate -> dedupe -> classify -> verified only -> promote -> index."""
    r = _run_context(conn, run_id)
    if r is None:
        return []
    verified = conn.execute("""SELECT evaluator_type FROM evaluations WHERE run_id=? AND passed=1
                               AND evaluator_type IN ('deterministic','human')""", (run_id,)).fetchall()
    if not r["accepted"] or not verified:
        return []  # self-report alone never becomes organizational knowledge
    wr = db.loads(r["worker_return"]) or {}
    checks = "; ".join(c for c in (db.loads(r["metadata"]) or {}).get("checks", []) or [])
    evidence = ", ".join(map(str, (wr.get("EVIDENCE") or [])[:4]))
    text = (f"[{r['bucket']}/{r['risk']}] \"{r['raw_request'][:200]}\" was accepted from {r['agent_id']} "
            f"(verified by {verified[0][0]}{': ' + checks if checks else ''}). "
            f"Result: {str(wr.get('RESULT') or '')[:400]}" + (f" Evidence: {evidence}." if evidence else ""))
    conf = 0.9 if verified[0][0] == "human" else 0.8
    mid, created = add_memory(conn, "task_signature", run_id, text, project_id=r["project_id"], confidence=conf,
                              source_run_id=run_id, embedder=embedder, metadata={"agent_id": r["agent_id"],
                                                                                 "bucket": r["bucket"]})
    if created:
        conn.execute("INSERT INTO lessons(lesson_id, memory_id, scope, source_run_id, created_at) VALUES (?,?,?,?,?)",
                     (db.new_id("les"), mid, f"project:{r['project_id']}", run_id, db.now()))
        conn.commit()
    return [mid]


def learn_from_failure(conn, run_id: str, embedder=None) -> list[str]:
    r = _run_context(conn, run_id)
    if r is None or r["failure_type"] not in FAILURES_WORTH_REMEMBERING:
        return []
    ev = conn.execute("SELECT evidence FROM evaluations WHERE run_id=? ORDER BY created_at DESC LIMIT 1",
                      (run_id,)).fetchone()
    e = db.loads(ev[0]) if ev else {}
    checks = (e.get("checks") or {}).get("results") or []
    detail = "; ".join(f"`{c['cmd']}` exit {c['exit_code']}: {c['tail'][-160:]}" for c in checks[:2]) or str(e.get("error") or "")
    text = (f"[{r['bucket']}/{r['risk']}] \"{r['raw_request'][:200]}\" failed with {r['agent_id']} "
            f"({r['failure_type']}). {detail[:400]}")
    mid, _ = add_memory(conn, "failure_summary", run_id, text, project_id=r["project_id"], confidence=0.7,
                        source_run_id=run_id, embedder=embedder, metadata={"agent_id": r["agent_id"]})
    return [mid]


def reindex(conn, embedder, batch: int = 32) -> int:
    """Rebuild vectors from canonical text. Losing the vector index never loses organizational truth."""
    rows = conn.execute("""SELECT m.memory_id, m.text, m.content_hash FROM memory_documents m
                           LEFT JOIN memory_embeddings e ON e.memory_id=m.memory_id AND e.model=?
                           WHERE e.memory_id IS NULL OR e.content_hash != m.content_hash""", (embedder.model,)).fetchall()
    for i in range(0, len(rows), batch):
        chunk = rows[i:i + batch]
        for r, vec in zip(chunk, embedder.embed([r["text"] for r in chunk])):
            _store_vector(conn, r["memory_id"], r["content_hash"], embedder.model, vec)
        conn.commit()
    return len(rows)


def store_artifact(conn, home: Path, content: str | bytes, *, run_id=None, media_type="text/plain", summary=None) -> str:
    data = content.encode() if isinstance(content, str) else content
    sha = hashlib.sha256(data).hexdigest()
    path = Path(home) / "artifacts" / sha[:2] / sha
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    conn.execute("""INSERT OR IGNORE INTO artifacts(artifact_id, path, size, media_type, run_id, summary, created_at)
                    VALUES (?,?,?,?,?,?,?)""", (sha, str(path), len(data), media_type, run_id, summary, db.now()))
    conn.commit()
    return sha


def health(conn, embedder=None) -> dict:
    """FTS and vector health separately, plus the retrieval mode the next search will actually use."""
    docs = conn.execute("SELECT count(*) FROM memory_documents").fetchone()[0]
    live = conn.execute("SELECT count(*) FROM memory_documents WHERE superseded_by IS NULL").fetchone()[0]
    fts_rows = conn.execute("SELECT count(*) FROM memory_fts").fetchone()[0]
    try:
        conn.execute("SELECT rowid FROM memory_fts WHERE memory_fts MATCH '\"health\"' LIMIT 1").fetchall()
        fts_ok = fts_rows == docs
    except Exception:  # noqa: BLE001 - a broken FTS index is a health finding, not a crash
        fts_ok = False
    out = {"documents": docs, "live_documents": live, "stale_superseded": docs - live,
           "fts": {"rows": fts_rows, "status": "healthy" if fts_ok else "inconsistent (rebuild)"}}
    if embedder is None:
        out["vector"] = {"status": "not configured"}
        out["mode"] = "fts_only: no embedding provider configured"
        out["embedder"] = "not configured"
        return out
    embedded = conn.execute("""SELECT count(*) FROM memory_embeddings e JOIN memory_documents m ON m.memory_id=e.memory_id
                               WHERE e.model=? AND e.content_hash=m.content_hash""", (embedder.model,)).fetchone()[0]
    try:
        embedder.embed(["health"])
        status = "healthy"
    except EmbeddingUnavailable as e:
        status = f"unavailable: {str(e)[:80]}"
    out["vector"] = {"status": status, "model": embedder.model, "embedded": embedded,
                     "coverage": round(embedded / docs, 3) if docs else None}
    out["embedded"], out["embedder"] = embedded, status
    out["mode"] = "hybrid (FTS5 + vectors, RRF)" if status == "healthy" else f"fts_only: vector {status}"
    return out


def similar_outcomes(conn, text: str, *, embedder=None, project_id=None, k: int = 5) -> list[dict]:
    """Verified outcomes of semantically/lexically similar past tasks: evidence for routing, not context."""
    hits = search(conn, text, embedder=embedder, k=k, max_chars=20_000, project_id=project_id,
                  entity_types=["task_signature", "failure_summary"])
    return [{"run_id": h["entity_id"], "agent_id": h["metadata"].get("agent_id"),
             "success": h["entity_type"] == "task_signature", "score": h["score"]}
            for h in hits if h["metadata"].get("agent_id")]
