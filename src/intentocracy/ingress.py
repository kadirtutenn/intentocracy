"""Intent Ingress: what a Notch/Dashboard composer may add to a plain intent — a follow-up link and attached files.
A follow-up is a NEW intent through the same pipeline as any CLI submission. It carries context, never authority:
permission flags come only from the request itself, and the parent mission and its mandate are never touched."""
import mimetypes
import re
import sqlite3
from pathlib import Path

from . import db, security

MAX_ARTIFACT_BYTES = 10_000_000
INLINE_CHARS = 4000
SECRET_DIRS = {".ssh", ".aws", ".gnupg", ".kube", ".docker", "Keychains", ".password-store"}
SECRET_NAMES = re.compile(r"^(\.env.*|\.netrc|\.git-credentials|\.pgpass|\.npmrc|\.pypirc|id_(rsa|dsa|ecdsa|ed25519)|.*\.(pem|key|p12|pfx|keychain-db))$")
ORIGINS = {"cli", "notch", "dashboard", "api"}


def _is_text(data: bytes) -> bool:
    try:
        data[:65536].decode("utf-8")
        return b"\0" not in data[:65536]
    except UnicodeDecodeError:
        return False


def attach(conn, home: Path, refs: list) -> list[dict]:
    """ArtifactRef -> {artifact_id, name, media_type, size}. `{"path": ...}` ingests a local file into the
    content-addressed store (secrets redacted from text); `{"artifact_id": ...}` references one already stored."""
    from .memory import store_artifact
    out = []
    for ref in refs or []:
        if not isinstance(ref, dict):
            raise ValueError("an artifact ref must be an object with `path` or `artifact_id`")
        if ref.get("artifact_id"):
            row = conn.execute("SELECT artifact_id, media_type, size FROM artifacts WHERE artifact_id=?",
                               (ref["artifact_id"],)).fetchone()
            if row is None:
                raise ValueError(f"unknown artifact {ref['artifact_id']}")
            out.append({"artifact_id": row[0], "name": ref.get("name") or row[0][:12], "media_type": row[1], "size": row[2]})
            continue
        p = Path(ref.get("path") or "").expanduser()
        if not p.is_file():
            raise ValueError(f"attachment not found: {p}")
        if SECRET_DIRS & set(p.resolve().parts) or SECRET_NAMES.match(p.resolve().name):
            raise ValueError(f"refusing to attach a credential file: {p.name}")
        if p.stat().st_size > MAX_ARTIFACT_BYTES:
            raise ValueError(f"attachment too large (> {MAX_ARTIFACT_BYTES // 1_000_000} MB): {p.name}")
        data = p.read_bytes()
        media = mimetypes.guess_type(p.name)[0] or ("text/plain" if _is_text(data) else "application/octet-stream")
        if _is_text(data):
            data = security.redact(data.decode("utf-8", "replace")).encode()
            media = media if media.startswith("text/") else "text/plain"
        sha = store_artifact(conn, home, data, media_type=media, summary=f"attachment {p.name}")
        out.append({"artifact_id": sha, "name": ref.get("name") or p.name, "media_type": media, "size": len(data)})
    return out


def link_artifacts(conn, intent_id: str, refs: list[dict]) -> None:
    for r in refs:
        conn.execute("INSERT OR IGNORE INTO intent_artifacts(intent_id, artifact_id, name, created_at) VALUES (?,?,?,?)",
                     (intent_id, r["artifact_id"], r["name"], db.now()))
    if refs:
        db.record_event(conn, "intent.artifacts_attached", {"artifacts": [r["artifact_id"] for r in refs]}, intent_id=intent_id)
    conn.commit()


def infer_project(conn, text: str) -> tuple[str, str] | None:
    """No project given (Notch/Dashboard): a known project NAMED in the text wins (longest name). Anything else stays
    unresolved (None): guessing from history bound system questions to whatever repo was touched last."""
    low = text.lower()
    named = sorted(((r[0], r[1]) for r in conn.execute("SELECT name, path FROM projects") if len(r[0]) > 2
                    and re.search(rf"(?<![\w-]){re.escape(r[0].lower())}(?![\w-])", low)), key=lambda x: -len(x[0]))
    if named:
        return named[0][1], "named"
    return None


def accept(conn, body: dict) -> None:
    """The acceptance guarantee: the moment Core returns a mission_id it is already a row (state NEW), so it is
    queryable while queued, survives a restart (recover() fails NEW missions) and every later write upserts onto it."""
    t = db.now()
    # risk 'low' is only the NOT NULL placeholder: classification_status='pending' says it is not a classification
    conn.execute("""INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, classification_status, idempotency_key,
                                        created_at) VALUES (?,?,?,?,'pending',?,?)""",
                 (body["intent_id"], security.redact(body["text"]), security.redact(body["text"]), "low",
                  body.get("idempotency_key"), t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, state, created_at, updated_at) VALUES (?,?,?,?,?)",
                 (body["mission_id"], body["intent_id"], "NEW", t, t))
    if body.get("follow_up_of"):
        conn.execute("UPDATE missions SET follow_up_of=? WHERE mission_id=?", (body["follow_up_of"], body["mission_id"]))
    db.record_event(conn, "intent.accepted", {"origin": body["origin"]}, intent_id=body["intent_id"], mission_id=body["mission_id"])


def granted_write(conn, mission_id: str | None, depth: int = 10) -> bool:
    """True when a human granted write to this mission or an earlier one it continues (follow-up or re-run after a
    grant). Read from the grant records, never from any text: a follow-up of approved work is not asked again."""
    while mission_id and depth > 0:
        if conn.execute("""SELECT 1 FROM events WHERE mission_id=? AND kind='mission.transition'
                           AND json_extract(payload, '$.grant.allow_write')""", (mission_id,)).fetchone():
            return True
        row = conn.execute("SELECT coalesce(parent_mission_id, follow_up_of) FROM missions WHERE mission_id=?", (mission_id,)).fetchone()
        mission_id, depth = row and row[0], depth - 1
    return False


def prepare(conn, home: Path, body: dict) -> dict:
    """Validate and normalize a submission BEFORE it is queued (errors are the caller's, not a dangling job). A follow-up
    inherits the parent's project when none is given; attachments become ArtifactRefs. Authority flags are untouched."""
    body = dict(body)
    parent = body.get("follow_up_of")
    if parent:
        row = conn.execute("""SELECT m.mission_id, p.path FROM missions m LEFT JOIN projects p ON p.project_id=m.project_id
                              WHERE m.mission_id=?""", (parent,)).fetchone()
        if row is None:
            raise ValueError(f"follow_up_of: unknown mission {parent}")
        body["project"] = body.get("project") or row[1]
    origin = body.get("origin") or "api"
    if origin not in ORIGINS:
        raise ValueError(f"origin must be one of {sorted(ORIGINS)}")
    if not body.get("project") and origin in ("notch", "dashboard"):  # the human states intent, not a path
        found = infer_project(conn, body["text"])
        body["project"], body["project_how"] = found or (None, "unresolved")
    elif body.get("project"):
        body.setdefault("project_how", "explicit")
    else:
        body["project_how"] = "unresolved"
    body["origin"] = origin
    key = body.get("idempotency_key")
    if key and (dup := _first(conn, key)):   # a resend returns the first mission instead of creating a second one
        return {**body, "intent_id": dup[0], "mission_id": dup[1], "duplicate": True}
    body["intent_id"], body["mission_id"] = db.new_id("int"), db.new_id("mis")   # returned with the 202; _run_once uses them
    body["artifact_refs"] = attach(conn, home, body.get("artifacts"))
    try:
        accept(conn, body)
    except sqlite3.IntegrityError:
        conn.rollback()
        if key and (dup := _first(conn, key)):   # a concurrent resend won the unique index: same answer, not a 500
            return {**body, "intent_id": dup[0], "mission_id": dup[1], "duplicate": True}
        raise
    return body


def _first(conn, key: str):
    return conn.execute("""SELECT i.intent_id, m.mission_id FROM intents i JOIN missions m ON m.intent_id=i.intent_id
                           WHERE i.idempotency_key=? ORDER BY m.created_at LIMIT 1""", (key,)).fetchone()


def context(conn, follow_up_of: str | None, refs: list[dict]) -> list[dict]:
    """Mandate inputs describing the prior mission and the attached files (bounded; text is inlined, binaries by reference)."""
    inputs = []
    if follow_up_of:
        m = conn.execute("""SELECT m.state, i.raw_request, r.run_id, r.worker_return, r.acceptance_source,
                                   json_extract(r.metadata, '$.acceptance_state')
                            FROM missions m JOIN intents i ON i.intent_id=m.intent_id
                            LEFT JOIN runs r ON r.mission_id=m.mission_id
                            WHERE m.mission_id=? ORDER BY r.started_at DESC LIMIT 1""", (follow_up_of,)).fetchone()
        if m:
            result = (db.loads(m[3]) or {}).get("RESULT") if m[3] else None
            inputs.append({"type": "followup", "text": security.redact(
                f"This continues mission {follow_up_of} (state {m[0]}"
                + (f", acceptance {m[5]}" if m[5] else "") + f"). Earlier request: {m[1][:500]}"
                + (f" Earlier result: {str(result)[:800]}" if result else ""))})
    for r in refs:
        text = None
        if r["media_type"].startswith("text/"):
            row = conn.execute("SELECT path FROM artifacts WHERE artifact_id=?", (r["artifact_id"],)).fetchone()
            if row and Path(row[0]).exists():
                text = Path(row[0]).read_text(errors="replace")[:INLINE_CHARS]
        inputs.append({"type": "attachment", "name": r["name"], "artifact_id": r["artifact_id"],
                       "media_type": r["media_type"], "size": r["size"], "text": text})
    return inputs
