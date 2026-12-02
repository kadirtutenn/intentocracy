import json
import subprocess
from pathlib import Path

import pytest

from intentocracy import db, memory, orchestrator
from intentocracy.config import load_settings
from tests.helpers import agent, git_repo
from tests.test_spine import claude_runner

GROUPS = [{"car", "automobile", "vehicle"}, {"timeout", "latency", "slow"}, {"router", "routing", "dispatch"}]


class FakeEmbedder:
    model = "fake-embed"

    def __init__(self, down=False):
        self.down, self.calls = down, 0

    def embed(self, texts):
        self.calls += 1
        if self.down:
            raise memory.EmbeddingUnavailable("connection refused")
        out = []
        for t in texts:
            words = set(t.lower().replace(".", " ").split())
            out.append([1.0 if words & g else 0.0 for g in GROUPS] + [0.01])
        return out


def test_fts_query_sanitized(conn):
    memory.add_memory(conn, "lesson", "x", 'pool timeout: "OperationalError" (NEAR) in db.connect AND retries')
    for q in ['OperationalError: "pool" (NEAR) AND OR *', "db.connect()", "-- ; DROP"]:
        memory.search(conn, q)  # must not raise
    assert memory.search(conn, 'OperationalError "pool"')[0]["entity_type"] == "lesson"
    assert memory.fts_query("!!! ??") is None


def test_rrf_merge():
    s = memory.rrf(["a", "b", "c"], ["c", "a"])
    assert max(s, key=s.get) == "a" and s["c"] > s["b"]


def test_dedupe_by_hash(conn):
    m1, c1 = memory.add_memory(conn, "lesson", "x", "Profile checkout before resizing the pool.")
    m2, c2 = memory.add_memory(conn, "lesson", "y", "profile  checkout before resizing the POOL.")
    assert m1 == m2 and c1 and not c2


def test_rejects_non_embeddable_types(conn):
    with pytest.raises(ValueError):
        memory.add_memory(conn, "raw_event_log", "x", "everything")


def test_semantic_hit_without_lexical_overlap(conn):
    e = FakeEmbedder()
    memory.add_memory(conn, "lesson", "x", "Car repair needs the torque table.", embedder=e)
    hits = memory.search(conn, "automobile", embedder=e)
    assert hits and hits[0]["sources"] == ["vector"] and not hits.degraded


def test_vector_down_fts_only(conn):
    memory.add_memory(conn, "lesson", "x", "router dispatch uses Beta priors", embedder=FakeEmbedder(down=True))
    hits = memory.search(conn, "router priors", embedder=FakeEmbedder(down=True))
    assert hits[0]["sources"] == ["fts"] and "unavailable" in hits.degraded[0]
    assert "no embedding provider" in memory.search(conn, "router").degraded[0]


def test_reindex_rebuilds(conn):
    for i in range(3):
        memory.add_memory(conn, "lesson", str(i), f"lesson number {i} about latency")
    e = FakeEmbedder()
    assert memory.reindex(conn, e) == 3 and memory.reindex(conn, e) == 0
    conn.execute("DELETE FROM memory_embeddings")
    assert memory.reindex(conn, e) == 3
    assert memory.search(conn, "slow", embedder=e)[0]["sources"] == ["vector"]


def test_budget_limits_context(conn):
    for i in range(10):
        memory.add_memory(conn, "lesson", str(i), f"router lesson {i} " + "x" * 300)
    hits = memory.search(conn, "router lesson", k=10, max_chars=700)
    assert 1 <= len(hits) <= 2


def test_artifact_content_addressed(conn, settings):
    a = memory.store_artifact(conn, settings.home, "big output")
    b = memory.store_artifact(conn, settings.home, "big output")
    assert a == b and Path(conn.execute("SELECT path FROM artifacts WHERE artifact_id=?", (a,)).fetchone()[0]).read_text() == "big output"


@pytest.fixture
def proj(tmp_path):
    return git_repo(tmp_path / "proj")


def test_unverified_not_promoted(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    out = orchestrator.run_intent(conn, settings, "summarize app.py", proj, run=claude_runner())  # self-report only
    assert out.accepted and conn.execute("SELECT count(*) FROM memory_documents").fetchone()[0] == 0


def test_proof2_lesson_reaches_later_related_mandate(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    e = FakeEmbedder()
    a = orchestrator.run_intent(conn, settings, "explain the routing in app.py", proj, run=claude_runner(),
                                verify_cmds=["test -f app.py"], embedder=e)
    assert a.state == "ARCHIVED"
    assert conn.execute("SELECT entity_type FROM memory_documents").fetchone()[0] == "task_signature"
    b = orchestrator.run_intent(conn, settings, "describe how dispatch works in app.py", proj, run=claude_runner(),
                                verify_cmds=["true"], embedder=e)
    body = db.loads(conn.execute("SELECT m.body FROM mandates m JOIN tasks t ON t.task_id=m.task_id WHERE t.mission_id=?",
                                 (b.mission_id,)).fetchone()[0])
    assert any("explain the routing in app.py" in i["text"] for i in body["inputs"])


def test_failure_summary_remembered(conn, settings, proj):
    agent(conn, "claude:default@haiku")
    out = orchestrator.run_intent(conn, settings, "add a greeting function to app.py", proj, allow_write=True,
                                  run=claude_runner(writes={"app.py": "pass\n"}), verify_cmds=["grep -q nonexistent app.py"])
    assert out.failure_type == "MODEL"
    txt = conn.execute("SELECT text FROM memory_documents WHERE entity_type='failure_summary'").fetchone()[0]
    assert "grep -q nonexistent" in txt


@pytest.mark.live
def test_ollama_embedder_real():
    s = load_settings()
    e = memory.OllamaEmbedder(s.embed_url, s.embed_model)
    v = e.embed(["routing decision", "agent selection"])
    assert len(v) == 2 and len(v[0]) >= 256
