"""Paired replication of the `--tools` claim (docs/EVALUATION.md: -68% tokens, outcomes unchanged, n=1 per task).
8 benchmark keys x 2 arms x 1 run, claude:default@haiku, through benchmarks.run (real mandate, worktree, check, usage parsing).
CONTROL drops the `--tools` pair from adapters.Claude.command by monkeypatch; TREATMENT is the code as it stands.

  uv run python evals/toolset/run.py run      # spends worker runs; resumable, skips finished (key, arm)
  uv run python evals/toolset/run.py report   # runs.jsonl -> results.json
  uv run python evals/toolset/run.py selftest # no worker runs: fake runtime + statistics check

State lives in $TOOLSET_WORK (default evals/toolset/.work, git-ignored), never in ~/.intentocracy.
"""
import hashlib, json, math, os, statistics, subprocess, sys
from itertools import product
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORK = Path(os.environ.get("TOOLSET_WORK", HERE / ".work")).resolve()
os.environ["INTENTOCRACY_HOME"] = str(WORK / "home")          # set before the project reads it
os.environ["INTENTOCRACY_VAULT"] = str(WORK / "no-vault")
os.environ["INTENTOCRACY_EMBEDDING_BACKEND"] = "none"
sys.path[:0] = [str(HERE.parents[1] / "src"), str(HERE.parent / "discrim")]

import benchmarks  # noqa: E402  (evals/discrim/benchmarks.py)
import tasks  # noqa: E402  (evals/toolset/tasks.py)
from intentocracy import adapters, db, registry  # noqa: E402
from intentocracy.config import load_settings  # noqa: E402

# Fixed in advance. note(imara): PENDING scale-up = more keys (20 mut + 12 hard exist) and >1 run per cell; 8 pairs is a pilot.
KEYS = ["mut-00", "mut-05", "mut-10", "mut-15", "hard-00", "hard-03", "hard-06", "hard-09"]
AGENT = "claude:default@haiku"   # note(imara): PENDING other runtimes: opencode and codex have no verified equivalent flag.
ARMS = ("control", "treatment")
MAX_RUNS, MAX_RETRIES = 16, 2
WEIGHTS = {"fresh": 0.4, "cache_write": 0.4, "output": 0.8, "cache_read": 0.05}   # router cost_weights; cache write as fresh
COMPONENTS = tuple(WEIGHTS)
LOG = WORK / "runs.jsonl"


def rows():
    return [json.loads(x) for x in LOG.read_text().splitlines()] if LOG.exists() else []


def set_arm(arm, orig=adapters.Claude.command):
    def command(self, *a, **kw):
        cmd = orig(self, *a, **kw)
        if arm == "control":   # the default tool set: no --tools flag at all
            i = cmd.index("--tools")
            del cmd[i:i + 2]
        return cmd
    adapters.Claude.command = command


def one(conn, settings, key, arm, run):
    seen = {}

    def spy(agent, prompt, workdir, **kw):   # same execute(), we only keep the ExecResult and the flag that was sent
        cmd = adapters.ADAPTERS["claude"].command(agent, prompt, workdir, kw["write"], None, kw["timeout_s"])
        seen["tools_flag"] = cmd[cmd.index("--tools") + 1] if "--tools" in cmd else None
        seen["res"] = adapters.execute(agent, prompt, workdir, **kw)
        return seen["res"]

    set_arm(arm)
    benchmarks.execute, benchmarks.BENCHMARKS, benchmarks.fixture_repo = spy, tasks.BENCHMARKS, tasks.fixture_repo
    out = benchmarks.run(conn, settings, AGENT, key, run=run)
    res, u = seen["res"], seen["res"].usage or {}
    (WORK / "raw").mkdir(exist_ok=True)
    (WORK / "raw" / f"{key}.{arm}.{len(rows())}.json").write_text(res.stdout or "")   # scratch only, never reported
    err_class = registry.classify_failure(res.error) if res.error else None
    infra = bool(res.error) and not res.timed_out and (err_class in ("quota_unavailable", "temporarily_failed") or not u)
    return {"key": key, "arm": arm, "accepted": bool(out["passed"]), "failure_type": out["failure_type"],
            "fresh": u.get("input_fresh_tokens"), "cache_read": u.get("cache_read_tokens"),
            "cache_write": u.get("cache_write_tokens"), "output": u.get("output_tokens"),
            "model_calls": u.get("model_calls"),
            # note(imara): INCONCLUSIVE tool calls: `claude --output-format json` reports num_turns only, no tool-call count.
            "tool_calls": u.get("tool_calls"),
            "permission_denials": u.get("permission_denials"), "wall_s": round(res.wall_time_s, 2),
            "list_price_equivalent_usd": u.get("monetary_estimated_usd"), "usage_partial": bool(u.get("usage_partial")),
            "timed_out": res.timed_out, "tools_flag": seen["tools_flag"], "infra_error": infra, "error_class": err_class}


def do_run(run=subprocess.run):
    WORK.mkdir(parents=True, exist_ok=True)
    settings = load_settings()
    assert str(settings.home).startswith(str(WORK)), settings.home
    conn = db.connect(settings.db_path)
    if not conn.execute("SELECT 1 FROM agents WHERE agent_id=?", (AGENT,)).fetchone():
        t = db.now()
        conn.execute("""INSERT INTO agents(agent_id, adapter, display_name, provider, model, enforces, healthy, status,
                        status_reason, last_seen, created_at) VALUES (?,?,?,?,?,?,1,'healthy','toolset eval',?,?)""",
                     (AGENT, "claude", AGENT, "anthropic", "haiku", db.dumps(["read", "write"]), t, t))
        conn.commit()
    for i, key in enumerate(KEYS):
        for arm in (ARMS if i % 2 == 0 else ARMS[::-1]):   # arm order alternates across keys
            done = rows()
            if any(r["key"] == key and r["arm"] == arm and not r["infra_error"] for r in done):
                continue
            if any(r["error_class"] == "quota_unavailable" for r in done):
                # note(imara): BLOCKED quota/credit/auth error from the CLI stops the experiment; never worked around.
                return print("BLOCKED: quota/credit/auth error class recorded; not continuing")
            if len(done) >= MAX_RUNS + MAX_RETRIES or sum(r["infra_error"] for r in done) > MAX_RETRIES:
                return print("STOPPED: run cap reached")
            r = one(conn, settings, key, arm, run)
            with LOG.open("a") as f:
                f.write(json.dumps(r) + "\n")
            print(json.dumps({k: r[k] for k in ("key", "arm", "accepted", "wall_s", "infra_error", "error_class")}), flush=True)
            if r["error_class"] == "quota_unavailable":
                return print("BLOCKED: quota/credit/auth error class; stopping")


def sign_test(d):
    """Exact two-sided sign test; zeros dropped."""
    pos, neg = sum(x > 0 for x in d), sum(x < 0 for x in d)
    n, k = pos + neg, min(pos, neg)
    p = min(1.0, 2 * sum(math.comb(n, i) for i in range(k + 1)) / 2 ** n) if n else 1.0
    return {"n_nonzero": n, "positive": pos, "negative": neg, "p_two_sided": round(p, 4)}


def wilcoxon(d):
    """Exact two-sided Wilcoxon signed-rank by enumerating all 2^n sign assignments; zeros dropped, ties get mean ranks."""
    d = [x for x in d if x]
    if not d:
        return {"n_nonzero": 0, "W_plus": 0, "p_two_sided": 1.0}
    a = sorted(abs(x) for x in d)
    rank = {v: statistics.mean(i + 1 for i, y in enumerate(a) if y == v) for v in set(a)}
    r = [rank[abs(x)] for x in d]
    w, mid = sum(ri for ri, x in zip(r, d) if x > 0), sum(r) / 2
    hits = sum(abs(sum(ri for ri, s in zip(r, signs) if s) - mid) >= abs(w - mid) - 1e-9 for signs in product((0, 1), repeat=len(r)))
    return {"n_nonzero": len(d), "W_plus": w, "p_two_sided": round(hits / 2 ** len(r), 4)}


def weighted(r):
    return round(sum(WEIGHTS[c] * (r[c] or 0) for c in COMPONENTS), 1)


def raw_total(r):
    return sum(r[c] or 0 for c in COMPONENTS)   # recomputed from components, not the CLI's own total


def report():
    all_rows = rows()
    valid = {(r["key"], r["arm"]): r for r in all_rows if not r["infra_error"]}   # last valid run per cell
    arms = {}
    for arm in ARMS:
        rs = [valid[(k, arm)] for k in KEYS if (k, arm) in valid]
        acc = sum(r["accepted"] for r in rs)
        per = lambda v: round(v / acc, 2) if acc else None  # noqa: E731  cost of failures is paid by the accepted ones
        usd = [r["list_price_equivalent_usd"] for r in rs]
        arms[arm] = {"runs": len(rs), "accepted": acc,
                     "component_sums": {c: sum(r[c] or 0 for r in rs) for c in COMPONENTS},
                     "raw_tokens_sum": sum(map(raw_total, rs)), "weighted_tokens_sum": round(sum(map(weighted, rs)), 1),
                     "wall_s_sum": round(sum(r["wall_s"] for r in rs), 2),
                     "model_calls_sum": sum(r["model_calls"] or 0 for r in rs),
                     "list_price_equivalent_usd_sum": round(sum(usd), 4) if all(x is not None for x in usd) else None,
                     "per_accepted": {"weighted_tokens": per(sum(map(weighted, rs))), "raw_tokens": per(sum(map(raw_total, rs))),
                                      "wall_s": per(sum(r["wall_s"] for r in rs)),
                                      "list_price_equivalent_usd": round(sum(usd) / acc, 4) if acc and all(x is not None for x in usd) else None}}
    pairs = [k for k in KEYS if all((k, a) in valid for a in ARMS)]
    metrics = {"weighted_tokens": weighted, "raw_tokens": raw_total, "wall_s": lambda r: r["wall_s"],
               "model_calls": lambda r: r["model_calls"] or 0, **{c: (lambda r, c=c: r[c] or 0) for c in COMPONENTS}}
    paired = {}
    for name, f in metrics.items():
        d = [round(f(valid[(k, "treatment")]) - f(valid[(k, "control")]), 2) for k in pairs]
        rel = [round(f(valid[(k, "treatment")]) / f(valid[(k, "control")]) - 1, 4) for k in pairs if f(valid[(k, "control")])]
        paired[name] = {"diff_treatment_minus_control": dict(zip(pairs, d)), "median_diff": statistics.median(d) if d else None,
                        "median_relative_diff": statistics.median(rel) if rel else None,
                        "sign_test": sign_test(d), "wilcoxon_signed_rank": wilcoxon(d)}
    discordant = {k: {a: valid[(k, a)]["accepted"] for a in ARMS} for k in pairs
                  if valid[(k, "control")]["accepted"] != valid[(k, "treatment")]["accepted"]}
    blocked = any(r["error_class"] == "quota_unavailable" for r in all_rows)
    c, t = arms["control"], arms["treatment"]
    ratio = lambda a, b: round(a / b - 1, 4) if a and b else None  # noqa: E731
    out = {
        "state": "BLOCKED" if blocked else "COMPLETE" if len(pairs) == len(KEYS) else "PARTIAL",
        "design": {"agent": AGENT, "keys": KEYS, "arms": {"control": "no --tools flag (CLI default tool set)",
                   "treatment": "--tools " + adapters.CLAUDE_TOOLS + ",Edit,Write (all 8 keys are write tasks)"},
                   "runs_per_cell": 1, "arm_order": "control first on even key index, treatment first on odd",
                   "weights": WEIGHTS, "adapters_py_sha256_16": hashlib.sha256(Path(adapters.__file__).read_bytes()).hexdigest()[:16],
                   "claude_cli": subprocess.run(["claude", "--version"], capture_output=True, text=True).stdout.strip()},
        "worker_runs_spent": len(all_rows), "infra_error_runs": sum(r["infra_error"] for r in all_rows), "complete_pairs": len(pairs),
        "arms": arms,
        "aggregate_relative_change_treatment_vs_control": {
            "weighted_tokens_per_accepted": ratio(t["per_accepted"]["weighted_tokens"], c["per_accepted"]["weighted_tokens"]),
            "raw_tokens_per_accepted": ratio(t["per_accepted"]["raw_tokens"], c["per_accepted"]["raw_tokens"]),
            "wall_s_per_accepted": ratio(t["per_accepted"]["wall_s"], c["per_accepted"]["wall_s"]),
            "list_price_equivalent_usd_per_accepted": ratio(t["per_accepted"]["list_price_equivalent_usd"], c["per_accepted"]["list_price_equivalent_usd"])},
        "paired": paired,
        "discordant_acceptance": discordant,
        "acceptance_verdict": "INCONCLUSIVE: 8 pairs cannot show the acceptance rates are equal; "
                              + (f"{len(discordant)} key(s) differ between arms" if discordant else "no key differed between arms in this sample"),
        "power_note": "n=8 pairs, one run per cell: the smallest possible two-sided p is 0.0078 (all 8 one way); "
                      "a non-significant difference is not equivalence. Run-to-run variance within a cell is unmeasured.",
        "tool_calls": "not exposed by `claude --output-format json` (num_turns is reported as model_calls); null per run",
        "rows": [{k: v for k, v in r.items()} | {"weighted_tokens": weighted(r), "raw_tokens": raw_total(r)} for r in all_rows],
    }
    (HERE / "results.json").write_text(json.dumps(out, indent=1) + "\n")
    print(json.dumps({k: out[k] for k in ("state", "worker_runs_spent", "complete_pairs", "arms",
                                           "aggregate_relative_change_treatment_vs_control", "discordant_acceptance")}, indent=1))
    print(json.dumps({m: {k: v for k, v in p.items() if k != "diff_treatment_minus_control"} for m, p in paired.items()}, indent=1))


def selftest():
    assert sign_test([-1] * 8)["p_two_sided"] == round(2 / 256, 4)
    assert sign_test([1, -1, 0])["p_two_sided"] == 1.0
    assert wilcoxon([-1, -2, -3, -4, -5, -6, -7, -8]) == {"n_nonzero": 8, "W_plus": 0, "p_two_sided": round(2 / 256, 4)}
    assert wilcoxon([1, -2, -3, -4, -5, -6, -7, -8])["p_two_sided"] == round(4 / 256, 4)   # W+=1: {0,1,35,36}
    assert wilcoxon([1, -1])["p_two_sided"] == 1.0
    sent = []

    def fake(cmd, **kw):   # an injected runtime: execute() never starts the CLI
        sent.append("--tools" in cmd)
        return subprocess.CompletedProcess(cmd, 0, json.dumps({"result": json.dumps({"STATUS": "DONE", "RESULT": "x"}), "num_turns": 2,
                                           "usage": {"input_tokens": 10, "cache_creation_input_tokens": 3, "cache_read_input_tokens": 100, "output_tokens": 5}}), "")
    do_run(run=fake)
    rs = rows()
    assert len(rs) == 16 and sent == [r["arm"] == "treatment" for r in rs], sent
    assert [r["arm"] for r in rs[:4]] == ["control", "treatment", "treatment", "control"]
    assert all(r["tools_flag"] == (adapters.CLAUDE_TOOLS + ",Edit,Write" if r["arm"] == "treatment" else None) for r in rs)
    assert weighted(rs[0]) == 0.4 * 13 + 0.8 * 5 + 0.05 * 100 and raw_total(rs[0]) == 118
    print("selftest ok")


if __name__ == "__main__":
    {"run": do_run, "report": report, "selftest": selftest}[sys.argv[1]]()
