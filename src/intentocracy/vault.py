"""Caroline vault as a READ-ONLY source of technical skills and knowledge (ADR-024).

Skills/*/SKILL.md join the Skill Commons as source "caroline". Knowledge and lesson notes are indexed as short manifests
(`vault_note`: title + summary, a pointer to the file) and their body is read lazily, one bounded fragment per selected
note, when a mandate needs it. Privacy is an allowlist, not a blocklist: only the technical/business folders below are ever
read; Personal, Mental, Life, Finance, Inbox, Ingestion, daily, Sessions... are never touched. Nothing here writes to the
vault. Path: env INTENTOCRACY_VAULT, else config `vault.path`, else the default below."""
import os
import re
from pathlib import Path

from . import db, memory, skills

DEFAULT = Path.home() / "Desktop/projects/personal/caroline/vault"
NOTE_GLOBS = ("Knowledge/Technical", "Knowledge/Design", "Knowledge/Security-Privacy", "Knowledge/Business",
              "Lessons/Technical", "Lessons/Business", "Lessons/process", "Lessons/data")
PROJECT_LESSONS = "Projects/*/lessons.md"
MAX_NOTES = 400
SUMMARY_CHARS = 300


def root(conn=None) -> Path | None:
    raw = os.environ.get("INTENTOCRACY_VAULT") or (db.get_config(conn, "vault.path") if conn is not None else None)
    p = Path(raw).expanduser() if raw else DEFAULT
    return p if p.is_dir() else None


def skill_roots(conn=None) -> dict[str, Path]:
    r = root(conn)
    return {"caroline": r / "Skills"} if r and (r / "Skills").is_dir() else {}


def _private(text: str) -> bool:
    fm = skills.frontmatter(text)
    return str(fm.get("private", "")).lower() in ("true", "yes") or str(fm.get("privacy", "")).lower() in ("private", "personal")


def note_files(r: Path) -> list[Path]:
    files = [f for g in NOTE_GLOBS for f in sorted((r / g).rglob("*.md")) if f.name.lower() != "index.md"]
    files += sorted(r.glob(PROJECT_LESSONS))
    return [f for f in files if not any(p.startswith(".") for p in f.relative_to(r).parts)][:MAX_NOTES]


def manifest(path: Path, r: Path) -> tuple[str, str] | None:
    """(entity_id, text) of one note, or None when it is private/empty. Reads the file once; only the head is kept."""
    try:
        text = path.read_text(errors="replace")
    except OSError:
        return None
    if _private(text):
        return None
    body = skills.body(str(path))
    title = (re.search(r"^#\s+(.+)$", body, re.M) or [None, path.stem])[1].strip()
    summary = " ".join(re.sub(r"^#.*$|[#>*`|-]", " ", body, flags=re.M).split())[:SUMMARY_CHARS]
    return str(path.relative_to(r)), f"vault {path.relative_to(r).parent.name} note {title}: {summary}"


def index_notes(conn, embedder=None) -> int:
    r = root(conn)
    if r is None:
        return 0
    n = 0
    for f in note_files(r):
        if (m := manifest(f, r)):
            n += memory.add_memory(conn, "vault_note", m[0], m[1], confidence=0.5, embedder=embedder)[1]
    return n


def notes_for(conn, text: str, *, embedder=None, k: int = 2, max_chars: int = skills.MAX_FRAGMENT) -> list[dict]:
    """Relevant notes as [{name, text}], each body read lazily and cut to MAX_FRAGMENT (and to what is left of `max_chars`)."""
    r = root(conn)
    if r is None or not db.get_config(conn, "vault.notes", False):
        # opt-in (config vault.notes=true): measured on the live vault, the top note was off-topic for most tasks
        # (similarity to the task barely above the corpus median), so notes cost tokens and mislead by default
        return []
    out, left = [], max_chars
    for h in memory.search(conn, text, embedder=embedder, k=k, max_chars=40_000, entity_types=["vault_note"]):
        f = (r / h["entity_id"]).resolve()
        if r.resolve() not in f.parents or not f.is_file() or left < 200:   # never follow a path out of the vault
            continue
        frag = skills.body(str(f))[: min(skills.MAX_FRAGMENT, left)]
        left -= len(frag)
        out.append({"name": f"vault:{h['entity_id']}", "text": frag})
    return out
