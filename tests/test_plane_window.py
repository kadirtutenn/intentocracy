"""DecisionPlane hardening: window protection, content-addressed cache, single-flight, failures never cached."""
import threading
import time

import pytest

from intentocracy import db, plane, window
from intentocracy.ollaya import OllayaUnavailable
from tests.helpers import ScriptedOllaya, choice_ans, noul_ans

P = plane.Preset("w-preset", "1", {"a": plane.noul("q?", "y", "n"), "b": plane.choice("which?", {"x": "x", "y": "y"})})
ANS = lambda s, q: {"a": noul_ans(0.9), "b": choice_ans("x", {"x": 0.7, "y": 0.3})}
BIG = "def f(x):\n    return {k: v for k, v in x.items() if v is not None}  # filter\n" * 60


class Versioned(ScriptedOllaya):
    """Stand-in for a live client: exposes the serving runtime like OllayaClient.runtime()."""
    model = "laya"

    def __init__(self, script=None, digest="d1", effective="laya:en", **kw):
        super().__init__(script, **kw)
        self.digest, self.effective = digest, effective
        self.runtime_fp = {"server": "0.7.1", "models": {"laya:en": "9e5247e3c4f50122c3f8decd0bb1369dae719538582ae882436852e36e700c80",
                                                         "laya:multilingual": self.digest}}

    def runtime(self):
        return self.runtime_fp

    def decide_full(self, state, questions):
        a, lat, meta = super().decide_full(state, questions)
        return a, lat, {**meta, "effective_model": self.effective}


# --- 1. no silent truncation ---------------------------------------------------------------------------------------
def test_oversize_decision_fails_visibly_before_any_call(conn):
    c = ScriptedOllaya(ANS)
    pl = plane.DecisionPlane(conn, c)
    with pytest.raises(plane.DecisionTooLarge) as e:
        pl.ask(P, BIG, subsystem="t")
    assert isinstance(e.value, OllayaUnavailable)                      # callers' fail-safe path still catches it
    i = e.value.info
    assert i["estimated"] > i["safe"] and i["window"] == window.FALLBACK and i["preset"] == "w-preset" and not i["reduced"]
    assert c.calls == []                                               # never sent, so never silently cut by the server
    assert conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0
    ev = conn.execute("SELECT payload FROM events WHERE kind='plane.too_large'").fetchall()
    assert len(ev) == 1 and db.loads(ev[0][0])["info"]["estimated"] == i["estimated"]
    assert pl.try_ask(P, BIG, subsystem="t") is None and len(c.calls) == 0
    assert conn.execute("SELECT count(*) FROM events WHERE kind='plane.unavailable'").fetchone()[0] == 0   # logged once, as too_large


def test_batch_with_one_oversize_state_calls_nothing(conn):
    c = ScriptedOllaya(ANS)
    with pytest.raises(plane.DecisionTooLarge):
        plane.DecisionPlane(conn, c).ask_many(P, ["small", BIG, "small2"], subsystem="t")
    assert c.calls == []


def test_only_an_explicit_caller_reduction_may_shrink_and_it_is_checked_and_recorded(conn):
    c = ScriptedOllaya(ANS)
    pl = plane.DecisionPlane(conn, c)
    seen = {}

    def reduce(state, budget_tokens):
        seen["budget"] = budget_tokens
        return plane.fit(state, budget_tokens, keep="ends")
    d = pl.ask(P, BIG, subsystem="t", reduce=reduce)
    assert d["a"].value is True and len(c.calls) == 1 and window.estimate(c.calls[0][0]) <= seen["budget"]
    ev = db.loads(conn.execute("SELECT payload FROM events WHERE kind='plane.reduced'").fetchone()[0])
    assert ev["before_tokens"] > ev["after_tokens"] and ev["state_digest"]
    with pytest.raises(plane.DecisionTooLarge) as e:                   # a reduction that does not reduce enough still fails
        pl.ask(P, BIG + "x", subsystem="t", reduce=lambda s, n: s)
    assert e.value.info["reduced"] is True and len(c.calls) == 1


def test_estimate_is_pessimistic_for_the_content_that_broke_the_old_chars_per_token_rule():
    json_like = '{"a": [1, 2, 3], "k": {"x": null, "y": "z"}}' * 20          # measured 1.7 chars/token on laya:en
    assert window.estimate(json_like) >= len(json_like) / 1.7
    assert window.estimate("修复解析器中的错误") >= 18 and window.estimate(" " * 80) >= 80


def test_window_is_bound_to_model_and_runtime_version():
    rt = {"server": "0.7.1", "models": {m: r["digest"] for m, r in window.WINDOWS.items()}}
    assert window.limit("laya", rt) == {"window": 512, "safe": 480, "proven": True, "candidates": ["laya:en", "laya:multilingual"]}
    assert window.window_for("laya:multilingual", rt) == (1024, True)
    changed = {**rt, "models": {**rt["models"], "laya:multilingual": "new-digest"}}
    assert window.window_for("laya:multilingual", changed) == (512, False)    # unproven: held to the smallest measured window
    assert window.window_for("laya:en", {**rt, "server": "0.8.0"}) == (512, False)
    assert window.limit("some-new-model")["window"] == window.FALLBACK


def test_post_hoc_truncation_flag_is_still_a_backstop_and_never_cached(conn):
    c = ScriptedOllaya(ANS)
    orig = c.decide_full
    c.decide_full = lambda s, q: (lambda r: (r[0], r[1], {**r[2], "state_truncated": True}))(orig(s, q))
    pl = plane.DecisionPlane(conn, c)
    with pytest.raises(plane.StateTruncated):
        pl.ask(P, "short", subsystem="t")
    assert conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0
    assert conn.execute("SELECT count(*) FROM events WHERE kind='plane.truncated'").fetchone()[0] == 1


# --- 2/3. content-addressed cache ----------------------------------------------------------------------------------
def test_exact_duplicate_costs_zero_additional_calls_and_normalization_is_applied(conn):
    c = Versioned(ANS)
    pl = plane.DecisionPlane(conn, c)
    pl.ask(P, {"a": 1, "b": "x"}, subsystem="t")
    d = pl.ask(P, {"b": "x", "a": 1}, subsystem="t")                   # same state, other key order
    assert d.cached and len(c.calls) == 1
    pl.ask(P, "line one  \r\nline two\n", subsystem="t")
    assert pl.ask(P, "line one\nline two", subsystem="t").cached and len(c.calls) == 2
    r = conn.execute("SELECT source, effective_model, runtime FROM ollaya_decisions ORDER BY created_at DESC").fetchone()
    assert r["source"] == "cache" and r["effective_model"] == "laya:en" and "0.7.1" in r["runtime"]


@pytest.mark.parametrize("change", ["state", "question", "preset_version", "model", "runtime", "effective_routing_digest"])
def test_every_input_that_changes_the_meaning_invalidates_the_cache(conn, change):
    c = Versioned(ANS)
    pl = plane.DecisionPlane(conn, c)
    pl.ask(P, "same state", subsystem="t")
    state, preset = "same state", P
    if change == "state":
        state = "same state but different"
    elif change == "question":
        preset = plane.Preset("w-preset", "1", {**P.questions, "a": plane.noul("a different question?", "y", "n")})
    elif change == "preset_version":
        preset = plane.Preset("w-preset", "2", P.questions)
    elif change == "model":
        c.model = "laya:multilingual"
    elif change == "runtime":
        c.runtime_fp = {**c.runtime_fp, "server": "0.7.2"}
    elif change == "effective_routing_digest":
        c.runtime_fp = {**c.runtime_fp, "models": {**c.runtime_fp["models"], "laya:multilingual": "retrained"}}
    d = pl.ask(preset, state, subsystem="t")
    assert not d.cached and len(c.calls) == 2


def test_unreadable_runtime_means_no_cache_not_a_guess(conn):
    c = Versioned(ANS)
    c.runtime = lambda: None
    pl = plane.DecisionPlane(conn, c)
    pl.ask(P, "s", subsystem="t")
    pl.ask(P, "s", subsystem="t")
    assert len(c.calls) == 2 and conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0
    assert conn.execute("SELECT count(*) FROM events WHERE kind='plane.cache_bypass'").fetchone()[0] == 1


# --- 4. single flight ----------------------------------------------------------------------------------------------
def test_concurrent_identical_misses_make_exactly_one_request(conn):
    gate = threading.Event()

    def slow(state, q):
        gate.wait(5)
        return ANS(state, q)
    c = Versioned(slow)
    pl = plane.DecisionPlane(conn, c)
    out, errs = [], []

    def worker():
        try:
            out.append(pl.ask(P, "shared state", subsystem="t"))
        except Exception as e:      # noqa: BLE001
            errs.append(e)
    ts = [threading.Thread(target=worker) for _ in range(8)]
    [t.start() for t in ts]
    time.sleep(0.3)
    gate.set()
    [t.join(10) for t in ts]
    assert not errs and len(out) == 8 and len(c.calls) == 1
    assert sorted(d.cached for d in out) == [False] + [True] * 7
    assert {d["a"].value for d in out} == {True}
    assert conn.execute("SELECT count(*) FROM ollaya_decisions WHERE source='coalesced'").fetchone()[0] == 7
    assert plane.calls_last_hour(conn, "t") == 1                       # waiters cost no budget


def test_concurrent_waiters_share_the_failure_and_nothing_is_cached(conn):
    gate = threading.Event()

    def slow_fail(state, q):
        gate.wait(5)
        raise OllayaUnavailable("model unloaded")
    c = Versioned()
    c.script = slow_fail
    pl = plane.DecisionPlane(conn, c)
    errs = []
    ts = [threading.Thread(target=lambda: errs.append(_catch(pl))) for _ in range(5)]
    [t.start() for t in ts]
    time.sleep(0.3)
    gate.set()
    [t.join(10) for t in ts]
    assert len(c.calls) == 1 and all(isinstance(e, OllayaUnavailable) for e in errs)
    assert conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0
    c.script = ANS                                                        # recovered: the next ask really calls
    assert not pl.ask(P, "shared state", subsystem="t").cached and len(c.calls) == 2


def _catch(pl):
    try:
        pl.ask(P, "shared state", subsystem="t")
    except Exception as e:      # noqa: BLE001
        return e


def test_parallel_batch_cannot_overspend_a_budget_and_dedupes_identical_states(conn):
    c = Versioned(ANS)
    db.set_config(conn, "plane.budget", {"t": {"calls_per_hour": 2}}, "tight")
    out = plane.DecisionPlane(conn, c).ask_many(P, ["s1", "s2", "s3", "s4"], subsystem="t", workers=4)
    assert sum(o is not None for o in out) == 2 and len(c.calls) == 2
    c2 = Versioned(ANS)
    out = plane.DecisionPlane(db.connect(":memory:"), c2).ask_many(P, ["same"] * 6, subsystem="t", workers=6)
    assert all(o is not None for o in out) and len(c2.calls) == 1


# --- 5. failures are telemetry, not cache entries -------------------------------------------------------------------
@pytest.mark.parametrize("bad, kind", [
    (lambda s, q: {"a": noul_ans(0.9)}, "plane.malformed"),                      # missing question
    (lambda s, q: {"a": {"type": "noul"}, "b": choice_ans("x")}, "plane.malformed"),   # unparseable answer
    (lambda s, q: (_ for _ in ()).throw(OllayaUnavailable("model not available")), "plane.unavailable"),
])
def test_failures_never_enter_the_decision_cache(conn, bad, kind):
    c = Versioned(bad)
    pl = plane.DecisionPlane(conn, c)
    with pytest.raises(OllayaUnavailable):
        pl.ask(P, "s", subsystem="t")
    assert conn.execute("SELECT count(*) FROM decision_cache").fetchone()[0] == 0
    assert conn.execute("SELECT count(*) FROM ollaya_decisions").fetchone()[0] == 0
    assert conn.execute("SELECT count(*) FROM events WHERE kind=?", (kind,)).fetchone()[0] == 1
    c.script = ANS                                                        # the model recovers: the next ask really calls
    assert not pl.ask(P, "s", subsystem="t").cached and len(c.calls) == 2


def test_underestimate_is_reported_when_the_server_counts_more_than_we_predicted(conn):
    c = Versioned(ANS)
    orig = c.decide_full
    c.decide_full = lambda s, q: (lambda r: (r[0], r[1], {**r[2], "input_tokens": 9999}))(orig(s, q))
    plane.DecisionPlane(conn, c).ask(P, "tiny", subsystem="t")
    assert conn.execute("SELECT count(*) FROM events WHERE kind='plane.estimator_underestimate'").fetchone()[0] == 1


# --- live: the table and the estimator against the real server ----------------------------------------------------
@pytest.mark.live
def test_live_windows_and_estimator_hold_on_this_server():
    from intentocracy.ollaya import OllayaClient
    base = "http://127.0.0.1:11435"
    rt = OllayaClient(base, "laya").runtime()
    assert rt, "Ollaya not reachable"
    r = window.calibrate(lambda m: OllayaClient(base, m), rt)
    assert r["ok"], r
