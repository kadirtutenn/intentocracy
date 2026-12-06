"""Intent normalization and project resolution."""
import os
import re
import subprocess
from collections import Counter
from pathlib import Path

from . import db
from .mandate import validate

SKIP_DIRS = {".git", "node_modules", ".venv", "venv", "__pycache__", "build", "dist", ".next", "Pods", "DerivedData", "target"}
LANG = {".py": "python", ".ts": "typescript", ".tsx": "typescript", ".js": "javascript", ".jsx": "javascript",
        ".swift": "swift", ".go": "go", ".rs": "rust", ".java": "java", ".kt": "kotlin", ".dart": "dart",
        ".rb": "ruby", ".php": "php", ".cs": "csharp", ".cpp": "cpp", ".c": "c", ".m": "objc"}
MAX_FILES = 5000


def _git(path: Path, *args) -> str | None:
    try:
        out = subprocess.run(["git", "-C", str(path), *args], capture_output=True, text=True, timeout=15)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return out.stdout.strip() if out.returncode == 0 else None


def dominant_language(path: Path) -> str | None:
    counts, seen = Counter(), 0
    for root, dirs, files in os.walk(path):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS and not d.startswith(".")]
        for f in files:
            lang = LANG.get(Path(f).suffix)
            if lang:
                counts[lang] += 1
            seen += 1
            if seen >= MAX_FILES:  # ponytail: sampled scan; use `git ls-files` stats if mis-detections show up
                break
        if seen >= MAX_FILES:
            break
    return counts.most_common(1)[0][0] if counts else None


def resolve_project(conn, path) -> dict:
    p = Path(path).expanduser().resolve()
    if not p.is_dir():
        raise FileNotFoundError(f"project path not found: {p}")
    top = _git(p, "rev-parse", "--show-toplevel")
    is_git = top is not None and Path(top).resolve() == p
    sha = _git(p, "rev-parse", "HEAD") if is_git else None
    commits = int(_git(p, "rev-list", "--count", "HEAD") or 0) if sha else 0
    lang = dominant_language(p)
    stage = "greenfield" if lang is None else ("prototype" if commits < 20 else "active_development")
    t = db.now()
    row = conn.execute("SELECT project_id FROM projects WHERE path=?", (str(p),)).fetchone()
    pid = row[0] if row else db.new_id("prj")
    pid = conn.execute(   # RETURNING: a concurrent mission may have inserted this path first; its id wins
        """INSERT INTO projects(project_id, path, name, stage, dominant_language, git_sha, metadata, created_at, updated_at)
           VALUES (?,?,?,?,?,?,?,?,?)
           ON CONFLICT(path) DO UPDATE SET stage=excluded.stage, dominant_language=excluded.dominant_language,
             git_sha=excluded.git_sha, metadata=excluded.metadata, updated_at=excluded.updated_at
           RETURNING project_id""",
        (pid, str(p), p.name, stage, lang, sha, db.dumps({"is_git": is_git, "commits": commits}), t, t),
    ).fetchone()[0]
    conn.commit()
    return {"project_id": pid, "path": str(p), "name": p.name, "stage": stage, "dominant_language": lang,
            "git_sha": sha, "is_git": is_git}


FILLER_LEAD = re.compile(r"^(?:(?:hey|hi|hello|merhaba|selam|please|l[üu]tfen|can you|could you|would you|can u)\b[,:!\s]*)+", re.I)
FILLER_TAIL = re.compile(r"(?:[,\s]+(?:please|l[üu]tfen|thanks|thank you|te[şs]ekk[üu]rler|sa[ğg]ol))+[.!\s]*$", re.I)


def normalize_goal(text: str) -> str:
    """Deterministic goal rewrite: whitespace collapsed, greeting/politeness framing dropped, one line. The
    raw request is stored separately and never altered; an empty result falls back to it."""
    t = " ".join(text.split())
    lead = FILLER_LEAD.sub("", t)
    t2 = FILLER_TAIL.sub("", lead).strip(" ,:")
    if lead != t:
        t2 = t2.rstrip("?").strip()   # "can you X?" is a request for X
    return t2 if len(t2) >= 3 else t


def no_project(home: Path) -> dict:
    """A system-level intent has no repository: an empty scratch directory stands in as cwd, project_id stays NULL."""
    d = Path(home) / "scratch"
    d.mkdir(parents=True, exist_ok=True)
    return {"project_id": None, "path": str(d), "name": "none", "stage": "greenfield", "dominant_language": None,
            "git_sha": None, "is_git": False}


def create_intent(conn, intent_id: str, text: str, risk: str, project: dict, verify_cmds: list[str], goal: str | None = None) -> dict:
    """`goal` is the work when it is not the text itself (a bare follow-up continues its parent's goal)."""
    from .security import redact
    text = redact(text)
    intent = {
        "intent_id": intent_id,
        "raw_request_ref": f"intents/{intent_id}",
        "desired_outcome": normalize_goal(redact(goal) if goal else text),
        "constraints": ["Stay within the mandate's permissions"]
                       + ([f"Preserve the project's existing stack"
                           + (f" ({project['dominant_language']})" if project.get("dominant_language") else "")]
                          if project["project_id"] else []),
        "priorities": ["correctness", "cost"],
        "risk": risk,
        "project_id": project["project_id"],
        "success_criteria": [f"`{c}` exits 0" for c in verify_cmds] or ["Return contract filled with checkable evidence"],
    }
    validate(intent, "intent")
    conn.execute(
        """INSERT INTO intents(intent_id, raw_request, desired_outcome, constraints, priorities, success_criteria, risk,
                               project_id, created_at) VALUES (?,?,?,?,?,?,?,?,?)
           ON CONFLICT(intent_id) DO UPDATE SET raw_request=excluded.raw_request, desired_outcome=excluded.desired_outcome,
             constraints=excluded.constraints, priorities=excluded.priorities, success_criteria=excluded.success_criteria,
             risk=excluded.risk, classification_status='classified', project_id=excluded.project_id""",
        (intent_id, text, intent["desired_outcome"], db.dumps(intent["constraints"]), db.dumps(intent["priorities"]),
         db.dumps(intent["success_criteria"]), risk, project["project_id"], db.now()),
    )
    db.record_event(conn, "intent.created", {"text": text, "risk": risk}, intent_id=intent_id)
    return intent
