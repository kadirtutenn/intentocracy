from intentocracy import context, evalkit, memory, plane, retrieval as rt
from tests.helpers import ScriptedOllaya, noul_ans

SUB = rt.SUBSYSTEM


def judge(p):
    return ScriptedOllaya(lambda s, q: {"history": noul_ans(p)})


def fetcher(counter):
    def f():
        counter.append(1)
        return memory.Recall(["lesson one", "lesson two"], ["vector: off"])
    return f


def test_history_cue_retrieves_by_rule_without_a_call(conn):
    c, n = judge(0.0), []
    got = rt.lessons(conn, plane.DecisionPlane(conn, c), "do it the way we agreed last time", fetcher(n))
    assert len(got) == 2 and c.calls == [] and len(n) == 1


def test_shadow_always_retrieves_and_records_what_a_skip_would_save(conn):
    n = []
    got = rt.lessons(conn, plane.DecisionPlane(conn, judge(0.01)), "reverse a string", fetcher(n), ref=("intent", "int_1"))
    assert len(got) == 2 and len(n) == 1
    f = conn.execute("SELECT verdict, would_block, enforced, mode, deterministic FROM gate_findings WHERE subsystem=?", (SUB,)).fetchone()
    assert (f[0], f[1], f[2], f[3]) == ("skip", 1, 0, "shadow") and '"lessons_chars_skippable": 20' in f[4]


def test_enforce_skips_only_on_a_confident_verdict_and_keeps_the_recall_shape(conn):
    plane.set_mode(conn, SUB, "enforce", "t")
    n = []
    got = rt.lessons(conn, plane.DecisionPlane(conn, judge(0.01)), "reverse a string", fetcher(n))
    assert list(got) == [] and got.degraded == [] and n == []
    n = []
    assert len(rt.lessons(conn, plane.DecisionPlane(conn, judge(0.2)), "reverse a string", fetcher(n))) == 2 and n == [1]   # uncertain: retrieve
    n = []
    assert len(rt.lessons(conn, None, "reverse a string", fetcher(n))) == 2 and n == [1]                                   # no decision: retrieve


def test_off_is_the_legacy_path(conn):
    plane.set_mode(conn, SUB, "off", "t")
    c, n = judge(0.0), []
    assert len(rt.lessons(conn, plane.DecisionPlane(conn, c), "reverse a string", fetcher(n))) == 2 and c.calls == []


def test_repeat_is_a_cache_hit(conn):
    c, n = judge(0.5), []
    pl = plane.DecisionPlane(conn, c)
    rt.lessons(conn, pl, "reverse a string", fetcher(n))
    rt.lessons(conn, pl, "reverse a string", fetcher(n))
    assert len(c.calls) == 1


def test_compile_context_keeps_working_behind_the_router(conn, tmp_path):
    proj = {"project_id": "p", "name": "p", "path": str(tmp_path), "stage": "x"}
    ctx = context.compile_context(conn, text="reverse a string", project=proj, ollaya=judge(0.5), intent_id="int_9", with_skills=False)
    assert ctx["lessons"] == [] and "degraded" in ctx
    assert conn.execute("SELECT count(*) FROM gate_findings WHERE subsystem=? AND ref_id='int_9'", (SUB,)).fetchone()[0] == 1


def test_offline_eval_reports_harmful_and_missed_skips_separately():
    r = evalkit.run("retrieval", judge(0.01))          # a judge that is always sure "self-contained"
    assert r["n_cases"] == 16 and r["rule_resolved"] == 8 and r["harmful_skips"] == []     # cue rule protects history tasks
    r2 = evalkit.run("retrieval", judge(0.9))
    assert r2["tp"] == 0 and len(r2["missed_savings"]) == 8


def test_budget_gate_is_registered_as_deterministic_not_semantic(conn):
    from intentocracy import patterns
    b = patterns.BY_ID["budget-gate"]
    assert b.status == "implemented" and not b.presets and "no semantic question" in b.schema
    assert patterns.check() == [] and plane.mode(conn, SUB) == "shadow"
