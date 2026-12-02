-- Decision identity now includes the serving runtime and the effective (routed) model; old entries were keyed without
-- them and cannot be trusted, so the (rebuildable) cache is cleared.
DELETE FROM decision_cache;
ALTER TABLE decision_cache ADD COLUMN effective_model TEXT;
ALTER TABLE decision_cache ADD COLUMN runtime TEXT;
ALTER TABLE decision_cache ADD COLUMN contract TEXT;
ALTER TABLE ollaya_decisions ADD COLUMN effective_model TEXT;
ALTER TABLE ollaya_decisions ADD COLUMN runtime TEXT;
ALTER TABLE ollaya_decisions ADD COLUMN est_tokens INTEGER;          -- the plane's pre-call estimate, to compare with input_tokens
ALTER TABLE ollaya_decisions ADD COLUMN source TEXT NOT NULL DEFAULT 'live';   -- live | cache | coalesced

-- Evaluation results are NOT decision cache entries: keyed by implementation, suite, case, model/runtime and presets.
CREATE TABLE eval_results (
  cache_key TEXT PRIMARY KEY,
  suite TEXT NOT NULL,
  suite_version TEXT NOT NULL,
  case_id TEXT NOT NULL,
  impl_digest TEXT NOT NULL,
  model_fp TEXT NOT NULL,
  preset_fp TEXT NOT NULL,
  result TEXT NOT NULL,
  hits INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  last_hit_at TEXT
);
CREATE INDEX idx_eval_suite ON eval_results(suite, case_id);

-- Executor context telemetry: one row per observation of a session. NULL = the adapter did not expose it.
CREATE TABLE context_samples (
  sample_id TEXT PRIMARY KEY,
  session_key TEXT NOT NULL,
  run_id TEXT,
  agent_id TEXT,
  seq INTEGER NOT NULL,
  turns INTEGER,
  context_tokens INTEGER,
  cached_input_tokens INTEGER,
  uncached_input_tokens INTEGER,
  cache_write_tokens INTEGER,
  output_tokens INTEGER,
  growth_tokens INTEGER,
  created_at TEXT NOT NULL
);
CREATE INDEX idx_ctx_session ON context_samples(session_key, seq);
