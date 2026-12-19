# evals/memory: retrieval quality, speed and token economy of `memory.search`

`run.py` works on a COPY of a ledger (default: the historical backup, `INTENTOCRACY_REPLAY_DB` overrides). Only local
models are called (query embedding; `gen` asks a small local model for one question per sampled note). Query text comes
from private notes, so it stays in `$MEMBENCH_WORK` (default `~/.cache/intentocracy-membench`); `results.json` holds
aggregates only. Results and limits: `docs/EVIDENCE.md` section 3.

**Limits.** One corpus, one machine. The generated questions come from a 2B local model and each has exactly one
relevant note by construction (another note may answer it as well and is counted wrong). Scaling repeats real documents,
so it measures cost, not quality. Nothing here says whether recalled memory helps a worker.
