# `--tools` replication (paired, n=8)

Claim under test (docs/EVALUATION.md): passing `--tools Read,Grep,Glob,Bash,WebFetch,WebSearch[,Edit,Write]` to the
claude worker cuts tokens ~68% with unchanged outcomes (was n=1 per task, two tasks).

**Design (fixed before any run).** Keys `mut-00, mut-05, mut-10, mut-15, hard-00, hard-03, hard-06, hard-09`; agent
`claude:default@haiku`; CONTROL = no `--tools` flag (dropped by monkeypatching `adapters.Claude.command`), TREATMENT =
the code as it stands; one run per cell, arm order alternated across keys; 16 runs. Each run goes through
`benchmarks.run` (real mandate, detached worktree, deterministic check, `Claude.extract` usage) in an isolated
`INTENTOCRACY_HOME`. Cost per accepted outcome = SUM(cost of all runs in the arm) / COUNT(accepted).

**Result (2026-12-07, claude CLI 2.1.312, 16 runs, 0 retries).** Accepted 8/8 in both arms, no discordant key.
Weighted tokens per accepted outcome 9642 -> 4534 (-53%); raw tokens 102748 -> 35247 (-66%); list-price-equivalent
USD -44%. All 8 paired token differences are negative (exact sign test and Wilcoxon p = 0.0078, the minimum for n=8).
Wall seconds 15.9 -> 15.1 per accepted: INCONCLUSIVE (5 of 8 faster, sign p = 0.73). Output tokens and model calls:
INCONCLUSIVE. Acceptance equality: INCONCLUSIVE (8/8 vs 8/8 cannot establish equal rates; these keys are easy for haiku).

**Rerun.** `uv run python evals/toolset/run.py selftest` (no worker runs), then `run` (spends 16 haiku runs,
resumable), then `report` (writes `results.json`). State goes to `$TOOLSET_WORK` (default `evals/toolset/.work/`).

**Limits.** One run per cell, so within-cell variance is unmeasured; n=8 gives little power, and a non-significant
difference is not equivalence. One model, one runtime (opencode and codex have no verified equivalent flag), one tiny
fixture repo, short tasks (3-7 model calls): the saving is a fixed per-call overhead, so its relative size will differ
on long tasks. Tool-call counts are not exposed by `claude --output-format json`. The dollar figure is the CLI's own
list-price estimate, not a charge. Ceiling effect: no task failed, so harm to harder tasks is untested.
