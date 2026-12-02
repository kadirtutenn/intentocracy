from intentocracy import db, evalkit, orchestrator, outadmit, plane
from tests.helpers import ScriptedOllaya, choice_ans

CASES = {c["id"]: c for c in evalkit.load("toolout")}
SUB = outadmit.SUBSYSTEM


def judge(label, p=0.9):
    return ScriptedOllaya(lambda s, q: {"admit": choice_ans(label, {label: p, "keep": 1 - p})})


def setup(conn, mode="enforce", client=None):
    plane.set_mode(conn, SUB, mode, "test")
    return plane.DecisionPlane(conn, client or judge("keep"))


def test_failure_signal_survives_even_when_the_judge_says_drop_everything(conn):
    pl = setup(conn, client=judge("drop"))
    for cid, c in CASES.items():
        if c.get("needed_ambiguous"):
            continue                       # the judge is allowed to be wrong about AMBIGUOUS chunks only
        r = outadmit.admit(conn, pl, c["output"], c["task"])
        assert all(m in r["admitted"] for m in c["must_keep"]), cid


def test_budget_is_respected_and_noise_is_stated_not_hidden(conn):
    pl = setup(conn)
    c = CASES["pytest-assert"]
    r = outadmit.admit(conn, pl, c["output"], c["task"])
    assert len(r["admitted"]) <= outadmit.BUDGET_CHARS and "omitted" in r["admitted"]
    assert r["stats"]["admitted_tokens"] < r["stats"]["raw_tokens"] * 0.5


def test_low_confidence_or_unavailable_means_keep_never_drop(conn):
    c = CASES["ambiguous-config"]
    low = outadmit.admit(conn, setup(conn, client=judge("drop", p=0.55)), c["output"], c["task"])
    assert "http.timeout = 3" in low["admitted"] and low["stats"]["omitted"]["judged_drop"] == 0
    none = outadmit.admit(conn, None, c["output"], c["task"])         # no judge: shortened by rule, nothing judged-dropped
    assert none["stats"]["judged"] == 0 and none["stats"]["omitted"]["judged_drop"] == 0


def test_cache_hit_proof_repeat_costs_no_decision_calls(conn):
    client = judge("keep")
    pl = setup(conn, client=client)
    c = CASES["ambiguous-config"]
    outadmit.admit(conn, pl, c["output"], c["task"])
    first = len(client.calls)
    assert first > 0
    outadmit.admit(conn, pl, c["output"], c["task"])
    assert len(client.calls) == first
    assert conn.execute("SELECT count(*) FROM ollaya_decisions WHERE contract='tool-output-chunk' AND cached=1").fetchone()[0] > 0


def test_shadow_is_the_default_and_changes_nothing_enforce_uses_the_admitted_text(conn):
    c = CASES["pytest-assert"]
    assert plane.mode(conn, SUB) == "shadow"
    sh = outadmit.admit(conn, plane.DecisionPlane(conn, judge("keep")), c["output"], c["task"], ref=("run", "run_1"))
    assert sh["text"] == c["output"][-outadmit.LEGACY_CHARS:] and sh["admitted"] != sh["text"]
    plane.set_mode(conn, SUB, "enforce", "test")
    en = outadmit.admit(conn, plane.DecisionPlane(conn, judge("keep")), c["output"], c["task"], ref=("run", "run_2"))
    assert en["text"] == en["admitted"]
    f = conn.execute("SELECT mode, enforced FROM gate_findings WHERE subsystem=? ORDER BY created_at", (SUB,)).fetchall()
    assert [(r[0], r[1]) for r in f] == [("shadow", 0), ("enforce", 1)]


def test_admit_checks_never_persists_raw_and_shadow_brief_equals_legacy(conn):
    c = CASES["jest-expected"]
    checks = {"passed": False, "results": [{"cmd": "npm test", "exit_code": 1, "seconds": 1, "tail": c["output"][-800:], "raw": c["output"]},
                                           {"cmd": "ok", "exit_code": 0, "seconds": 1, "tail": "", "raw": "x" * 5000}]}
    outadmit.admit_checks(conn, judge("keep"), checks, c["task"], ref=("run", "run_3"))
    bad, good = checks["results"]
    assert "raw" not in bad and "raw" not in good
    assert bad["brief"] == bad["tail"][-400:]                      # shadow: the legacy retry text is unchanged
    assert bad["admission"]["mode"] == "shadow" and bad["admission"]["admitted_chars"] <= outadmit.BUDGET_CHARS


def test_retry_text_uses_the_brief_when_there_is_one():
    h = [{"agent_id": "a", "failure_type": "MODEL", "unmet": ["check failed: t (exit 1)"],
          "checks": [{"cmd": "t", "exit_code": 1, "tail": "TAIL" * 200, "brief": "THE CAUSE"}]}]
    assert "THE CAUSE" in orchestrator._retry_text(h) and "TAILTAIL" not in orchestrator._retry_text(h)
    h[0]["checks"][0].pop("brief")
    assert "TAILTAIL" in orchestrator._retry_text(h)


def test_offline_eval_beats_the_legacy_tail_at_the_same_budget():
    r = evalkit.run("toolout", judge("keep"))
    assert r["fn"] == 0 and r["admitted_keeps_cause"] == f"{r['n_cases']}/{r['n_cases']}"
    assert int(r["legacy_keeps_cause"].split("/")[0]) < r["n_cases"]
    assert r["mean_token_saving_vs_raw"] > 0.6


def test_gate_is_registered_shadow_first_in_the_registry(conn):
    from intentocracy import patterns
    p = patterns.BY_ID["tool-output-admission-gate"]
    assert p.status == "implemented" and plane.mode(conn, p.key) == "shadow" and patterns.check() == []


from tests.test_spine import claude, claude_runner, go, proj  # noqa: E402,F401  (fixtures)


def test_spine_failed_check_records_the_finding_and_binds_the_verified_outcome(conn, settings, proj, claude):
    cmd = "sh -c 'echo progress; echo \"error: boom in app.py:1\" >&2; exit 1'"
    out = go(conn, settings, "summarize app.py", proj, claude_runner(), verify_cmds=[cmd], max_attempts=1)
    assert out.accepted is False
    f = conn.execute("SELECT mode, enforced, outcome, deterministic FROM gate_findings WHERE subsystem=?", (SUB,)).fetchone()
    assert f["mode"] == "shadow" and f["enforced"] == 0
    assert db.loads(f["outcome"]) == {"bad": True, "verified": True, "accepted": False}      # verified truth reached the finding
    ev = out.evidence["checks"][0]
    assert ev["brief"] == ev["tail"][-400:] and "raw" not in ev                              # shadow: retry text unchanged
    assert db.loads(f["deterministic"])["signal_lines_kept"] >= 1
