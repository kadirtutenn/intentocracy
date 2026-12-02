# Known retrieval failures (Skill Router shortlist, FTS5-only, no embedder)

Recorded 2026-10-07 from the offline 30-case run. These cases never reach the judge: the deterministic shortlist
does not contain the expected skill. Not a judge failure (an oracle judge still misses them). `memory.py` is
deliberately NOT changed in this milestone; fixing retrieval is a separate, later decision.

| case | expected skill | note |
|---|---|---|
| sr04 | sql-migrations | "migration" vs manifest "migrations" (no stemming) |
| sr05 | sql-migrations | same |
| sr06 | sql-migrations | Turkish |
| sr17 | performance-profiling | Turkish |
| sr21 | docs-writing | Turkish |

Baseline: raw 25/30 (0.833), independent-family 0.86, variant consistency 0.80. Compare after any retrieval change.
