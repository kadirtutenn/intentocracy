import pytest

from intentocracy import context, db, intent, memory, skills
from intentocracy.ollaya import OllayaClient
from tests.helpers import agent, git_repo, verified_run

SKILL = """---
name: {name}
description: >
  {desc}
  second line of the description.
version: 1.0
---
# {name}
{body}
"""


def make_skill(root, name, desc, body="Do the thing carefully.\n" * 5):
    d = root / name
    d.mkdir(parents=True, exist_ok=True)
    (d / "SKILL.md").write_text(SKILL.format(name=name, desc=desc, body=body))
    return d / "SKILL.md"


def test_frontmatter_folded_and_plain():
    fm = skills.frontmatter(SKILL.format(name="x", desc="first", body="b"))
    assert fm["name"] == "x" and fm["description"] == "first second line of the description." and fm["version"] == "1.0"


def test_skill_index_digest_dedupe(conn, tmp_path):
    root = tmp_path / "skills"
    make_skill(root, "pytest-helper", "write and debug pytest suites")
    make_skill(root, "sql-tuning", "tune sqlite indexes")
    assert skills.discover_skills(conn, {"t": root}) == {"found": 2, "new": 2, "changed": 0, "gone": 0}
    assert skills.discover_skills(conn, {"t": root})["new"] == 0
    f = make_skill(root, "sql-tuning", "tune sqlite indexes and queries")
    assert skills.discover_skills(conn, {"t": root})["changed"] == 1
    live = conn.execute("""SELECT count(*) FROM memory_documents WHERE entity_type='skill_manifest'
                           AND superseded_by IS NULL""").fetchone()[0]
    assert live == 2  # the old manifest text is superseded, not duplicated
    f.unlink()
    assert skills.discover_skills(conn, {"t": root})["gone"] == 1
    retired = conn.execute("SELECT count(*) FROM memory_documents WHERE superseded_by='retired'").fetchone()[0]
    assert retired == 1 and memory.search(conn, "tune sqlite indexes queries", entity_types=["skill_manifest"]) == []
    make_skill(root / ".trash", "old", "deleted skill")
    assert skills.discover_skills(conn, {"t": root})["found"] == 1


def fake_ollaya(pick: str):
    def t(url, body, timeout):
        crit = body["questions"]["skill"]["criteria"]
        key = next((k for k, v in crit.items() if v.startswith(pick)), "none")
        probs = {k: (0.7 if k == key else 0.3 / (len(crit) - 1)) for k in crit}
        return {"answers": {"skill": {"type": "choice", "choice": key, "confidence": 0.6, "probabilities": probs}}}
    return OllayaClient("http://x", "laya", transport=t)


def test_select_skills_ollaya_filters(conn, tmp_path):
    root = tmp_path / "skills"
    make_skill(root, "pytest-helper", "write and debug pytest test suites")
    make_skill(root, "pytest-coverage", "measure pytest coverage")
    skills.discover_skills(conn, {"t": root})
    chosen = skills.select_skills(conn, "debug the failing pytest suite", ollaya=fake_ollaya("pytest-helper"))
    assert [c["name"] for c in chosen] == ["pytest-helper"]
    assert skills.select_skills(conn, "debug the failing pytest suite", ollaya=fake_ollaya("zzz")) == []
    assert conn.execute("SELECT count(*) FROM ollaya_decisions WHERE contract='skill-router'").fetchone()[0] == 2


def test_skill_lift_computation(conn):
    agent(conn, "a:1")
    for passed, used in [(1, 1), (1, 1), (1, 1), (0, 0), (1, 0), (0, 0)]:
        rid = verified_run(conn, "a:1", "testing", bool(passed))
        if used:
            conn.execute("UPDATE runs SET metadata=json_set(metadata, '$.skills', json('[\"s1\"]')) WHERE run_id=?", (rid,))
    conn.execute("INSERT INTO skills(skill_id, name, source, path, digest, description, last_seen, created_at) "
                 "VALUES ('s1','s','t','p','d','x','t','t')")
    conn.commit()
    assert skills.skill_lift(conn, "s1", "testing") == pytest.approx(1 - 1 / 3)
    assert skills.skill_lift(conn, "s1", "research") is None


def test_context_respects_budget(conn, tmp_path):
    p = intent.resolve_project(conn, git_repo(tmp_path / "proj"))
    for i in range(20):
        memory.add_memory(conn, "lesson", str(i), f"routing lesson {i}: " + "detail " * 60)
    root = tmp_path / "skills"
    make_skill(root, "routing-guide", "routing lesson guide", body="step\n" * 2000)
    skills.discover_skills(conn, {"t": root})
    ctx = context.compile_context(conn, text="routing lesson", project=p, budget_tokens=400)
    assert ctx["tokens_estimate"] <= 400
    assert ctx["lessons"] and len(ctx["skill_fragments"]) <= 1
    assert "proj" in ctx["project_state"]


def test_tools_never_copy_env(conn, monkeypatch, tmp_path):
    (tmp_path / ".codex").mkdir()
    (tmp_path / ".codex/config.toml").write_text('[mcp_servers.db]\ncommand = "x"\n[mcp_servers.db.env]\nTOKEN = "secret"\n')
    monkeypatch.setattr(skills, "HOME", tmp_path)
    assert skills.discover_tools(conn) == 1
    assert "secret" not in conn.execute("SELECT manifest FROM tools").fetchone()[0]
