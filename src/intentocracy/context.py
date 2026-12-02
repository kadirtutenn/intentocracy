"""Context Compiler: the smallest useful package for one mandate. Context, skills and tools must be earned."""
import os
from pathlib import Path

from . import autocompact, memory, plane, retrieval, skills, vault

CHARS_PER_TOKEN = 4
SHARE = {"project": 0.15, "lessons": 0.40, "skills": 0.45}
SKIP = {".git", "node_modules", ".venv", "__pycache__", ".DS_Store"}


def project_state(project: dict, max_entries: int = 25) -> str:
    p = Path(project["path"])
    try:
        entries = sorted(e for e in os.listdir(p) if e not in SKIP)
    except OSError:
        entries = []
    shown = ", ".join(entries[:max_entries]) + (f", ... (+{len(entries) - max_entries})" if len(entries) > max_entries else "")
    return (f"project {project['name']} ({project.get('dominant_language') or 'unknown stack'}, "
            f"stage {project.get('stage')}, git {str(project.get('git_sha') or 'none')[:10]}); top level: {shown}")


def compile_context(conn, *, text: str, project: dict, embedder=None, ollaya=None, budget_tokens: int = 1500,
                    intent_id=None, with_skills: bool = True) -> dict:
    budget_tokens = min(budget_tokens, autocompact.cap(conn))   # ADR-024: never past the context cap
    budget = budget_tokens * CHARS_PER_TOKEN
    state = project_state(project)[: int(budget * SHARE["project"])]
    lessons = retrieval.lessons(conn, plane.DecisionPlane(conn, ollaya) if ollaya is not None else None, text,
                                lambda: memory.lessons_for(conn, text, project_id=project["project_id"] or memory.GLOBAL_ONLY, embedder=embedder,
                                                           max_chars=int(budget * SHARE["lessons"])),
                                ref=("intent", intent_id) if intent_id else None, intent_id=intent_id)
    chosen, frags, left = [], [], int(budget * SHARE["skills"])
    if with_skills:
        for s in skills.select_skills(conn, text, embedder=embedder, ollaya=ollaya, intent_id=intent_id):
            frag = skills.fragment(s, max_chars=min(skills.MAX_FRAGMENT, left))
            if not frag or len(frag) > left:
                continue
            left -= len(frag)
            chosen.append({"skill_id": s["skill_id"], "name": s["name"], "digest": s["digest"], "path": s["path"]})
            frags.append({"name": s["name"], "text": frag})
    notes = []
    if with_skills:   # vault notes ride the skills share: earned by relevance, read lazily, bounded by what is left
        notes = vault.notes_for(conn, text, embedder=embedder, max_chars=left)
        left -= sum(len(n["text"]) for n in notes)
    used = len(state) + sum(len(n["text"]) for n in notes)
    used += sum(map(len, lessons)) + sum(len(f["text"]) for f in frags)
    return {"project_state": state, "lessons": list(lessons), "skills": chosen, "skill_fragments": frags, "notes": notes,
            "degraded": lessons.degraded, "tokens_estimate": used // CHARS_PER_TOKEN, "budget_tokens": budget_tokens}
