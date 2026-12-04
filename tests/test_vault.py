from intentocracy import context, db, skills, vault

SKILL = "---\nname: vault-skill\ndescription: Tune sqlite wal checkpoints for write heavy workloads\n---\nUse PRAGMA wal_autocheckpoint.\n"


def make_vault(tmp_path):
    v = tmp_path / "vault"
    (v / "Skills/vault-skill").mkdir(parents=True)
    (v / "Skills/vault-skill/SKILL.md").write_text(SKILL)
    for rel, text in {"Knowledge/Technical/sqlite.md": "# SQLite WAL\nWAL checkpoint starvation happens with long readers. " + "x " * 2000,
                      "Lessons/Technical/Software-Engineering/idx.md": "# Index lesson\nCheck the query plan before adding an index.",
                      "Knowledge/Personal/diary.md": "# Diary\nsqlite WAL private feelings",
                      "Lessons/Personal/secret.md": "# Secret\nsqlite WAL secret",
                      "Inbox/raw.md": "# Raw\nsqlite WAL inbox", "daily/2026-10-26.md": "sqlite WAL daily",
                      "Knowledge/Technical/hidden.md": "---\nprivate: true\n---\n# Hid\nsqlite WAL hidden",
                      "Projects/app/lessons.md": "# App lessons\nsqlite WAL busy_timeout must be set per connection."}.items():
        (v / rel).parent.mkdir(parents=True, exist_ok=True)
        (v / rel).write_text(text)
    return v


def test_vault_skills_are_indexed_as_caroline_and_private_folders_never_are(conn, tmp_path, monkeypatch):
    v = make_vault(tmp_path)
    monkeypatch.setenv("INTENTOCRACY_VAULT", str(v))
    before = {p: p.read_bytes() for p in v.rglob("*.md")}
    skills.discover_skills(conn)
    assert conn.execute("SELECT source FROM skills WHERE name='vault-skill'").fetchone()[0] == "caroline"
    ids = {r[0] for r in conn.execute("SELECT entity_id FROM memory_documents WHERE entity_type='vault_note'")}
    assert ids == {"Knowledge/Technical/sqlite.md", "Lessons/Technical/Software-Engineering/idx.md", "Projects/app/lessons.md"}
    assert {p: p.read_bytes() for p in v.rglob("*.md")} == before      # read-only: not one byte written


def test_notes_are_lazy_bounded_and_counted_in_the_compiled_context(conn, tmp_path, monkeypatch):
    monkeypatch.setenv("INTENTOCRACY_VAULT", str(make_vault(tmp_path)))
    skills.discover_skills(conn)
    assert vault.notes_for(conn, "sqlite WAL checkpoint starvation") == []   # opt-in: off until the Sovereign turns it on
    db.set_config(conn, "vault.notes", True, "test")
    notes = vault.notes_for(conn, "sqlite WAL checkpoint starvation")
    assert notes and all(len(n["text"]) <= skills.MAX_FRAGMENT for n in notes) and notes[0]["name"].startswith("vault:")
    ctx = context.compile_context(conn, text="sqlite WAL checkpoint starvation", project={"path": str(tmp_path), "name": "p", "project_id": "p"})
    assert ctx["notes"] and ctx["tokens_estimate"] >= sum(len(n["text"]) for n in ctx["notes"]) // 4


def test_no_vault_is_a_no_op(conn):
    assert vault.root() is None and vault.skill_roots() == {} and vault.notes_for(conn, "anything") == []
