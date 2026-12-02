import json

from tests.test_daemon import plane  # noqa: F401 - fixture

from intentocracy import archmap, db, dbview, uiapi
from tests.helpers import agent, verified_run


def project(conn, name, path, pid=None):
    pid = pid or db.new_id("prj")
    conn.execute("INSERT INTO projects(project_id, path, name, stage, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 (pid, str(path), name, "active_development", db.now(), db.now()))
    conn.commit()
    return pid


def mission(conn, pid, origin, state="ARCHIVED", text="do it", parent_intent=None, updated=None):
    iid, mid, t = db.new_id("int"), db.new_id("mis"), updated or db.now()
    conn.execute("""INSERT INTO intents(intent_id, raw_request, desired_outcome, risk, project_id, origin, parent_intent_id, created_at)
                    VALUES (?,?,?,?,?,?,?,?)""", (iid, text, text, "low", pid, origin, parent_intent, t))
    conn.execute("INSERT INTO missions(mission_id, intent_id, project_id, state, created_at, updated_at) VALUES (?,?,?,?,?,?)",
                 (mid, iid, pid, state, t, t))
    conn.commit()
    return mid, iid


def test_origin_filter_hides_system_and_scratch_missions_by_default(conn, tmp_path):
    real, scratch = project(conn, "app", tmp_path / "x"), project(conn, "app", "/private/tmp/scratch/app")
    conn.execute("UPDATE projects SET path=? WHERE project_id=?", ("/Users/me/code/app", real))
    user, _ = mission(conn, real, "notch")
    replay, _ = mission(conn, real, "replay")
    legacy, _ = mission(conn, None, None)
    temp, _ = mission(conn, scratch, "api")
    ids = lambda o: {m for (m,) in conn.execute(f"SELECT m.mission_id FROM missions m JOIN intents i USING(intent_id) "
                                                f"LEFT JOIN projects p ON p.project_id=m.project_id WHERE {uiapi.origin_sql(o)}")}
    assert ids("user") == {user} and ids("system") == {replay, legacy, temp} and ids("all") == {user, replay, legacy, temp}


def test_active_lists_running_work_with_subtasks_and_ignores_stale_ones(conn, tmp_path):
    pid = project(conn, "app", "/Users/me/code/app")
    run_m, _ = mission(conn, pid, "api", "RUNNING")
    stale, _ = mission(conn, pid, "api", "VERIFYING", updated="2026-01-01T00:00:00.000000Z")
    done, _ = mission(conn, pid, "api", "ARCHIVED")
    agent(conn, "a:m")
    conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES ('t0',?,?,?,?)", (run_m, "x", "plan", db.now()))
    conn.execute("INSERT INTO tasks(task_id, mission_id, parent_task_id, bucket, description, created_at) VALUES ('t1',?,?,?,?,?)",
                 (run_m, "t0", "code_small_edit", "part one", db.now()))
    conn.execute("INSERT INTO runs(run_id, mission_id, task_id, agent_id, started_at, status) VALUES ('r1',?,?,?,?,?)",
                 (run_m, "t1", "a:m", db.now(), "running"))
    conn.commit()
    got = uiapi.active(conn)
    assert [a["mission_id"] for a in got["active"]] == [run_m] and got["active"][0]["agent_id"] == "a:m"
    wf = got["active"][0]["workflow"]
    assert wf["subtasks"]["running"] == 1 and wf["steps"][0]["state"] == "running" and got["active"][0]["elapsed_s"] is not None
    assert {a["mission_id"] for a in uiapi.active(conn, [stale])["active"]} == {run_m, stale}      # a live job is always shown


def test_projects_dedupe_hide_scratch_and_order_by_last_activity(conn, tmp_path):
    a1, a2 = project(conn, "alpha", tmp_path / "alpha"), project(conn, "alpha", tmp_path / "alpha2" )
    conn.execute("UPDATE projects SET path='/Users/me/alpha' WHERE project_id=?", (a1,))
    conn.execute("UPDATE projects SET path='/Users/me/alpha-link' WHERE project_id=?", (a2,))   # same repo, second id
    b = project(conn, "beta", "/Users/me/beta")
    scratch = project(conn, "scratch", "/private/tmp/x/scratch")
    conn.commit()
    mission(conn, b, "api", updated="2026-10-20T00:00:00.000000Z")
    mission(conn, a2, "api", updated="2026-10-25T00:00:00.000000Z")
    got = uiapi.projects(conn)
    assert [p["name"] for p in got["projects"]] == ["alpha", "beta"] and scratch not in {p["project_id"] for p in got["projects"]}
    assert got["projects"][0]["project_id"] == a2 and [x["project_id"] for x in got["projects"][0]["aliases"]] == [a1]
    assert got["recent"][0] == a2 and any(p["temp"] for p in uiapi.projects(conn, include_system=True)["projects"])


def test_diagram_is_derived_from_imports_and_a_curated_file_overrides(tmp_path):
    pkg = tmp_path / "src" / "demo"
    pkg.mkdir(parents=True)
    (pkg / "__init__.py").write_text("")
    (pkg / "cli.py").write_text("from . import core\n")
    (pkg / "core.py").write_text("from .store import save\n")
    (pkg / "store.py").write_text("x = 1\n")
    d = archmap.diagram({"path": str(tmp_path), "project_id": "p", "name": "demo"})
    assert d["source"] == "derived" and {n["id"] for n in d["nodes"]} == {"cli", "core", "store"}
    assert {(e["from"], e["to"]) for e in d["edges"]} == {("cli", "core"), ("core", "store")}
    assert [n["kind"] for n in d["nodes"] if n["id"] == "cli"] == ["entry"] and d["generated_at"]
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs/architecture.json").write_text(json.dumps({"nodes": [{"id": "a"}, {"id": "b", "label": "B"}],
                                                                  "edges": [{"from": "a", "to": "b"}, {"from": "a", "to": "zz"}]}))
    d = archmap.diagram({"path": str(tmp_path), "project_id": "p", "name": "demo"})
    assert d["source"] == "curated" and len(d["edges"]) == 1 and d["nodes"][1]["label"] == "B"


def test_this_repos_curated_architecture_is_valid():
    from pathlib import Path
    d = archmap.curated(Path(__file__).parent.parent)
    assert d and len(d["nodes"]) > 15 and len(d["edges"]) > 20


def test_db_view_scopes_join_only_tables_by_project_id_and_flags_the_rest(conn, settings, tmp_path):
    p1, p2 = project(conn, "one", "/Users/me/one"), project(conn, "two", "/Users/me/two")
    m1, _ = mission(conn, p1, "api")
    m2, _ = mission(conn, p2, "api")
    for m, tid in ((m1, "t1"), (m2, "t2")):
        conn.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", (tid, m, "x", "d", db.now()))
        conn.execute("INSERT INTO mandates(mandate_id, task_id, body, digest, created_at) VALUES (?,?,?,?,?)", ("m" + tid, tid, "{}", "d", db.now()))
    conn.commit()
    got = dbview.rows(settings.db_path, "mandates", p1)         # by project id; mandates link only via task -> mission
    assert got["total"] == 1 and got["scope"] == "project"
    assert dbview.rows(settings.db_path, "mandates", "two")["total"] == 1       # by name still works
    assert dbview.rows(settings.db_path, "mandates")["total"] == 2
    t = {x["name"]: x for x in dbview.tables(settings.db_path, p1)["tables"]}
    assert t["agents"]["scope"] == "global" and t["agents"]["global_reason"] and t["mandates"]["row_count"] == 1


def test_leaderboard_carries_both_scores_and_routed_to_and_model_history(conn):
    agent(conn, "claude:default@sonnet")
    conn.execute("UPDATE agents SET model='sonnet' WHERE agent_id='claude:default@sonnet'")
    for ok in (True, True, False):
        verified_run(conn, "claude:default@sonnet", "debugging", ok, cost={"total_tokens": 1000})
    row = uiapi.leaderboard(conn, "debugging")[0]
    assert row["agent_id"] == "claude:default@sonnet" and row["verified_samples"] == 3 and row["tokens_per_accepted"] == 1500
    assert "external_score" in row and row["external_metric"] == "terminal_bench_40"
    g = uiapi.leaderboard_buckets(conn, "debugging", limit=1)["buckets"][0]
    assert g["bucket"] == "debugging" and g["routed_to"][0]["agent_id"] == "claude:default@sonnet" and len(g["models"]) == 1
    h = uiapi.model_history(conn, "claude", "sonnet", limit=2)
    assert h["total"] == 3 and len(h["history"]) == 2 and h["history"][0]["bucket"] == "debugging"
    assert uiapi.model_history(conn, "nope")["history"] == []


def test_log_tail_is_human_readable_redacted_and_quiet_by_default(conn):
    db.record_event(conn, "intent.created", {"text": "fix it with key sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456"})
    db.record_event(conn, "mission.transition", {"from": "PLANNED", "to": "RUNNING", "reason": ""}, mission_id="m1")
    db.record_event(conn, "skills.discovery", {"found": 3})
    got = uiapi.tail(conn, 10)
    assert [l["kind"] for l in got["lines"]] == ["intent.created", "mission.transition"]
    assert got["lines"][0]["message"].startswith("intent received") and "sk-ant" not in got["lines"][0]["message"]
    assert got["lines"][1]["message"] == "executing"
    assert uiapi.tail(conn, 10, after=got["cursor"])["lines"] == []
    assert any(l["kind"] == "skills.discovery" for l in uiapi.tail(conn, 10, everything=True)["lines"])


def test_http_routes_exist_and_are_additive(plane):    # noqa: F811
    s, pl, c = plane
    conn = pl.conn()
    pid = project(conn, "app", "/Users/me/app")
    mission(conn, pid, "notch", "RUNNING")
    db.record_event(conn, "intent.created", {"text": "hello"})
    assert len(c.get("/missions")) == 1 and c.get("/missions?origin=system") == [] and len(c.get("/missions?active=1")) == 1
    assert c.get("/missions")[0]["workflow"]["stage"] == "running"
    assert c.get("/active")["count"] == 1
    assert c.get("/projects")["projects"][0]["name"] == "app"
    assert c.get(f"/projects/{pid}/diagram")["source"] in ("derived", "curated")
    assert c.get("/logs/tail?n=5")["lines"][-1]["message"].startswith("intent received")
    assert c.get("/leaderboard") == [] and c.get("/leaderboard/buckets") == {"buckets": []}
    assert c.get("/leaderboard/model?agent=none")["history"] == []
    assert c.get("/context")["max_tokens"] == 120_000 and c.get("/status")["context"]["autocompact"] is True
