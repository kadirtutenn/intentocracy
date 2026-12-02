"""Eval identity (duplicates / families / variants) and per-case result caching, separate from the runtime decision cache."""
import pytest

from intentocracy import db, evalkit
from tests.helpers import ScriptedOllaya, choice_ans

CASES = [{"id": "a", "task": "t-a", "expect": "x"}, {"id": "b", "task": "t-b", "expect": "x"}, {"id": "c", "task": "t-c", "expect": "y"}]


def fake_cache(monkeypatch, suite="completion", client=None, cases=CASES, store=None, fresh=False):
    client = client or ScriptedOllaya()
    return evalkit.EvalCache(suite, client, cases, store, fresh)


def run_all(ec, calls, correct=lambda c: True):
    for c, ident in ec.items:
        ec.get(ident, lambda c=c: calls.append(c["id"]) or {"ok": correct(c), "pred": c["expect"] if correct(c) else "?", "expect": c["expect"]})


# --- identity ------------------------------------------------------------------------------------------------------
def test_identity_is_stable_content_addressed_and_explicit_about_relations():
    cases = [{"id": "base", "task": "fix the flaky test", "expect": "py"},
             {"id": "tr", "task": "testi düzelt", "expect": "py", "variant_of": "base"},
             {"id": "tr2", "task": "flaky testi onar", "expect": "py", "variant_of": "tr"},      # chain -> same family
             {"task": "write a regex", "expect": "re"},                                          # no id -> derived from content
             {"task": "write a regex", "expect": "re", "note": "copy"},                          # exact duplicate (note is meta)
             {"id": "lab", "task": "other", "expect": "o", "family_id": "F"},
             {"id": "lab2", "task": "other, rephrased", "expect": "o", "family_id": "F"}]
    ids = evalkit.identify(cases)
    assert [i["family"] for i in ids][:3] == ["base"] * 3
    assert ids[3]["case_id"] == ids[4]["case_id"] and ids[3]["case_id"].startswith("c-") and ids[4]["duplicate_of"] == ids[3]["case_id"]
    assert ids[5]["family"] == ids[6]["family"] == "F"
    assert evalkit.identify(list(reversed(cases)))[-1]["case_id"] == "base"                    # ids survive reordering
    with pytest.raises(ValueError):
        evalkit.identify([{"id": "x", "task": "1"}, {"id": "x", "task": "2"}])
    with pytest.raises(ValueError):
        evalkit.identify([{"id": "x", "task": "1", "variant_of": "nope"}])
    with pytest.raises(ValueError):
        evalkit.identify([{"id": "x", "task": "1", "family_id": "f", "variant_of": "x"}])


def row(ident, ok, pred="p", expect="e"):
    return {**{k: ident[k] for k in ("case_id", "chash", "family")}, "ok": ok, "pred": pred, "expect": expect}


def test_duplicates_and_variants_do_not_inflate_independent_accuracy():
    # one task answered right, copied 5 times and paraphrased 4 times; two other independent tasks answered wrong
    cases = ([{"id": "a", "task": "A", "expect": "e"}] + [{"id": f"a-dup{i}", "task": "A", "expect": "e"} for i in range(5)]
             + [{"id": f"a-v{i}", "task": f"A rephrased {i}", "expect": "e", "variant_of": "a"} for i in range(4)]
             + [{"id": "b", "task": "B", "expect": "e"}, {"id": "c", "task": "C", "expect": "e"}])
    ids = evalkit.identify(cases)
    r = evalkit.case_report([row(i, c["task"].startswith("A")) for c, i in zip(cases, ids)])
    assert r["raw"] == {"n": 12, "accuracy": round(10 / 12, 3)}                                  # looks great...
    assert r["exact_duplicates"] == 5 and r["variants"] == 4
    assert r["independent"] == {"families": 3, "accuracy": round(1 / 3, 3)}                      # ...is really 1 of 3 families


def test_variant_consistency_is_reported_separately():
    cases = [{"id": "a", "task": "A", "expect": "e"}, {"id": "a2", "task": "A2", "expect": "e", "variant_of": "a"},
             {"id": "b", "task": "B", "expect": "e"}, {"id": "b2", "task": "B2", "expect": "e", "variant_of": "b"}]
    ids = evalkit.identify(cases)
    preds = ["p", "p", "p", "q"]                      # family a agrees with itself, family b does not
    r = evalkit.case_report([row(i, True, pred) for i, pred in zip(ids, preds)])
    assert r["variant_consistency"] == {"families_with_variants": 2, "consistent": 0.5}
    assert r["raw"]["accuracy"] == r["independent"]["accuracy"] == 1.0


def test_real_skillrouter_corpus_has_unique_ids_and_declared_variants():
    cases = evalkit.load("skillrouter")
    ids = evalkit.identify(cases)
    assert len(cases) == 30 and len({i["case_id"] for i in ids}) == 30 and not any(i["duplicate_of"] for i in ids)
    fams = {i["family"] for i in ids}
    assert len(fams) == 25 and sum(1 for c in cases if c.get("variant_of")) == 5


# --- result cache --------------------------------------------------------------------------------------------------
def test_unchanged_cases_on_unchanged_implementation_are_not_recomputed(monkeypatch):
    store, calls = db.connect(":memory:"), []
    run_all(fake_cache(monkeypatch, store=store), calls)
    assert calls == ["a", "b", "c"]
    ec = fake_cache(monkeypatch, store=store)
    run_all(ec, calls)
    assert calls == ["a", "b", "c"] and (ec.hits, ec.misses) == (3, 0)
    assert store.execute("SELECT sum(hits) FROM eval_results").fetchone()[0] == 3
    changed = [CASES[0], CASES[1], {**CASES[2], "task": "t-c edited"}]                         # one case edited -> only it reruns
    ec = fake_cache(monkeypatch, store=store, cases=changed)
    run_all(ec, calls)
    assert calls == ["a", "b", "c", "c"] and (ec.hits, ec.misses) == (2, 1)


def test_force_fresh_recomputes_everything_and_replaces_the_stored_result(monkeypatch):
    store, calls = db.connect(":memory:"), []
    run_all(fake_cache(monkeypatch, store=store), calls)
    ec = fake_cache(monkeypatch, store=store, fresh=True)
    run_all(ec, calls)
    assert len(calls) == 6 and ec.stats()["eval_cache"]["fresh"] is True
    assert store.execute("SELECT count(*) FROM eval_results").fetchone()[0] == 3


def test_no_store_means_nothing_is_reused(monkeypatch):
    calls = []
    run_all(fake_cache(monkeypatch), calls)
    run_all(fake_cache(monkeypatch), calls)
    assert len(calls) == 6


@pytest.mark.parametrize("what", ["implementation", "suite_version", "model", "runtime", "preset"])
def test_implementation_suite_model_and_preset_changes_invalidate_results(monkeypatch, what):
    store, calls = db.connect(":memory:"), []
    c = ScriptedOllaya()
    run_all(fake_cache(monkeypatch, client=c, store=store), calls)
    if what == "implementation":
        monkeypatch.setattr(evalkit, "impl_digest", lambda suite: "edited-code")
    elif what == "suite_version":
        monkeypatch.setitem(evalkit.SUITE_VERSION, "completion", "2")
    elif what == "model":
        c.model = "laya:multilingual"
    elif what == "runtime":
        c.runtime = lambda: {"server": "0.7.2"}
    elif what == "preset":
        monkeypatch.setattr(evalkit, "preset_fp", lambda suite: "new-question-wording")
    ec = fake_cache(monkeypatch, client=c, store=store)
    run_all(ec, calls)
    assert len(calls) == 6 and ec.misses == 3, what


def test_impl_digest_follows_the_source_of_the_suite_modules(tmp_path, monkeypatch):
    base = evalkit.impl_digest("skillrouter")
    assert base == evalkit.impl_digest("skillrouter") and base != evalkit.impl_digest("completion")
    assert evalkit.preset_fp("completion") != evalkit.preset_fp("skillrouter")


def test_eval_cache_is_a_separate_store_from_the_runtime_decision_cache(monkeypatch):
    from intentocracy import plane
    store = db.connect(":memory:")
    c = ScriptedOllaya(lambda s, q: {"skill": choice_ans("none", {"none": 0.9})})
    pl = plane.DecisionPlane(store, c)
    pl.ask(plane.Preset("p", "1", {"skill": plane.choice("q", {"none": "none"})}), "s", subsystem="t")
    assert store.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 1
    assert store.execute("SELECT count(*) FROM eval_results").fetchone()[0] == 0
    run_all(fake_cache(monkeypatch, store=store), [])
    assert store.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 1          # unchanged by eval runs
    assert store.execute("SELECT count(*) FROM eval_results").fetchone()[0] == 3


def test_real_suite_reuses_results_end_to_end(tmp_path):
    from tests.test_evalkit import oracle_for_completion
    store = db.connect(tmp_path / "ev.db")
    c = oracle_for_completion()
    first = evalkit.run("completion", c, store=store)
    second = evalkit.run("completion", oracle_for_completion(), store=store)
    assert first["eval_cache"]["computed"] == first["cases"]["raw"]["n"] and first["eval_cache"]["hits"] == 0
    assert second["eval_cache"]["computed"] == 0 and second["eval_cache"]["hits"] == first["cases"]["raw"]["n"]
    assert second["decision_calls"] == 0 and second["verdict_exact"] == first["verdict_exact"]
    third = evalkit.run("completion", oracle_for_completion(), store=store, fresh=True)
    assert third["eval_cache"]["computed"] == first["cases"]["raw"]["n"] and third["decision_calls"] == first["decision_calls"]


def test_judges_that_answer_differently_never_share_cached_results(monkeypatch):
    store, calls = db.connect(":memory:"), []
    yes = ScriptedOllaya(lambda s, q: {"skill": choice_ans("a")})
    no = ScriptedOllaya(lambda s, q: {"skill": choice_ans("none")})
    run_all(fake_cache(monkeypatch, client=yes, store=store), calls)
    ec = fake_cache(monkeypatch, client=no, store=store)
    run_all(ec, calls)
    assert ec.misses == 3
