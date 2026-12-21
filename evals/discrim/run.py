"""Discriminating task suite: every healthy agent (tiers 1-4) runs every task once; the verdict is a HIDDEN check.
Runs go through benchmarks.run (real mandate, detached worktree, usage parsing) in an isolated home per agent.

  uv run python evals/discrim/run.py selfcheck          # no worker runs: every task's fixture/naive/solution vs its checks
  uv run python evals/discrim/run.py run <agent_id>     # spends worker runs; resumable; one process per agent may run in parallel
  uv run python evals/discrim/run.py report [agent...]  # ledgers -> results.json (block, acceptance matrix, policy replay)

State lives in $DISCRIM_WORK (default ~/.cache/intentocracy-discrim: OUTSIDE the repo, so a worker's worktree has no
path to the hidden checks), never in ~/.intentocracy. The live ledger is opened read-only, only to copy the agent row.
"""
import json, os, random, shutil, sqlite3, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
TASKS = Path(os.environ.get("DISCRIM_TASKS", HERE / "tasks")).resolve()
WORK = Path(os.environ.get("DISCRIM_WORK", Path.home() / ".cache" / "intentocracy-discrim")).resolve()
LIVE = Path(os.environ.get("DISCRIM_LIVE_DB", Path.home() / ".intentocracy" / "intentocracy.db"))
AGENT = sys.argv[2] if len(sys.argv) > 2 and sys.argv[1] == "run" else "none"
os.environ["INTENTOCRACY_HOME"] = str(WORK / "homes" / AGENT.replace("/", "_"))   # set before the project reads it
os.environ["INTENTOCRACY_VAULT"] = str(WORK / "no-vault")
os.environ["INTENTOCRACY_EMBEDDING_BACKEND"] = "none"
os.environ.setdefault("INTENTOCRACY_RUN_TIMEOUT_SECONDS", "600")   # fixed in advance: the per-attempt time limit of this suite
sys.path[:0] = [str(HERE.parents[1] / "src"), str(HERE.parent / "replay")]

import benchmarks  # noqa: E402  (evals/discrim/benchmarks.py)
from intentocracy import adapters, db, registry, verify  # noqa: E402
from intentocracy.config import load_settings  # noqa: E402

SHOWN = "python3 smoke.py"
MAX_INFRA = 3          # infrastructure errors tolerated per agent before the loop stops
ORDER_SEED, ORDERS = 20261207, 200
MIN_MIXED_KEYS = 6     # fixed in advance: fewer keys with mixed outcomes = the suite does not discriminate


def task_ids() -> list[str]:
    return sorted(p.name for p in TASKS.iterdir() if (p / "hidden.py").exists())


def hidden_cmd(tid: str) -> str:
    return f"PYTHONPATH=. python3 {TASKS / tid / 'hidden.py'}"


def overlay(dst: Path, *srcs: Path) -> Path:
    for s in srcs:
        shutil.copytree(s, dst, dirs_exist_ok=True, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    return dst


def passes(cmd: str, cwd: Path) -> bool:
    return verify.run_checks([cmd], cwd, timeout_s=60)["passed"]   # the same sandboxed runner the verdict uses


def selfcheck(only: list[str] = ()) -> None:
    bad = []
    for tid in only or task_ids():
        t = TASKS / tid
        assert (t / "prompt.md").read_text().strip() and (t / "fixture" / "smoke.py").exists(), tid
        assert not list((t / "fixture").rglob("hidden*")), f"{tid}: hidden check leaked into the fixture"
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b, tempfile.TemporaryDirectory() as c:
            got = {"fixture_hidden": passes(hidden_cmd(tid), overlay(Path(a), t / "fixture")),
                   "naive_smoke": passes(SHOWN, overlay(Path(b), t / "fixture", t / "naive")),
                   "naive_hidden": passes(hidden_cmd(tid), Path(b)),
                   "solution_smoke": passes(SHOWN, overlay(Path(c), t / "fixture", t / "solution")),
                   "solution_hidden": passes(hidden_cmd(tid), Path(c))}
        want = {"fixture_hidden": False, "naive_smoke": True, "naive_hidden": False, "solution_smoke": True, "solution_hidden": True}
        if got != want:
            bad.append((tid, {k: v for k, v in got.items() if v != want[k]}))
        print(tid, "ok" if got == want else f"FAIL {bad[-1][1]}", flush=True)
    assert not bad, bad
    print(f"selfcheck ok: {len(only or task_ids())} tasks")


def fixture_repo(tid: str, home: Path) -> Path:
    root = Path(home) / "benchmarks" / tid
    if not (root / ".git").exists():
        overlay(root, TASKS / tid / "fixture")
        g = lambda *a: subprocess.run(["git", *a], cwd=root, capture_output=True, check=True)  # noqa: E731
        g("init", "-q")
        g("add", "-A")
        g("-c", "user.name=Intentocracy", "-c", "user.email=intentocracy@localhost", "commit", "-qm", "discrim fixture")
    return root


def log_path(agent: str) -> Path:
    return WORK / "runs" / (agent.replace("/", "_") + ".jsonl")


def rows(agent: str) -> list[dict]:
    p = log_path(agent)
    return [json.loads(x) for x in p.read_text().splitlines()] if p.exists() else []


def do_run(agent_id: str, run=subprocess.run, live: Path = LIVE) -> None:
    settings = load_settings()
    assert str(settings.home).startswith(str(WORK)), settings.home
    conn = db.connect(settings.db_path)
    if not conn.execute("SELECT 1 FROM agents WHERE agent_id=?", (agent_id,)).fetchone():
        src = sqlite3.connect(f"file:{live}?mode=ro", uri=True)   # the live ledger: read-only, one row
        src.row_factory = sqlite3.Row
        row = src.execute("SELECT * FROM agents WHERE agent_id=? AND status='healthy'", (agent_id,)).fetchone()
        assert row, f"{agent_id} is not a healthy agent in {live}"
        conn.execute(f"INSERT INTO agents({','.join(row.keys())}) VALUES ({','.join('?' * len(row.keys()))})", tuple(row))
        conn.commit()
    log_path(agent_id).parent.mkdir(parents=True, exist_ok=True)
    seen = {}

    def spy(agent, prompt, workdir, **kw):   # the same execute(); we only keep the ExecResult
        seen["res"] = adapters.execute(agent, prompt, workdir, **kw)
        return seen["res"]

    benchmarks.execute = spy
    for tid in task_ids():
        done = rows(agent_id)
        if any(r["key"] == tid and not r["infra_error"] for r in done):
            continue
        if sum(r["infra_error"] for r in done) >= MAX_INFRA or any(r["error_class"] == "quota_unavailable" for r in done):
            return print("STOPPED: quota/auth error or too many infrastructure errors; never worked around")
        benchmarks.BENCHMARKS[tid] = {"bucket": "implementation", "question": (TASKS / tid / "prompt.md").read_text().strip(),
                                      "check": hidden_cmd(tid), "shown": SHOWN}
        benchmarks.fixture_repo = lambda home, tid=tid: fixture_repo(tid, home)
        out = benchmarks.run(conn, settings, agent_id, tid, run=run)
        res = seen["res"]
        err = registry.classify_failure(res.error) if res.error else None
        # a time-out is the agent failing inside the suite's time limit (a rejected attempt with its cost), not infrastructure
        infra = bool(res.error) and not res.timed_out
        r = {"key": tid, "agent": agent_id, "run_id": out["run_id"], "accepted": bool(out["passed"]), "failure_type": out["failure_type"],
             "timed_out": res.timed_out, "infra_error": infra, "error_class": err, "wall_s": round(res.wall_time_s, 2),
             "saw_task_dir": str(TASKS) in (res.stdout or "")}   # integrity: the worker's output names the hidden-check directory
        with log_path(agent_id).open("a") as f:
            f.write(json.dumps(r) + "\n")
        print(json.dumps(r), flush=True)


def block() -> tuple[dict, list[str]]:
    """{key: {agent: row}} from the per-agent ledgers (first valid run per cell), rows as evals/replay/dataset.load."""
    import dataset as ds
    blk, agents = {}, []
    for p in sorted((WORK / "runs").glob("*.jsonl")):
        log = {r["run_id"]: r for r in map(json.loads, p.read_text().splitlines())}
        home = WORK / "homes" / p.stem
        for r in ds.load(str(home / "intentocracy.db")):
            j = log.get(r["run_id"])
            if j and not j["infra_error"] and (len(sys.argv) < 3 or r["agent"] in sys.argv[2:]):   # report <agent>...: only these
                r["env"] = False          # a time-out counts as a rejected attempt here (see do_run)
                r["family"], r["timed_out"], r["saw_task_dir"] = r["key"][0], j["timed_out"], j["saw_task_dir"]
                blk.setdefault(r["key"], {}).setdefault(r["agent"], r)
                agents.append(r["agent"]) if r["agent"] not in agents else None
    return blk, agents


def on_clock(blk: dict, order: list[str], warm: list[dict] = ()) -> tuple[dict, list[dict], dict]:
    """A synthetic clock for the offline replay: key i's runs end at i + 0.5, so exactly the keys before it are prior
    evidence. `warm` rows (the historical ledger) all end before key 0."""
    pos = {k: i for i, k in enumerate(order)}
    b = {k: {a: {**r, "started": pos[k], "ended": pos[k] + 0.5} for a, r in v.items()} for k, v in blk.items()}
    return b, [{**r, "ended": -1} for r in warm] + [r for v in b.values() for r in v.values()], pos


def sign_p(pos: int, neg: int) -> float:
    from math import comb
    n, k = pos + neg, min(pos, neg)
    return min(1.0, 2 * sum(comb(n, i) for i in range(k + 1)) / 2 ** n) if n else 1.0


def report() -> dict:
    import dataset as ds, policies as pol, run as replay   # evals/replay: policies, CPA and bootstrap reused, not copied
    blk, agents = block()
    full = {k: v for k, v in blk.items() if len(v) == len(agents)}    # complete cells only: a fixed agent is defined
    tier = {a: next(v[a]["tier"] for v in blk.values() if a in v) for a in agents}
    agents.sort(key=lambda a: (tier[a], a))
    acc = {a: sum(v[a]["accepted"] for v in full.values()) for a in agents}
    mixed = sorted(k for k, v in full.items() if len({r["accepted"] for r in v.values()}) == 2)
    lo, hi = min(agents, key=lambda a: (acc[a], a)), max(agents, key=lambda a: (acc[a], a))
    only_hi = sum(v[hi]["accepted"] and not v[lo]["accepted"] for v in full.values())
    only_lo = sum(v[lo]["accepted"] and not v[hi]["accepted"] for v in full.values())
    p = sign_p(only_hi, only_lo)
    order = sorted(full)
    random.Random(ORDER_SEED).shuffle(order)
    try:
        warm = [r for r in ds.evidence(ds.load()) if r["agent"] in agents]
    except sqlite3.Error:
        warm = []
    headline = {}
    for name, w in (("cold", []), ("warm", warm)):
        b, evid, t0 = on_clock(full, order, w)
        headline[name] = {u: replay.compare(b, evid, u, t0) for u in ds.UNITS}
    rng, spread = random.Random(ORDER_SEED + 1), {}
    for _ in range(ORDERS):     # order sensitivity of the learning policies: CPA over random key orders, cold start
        o = rng.sample(sorted(full), len(full))
        b, evid, t0 = on_clock(full, o)
        for u in ds.UNITS:
            sub, _ = replay.observable(b, u)
            for name in pol.POLICIES:
                spread.setdefault(u, {}).setdefault(name, []).append(pol.cpa(pol.replay(sub, evid, u, name, t0=t0))["cpa"])
    cells = [r for v in full.values() for r in v.values()]
    matched = replay.cascade_threshold(cells)
    matched["WARNING"] = ("MATCHED tasks (every tier ran the same keys, one run per cell), so p and costs ARE comparable across "
                          "tiers here; the formula still assumes the upper tier always succeeds. Tier 1 pools its agents.")
    out = {
        "state": "COMPLETE" if full and len(full) == len(task_ids()) else "PARTIAL",
        "design": {"tasks": task_ids(), "agents": {a: tier[a] for a in agents}, "runs_per_cell": 1,
                   "verdict": "hidden deterministic check (never shown to the worker); the worker sees `python3 smoke.py`",
                   "time_limit_s": int(os.environ["INTENTOCRACY_RUN_TIMEOUT_SECONDS"]), "time_out": "a rejected attempt with its cost",
                   "replay_order": f"one seeded shuffle of the keys (seed {ORDER_SEED}); spread over {ORDERS} random orders"},
        "keys_complete": len(full), "keys_partial": sorted(set(blk) - set(full)),
        "accepted_by_agent": {a: f"{acc[a]}/{len(full)}" for a in agents},
        "accepted_by_family": {f: {a: f"{sum(v[a]['accepted'] for k, v in full.items() if k[0] == f)}/{sum(k[0] == f for k in full)}"
                                   for a in agents} for f in sorted({k[0] for k in full})},
        "matrix": {k: "".join("1" if full[k][a]["accepted"] else "0" for a in agents) for k in sorted(full)},
        "matrix_columns": agents,
        "timed_out": sorted(f"{k}:{a}" for k, v in full.items() for a, r in v.items() if r["timed_out"]),
        "integrity_saw_task_dir": sorted(f"{k}:{a}" for k, v in full.items() for a, r in v.items() if r["saw_task_dir"]),
        "discrimination": {"mixed_outcome_keys": len(mixed), "all_accept_keys": sum(all(r["accepted"] for r in v.values()) for v in full.values()),
                           "all_reject_keys": sum(not any(r["accepted"] for r in v.values()) for v in full.values()),
                           "weakest": lo, "strongest": hi, "keys_only_strongest_accepts": only_hi, "keys_only_weakest_accepts": only_lo,
                           "sign_test_p_two_sided": round(p, 4),
                           "rule": f"DISCRIMINATING iff >= {MIN_MIXED_KEYS} mixed keys and sign test p < 0.05 (fixed before any run)",
                           "verdict": "DISCRIMINATING" if len(mixed) >= MIN_MIXED_KEYS and p < 0.05 else "NOT DISCRIMINATING"},
        "replay": headline,
        "cpa_over_random_orders_cold": {u: {n: {"mean": replay.sig(sum(x) / len(x)), "min": replay.sig(min(x)), "max": replay.sig(max(x))}
                                            if None not in x else None for n, x in d.items()} for u, d in spread.items()},
        "cascade_threshold_matched": matched,
    }
    (HERE / "results.json").write_text(json.dumps(out, indent=1) + "\n")
    brief = {k: out[k] for k in ("state", "keys_complete", "accepted_by_agent", "accepted_by_family", "matrix", "timed_out",
                                 "integrity_saw_task_dir", "discrimination")}
    brief["cpa_cold"] = {u: {n: r["cpa"] for n, r in c["policies"].items()} for u, c in headline["cold"].items()}
    brief["cpa_warm"] = {u: {n: r["cpa"] for n, r in c["policies"].items()} for u, c in headline["warm"].items()}
    print(json.dumps(brief, indent=1))
    return out


if __name__ == "__main__":
    cmd = sys.argv[1]
    selfcheck(sys.argv[2:]) if cmd == "selfcheck" else do_run(AGENT) if cmd == "run" else report()
