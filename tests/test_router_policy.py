"""Sovereign routing policy: overview contract, validation, pins/exclusions/constants, audit, safety gates untouched."""
import pytest

from intentocracy import db, router, routerpolicy
from intentocracy.daemon import Client, ControlPlane, serve
from intentocracy.config import load_settings
from tests.helpers import agent, task
from tests.test_graph_api import free_port
from tests.test_spine import claude_runner

A, B = "claude:default@haiku", "codex:default@gpt-x"
FP = {"bucket": "debugging", "risk": "low", "complexity": 1, "mutates": False}


@pytest.fixture
def plane(tmp_path, monkeypatch, conn):
    monkeypatch.setenv("INTENTOCRACY_PORT", str(free_port()))
    monkeypatch.setenv("OLLAYA_BASE_URL", "http://127.0.0.1:9")
    s = load_settings()
    agent(conn, A)
    agent(conn, B)
    httpd, pl = serve(s, ControlPlane(s, run=claude_runner()), block=False)
    yield Client(s)
    pl.stopping.set()
    httpd.shutdown()


def cands(conn, risk="low", write=False, ids=(A, B)):
    rows = [{**agent(conn, i), "metadata": {}} if not conn.execute("SELECT 1 FROM agents WHERE agent_id=?", (i,)).fetchone()
            else {"agent_id": i, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}} for i in ids]
    return router.eligible(rows, risk, write)


def route(conn, c, ex=None, fp=FP):
    _, tid = task(conn, fp["bucket"])
    return router.route(conn, tid, fp, c, ex)


def test_overview_contract(plane):
    o = plane.get("/router/overview")
    assert list(o)[:3] == ["mechanisms", "policy", "buckets"] and {"agents", "categories", "families", "pins"} <= set(o)
    assert o["mechanisms"] and set(o["mechanisms"][0]) == {"id", "name", "kind", "module", "description", "inputs", "outputs", "enabled", "editable"}
    assert o["policy"] == {"pinned": {}, "excluded_agents": [], "exploration_rate": None, "cost_weight": None,
                           "category_exclusions": {}, "category_pins": {}, "locked_pins": []}
    assert o["pins"]["count"] == 0
    assert "debugging" in o["buckets"] and A in o["agents"]


def test_validation_errors_and_audit(plane, conn):
    for bad in ({"pinned": {"nope": A}}, {"pinned": {"debugging": "x:y@z"}}, {"excluded_agents": ["ghost"]},
                {"exploration_rate": 0.9}, {"cost_weight": -1}, {"bogus": 1}):
        with pytest.raises(RuntimeError):
            plane.post("/router/policy", bad)
    res = plane.post("/router/policy", {"pinned": {"debugging": A}, "exploration_rate": 0.1})["policy"]
    assert res["pinned"] == {"debugging": A} and res["exploration_rate"] == 0.1 and res["cost_weight"] is None
    ev = db.loads(conn.execute("SELECT payload FROM events WHERE kind='router.policy_changed'").fetchone()[0])
    assert ev["before"]["pinned"] == {} and ev["after"]["pinned"] == {"debugging": A}
    assert plane.get("/router/overview")["policy"] == res


def test_pin_respected_when_eligible(conn):
    c, ex = cands(conn)
    routerpolicy.set_policy(conn, {"pinned": {"debugging": B}})
    d = route(conn, c, ex)
    assert d["selected_agent_id"] == B and "pinned by Sovereign policy" in d["rationale"]


def test_pin_ignored_with_reason_when_not_eligible(conn):
    agent(conn, A)
    weak = agent(conn, B, enforces=())          # cannot enforce read/write: only low risk via worktree, none at medium
    fp = {**FP, "risk": "medium"}
    c, ex = router.eligible([{**agent_row(conn, A)}, {**weak, "metadata": {}}], "medium", False)
    routerpolicy.set_policy(conn, {"pinned": {"debugging": B}})
    d = route(conn, c, ex, fp)
    assert d["selected_agent_id"] == A and f"pin {B} ignored: cannot enforce read at medium risk" in d["rationale"]


def agent_row(conn, i):
    return {"agent_id": i, "enforces": ["read", "write"], "unfiltered": 0, "metadata": {}}


def test_exclusion_respected(conn):
    c, ex = cands(conn)
    routerpolicy.set_policy(conn, {"excluded_agents": [A]})
    left = routerpolicy.drop_excluded(conn, c, ex)
    assert [x["agent_id"] for x in left] == [B] and "Sovereign" in ex[A]
    assert route(conn, left, ex)["selected_agent_id"] == B


def test_constants_replaced(conn):
    pol = router.policy(conn)
    assert routerpolicy.apply(conn, pol)["exploration_rate"] == 0.35
    routerpolicy.set_policy(conn, {"exploration_rate": 0.05, "cost_weight": 0.7})
    p = routerpolicy.apply(conn, pol)
    assert p["exploration_rate"] == p["econ_exploration_rate"] == 0.05 and p["cost_weight"] == 0.7
    c, ex = cands(conn)
    assert "cost_weight 0.7" in route(conn, c, ex)["rationale"]
    routerpolicy.set_policy(conn, {"exploration_rate": None})
    assert routerpolicy.apply(conn, pol)["exploration_rate"] == 0.35


def test_safety_gate_not_bypassed(conn):
    unf = agent(conn, "opencode:unf@x", unfiltered=1)
    ok = agent(conn, A)
    routerpolicy.set_policy(conn, {"pinned": {"debugging": "opencode:unf@x"}})
    c, ex = router.eligible([{**unf, "metadata": {}}, {**ok, "metadata": {}}], "low", True)   # unfiltered lane is read-only
    d = route(conn, c, ex)
    assert d["selected_agent_id"] == A and "pin opencode:unf@x ignored: unfiltered lane" in d["rationale"]


def test_categories_endpoint_and_policy_reply(plane):
    r = plane.post("/router/policy", {"category_exclusions": {"writing": {"families": ["codex"]}}, "pinned": {"debugging": A}})
    assert r["policy"]["pinned"] == {"debugging": A} and r["pinned"] == {"debugging": A}   # top-level copy for lenient clients
    c = plane.get("/router/categories")
    w = next(x for x in c["categories"] if x["id"] == "writing")
    assert w["exclude"]["families"] == ["codex"] and w["pin"] is None
    assert {f["id"] for f in c["families"]} == {"claude", "codex", "opencode", "agy"}
    assert plane.get("/router/overview")["pins"]["count"] == 1
    assert plane.get("/agents")[0]["status_reason"] is None or isinstance(plane.get("/agents")[0]["status_reason"], str)
    assert "probe_age_s" in plane.get("/agents")[0]
