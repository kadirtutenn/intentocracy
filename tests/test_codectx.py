import os
from pathlib import Path

from intentocracy import window, codectx as cx, plane
from tests.helpers import ScriptedOllaya, noul_ans

PY = '''import os


def alpha(x):
    """unrelated helper"""
    return x + 1


def retry_policy(history):
    """decide how many times to retry a failed attempt"""
    limit = 3
    for h in history:
        if h.failed:
            limit -= 1
    return limit


class Router:
    def route(self, task):
        return "agent"

    def escalate(self, failure):
        return failure.attempts + 1
'''


def repo(tmp_path, files):
    root = tmp_path / "repo"
    for rel, body in files.items():
        f = root / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(body)
    return root


def test_keywords_split_identifiers_drop_stopwords_keep_paths():
    k = cx.keywords("where is the retryPolicy for failed_attempts decided in src/router.py")
    assert {"retrypolicy", "retry", "policy", "failed_attempts", "failed", "attempts", "src/router.py"} <= set(k)
    assert "where" not in k and "the" not in k
    assert "yeniden" in cx.keywords("yeniden deneme politikası nerede") and "nerede" not in cx.keywords("yeniden deneme politikası nerede")


def test_stemming_bridges_prose_and_identifiers():
    assert cx.stem("scrubbed") == "scrubb" or cx.stem("redacted") == "redact"
    assert cx.stem("normalized") == "normal" or cx.stem("normalized").startswith("normal")
    assert cx.stem("cat") == "cat"


def test_python_passages_follow_the_ast(tmp_path):
    ps = cx.passages_of("a.py", PY)
    by = {p.symbol: (p.start, p.end) for p in ps}
    assert by["alpha"] == (4, 6) and by["retry_policy"] == (9, 15) and by["route"][0] == 19 and by["Router"][0] == 18


def test_other_languages_split_on_definition_lines():
    js = "const a = 1;\nfunction first() {\n  return 1;\n}\nasync function second() {\n  return 2;\n}\n"
    ps = [p for p in cx.passages_of("x.js", js) if p.symbol]
    assert [(p.start, p.end) for p in ps] == [(2, 4), (5, 7)]


def test_huge_units_become_addressable_windows():
    body = "def big():\n" + "\n".join(f"    x{i} = {i}" for i in range(300))
    ps = cx.passages_of("big.py", body)
    assert len(ps) > 3 and all(p.end - p.start < 2 * cx.WINDOW_LINES for p in ps)


def test_exact_ranges_and_numbered_lines(conn, tmp_path):
    root = repo(tmp_path, {"app/policy.py": PY, "app/other.py": "def nothing():\n    pass\n"})
    r = cx.resolve(conn, None, root, "how many times do we retry a failed attempt")
    top = r["ranges"][0]
    assert top.path == "app/policy.py" and top.start <= 9 and top.end >= 15
    assert f"[{top.ref()}]" in r["text"] and "10:     \"\"\"decide how many times" in r["text"]
    assert r["stats"]["reduction"] is not None and r["stats"]["stage"] == "lexical" and r["stats"]["decision_calls"] == 0


def test_credential_files_are_withheld_by_name_and_by_content(conn, tmp_path):
    root = repo(tmp_path, {"app.py": "def retry_policy():\n    return 3\n", ".env": "RETRY_POLICY=1\n", "keys/id_rsa": "retry policy",
                           "notes.py": "# retry policy\nTOKEN = 'ghp_" + "a" * 36 + "'\n", "creds.json": '{"private_key": "x", "retry": 1}'})
    files, withheld = cx.discover(root)
    assert "app.py" in files and ".env" not in files and "keys/id_rsa" not in files and withheld["credential file name"] >= 2
    r = cx.resolve(conn, None, root, "retry policy")
    assert all(p.path == "app.py" for p in r["ranges"]) and "ghp_" not in r["text"]


def test_symlinks_and_escapes_are_not_followed(conn, tmp_path):
    outside = tmp_path / "outside.py"
    outside.write_text("def retry_policy():\n    return 'secret outside'\n")
    root = repo(tmp_path, {"a.py": "x = 1\n"})
    os.symlink(outside, root / "link.py")
    files, withheld = cx.discover(root)
    assert "link.py" not in files and withheld.get("symlink or not a regular file") == 1


def test_vendored_and_generated_paths_are_skipped(tmp_path):
    root = repo(tmp_path, {"node_modules/m/i.js": "function retry(){}", "uv.lock": "x", "src/a.py": "x=1\n", "dist/b.js": "function retry(){}"})
    files, _ = cx.discover(root)
    assert files == ["src/a.py"]


def test_merge_joins_adjacent_ranges_and_keeps_best_score():
    a, b, c = cx.Passage("f", 1, 10, "a", 1.0), cx.Passage("f", 11, 20, "b", 3.0, "ollaya"), cx.Passage("f", 50, 60, "c", 2.0)
    m = cx.merge([c, b, a])
    assert [(p.start, p.end, p.score, p.source) for p in m] == [(1, 20, 3.0, "ollaya"), (50, 60, 2.0, "lexical")]


def many(n):
    """n functions that all mention the topic equally: a genuinely ambiguous lexical result."""
    return "\n\n".join(f"def handler_{i}(x):\n    # retry failed attempt {i}\n    return x\n" for i in range(n))


def test_clear_lexical_winner_costs_no_decision_calls(conn, tmp_path):
    root = repo(tmp_path, {"a.py": PY})
    c = ScriptedOllaya(lambda s, q: {"needed": noul_ans(0.9)})
    r = cx.resolve(conn, plane.DecisionPlane(conn, c), root, "retry failed attempt policy")
    assert not c.calls and r["stats"]["stage"] == "lexical"


def test_ambiguous_results_are_reranked_by_passage_relevance(conn, tmp_path):
    root = repo(tmp_path, {"h.py": many(30)})
    wanted = "handler_17"
    c = ScriptedOllaya(lambda s, q: {"needed": noul_ans(0.95 if wanted in s["passage"] or "attempt 17" in s["passage"] else 0.05)})
    r = cx.resolve(conn, plane.DecisionPlane(conn, c), root, "retry failed attempt")
    assert r["stats"]["stage"] == "ollaya" and 0 < len(c.calls) <= cx.RERANK_CANDIDATES
    assert len(r["ranges"]) == 1 and "attempt 17" in r["text"] and r["ranges"][0].source == "ollaya" and r["ranges"][0].p_needed >= 0.9
    assert all(plane.est_tokens(s) <= window.FALLBACK for s, _ in c.calls)


def test_plane_down_or_off_falls_back_to_lexical_order(conn, tmp_path):
    root = repo(tmp_path, {"h.py": many(30)})
    r = cx.resolve(conn, None, root, "retry failed attempt")
    assert r["ranges"] and r["stats"]["stage"] == "lexical"
    plane.set_mode(conn, "code_context", "off", "rollback")
    c = ScriptedOllaya(lambda s, q: {"needed": noul_ans(0.9)})
    assert cx.resolve(conn, plane.DecisionPlane(conn, c), root, "retry failed attempt")["stats"]["stage"] == "lexical" and not c.calls


def test_context_budget_and_no_hits(conn, tmp_path):
    root = repo(tmp_path, {"a.py": PY, "b.py": many(40)})
    r = cx.resolve(conn, None, root, "retry failed attempt", max_chars=500)
    assert len(r["text"]) <= 500 + 80
    none = cx.resolve(conn, None, root, "zebra giraffe quokka")
    assert none["ranges"] == [] and none["text"] == ""
