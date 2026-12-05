# Evaluation protocol (Core)

Main question: does mandate-based, evidence-driven routing reduce total cost per ACCEPTED outcome versus static agent selection, while preserving human control and risk constraints? A negative or null result is kept and reported as such.

| Claim | Instrument | Unit | Baseline | Reported |
|---|---|---|---|---|
| Classification is usable for routing scope | `evalkit.run("sizing", client)`; corpus `evals/sizing/build.py` (git history, labels from realized diff) | commit | deterministic path only (`client=None`) | size confusion, in-scope precision, false in-scope ids |
| Evidence routing vs static selection | `GET /economics/baseline` (`economics.baseline_report`) | key = benchmark id or task run by >=2 agents | `static:<agent>` per agent | accepted, tokens per accepted, `no_evidence_keys`; `descriptive_only` below 20 paired keys |
| M-size economic routing | `GET /economics/shadow` (`economics.shadow_report`) | routing decision | the routed pick | agree / disagree, no cost evidence; counterfactual outcomes are never imputed |

Rules: no look-ahead (estimates use runs that ended before the key); environment failures are excluded from agent economics; unknown cost is never imputed or ranked; cache reads are not fresh input; a result with fewer than the stated minimum keys is descriptive only; enforcement of anything is a Human Authority Gate, not a threshold.

## Measured so far (2026-10-14)
- sizing, 123 real commits (this repo): Ollaya complexity = 2 for 114/123 (S 36/38, M 37/41, L 41/44); AUC 0.485 vs realized size S vs M/L. With Ollaya down, size defaults to S for all, in-scope 0/123 (risk defaults medium). So today "S-sized" is a label, not a measurement; economic scope is effectively "rule-low-risk mutating".
- baseline, live ledger: 1 paired key (descriptive only; ledger has 19 runs). No claim possible yet. Next data need: a mutating, checkable task suite run across >=3 agents (>=20 keys).

## Paired baseline, mutating suite (2026-10-15)
Suite: `mut-00..mut-19` (`benchmarks.py`, removed 2026-12-05 with the Night Ministry; small edits judged by a deterministic python check on the produced tree, detached worktree, never applied). Run by haiku, codex gpt-5.6-luna, opencode big-pickle, agy default: 79/80 runs executed (one haiku key was already measured), 80/80 accepted.
- paired keys 22, `descriptive_only: false`. Static tokens per accepted: agy 31,675 · codex luna 80,752 · haiku 117,095 · big-pickle 159,402. Evidence-driven selection: 54,035 over 21 keys (1 key without evidence).
- **Result (negative for the router):** evidence selection beats three of four static agents but NOT the best static agent (agy, 31.7k vs 54.0k). The suite is at an acceptance ceiling (100% for every agent), so acceptance cannot discriminate and cost is the only signal.
- Caveats: tasks are easy and synthetic; token counters differ per runtime (cache/reasoning accounting), so cross-runtime token comparison is indicative only; the evidence estimate uses prior runs of any task (not bucket-matched) and early keys have few priors. No significance claim. Do not tune the router on this suite; a harder suite (acceptance below 100%) is the next data need.

## Harder suite `hard-00..hard-11` (2026-10-15)
Spec-heavy edits with stated edge cases (duration parser, semver compare, LRU, interval merge, quoted CSV, backoff, word wrap, account invariants, tokenizer, topo sort, retry decorator, money format); each check exercises every stated case and fails on the untouched fixture. Same four agents: 46/48 accepted (haiku, luna, agy 12/12; big-pickle 10/12, both failures MODEL).
- Combined with `mut-*`: 35 paired keys. Static tokens per accepted: agy 34,319 · luna 91,616 · haiku 126,608 · big-pickle 194,132 (31/33). Evidence selection 48,468 over 33 keys (2 without evidence).
- **Result unchanged (negative):** evidence routing does not beat the best static agent. The set is still near the acceptance ceiling (96%), so it separates agents on cost far more than on competence; it is not a capability ranking.
- Not acted on: no router retuning from this data (single synthetic task family, runtime-dependent token counters, evidence estimate not bucket-matched). A suite that actually splits acceptance (real repository tasks) is the remaining data need.

## agy model/effort variants and the cache-read correction (2026-10-15)
agy reports `total_tokens` WITHOUT cache reads (cache_read is a separate counter, ~80k per run for `default`), while claude/codex/opencode totals include cache. The earlier "agy is cheapest" (31.7k) was a counter artifact: input+cache+output for agy default is ~115k, on par with haiku (~129k). Compare cross-runtime only with cache-inclusive totals (below) and treat even those as indicative.

32 tasks (`mut-*` + `hard-*`) per agy variant, averages per run:
| variant | accepted | total (reported) | + cache read | output | wall |
|---|---|---|---|---|---|
| gemini-3.8-flash-low | 31/32 | 22.5k | 79.7k | 0.7k | 26 s |
| gemini-3.8-flash-medium | 31/32 | 25.0k | 87.6k | 2.5k | 39 s |
| gemini-3.8-flash-high | 34/34 | 30.5k | 109.6k | 5.4k | 59 s |
| default (resolves to high-class) | 32/32 | 34.3k | 114.8k | 6.2k | 64 s |
| claude-sonnet-4-6, claude-opus-4-6-thinking, gpt-oss-120b-medium | invalid | — | — | — | — |

The last three hit the account quota (HTTP 429, resets ~4.5 h) after the first few tasks; their errors were attributed TOOL instead of ENVIRONMENT because the adapter dropped agy's `error` text (fixed in `Agy.extract`, test added). Their 8–9 accepted runs are real; the other ~70 are provider rejections and must not be read as model failures. Re-attribution of the stored rows is a ledger edit awaiting approval.
- Finding: effort level, not model family, drives agy cost: flash-low is ~30% cheaper than default with one miss in 32. Not applied to routing (n=32 synthetic, single miss unexplained).

## Size predictor, out-of-sample (2026-10-15, `evals/sizing/heldout.py`)
Predictor: subject length in characters; threshold fixed from the train corpus only (this repo, 123 commits, T = 78 chars, train AUC 0.765). Held-out: six other repos of the same author (openship, lalalaya, bugunluk, QADIR-S, orlo, kitapp), 455 commits, labels from realized diffs.
- Pooled AUC 0.471 (chance); per repo 0.38-0.57. Precision of "S when <= T" 0.256 vs base rate 0.253 (no lift), recall 0.86.
- **Negative, kept:** the 0.77 on the train repo was a style artifact, as ADR-013 suspected. There is no validated size predictor. Held-out subjects are not stored; only aggregates are committed.
- Consequence: M-size scope stays defined by the realized diff, shadow routing stays recorded-only, `economics.size()` unchanged. Revisit only with a predictor that uses signal other than text length (e.g. files named in the task, project context) and clears held-out AUC >= 0.65 on >= 300 tasks.

## Real-repo suite: macOS UI backlog (2026-10-15)
Seven real tasks on this repository's `mac/` client (verify-command field, dead-code removal, failure_type label, awaiting-verdict count, agent status_reason, SSE notifications, TODO cleanup), each with `swift build` + a task grep as checks, routed live to agy gemini-3.8-flash-high: 7/7 accepted by the checks, 157-612 s each (agent time; host verification ~15 s), 110-400k tokens.
- **Acceptance by checks was not correctness.** Review found (1) the SSE change dropped every notification (the stream carries raw events, the code read a `notification` key that does not exist, and polling was switched off while streaming) and (2) a stale persisted cursor made the loop miss new notifications (first page only). Both passed the checks; both were fixed by hand and `IntentocracyBar --check-loop` now passes end to end. One check (`failure_type` grep) was vacuous (string already present elsewhere). Lesson: weak greps accept anything; the strongest evidence here was the closed-loop drive, not the task's own checks.
- Coverage replays (24 queued, 23 produced a verdict, one source task per key): accepted 14/24 overall; the split is by role and provider, not by model skill: `opencode:plan` agents 1/6 (read-only role replayed on a write task: a harness flaw, fixed in `router.eligible` and `enqueue_coverage_replays`), claude/agy-claude/gpt-oss rejected as ENVIRONMENT (quota), sonnet 0/2 TOOL (unattributed, open), codex 3/3, haiku 1/2, opus 1/1.
- Paired keys now 37; evidence selection 47.5k vs best static 34.3k tokens/accepted (agy counter caveat applies). No router change.
- Open: sonnet TOOL failures need an error-text look; plan-role rows already in the ledger count against merit and need Sovereign OK to re-attribute.


## Oracle gap: how much can agent routing win at all? (2026-12-03, `evals/oracle_gap.py`)
Complete block (every agent ran every key, nothing imputed): 7 executors (agy default/high/medium/low, haiku, codex luna, big-pickle) x 32 keys (`mut-*` + `hard-*`), first run per cell, ENVIRONMENT excluded, agy tokens include cache reads.
| policy | accepted | wall s / accepted | tokens / accepted |
|---|---|---|---|
| random (expectation) | 31.7/32 | 36.7 | 123.0k |
| best static, wall (codex luna) | 32/32 | 13.0 | 91.7k |
| best static, tokens (agy flash-low) | 32/32 | 26.1 | 82.5k |
| oracle per key | 32/32 | 12.7 | 71.1k (token oracle) |
- **Headroom is near zero on this suite:** oracle accepts nothing the best static agent misses (gap 0); cost headroom is 2% in wall time and 16% in tokens. Even a perfect agent router could not move the result here, so the router's earlier loss to the best static agent says nothing about routing in general: the suite has no routing signal.
- Consequence: the agent-choice claim needs a suite where agents disagree on acceptance (target 40-70% per agent). The same oracle-gap measure applies to every other decision layer (effort, skills, context slice, tool-output admission): each gets its own oracle over its own action set before any router for it is claimed to help.
