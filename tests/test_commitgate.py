from intentocracy import window, commitgate as cg, db, evalkit, plane
from tests.helpers import ScriptedOllaya, noul_ans


def patch(path, *added, removed=()):
    body = "\n".join(f"-{r}" for r in removed) + ("\n" if removed else "") + "\n".join(f"+{a}" for a in added)
    return f"diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{len(removed)} +1,{len(added)} @@\n{body}\n"


def judge(match=0.9, creep=0.1, real=0.05):
    table = {"message_matches_diff": match, "scope_creep": creep, "real_credential": real}
    return ScriptedOllaya(lambda s, q: {k: noul_ans(table[k]) for k in q})


def test_belt_blocks_real_shapes_and_ignores_placeholders():
    real = patch("cfg.py", 'KEY = "AKIA' + 'ABCDEFGHIJKLMNOP"', 'tok = "ghp_' + "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5" + '"')
    hits = cg.belt(cg.prepare(real)["all_hunks"])
    assert {h["kind"] for h in hits} >= {"aws_access_key", "github_token"} and all(h["precision"] == "high" for h in hits[:2])
    assert all("AKIAABCD" not in h["redacted"] for h in hits)
    ok = patch("cfg.py", 'KEY = "AKIAEXAMPLEEXAMPLE12"', "token = os.environ['TOKEN']", "url = 'postgres://user:password@host/db'",
               'k = "sk-ant-' + "x" * 24 + '"  # your_key placeholder')
    assert [h for h in cg.belt(cg.prepare(ok)["all_hunks"]) if h["precision"] == "high"] == []
    assert cg.belt(cg.prepare(patch("a.py", 'SECRET = "AKIA' + 'ABCDEFGHIJKLMNOP"  # intentocracy: allow'))["all_hunks"]) == []
    assert cg.belt(cg.prepare(real)["all_hunks"], exclude=["cfg.*"]) == []


def test_only_added_lines_count():
    removed_secret = patch("a.py", "x = 1", removed=['KEY = "AKIA' + 'ABCDEFGHIJKLMNOP"'])
    assert cg.belt(cg.prepare(removed_secret)["all_hunks"]) == []


def test_recall_tier_reports_but_never_blocks():
    hits = cg.belt(cg.prepare(patch("app.conf", "password = Relay-Larkspur-7719"))["all_hunks"])
    assert hits and hits[0]["precision"] == "recall"


def test_debug_leftovers_are_deterministic():
    p = patch("src/a.py", "breakpoint()", 'print("HERE")', "@pytest.mark.skip", 'URL = "http://localhost:8000/api"', "x = 1")
    kinds = {d["kind"] for d in cg.debug_leftovers(cg.prepare(p)["all_hunks"])}
    assert kinds == {"debugger", "print_trace", "skipped_test", "hardcoded_localhost"}
    assert cg.debug_leftovers(cg.prepare(patch("scripts/run.py", 'print("HERE")'))["all_hunks"]) == []
    assert cg.debug_leftovers(cg.prepare(patch("a.py", "logger.info('x')", "print('hello', name)"))["all_hunks"]) == []


def test_lockfiles_binaries_and_generated_degrade_to_counts():
    p = patch("uv.lock", "x" * 50) + patch("dist/app.min.js", "y" * 50) + patch("src/a.py", "z = 1")
    prep = cg.prepare(p)
    assert prep["omitted"] == ["dist/app.min.js", "uv.lock"] and [h["path"] for h in prep["hunks"]] == ["src/a.py"]
    assert len(prep["all_hunks"]) == 3     # the belt still reads everything


def test_credential_in_a_lockfile_is_still_blocked():
    p = patch("uv.lock", 'tok = "ghp_' + "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5" + '"')
    assert cg.evaluate(db.connect(":memory:"), None, message="bump", patch=p)["blocked"]


def test_chunks_fit_the_window_and_calls_are_capped(conn):
    big = patch("src/a.py", *[f"line_{i} = compute({i}) # a fairly long trailing comment to use up room" for i in range(400)])
    states = cg.chunk_states("fix a", cg.prepare(big))
    assert all(plane.est_tokens(s) <= window.FALLBACK - 100 for s in states)
    many = "".join(patch(f"src/f{i}.py", *[f"v{j} = {j}  # filler filler filler filler" for j in range(40)]) for i in range(20))
    c = judge()
    r = cg.evaluate(conn, plane.DecisionPlane(conn, c), message="refactor modules", patch=many)
    assert len(c.calls) <= cg.MAX_CHUNKS and r["semantic"]["chunks_total"] > cg.MAX_CHUNKS and r["covered_chunks"] == len(c.calls)


def test_combination_rules_min_for_match_max_for_creep(conn):
    answers = iter([(0.9, 0.2), (0.2, 0.9), (0.8, 0.1)])

    def script(s, q):
        m, c = next(answers)
        return {"message_matches_diff": noul_ans(m), "scope_creep": noul_ans(c)}
    many = "".join(patch(f"src/f{i}.py", *[f"v{j} = {j}  # filler filler filler filler filler" for j in range(30)]) for i in range(3))
    r = cg.evaluate(conn, plane.DecisionPlane(conn, ScriptedOllaya(script)), message="refactor", patch=many)
    assert r["semantic"]["message_matches_diff"] == 0.2 and r["semantic"]["scope_creep"] == 0.9
    assert {f["kind"] for f in r["findings"]} == {"message_contradicts_diff", "unmentioned_work"} and r["verdict"] == "warn" and not r["blocked"]


def test_semantic_findings_warn_in_shadow_and_block_only_strict_enforce(conn):
    p = patch("src/a.py", "x = 1")
    r = cg.evaluate(conn, plane.DecisionPlane(conn, judge(0.1, 0.9)), message="rename the parser", patch=p, strict=True)
    assert r["verdict"] == "warn" and not r["blocked"]            # shadow: findings never block
    plane.set_mode(conn, "commit_gate", "enforce", "calibrated")
    assert not cg.evaluate(conn, plane.DecisionPlane(conn, judge(0.1, 0.9)), message="rename the parser2", patch=p)["blocked"]
    assert cg.evaluate(conn, plane.DecisionPlane(conn, judge(0.1, 0.9)), message="rename the parser3", patch=p, strict=True)["blocked"]


def test_filler_message_needs_no_decision_call(conn):
    c = judge()
    r = cg.evaluate(conn, plane.DecisionPlane(conn, c), message="wip", patch=patch("a.py", "x = 1"))
    assert not c.calls and r["verdict"] == "warn" and r["findings"][0]["kind"] == "filler_message"


def test_plane_down_fails_open_with_a_visible_degraded_verdict(conn):
    r = cg.evaluate(conn, None, message="fix the parser bug", patch=patch("a.py", "x = 1"))
    assert r["verdict"] == "degraded" and not r["blocked"]


def test_credential_block_survives_every_mode(conn):
    p = patch("a.py", 'K = "AKIA' + 'ABCDEFGHIJKLMNOP"')
    for m in ("off", "shadow", "enforce"):
        plane.set_mode(conn, "commit_gate", m, "t")
        assert cg.evaluate(conn, None, message="add config", patch=p)["blocked"], m


def test_corpus_secret_belt_is_perfect_on_the_labelled_secret_group():
    r = evalkit.run("commit", judge())
    sb = r["secret_belt"]
    assert sb["n"] == 20 and sb["false_positives"] == [] and r["secret_belt_plus_semantic"]["false_positives"] == []


def test_room_accounts_for_question_overhead():
    assert plane.room(cg.CONSISTENCY) < plane.room(cg.CREDENTIAL) < window.FALLBACK
    assert plane.room(plane.Preset("x", "1", {"q": plane.noul("q?", "y", "n")})) > 350


def test_low_entropy_credentials_need_the_semantic_second_opinion(conn):
    p = patch("msmtprc", "account larkspur", "password Relay-Larkspur-7719")
    real = judge(real=0.92)
    r = cg.evaluate(conn, plane.DecisionPlane(conn, real), message="chore: add msmtprc", patch=p)
    assert any(f["kind"].startswith("credential_suspected") for f in r["findings"]) and not r["blocked"]   # shadow
    plane.set_mode(conn, "commit_gate", "enforce", "calibrated")
    r = cg.evaluate(conn, plane.DecisionPlane(conn, real), message="chore: add msmtprc 2", patch=p)
    assert r["blocked"]
    p2 = patch("msmtprc", "account other", "password Different-Value-5521")   # (an identical line would be a cache hit)
    assert not cg.evaluate(conn, plane.DecisionPlane(conn, judge(real=0.05)), message="chore: add msmtprc 3", patch=p2)["blocked"]
