"""Skill Commons: every skill on the machine indexed once, bodies loaded lazily, lift measured.
Also the tool/MCP registry (discoverable globally, injected only when a mandate needs it)."""
import hashlib
import json
import re
import tomllib
from pathlib import Path

from . import db, memory, security
from .ollaya import OllayaUnavailable

HOME = Path.home()
SKILL_ROOTS = {  # source -> root; project-scoped roots are added per project
    "claude": HOME / ".claude/skills",
    "claude-plugin": HOME / ".claude/plugins",
    "codex": HOME / ".codex/skills",
    "agents": HOME / ".agents/skills",
    "opencode": HOME / ".config/opencode",
}
PROJECT_SKILL_DIRS = [".claude/skills", ".opencode/skill", ".opencode/skills", ".agents/skills"]
MAX_FRAGMENT = 1200
STRONG_MATCH = 2 / (memory.RRF_K + 1) - 1e-9  # ranked first by both FTS and vectors


def frontmatter(text: str) -> dict:
    """Minimal YAML front matter: `key: value` and folded/literal blocks (`>`/`|`)."""
    m = re.match(r"---\n(.*?)\n---", text, re.S)
    if not m:
        return {}
    out, key, buf = {}, None, []
    for line in m.group(1).splitlines():
        km = re.match(r"^([A-Za-z_][\w-]*):\s*(.*)$", line)
        if km and not line.startswith(" "):
            if key and buf:
                out[key] = " ".join(buf).strip()
            key, val = km.group(1), km.group(2).strip()
            buf = [] if val in (">", "|", ">-", "|-", "") else None
            if buf is None:
                out[key], key = val.strip("\"'"), None
        elif key is not None and buf is not None:
            buf.append(line.strip())
    if key and buf:
        out[key] = " ".join(buf).strip()
    return out


def body(path: str) -> str:
    """Skill/vault note text without front matter. It goes into worker prompts, i.e. to model providers: redacted."""
    text = Path(path).read_text(errors="replace")
    return security.redact(re.sub(r"^---\n.*?\n---\n", "", text, count=1, flags=re.S).strip())


def scan(roots: dict[str, Path]) -> list[dict]:
    found = []
    for source, root in roots.items():
        if not root.is_dir():
            continue
        for f in sorted(root.rglob("SKILL.md")):
            if any(part.startswith(".") for part in f.relative_to(root).parts[:-1]):
                continue  # .trash, caches and other hidden dirs are not live skills
            try:
                text = f.read_text(errors="replace")
            except OSError:
                continue
            fm = frontmatter(text)
            name = fm.get("name") or f.parent.name
            desc = fm.get("description")
            if not desc:
                continue
            found.append({"skill_id": f"{source}:{name}:{hashlib.sha1(str(f).encode()).hexdigest()[:6]}",
                          "name": name, "source": source, "path": str(f), "version": fm.get("version"),
                          "digest": hashlib.sha256(text.encode()).hexdigest(), "description": desc[:1000],
                          "estimated_context_cost": len(text) // 4})
    return found


def discover_skills(conn, roots: dict[str, Path] | None = None, embedder=None) -> dict:
    """Upsert; unchanged digests are skipped; vanished skills go unhealthy; manifests become searchable memory."""
    t = db.now()
    from . import vault
    found = scan(roots or {**SKILL_ROOTS, **vault.skill_roots(conn)})   # the vault is read-only
    if roots is None:
        vault.index_notes(conn, embedder)
    new = changed = 0
    for s in found:
        row = conn.execute("SELECT digest FROM skills WHERE skill_id=?", (s["skill_id"],)).fetchone()
        if row and row[0] == s["digest"]:
            conn.execute("UPDATE skills SET last_seen=?, healthy=1 WHERE skill_id=?", (t, s["skill_id"]))
            continue
        new += row is None
        changed += row is not None
        conn.execute(
            """INSERT INTO skills(skill_id, name, source, path, version, digest, description, estimated_context_cost,
                                  last_seen, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)
               ON CONFLICT(skill_id) DO UPDATE SET digest=excluded.digest, description=excluded.description,
                 version=excluded.version, estimated_context_cost=excluded.estimated_context_cost,
                 last_seen=excluded.last_seen, healthy=1""",
            (s["skill_id"], s["name"], s["source"], s["path"], s["version"], s["digest"], s["description"],
             s["estimated_context_cost"], t, t))
        old = conn.execute("SELECT memory_id FROM memory_documents WHERE entity_type='skill_manifest' AND entity_id=?"
                           " AND superseded_by IS NULL", (s["skill_id"],)).fetchone()
        mid, _ = memory.add_memory(conn, "skill_manifest", s["skill_id"], f"skill {s['name']}: {s['description']}",
                                   confidence=0.6, embedder=embedder)
        if old and old[0] != mid:
            conn.execute("UPDATE memory_documents SET superseded_by=? WHERE memory_id=?", (mid, old[0]))
    seen = {s["skill_id"] for s in found}
    gone = [r[0] for r in conn.execute("SELECT skill_id FROM skills WHERE healthy=1") if r[0] not in seen]
    for sid in gone:
        conn.execute("UPDATE skills SET healthy=0 WHERE skill_id=?", (sid,))
    # manifests with no healthy copy left are retired from retrieval; a copy coming back revives them
    healthy_match = """EXISTS (SELECT 1 FROM skills s WHERE s.healthy=1
                       AND memory_documents.text = 'skill ' || s.name || ': ' || s.description)"""
    conn.execute(f"""UPDATE memory_documents SET superseded_by='retired' WHERE entity_type='skill_manifest'
                     AND superseded_by IS NULL AND NOT {healthy_match}""")
    conn.execute(f"""UPDATE memory_documents SET superseded_by=NULL WHERE entity_type='skill_manifest'
                     AND superseded_by='retired' AND {healthy_match}""")
    conn.commit()
    summary = {"found": len(found), "new": new, "changed": changed, "gone": len(gone)}
    db.record_event(conn, "skills.discovery", summary)
    return summary


def project_roots(project_path: str) -> dict[str, Path]:
    return {f"project:{d}": Path(project_path) / d for d in PROJECT_SKILL_DIRS if (Path(project_path) / d).is_dir()}


def select_skills(conn, text: str, *, embedder=None, ollaya=None, k: int = 2, candidates: int = 8,
                  intent_id=None) -> list[dict]:
    """Retrieval narrows, Ollaya judges relevance (bounded noul per candidate), history breaks ties."""
    from . import plane
    hits = memory.search(conn, text, embedder=embedder, k=candidates * 4, max_chars=40_000,
                         entity_types=["skill_manifest"])
    cands = []
    for h in hits:
        # manifests are deduplicated by content, so map back by text: any healthy copy of that skill qualifies
        row = conn.execute("""SELECT s.* FROM skills s JOIN memory_documents m
                              ON m.text = 'skill ' || s.name || ': ' || s.description
                              WHERE m.memory_id=? AND s.healthy=1 ORDER BY s.source LIMIT 1""",
                           (h["memory_id"],)).fetchone()
        if row and row["skill_id"] not in {c["skill_id"] for c in cands}:
            cands.append({**dict(row), "retrieval": h["score"]})
        if len(cands) == candidates:
            break
    if not cands:
        return []
    if ollaya is not None:
        # one relative choice (+ "none") — measured far better calibrated than per-skill yes/no questions
        crit = {f"s{i}": f"{c['name']}: {c['description'][:160]}" for i, c in enumerate(cands)}
        crit["none"] = "none of these skills is needed for this task"
        try:
            pl = plane.DecisionPlane(conn, ollaya, cache=False)
            preset = plane.Preset("skill-router", "2026-10-06.2", {"skill": plane.choice("Which skill is most relevant?", crit)})
            decision = pl.ask(preset, text, subsystem="skill_router", intent_id=intent_id)
            a = decision["skill"]
            probs = a.probabilities or {a.value: a.confidence}
            none_p = probs.get("none", 0.0)
            for i, c in enumerate(cands):
                c["relevance"] = probs.get(f"s{i}", 0.0)
            cands = [c for c in cands if c["relevance"] > none_p] if a.value != "none" else []
        except OllayaUnavailable:
            cands = [c for c in cands[:1] if c["retrieval"] >= STRONG_MATCH]
    else:
        cands = [c for c in cands[:1] if c["retrieval"] >= STRONG_MATCH]
    cands.sort(key=lambda c: (-(c.get("skill_lift") or 0), -c.get("relevance", 0), -c["retrieval"]))
    return cands[:k]


def fragment(skill: dict, max_chars: int = MAX_FRAGMENT) -> str:
    try:
        b = body(skill["path"])
    except OSError:
        return ""
    return b if len(b) <= max_chars else b[:max_chars].rsplit("\n", 1)[0] + f"\n[... full skill at {skill['path']}]"


def skill_lift(conn, skill_id: str, bucket: str, min_samples: int = 3) -> float | None:
    """Accepted rate with the skill minus without it, same bucket, verified runs only."""
    rows = conn.execute(
        """SELECT EXISTS(SELECT 1 FROM json_each(r.metadata, '$.skills') j WHERE j.value=?) AS used, r.accepted
           FROM runs r JOIN tasks t ON t.task_id=r.task_id
           WHERE t.bucket=? AND r.verified=1 AND r.accepted IS NOT NULL""", (skill_id, bucket)).fetchall()
    w = [r["accepted"] for r in rows if r["used"]]
    wo = [r["accepted"] for r in rows if not r["used"]]
    if len(w) < min_samples or len(wo) < min_samples:
        return None
    lift = sum(w) / len(w) - sum(wo) / len(wo)
    conn.execute("UPDATE skills SET skill_lift=? WHERE skill_id=?", (round(lift, 4), skill_id))
    conn.commit()
    return lift


def discover_tools(conn) -> int:
    """MCP servers configured for the runtimes. Recorded, never injected wholesale."""
    t, found = db.now(), []
    try:
        for name, cfg in (json.loads((HOME / ".claude.json").read_text()).get("mcpServers") or {}).items():
            found.append(("claude", name, cfg))
    except (OSError, ValueError):
        pass
    try:
        for name, cfg in (tomllib.loads((HOME / ".codex/config.toml").read_text()).get("mcp_servers") or {}).items():
            found.append(("codex", name, {k: v for k, v in cfg.items() if k != "env"}))  # never copy env (secrets)
    except (OSError, ValueError):
        pass
    for source, name, cfg in found:
        cfg = {k: v for k, v in cfg.items() if k not in ("env", "headers")}
        conn.execute("""INSERT INTO tools(tool_id, kind, name, source, manifest, last_seen, created_at)
                        VALUES (?,?,?,?,?,?,?) ON CONFLICT(tool_id) DO UPDATE SET manifest=excluded.manifest,
                        last_seen=excluded.last_seen, healthy=1""",
                     (f"mcp:{source}:{name}", "mcp", name, source, db.dumps(cfg), t, t))
    conn.commit()
    return len(found)
