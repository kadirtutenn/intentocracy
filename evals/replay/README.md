# evals/replay: offline replay base for router research

Pure offline computation on a READ-ONLY copy of the historical ledger (`~/hilren-livetest-backup/dot-intentocracy/intentocracy.db`,
override with `INTENTOCRACY_REPLAY_DB`). No model calls, no writes to any ledger, no task text on disk (ids and aggregates only).

| file | what it does |
|---|---|
| `dataset.py` | loads runs as plain rows; `full_information_block` (benchmark keys >= 2 agents ran, first run per agent x key, ENVIRONMENT and planner runs excluded); `complete_block` (every agent ran every key); `primary_decisions` (descriptive) |
| `src/intentocracy/prices.json` | list prices per model, USD per 1M tokens, each with `source` and `checked`; `null` = UNKNOWN. Shipped in the package (one table for router and replay); read by `intentocracy.imara.price_of` / `usd` |
| `policies.py` | policies, chronological replay, CPA, paired bootstrap. `@register(name, observe=...)` is the extension point; `lambda_rule` calls the router's IMARA shadow rule (`intentocracy.imara.rule`) |
| `run.py` | runs everything, prints JSON, writes `results/*.json` |
| `selfcheck.py` | asserts on a synthetic block: cascade adds failed-attempt cost, CPA is a ratio of aggregates, no look-ahead, unknown stays unknown |

    uv run python evals/replay/selfcheck.py
    uv run python evals/replay/run.py        # -> results/baseline.json, cascade_threshold.json, time_to_outcome.json

**Metric.** CPA = SUM(cost of all attempts) / COUNT(accepted keys), in three separate units: router-weighted tokens
(`economics._attempt_cost`, cache write counted as fresh input), list-price USD, wall seconds. The key is the statistical
unit; CIs are a paired bootstrap over keys (2000 replicates, fixed seed) of each policy's CPA minus best-fixed.

**Hindsight / in-sample (bounds, not evidence of improvement).** `oracle` (per-key best) and `best_fixed` (the agent
with the lowest CPA on these same keys). Every other policy uses only runs that ended before the key's first run.
`cascade_threshold.json` and `time_to_outcome.json` are in-sample observational summaries of primary runs.

**Known limits.**
- The complete block is 31 keys x 7 agents, replayed in one batch on 2026-10-15, six of seven agents at tier 1, and
  acceptance is saturated (29..31 of 31). Policies can differ almost only in cost; nothing here tests escalation.
- Token and USD cost is unknown for every agy cell (no fresh-input count). Per unit, agents with any unknown cost are
  dropped and the drop is reported (`agents_dropped_unknown_cost`): tokens and USD compare 3 agents, wall compares 7.
- USD is list price. Subscription runs (claude, codex, agy) are list-price-EQUIVALENT, not money paid. A free-tier
  agent costs 0, so USD "best fixed" is the free agent with fewer accepted keys: the USD ranking is degenerate.
- codex and agy report no cache-write tokens: their USD is a lower bound. `claude@haiku` mapping is not certain.
- The `wide` block has no agent covering all keys, so it has no best-fixed and no CIs: descriptive only.
- Cascade threshold: tiers ran different, unmatched tasks (selection bias); it assumes the upper tier always succeeds.
- Each policy decides and is scored in the same unit; ties break by agent id.
- `lambda_rule` is the router's shadow rule (`intentocracy.imara`), not a result: in tokens it ties cheapest on all 31 keys;
  in USD it never ranks the free agent, so it cannot match the degenerate free-agent best-fixed. Its lambda here uses
  primary+replay+shadow evidence; the router's uses primary runs only.
