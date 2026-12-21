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

## Where the tokens go, and what was changed (2026-12-07)
Ledger (33 runs): output is 2-6% of a run's raw tokens; the rest is context re-sent on every model call. The mandate we compile is 1.1-1.8k tokens (`run.brief`); a runtime's first request is ~15k (opencode) and its fixed system prompt plus tool definitions ride on every call. Tokens per run on the same task spread 31k-240k across tier-1 agents.
- **Claude tool set** (`adapters.CLAUDE_TOOLS`): same two tasks through `adapters.execute`, haiku, n=1 each. Write task 89.4k -> 28.9k tokens (3 calls both), read task 60.9k -> 19.2k (2 calls both): -68% tokens, -54%/-58% list-price estimate, both accepted outputs identical in substance. `--exclude-dynamic-system-prompt-sections` changed nothing measurable and is not used. opencode and codex are not reduced (no verified flag).
- **Router /8, /9**: non-high-risk work starts at the cheapest tier clearing the quality floor on a budget `p/(1-p) * (ratio-1) * typical success time`, a cut escalates a tier (never the same tier again, never a decomposition), and candidates are ranked by Thompson draw per unit of measured cost (tokens per attempt, cache writes counted as fresh input, times tier price). On a copy of the ledger (300 simulated write decisions per risk level) the index's picks cost 1-2% fewer weighted tokens per attempt than the cost-blind draw: small, because the eligible pool was four agents of similar measured cost, and in-sample. An earlier 47% was an artifact of cache writes being counted as free.
- **Negative, kept: no pre-routing size signal** (`evals/sizing/context_signal.py`). Features on the PARENT tree of each commit, no model call: files containing a task term (spread), files containing two (focus), files named in the task, text length. Seven repos, 477 commits, S vs M/L: pooled AUC spread 0.553, focus 0.524, named 0.479, length 0.482; per repo 0.30-0.57 (this repo 0.72-0.81 on n=20, not counted). Below the 0.65 bar set above. Size stays a thing measured during the run (the budget cut) and after it (the realized diff); commit subjects are terse, so repeat this on real intents once the ledger holds >= 300 with realized diffs.


_Correction (2026-12-07, later):_ the 1-2% in-sample figure above is a null result: on the replay base below no policy is distinguishable from another. The router/8 cold-start budget (180 s based) would have cut close to half of the work that was going to be accepted (time cuts below); the earlier "tier-1 success p90 148 s" is not reproduced on the historical ledger.

## Replay base on the historical ledger (2026-12-07, `evals/replay/`)
Dataset: `~/hilren-livetest-backup/dot-intentocracy/intentocracy.db` read-only (614 runs, 153 primary, 387 merit votes, 157 routing decisions, 2026-10-09..11-15). The live DB is fresh since 2026-12-04 (36 runs), so router/8 and /9 were calibrated on it only. Complete block: 7 agents x 31 keys (agy flash-medium has 31, not 32).
- **Negative: the block is acceptance-saturated** (29-31 of 31 per agent). Cheapest, p/c, cascade and the lambda rule pick the same agent (haiku) on every key, which is also the hindsight best fixed agent.
- Tokens CPA: 10,770 weighted tokens per accepted for all of them; oracle 9,732 (gap CI [-1546, -561]); no policy closes any of it.
- USD comparison is degenerate (free-tier agent has list price 0). 195 of 278 agy runs have no fresh-input count, so 4 agy agents drop out of token/USD comparisons.
- Conclusion: no routing policy can be distinguished on existing data. A suite with real failures and tiers 2-4 is the precondition for any routing claim.

## Cascade threshold on primary runs (observational, unmatched tasks, selection bias)
| tier | acceptance | n |
|---|---|---|
| 1 | 0.598 | 82 |
| 2 | 0.647 | 17 |
| 3 | 0.667 | 15 |
- Tier 1->2: the formula p > c_f/(C - c_s + c_f) is not valid in tokens (C 26.6k <= c_s 92.9k) nor in wall time (C 54 s <= c_s 230 s): in the measured units the upper tier was already cheaper. In USD it "pays", but c_s is known for 15 of 49 successes, mostly free-tier zeros.
- Tier 2->3 "pays" in all three units on 5-11 runs.

## Time cuts on tier-1 primary runs (49 accepted, 33 rejected)
| cut | accepted killed | rejected stopped |
|---|---|---|
| 180 s | 46.9% | 33.3% |
| 360 s | 16.3% | 18.2% |
| 610 s | 10.2% | 3.0% |
Accepted wall time, all tiers: p50 150.6 s, p90 485.6 s. A 180 s cold-start budget would have cut close to half of the work that was going to be accepted.

## router/10 and the lambda-rule shadow: recorded, not evaluated
- A budget cut is a right-censored observation (no merit vote, not an attempt for `economics.estimate`/`uneconomic`); metadata carries `budget_s`, `budget_cut`. With >= 10 finished runs at the tier the budget minimises expected cost on the measured time-to-outcome; the closed form stays the cold start. Each candidate carries a logged `propensity`.
- Lambda-rule shadow (`GET /imara/shadow`): recorded beside each routed decision, never applied. Historical ledger: 73 of 117 primary attempts have a known token cost (lambda ~106,848 weighted tokens), 36 a known USD cost (lambda ~0.83 USD), 16 of 21 agents unranked in USD. Replay: ties cheapest in tokens on 31/31 keys.
- No improvement is claimed for either. Known limits: a budget cannot grow back on its own data; ratio from `tier_cost_step` 3.0; C_up uses the upper tier's p90 success as certain.

## Claude tool set replication (2026-12-07, `evals/toolset/`)
8 keys x 2 arms, haiku, 16 worker runs, isolated home. Replaces the n=1 claim above.
| metric | before | after | change |
|---|---|---|---|
| accepted | 8/8 | 8/8 | - |
| raw tokens per accepted | 102,748 | 35,247 | -65.7% |
| router-weighted tokens | 9,642 | 4,534 | -53.0% |
| wall (s) | 15.95 | 15.10 | -5.3%, INCONCLUSIVE (Wilcoxon p 0.25) |
| list-price-equivalent USD | 0.0036 | 0.0020 | -44% |
8/8 pairs lower in tokens (exact sign test p 0.0078). "Outcomes unchanged" is INCONCLUSIVE: acceptance is at ceiling and harder tasks are untested. Tool-call count is not measurable from the CLI JSON.


## Memory benchmark (2026-12-19, `evals/memory/run.py`; summary of every lever in `docs/EVIDENCE.md`)
Copy of the historical ledger's memory (749 live documents, local 768-d embeddings), no paid model call.
- Quality, 150 locally generated questions: MRR@10 fts 0.752, vector 0.708, hybrid 0.750. Hybrid minus FTS -0.002 (paired bootstrap 95% CI [-0.032, 0.027]): **the vector side adds nothing measurable over FTS here.** Titles (n=336) are at ceiling; repeated requests n=12, descriptive only.
- Speed: FTS p50 0.41 ms; hybrid store cost p50 40.2 -> 13.0 ms after `_cosine` moved to `math.sumprod` (ranking identical 40/40). The vector scan is linear: 326 ms at 20,000 synthetic documents (1,009 ms before), FTS 4 ms.
- Tokens: 468 per mandate at the production budget against 164,954 of live memory (0.28%); bounded as memory grows. A bound against carrying memory whole, not a measured saving in worker runs.
- Not measured: whether recalled memory changes acceptance.
