# Evidence: what is measured to be better, by how much, and what is not

One page over every measurement in this repository that bears on cost, tokens, speed and the memory system. Each row
names its instrument, its n and its test; a result that is null, inconclusive or only a design bound is labelled so.
Details and limits live with each instrument (`docs/EVALUATION.md`, `evals/*/README.md`). Last run: 2026-12-19.

## 1. The cost model

A run makes `n` model calls. Call `t` sends a fixed harness prefix `H` (system prompt and tool definitions), the mandate
and compiled context `M`, and the transcript so far `G_t` (tool outputs and earlier turns), and returns `O_t`:

    tokens(run) = sum over t = 1..n of (H + M + G_t) + sum of O_t
    cost per accepted outcome (CPA) = sum of cost(all attempts) / count(accepted outcomes)

Historical ledger (153 primary attempts, 24 agents, 143.7M known tokens, `ctxecon` definitions, nothing imputed):
cache reads are **92.0%** of all input and output is **1.2%** of all tokens. So a run's cost is the context that is sent
again on every call, and the levers are `H`, `M`, `G_t`, the number of attempts, and the acceptance count.

## 2. Results by lever

| lever | change | measured | n, test | status |
|---|---|---|---|---|
| `H` | reduced Claude tool set (`adapters.CLAUDE_TOOLS`) | raw tokens per accepted 102,748 -> 35,247 (**-65.7%**); router-weighted -53.0%; list-price-equivalent USD -44% | 8 paired keys, 16 worker runs; 8/8 pairs lower, exact sign test p = 0.0078 | **shown** (one model, one runtime, short tasks) |
| `H` | same, wall time | 15.95 s -> 15.10 s per accepted | Wilcoxon p = 0.25 | inconclusive |
| `M` | memory is recalled under a budget instead of carried | 468 tokens per mandate (p95 651, max 673) against 164,954 tokens of live memory: **0.28%**, a factor of 352 | 150 queries, 749 live documents | design bound, see 3.3 |
| `M` | compiled mandate size | p50 889, p90 3,282 tokens | 672 mandates | descriptive |
| `G_t` | tool-output admission gate vs the legacy 400-character tail, same budget | cause of the failure kept in **10/10** vs 8/10; 79% fewer tokens than the raw output | 10 synthetic outputs, deterministic path | shown on the corpus; the gate runs in shadow by default |
| `G_t` | exact code context instead of whole files | 99.3% smaller, but the wanted symbol is found in only 0.269 of cases without the decision model | 26 questions, deterministic path | **not a claim** (recall too low without Ollaya) |
| whole pipeline | mandate + reduced tools vs bare task text | weighted tokens per accepted 42,799 -> 28,362 (-34%); accepted 7/8 vs 8/8 | 8 paired keys, sign test p = 0.07 | not significant |
| attempts | evidence-driven agent routing vs best fixed agent | no policy distinguishable; oracle headroom 0 accepted, 16% tokens | 31 keys x 7 agents | **null** (suite is acceptance-saturated) |
| speed | cosine in `memory.search` moved to `math.sumprod` | store cost of one hybrid recall p50 **40.2 -> 13.0 ms** (-68%), p95 68.2 -> 21.9 ms; ranking identical on 40/40 queries | 150 queries, 749 documents | **shown** (this change) |

## 3. The memory system (`evals/memory/run.py`, 2026-12-19)

Corpus: a copy of the historical ledger's memory, 1,011 documents (749 live, 262 superseded and kept out of recall),
768-dimension local embeddings. No paid model call; queries and embeddings come from local models.

### 3.1 Retrieval quality
Three arms through the production function: `fts` (FTS5 BM25 only), `vector` (cosine only), `hybrid` (both, fused by
reciprocal rank, as shipped). One relevant document per query; rank is looked up in the top 10.

| query set | arm | recall@1 | recall@3 | recall@10 | MRR@10 |
|---|---|---|---|---|---|
| generated questions, n = 150 | fts | 0.707 | 0.780 | 0.867 | 0.752 |
| | vector | 0.647 | 0.747 | 0.840 | 0.708 |
| | hybrid | 0.680 | 0.807 | 0.893 | 0.750 |
| note titles (known item), n = 336 | fts / vector / hybrid | 0.979 / 0.973 / 0.976 | 0.997 / 0.988 / 0.997 | 1.0 / 0.997 / 1.0 | 0.988 / 0.982 / 0.986 |
| repeated requests, n = 12 | fts / vector / hybrid | 0.417 / 0.167 / 0.417 | 0.667 / 0.667 / 0.750 | 1.0 / 0.917 / 1.0 | 0.597 / 0.433 / 0.622 |

- Generated questions: one question per sampled note from a small local model told not to reuse the title (measured
  share of a question's content words that occur in the title: 0.244).
- Hybrid minus FTS, MRR@10: -0.002, paired bootstrap 95% CI [-0.032, 0.027]. **The vector side adds nothing measurable
  over FTS on this set.** Hybrid minus vector: +0.042, CI [0.009, 0.076]: fusion is better than vectors alone.
- Titles are at ceiling and cannot separate the arms. Repeated requests (a later run's request against earlier outcomes
  of the same request, the later run's own memory retired first) is n = 12: descriptive only.

### 3.2 Speed
Wall time of one production recall over the whole live corpus, query vector already embedded.

| | p50 | p95 |
|---|---|---|
| FTS only | 0.41 ms | 0.63 ms |
| hybrid, before (pure-Python cosine) | 40.2 ms | 68.2 ms |
| hybrid, after (`math.sumprod`) | 13.0 ms | 21.9 ms |
| embedding the query (local, separate call) | 16.6 ms | 28.1 ms |

Growth, synthetic (the real documents and vectors repeated to N; cost only, quality at these sizes is not measured):

| documents | memory tokens | FTS p50 | hybrid p50 before | hybrid p50 after | tokens returned |
|---|---|---|---|---|---|
| 1,000 | 0.23M | 0.38 ms | 51 ms | 16 ms | 450 |
| 5,000 | 1.17M | 1.14 ms | 350 ms | 84 ms | 515 |
| 20,000 | 4.67M | 4.01 ms | 1,009 ms | 326 ms | 528 |

The vector side is a linear scan: about 50 microseconds per document before and 16 after. FTS stays under 5 ms at
20,000 documents. Storage is about 5.2 kB per document with its vector.

### 3.3 Token economy
`memory.lessons_for` may spend `k = 3` hits and 1,200 characters. What a mandate receives is bounded by
`max(1200 characters, the first hit)` whatever the size of the memory: 450 to 528 tokens while the synthetic memory
grows from 0.23M to 4.67M tokens. The live memory is 164,954 tokens, which is already above the 120k context cap
(ADR-024), so carrying it whole is not an option that could have been run; the factor of 352 is a bound against that
design, not a measured saving in worker runs. Because `M` is sent on every call, each token kept out of it is kept
out `n` times (4.5 calls per run on the tool-set suite).

## 4. Not shown
- Whether recalled memory changes acceptance. No memory-on / memory-off worker experiment exists, and the live lessons
  table is empty.
- That vectors help. On the one set that can tell, they do not; they cost 30 times the latency of FTS plus an embedding
  call. Whether to keep the vector side is an open decision.
- Any routing gain (section 2), any wall-time gain from the harness, and any effect of the tool-output gate in
  production (it is in shadow).
- Latency on another machine: all timings are one laptop, Python 3.12. On Python 3.11 the cosine falls back to the old
  speed.

## 5. Rerun

    uv run python evals/memory/run.py selfcheck
    uv run python evals/memory/run.py gen     # local model, once
    uv run python evals/memory/run.py run     # -> evals/memory/results.json
