# evals/discrim: a task suite on which agents differ

Why: on the old benchmark block every agent is accepted on 29..31 of 31 keys, so no routing policy can be told from
another (`evals/replay/README.md`). This suite is the missing precondition: matched tasks, real failures, tiers 1-4.

**Design (fixed before any worker run, 2026-12-07).**
- 24 tasks in three families, 8 each: `a*` implement from a dense written specification, `b*` debug a multi-file
  codebase with several interacting defects, `c*` extend a codebase under stated constraints.
- A task is a directory in `tasks/`: `prompt.md` (the whole task text), `fixture/` (the starting repository, with
  `smoke.py`), `hidden.py` (the verdict), `solution/` (reference), `naive/` (a hurried, incomplete answer).
- The worker sees the prompt and `python3 smoke.py`. The verdict is `hidden.py`, which the worker never sees: it lives
  outside the worker's repository, and the work directory is outside this repo (`~/.cache/intentocracy-discrim`).
- Fairness is checked, not assumed: `selfcheck` proves for every task that the untouched fixture FAILS the hidden
  check, the naive answer passes smoke but FAILS hidden, and the reference passes both, through the same sandboxed
  check runner the verdict uses.
- Agents: every agent that is healthy in the live registry (read-only): tier 1 `claude@haiku`, `codex@gpt-5.6-luna`;
  tier 2 `claude@sonnet`; tier 3 `claude@opus`; tier 4 `claude@fable`. One run per cell, time limit 600 s. A time-out
  is a rejected attempt with its cost; a provider/quota/auth error is infrastructure: retried up to 3 times per agent,
  then the agent stops. No task is added, dropped or edited after its first worker run.
- Decision rule: the suite is DISCRIMINATING iff at least 6 keys have mixed outcomes across agents AND the exact
  two-sided sign test between the agent with the most and the fewest accepted keys gives p < 0.05.
- Policies are those of `evals/replay/policies.py`, unchanged, replayed over the keys in one seeded order
  (cold start, and warm = the historical ledger as prior evidence), CPA with paired bootstrap CIs against the
  hindsight best fixed agent; plus the spread of CPA over 200 random key orders.

    uv run python evals/discrim/run.py selfcheck
    uv run python evals/discrim/run.py run 'claude:default@haiku'    # one process per agent; resumable
    uv run python evals/discrim/run.py report                        # -> results.json

**Limits (known before the run).**
- One run per cell: within-cell variance is unmeasured; a cell is one draw, not a rate.
- The tasks, hidden checks and references were written by Claude Opus 5.5 subagents (the tier-3 agent's model). This
  can favour claude models, opus most. No task was tuned on any worker's outcome.
- 24 keys: CIs are wide; only large differences can be shown.
- Small synthetic repositories, Python only, single-shot (no retry with feedback, no reviewer). Nothing here says how
  the agents rank on long real work.
- Workers run with the adapters as they stand (claude with the reduced tool set); codex and claude differ in harness,
  not only in model.
- USD is list price for subscription runs: list-price-EQUIVALENT, not money paid.

**Result (2026-12-07, PARTIAL: stopped early by the Sovereign to protect subscription quota).**
Runs finished: haiku 24/24 (21 accepted), sonnet 24/24 (23), codex-luna 19/24 (15), opus 9/24 (7), fable 5/24 (4).
No time-out, no infrastructure error, no worker output named the hidden-check directory. `results.json` holds the
block of the three agents with the most runs (19 complete keys: all of `a`, all of `b`, `c1`-`c3`).
- Verdict by the rule above: **NOT DISCRIMINATING** (5 mixed keys < 6; sonnet vs codex-luna 4:1, sign test p = 0.375).
  Accepted on the 19 keys: haiku 17, codex-luna 15, sonnet 18. Fourteen keys are accepted by all three, none rejected by all.
  The failures are in family `a` (a1, a5, a6, a8) and b2; family `b` is otherwise saturated.
- The unit decides the ranking. Cost per accepted outcome, fixed agent: weighted tokens haiku 29,770 / sonnet 17,390 /
  codex-luna 36,780; list-price-equivalent USD haiku 0.014 / sonnet 0.145 / codex-luna 0.023; wall seconds 88 / 61 / 208.
  In tokens the cheapest-tier policy is worse than fixed sonnet (paired bootstrap 95% CI of the CPA difference
  7,535..21,280, 19 keys, one seeded order); in USD haiku is ten times cheaper and nothing beats it.
  So the tier prior ("lower tier = cheaper") is wrong in the router's own token unit on matched tasks, and right in USD.
- Not shown: anything about tiers 3 and 4 (too few runs), any acceptance difference between haiku and sonnet (17 vs 18).

**Arms: what the pipeline around one fixed model changes (`arms.py`, 2026-12-07, haiku, keys a2 a4 a6 a8 b2 b4 b6 b8).**
`bare` = raw task text, CLI default tool set (still `--safe-mode`); `pipeline` = mandate + reduced tool set (the discrim
runs, reused). One run per cell, 8 new worker runs.
- Weighted tokens per accepted outcome: bare 42,799, pipeline 28,362 (-34%). Paired, bare is higher on 7 of 8 keys,
  median +93%; exact sign test p = 0.07, so NOT significant at 0.05 with n=8. List-price-equivalent USD 0.0175 vs 0.0138.
- Accepted: bare 8/8, pipeline 7/8 (a8). INCONCLUSIVE: one discordant key, one draw per cell. It is the wrong direction
  for the claim "outcomes unchanged" and is worth a repeat on a8.
- Wall: not comparable (the pipeline arm ran hours earlier beside four other agents).
- The `context` arm was NOT run: a dry run of the live Context Compiler (embedder and Ollaya on) selects 0 of 271
  skills, 0 notes and 0 lessons for all 8 tasks and adds ~18 tokens of project state. Skill and context selection has
  no effect to measure on this suite; the lessons table is empty.
