"""Python twin of rust/core/src/routerbench.rs G/H/I: PYTHONPATH=src INTENTOCRACY_HOME=<empty dir> uv run python router_bench.py"""
import json, os, tempfile, time
from pathlib import Path
from intentocracy import db, router
from tests.helpers import agent, verified_run, task

IDS = ["claude:default@sonnet", "claude:default@haiku", "codex:default@gpt-x", "opencode:build@free", "agy:default@gem"]
FP = {"bucket": "debugging", "risk": "medium", "complexity": 2, "mutates": True}

def setup(c):
    for ai, a in enumerate(IDS):
        agent(c, a)
        for k in range(15):
            cost = {"telemetry": "usage/2", "wall_time_s": 5.0 + (ai * 7 + k), "input_fresh_tokens": 1000 + 300 * ai + 17 * k, "output_tokens": 100 + 11 * k,
                    "cache_read_tokens": 5000, "total_tokens": 7000}
            verified_run(c, a, "debugging", (k + ai) % 3 != 0, cost=cost)
    mid, _ = task(c, "debugging")
    for i in range(200):
        c.execute("INSERT INTO tasks(task_id, mission_id, bucket, description, created_at) VALUES (?,?,?,?,?)", (f"tsk_b{i}", mid, "debugging", "x", db.now()))
    c.commit()
    return [{"agent_id": a, "enforces": ["read", "write"], "unfiltered": 0, "isolation": "native" if k % 2 == 0 else "worktree", "metadata": {"tier": k % 4 + 1}} for k, a in enumerate(IDS)]

def bench(name, n, f):
    for i in range(max(n // 10, 1)): f(i)
    t = time.perf_counter()
    for i in range(n): f(i)
    return (time.perf_counter() - t) * 1e6 / n

def once():
    res = {}
    c = db.connect(":memory:"); cs = setup(c)
    res["G_route_mem_5cand"] = bench("G", 1000, lambda i: router.route(c, f"tsk_b{i % 200}", FP, cs))
    fp2 = {**FP, "mutates": False}
    res["G2_route_mem_no_shadow"] = bench("G2", 1000, lambda i: router.route(c, f"tsk_b{i % 200}", fp2, cs))
    d = Path(tempfile.mkdtemp()); dc = db.connect(str(d / "route.db")); dcs = setup(dc)
    res["H_route_disk_5cand"] = bench("H", 300, lambda i: router.route(dc, f"tsk_b{i % 200}", FP, dcs))
    res["I_leaderboard"] = bench("I", 1000, lambda i: router.leaderboard(c))
    return res

runs = [once() for _ in range(3)]
for k in runs[0]:
    print("PYBENCH", k, sorted(r[k] for r in runs)[1])
