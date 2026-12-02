import json
import sqlite3
from datetime import datetime, timedelta, timezone

import pytest

from intentocracy import dbview, db, priors, router
from tests.test_daemon import plane  # noqa: F401 - fixture

PAGE = (r'<script>self.__next_f.push([1,"{\"models\":[{\"slug\":\"glm-5-3\",\"intelligenceIndex\":52.5,'
        r'\"terminalBench40\":31,\"intelligenceIndexCostPerTask\":0.42}, {\"intelligenceIndex\":99,'
        r'\"terminalBench40\":88}]}"])</script>')


def seed(models, attempted=None):
    d = {"source": priors.SOURCE, "attempted_at": attempted, "fetched_at": None, "models": models}
    priors._save(d)
    return d


def test_parse_first_model_only_and_unknown_is_null():
    assert priors.parse_page(PAGE) == {"intelligence_index": 52.5, "terminal_bench_40": 31.0, "cost_per_task": 0.42,
                                       "output_speed": None, "time_per_task": None}
    assert priors.parse_page("<html>nothing</html>") == {k: None for k in priors.METRICS}


def test_refresh_failure_keeps_previous_values():
    seed({"a": {"slug": "a", "intelligence_index": 10.0}, "b": {"slug": "b"}, "c": {"slug": None}})

    def fetcher(slug):
        if slug == "a":
            raise OSError("down")
        return {"intelligence_index": 5.0, "terminal_bench_40": None, "cost_per_task": None}
    res = priors.refresh(fetcher)
    m = priors.load()["models"]
    assert m["a"]["intelligence_index"] == 10.0 and "a" in res["errors"]
    assert m["b"]["intelligence_index"] == 5.0 and m["b"]["epistemic"] == "external"
    assert "c" not in m and priors.load()["fetched_at"]   # slug-less placeholders outside the seed are pruned


def test_weekly_schedule_decision():
    now = datetime.now(timezone.utc)
    ts = lambda d: (now - timedelta(days=d)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
    assert priors.due({"attempted_at": None}, now)
    assert not priors.due({"attempted_at": ts(6)}, now)
    assert priors.due({"attempted_at": ts(8)}, now)


LIST = (r'<script>self.__next_f.push([1,"[{"id":"u1","slug":"glm-5-3","name":"GLM-5.3","intelligenceIndex":44.7,'
        r'"intelligenceIndexIsEstimated":false,"terminalBench40":0.42,"timescaleData":{"medianOutputSpeed":76.7}},'
        r'{"id":"u2","slug":"deepseek-v4-1-flash","intelligenceIndex":39.4,"intelligenceIndexIsEstimated":false,'
        r'"terminalBench40":0.27,"timescaleData":{"medianOutputSpeed":175.8}}]"])</script>')


def test_listing_and_slug_guess_cover_unmapped_free_models():
    got = priors.parse_list(LIST)
    assert got["glm-5-3"]["intelligence_index"] == 44.7 and got["deepseek-v4-1-flash"]["output_speed"] == 175.8
    assert priors.slug_for("opencode/deepseek-v4.1-flash-free") == "deepseek-v4-1-flash"
    assert priors.slug_for("opencode-go/glm-5.3") == "glm-5-3" and priors.slug_for("gemini-3.8-flash-high") == "gemini-3-8-flash"
    assert priors.slug_for("opencode/step-5-preview-free") == "step-5" and priors.slug_for("haiku") == "claude-haiku-5-5"
    seed({})
    pages = []
    res = priors.refresh(lambda slug: pages.append(slug) or dict.fromkeys(priors.METRICS),
                         agents=["opencode:build@opencode/deepseek-v4.1-flash-free", "opencode:build@opencode-go/glm-5.3"],
                         lister=lambda: got)
    m = priors.load()["models"]
    assert m["deepseek-v4-1-flash"]["output_speed"] == 175.8 and m["glm-5-3"]["terminal_bench_40"] == 0.42
    assert "glm-5-3" not in pages and res["updated"] >= 2          # listed models need no page fetch
    assert priors.alias_for("opencode:build@opencode/deepseek-v4.1-flash-free") == "deepseek-v4-1-flash"
    assert priors.speed("opencode:build@opencode/deepseek-v4.1-flash-free") == 1.0
    assert priors.speed("opencode:build@opencode-go/glm-5.3") == 0.0


def test_prior_for_clamps_and_falls_back():
    seed({"opus": {"slug": "x", "intelligence_index": 10, "terminal_bench_40": 0},
          "haiku": {"slug": "y", "intelligence_index": 50, "terminal_bench_40": 100},
          "sonnet": {"slug": "z"}})
    lo = router.prior_for("claude:default@opus", "architecture")
    hi = router.prior_for("claude:default@haiku", "architecture")
    assert lo == pytest.approx((1.8, 4.2)) and hi == pytest.approx((4.8, 1.2))
    assert router.prior_for("claude:default@haiku", "debugging") == pytest.approx(hi)  # terminal bench top
    assert router.prior_for("claude:default@opus", "debugging") == pytest.approx((1.8, 4.2))
    assert router.prior_for("claude:default@sonnet", "architecture") == router.PRIOR  # no metric, no family head start
    assert router.prior_for("claude:default@haiku") == router.PRIOR  # no bucket
    assert router.prior_for("agy:default@gemini-x", "research") == router.PRIOR


def test_seed_has_no_invented_numbers():
    seed_models = json.loads(priors.SEED.read_text())["models"]
    assert all(v.get(m) is None for v in seed_models.values() for m in priors.METRICS)


@pytest.fixture
def ledger(conn, settings):
    for pid, name in (("p1", "alpha"), ("p2", "beta")):
        conn.execute("INSERT INTO projects(project_id,path,name,created_at,updated_at) VALUES (?,?,?,?,?)",
                     (pid, f"/{name}", name, db.now(), db.now()))
        conn.execute("INSERT INTO intents(intent_id,raw_request,desired_outcome,risk,project_id,created_at) "
                     "VALUES (?,?,?,?,?,?)", (f"i{pid}", "x", "y", "low", pid, db.now()))
        conn.execute("INSERT INTO missions(mission_id,intent_id,project_id,state,created_at,updated_at) "
                     "VALUES (?,?,?,?,?,?)", (f"m{pid}", f"i{pid}", pid, "DONE", db.now(), db.now()))
        conn.execute("INSERT INTO events(event_id,ts,kind,mission_id,payload) VALUES (?,?,?,?,?)",
                     (f"e{pid}", db.now(), "k", f"m{pid}", "{}"))
    conn.execute("INSERT INTO agents(agent_id,adapter,display_name,metadata,created_at) VALUES ('a','a','a','{}',?)",
                 (db.now(),))
    conn.execute("INSERT INTO events(event_id,ts,kind,payload) VALUES ('big',?,?,?)", (db.now(), "k", "z" * 5000))
    conn.commit()
    return settings.db_path


def test_db_allowlist_filter_redaction_readonly(ledger):
    with pytest.raises(dbview.UnknownTable):
        dbview.rows(ledger, "sqlite_master")
    with pytest.raises(dbview.UnknownTable):
        dbview.rows(ledger, "missions; DROP TABLE missions")
    r = dbview.rows(ledger, "missions", "alpha")
    assert r["total"] == 1 and r["project_scoped"] and r["rows"][0][0] == "mp1"
    ev = dbview.rows(ledger, "events", "alpha")
    assert ev["total"] == 1  # joined via mission; unlinked events excluded
    assert dbview.rows(ledger, "agents", "alpha")["project_scoped"] is False
    allev = dbview.rows(ledger, "events", limit=9999)
    assert allev["total"] == 3
    cell = next(row for row in allev["rows"] if row[0] == "big")[allev["columns"].index("payload")]
    assert len(cell) == 2049 and cell.endswith("…")
    runs = dbview.rows(ledger, "runs")
    assert "environment" in runs["redacted"] and "environment" not in runs["columns"]
    tb = {t["name"]: t for t in dbview.tables(ledger, "alpha")["tables"]}
    assert tb["missions"]["row_count"] == 1 and tb["agents"]["project_scoped"] is False
    assert not any(c["name"] == "environment" for c in tb["runs"]["columns"])
    with pytest.raises(sqlite3.OperationalError):
        dbview.ro(ledger).execute("DELETE FROM missions")


def test_endpoints(plane, ledger):  # noqa: F811
    client = plane[2]
    got = client.get("/priors")
    assert set(got) == {"source", "fetched_at", "next_refresh_at", "bucket_metric", "models", "agents"}
    assert got["bucket_metric"]["debugging"] == "terminal_bench_40"
    assert set(client.get("/db/tables")["tables"][0]) >= {"name", "columns", "row_count", "project_scoped", "scope", "global_reason"}
    assert set(client.get("/db/rows?table=missions&project=alpha")) == {
        "table", "columns", "rows", "total", "redacted", "project_scoped", "scope", "global_reason"}
    with pytest.raises(Exception) as e:
        client.get("/db/rows?table=nope")
    assert "not found" in str(e.value)


def test_memory_search_project_filter(plane, ledger, conn):  # noqa: F811
    from intentocracy import memory
    memory.add_memory(conn, "lesson", "1", "zebra stripes alpha", project_id="p1")
    memory.add_memory(conn, "lesson", "2", "zebra stripes beta", project_id="p2")
    c = plane[2]
    texts = lambda path: {i["text"] for i in c.get(path)["items"]}
    assert texts("/memory/search?q=zebra") == {"zebra stripes alpha", "zebra stripes beta"}
    assert texts("/memory/search?q=zebra&project=alpha") == {"zebra stripes alpha"}
    assert texts("/memory/search?q=zebra&project=nope") == set()
