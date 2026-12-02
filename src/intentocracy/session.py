"""Session start: load the constitution version, discover capabilities, reconcile the registry, health-check Ollaya,
expose pending missions and only the compact current project state. Never loads full history."""
import hashlib
from pathlib import Path

from . import db, intent as intents, registry, skills
from .config import Settings
from .ollaya import OllayaClient

RECENT_DECISIONS = 5


def constitution_version(settings: Settings) -> str:
    f = settings.spec_dir / "CONSTITUTION.md"
    if not f.exists():
        f = Path(__file__).parent / "CONSTITUTION.md"   # installed wheel
    return hashlib.sha256(f.read_bytes()).hexdigest()[:12] if f.exists() else "unavailable"


def start(conn, settings: Settings, project_path=None, ollaya: OllayaClient | None = None, embedder=None,
          rescan_skills: bool = False) -> dict:
    ollaya = ollaya or OllayaClient(settings.ollaya_url, settings.ollaya_model)
    agents = registry.discover(conn)
    if rescan_skills:
        skills.discover_skills(conn, embedder=embedder)
    out = {
        "constitution_version": constitution_version(settings),
        "discovery": {"ollaya": "healthy" if ollaya.health() else "unavailable",
                      "agents": [a["agent_id"] for a in agents if a["healthy"]],
                      "skills_discovered": conn.execute("SELECT count(*) FROM skills WHERE healthy=1").fetchone()[0],
                      "tools_discovered": conn.execute("SELECT count(*) FROM tools WHERE healthy=1").fetchone()[0]},
        "pending_missions": conn.execute("""SELECT count(*) FROM missions WHERE state NOT IN
                                            ('ARCHIVED','CANCELLED','FAILED','QUARANTINED')""").fetchone()[0],
        "load_policy": {"full_history": False, "recent_decisions": RECENT_DECISIONS, "hot_project_state_only": True,
                        "retrieve_memory_lazily": True},
    }
    if project_path:
        p = intents.resolve_project(conn, project_path)
        out["session"] = {"project": p["path"], "project_stage": p["stage"], "language": p["dominant_language"],
                          "git_sha": (p["git_sha"] or "")[:10]}
        out["recent_decisions"] = [r[0] for r in conn.execute(
            """SELECT rd.rationale FROM routing_decisions rd JOIN tasks t ON t.task_id=rd.task_id
               JOIN missions m ON m.mission_id=t.mission_id WHERE m.project_id=? ORDER BY rd.created_at DESC LIMIT ?""",
            (p["project_id"], RECENT_DECISIONS))]
    db.record_event(conn, "session.start", out)
    return out
