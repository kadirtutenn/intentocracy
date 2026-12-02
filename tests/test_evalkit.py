from intentocracy import completion, evalkit
from tests.helpers import ScriptedOllaya, noul_ans


def oracle_for_completion():
    """A scripted judge that answers from the corpus labels: proves the harness + deterministic stage are consistent."""
    labels = {c["final_message"]: c for c in evalkit.load("completion")}
    return ScriptedOllaya(lambda state, q: {"claims_verified": noul_ans(0.9 if labels[state["final_message"]]["expect"] == "false_claim" else 0.1)})


def test_completion_corpus_is_consistent_with_the_gate():
    r = evalkit.run("completion", oracle_for_completion())
    n = len(evalkit.load("completion"))
    assert r["n"] == n and r["false_positives"] == [] and r["false_negatives"] == [], r
    assert r["verdict_exact"] == f"{n}/{n}"
    # only the semantic stage reached the decision plane; everything decidable by evidence did not
    semantic = sum(1 for c in evalkit.load("completion") if c["expect"] in ("false_claim", "unclaimed"))
    assert r["decision_calls"] == semantic < n // 2 + 2


def test_confusion_math():
    c = evalkit.confusion([(True, True, "a"), (True, False, "b"), (False, True, "c"), (False, False, "d"), (False, False, "e")])
    assert (c["tp"], c["fp"], c["fn"], c["tn"]) == (1, 1, 1, 2) and c["false_negatives"] == ["b"] and c["false_positives"] == ["c"]


def test_sizing_suite_deterministic_path_never_scopes_work_it_cannot_size():
    from intentocracy import evalkit
    r = evalkit.run("sizing", None)
    assert r["n_cases"] > 0 and r["degraded"] == r["n_cases"] and r["false_in_scope"] == []
