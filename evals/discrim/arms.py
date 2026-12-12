"""What does the pipeline around one fixed model cost or save? Three arms on the same 8 discrim tasks, claude@haiku.

  bare      the raw task text, no mandate, the CLI's default tool set (still --safe-mode: the user's own hooks and
            CLAUDE.md are NOT loaded, so a truly "normal" call would carry more than this arm)
  pipeline  the mandate + reduced tool set, as benchmarks.run sends it. Reused from the discrim run: no new worker runs
  context   pipeline + what the live orchestrator's Context Compiler adds: project state, selected skills, vault notes

  uv run python evals/discrim/arms.py run bare      # 8 worker runs, resumable
  uv run python evals/discrim/arms.py run context   # 8 worker runs, resumable
  uv run python evals/discrim/arms.py report        # -> arms_results.json
"""
import json, os, statistics, sys
from pathlib import Path

AGENT = "claude:default@haiku"
KEYS = ["a2", "a4", "a6", "a8", "b2", "b4", "b6", "b8"]   # fixed by rule (even ids of families a and b), not by outcome
BASE = Path.home() / ".cache"
HOME = lambda arm: BASE / ("intentocracy-discrim" if arm == "pipeline" else f"intentocracy-discrim-arms/{arm}")  # noqa: E731
CMD, ARM = sys.argv[1], (sys.argv[2] if len(sys.argv) > 2 else "pipeline")
os.environ["DISCRIM_WORK"] = str(HOME(ARM))
sys.argv = [sys.argv[0], "run", AGENT]        # run.py derives its isolated home from argv at import
sys.path.insert(0, str(Path(__file__).resolve().parent))
import run as R  # noqa: E402
from intentocracy import adapters, context, db, mandate, skills  # noqa: E402
from intentocracy.config import load_settings  # noqa: E402


def do_run() -> None:
    assert ARM in ("bare", "context"), ARM
    cur, fixture = {}, R.fixture_repo

    def fixture_repo(tid, home):
        cur["tid"] = tid
        return fixture(tid, home)

    R.fixture_repo, R.task_ids = fixture_repo, lambda: KEYS
    if ARM == "bare":
        R.benchmarks.autocompact.render = lambda conn, m: (R.TASKS / cur["tid"] / "prompt.md").read_text().strip()
        orig = adapters.Claude.command

        def command(self, *a, **kw):
            cmd = orig(self, *a, **kw)
            i = cmd.index("--tools")
            del cmd[i:i + 2]
            return cmd
        adapters.Claude.command = command
    else:
        settings = load_settings()
        conn = db.connect(settings.db_path)
        skills.discover_skills(conn, roots=skills.SKILL_ROOTS)   # the user's real skill roots, as the live daemon scans them
        build = mandate.build_mandate

        def build_mandate(**kw):
            repo = fixture(cur["tid"], settings.home)
            ctx = context.compile_context(conn, text=kw["intent"]["desired_outcome"], project={
                "path": str(repo), "name": cur["tid"], "project_id": None, "git_sha": "fixture", "stage": None, "dominant_language": "python"})
            with (HOME(ARM) / "context.jsonl").open("a") as f:
                f.write(json.dumps({"key": cur["tid"], "skills": [s["name"] for s in ctx["skills"]], "notes": len(ctx["notes"]),
                                    "lessons": len(ctx["lessons"]), "tokens_estimate": ctx["tokens_estimate"]}) + "\n")
            return build(**kw, skills=[s["name"] for s in ctx["skills"]],   # the same inputs orchestrator.execute passes
                         extra_inputs=[{"type": "project_state", "text": ctx["project_state"]}]
                         + [{"type": "skill", **s} for s in ctx["skill_fragments"]] + [{"type": "knowledge", **n} for n in ctx["notes"]])
        mandate.build_mandate = build_mandate
    R.do_run(AGENT)


def cells(arm: str) -> dict:
    import dataset as ds
    work = HOME(arm)
    log = {r["run_id"]: r for r in map(json.loads, (work / "runs" / f"{AGENT}.jsonl").read_text().splitlines()) if not r["infra_error"]}
    out = {}
    for r in ds.load(str(work / "homes" / AGENT / "intentocracy.db")):
        if r["run_id"] in log and r["key"] in KEYS:
            out.setdefault(r["key"], r)
    return out


def report() -> dict:
    arms = {a: cells(a) for a in ("bare", "pipeline", "context") if (HOME(a) / "runs" / f"{AGENT}.jsonl").exists()}
    summary = {a: {"runs": len(c), "accepted": sum(r["accepted"] for r in c.values()),
                   **{u: round(sum(r["cost"][u] for r in c.values()) / max(1, sum(r["accepted"] for r in c.values())), 4)
                      for u in ("tok", "usd", "wall")}} for a, c in arms.items()}
    paired = {}
    for a in arms:
        if a == "pipeline":
            continue
        keys = [k for k in KEYS if k in arms[a] and k in arms["pipeline"]]
        for u in ("tok", "usd", "wall"):
            rel = [arms[a][k]["cost"][u] / arms["pipeline"][k]["cost"][u] - 1 for k in keys]
            paired.setdefault(f"{a}_vs_pipeline", {})[u] = {
                "pairs": len(keys), "median_relative_diff": round(statistics.median(rel), 4) if rel else None,
                "higher": sum(x > 0 for x in rel), "lower": sum(x < 0 for x in rel),
                "sign_test_p": round(R.sign_p(sum(x > 0 for x in rel), sum(x < 0 for x in rel)), 4)}
    ctx_log = HOME("context") / "context.jsonl"
    out = {"design": {"agent": AGENT, "keys": KEYS, "runs_per_cell": 1, "per_accepted": "SUM(cost of all runs in the arm) / COUNT(accepted)",
                      "units": "tok = router-weighted tokens; usd = list-price-EQUIVALENT; wall = seconds",
                      "limits": "n=8, one run per cell; the pipeline arm ran hours earlier beside other agents (wall not comparable); "
                                "skill selection ran without embedder or Ollaya (text match only)"},
           "per_accepted": summary, "paired": paired,
           "accepted_by_key": {k: {a: c[k]["accepted"] for a, c in arms.items() if k in c} for k in KEYS},
           "context_added": [json.loads(x) for x in ctx_log.read_text().splitlines()] if ctx_log.exists() else []}
    (Path(__file__).resolve().parent / "arms_results.json").write_text(json.dumps(out, indent=1) + "\n")
    print(json.dumps(out, indent=1))
    return out


if __name__ == "__main__":
    do_run() if CMD == "run" else report()
