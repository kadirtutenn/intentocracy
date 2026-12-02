-- DecisionPlane: every typed decision is attributable to a subsystem, preset version and (later) a verified outcome.
ALTER TABLE ollaya_decisions ADD COLUMN subsystem TEXT;
ALTER TABLE ollaya_decisions ADD COLUMN question_hash TEXT;
ALTER TABLE ollaya_decisions ADD COLUMN mode TEXT NOT NULL DEFAULT 'live';       -- live | shadow
ALTER TABLE ollaya_decisions ADD COLUMN cached INTEGER NOT NULL DEFAULT 0;
ALTER TABLE ollaya_decisions ADD COLUMN ref_type TEXT;                           -- run | commit | skill | scan | ...
ALTER TABLE ollaya_decisions ADD COLUMN ref_id TEXT;
ALTER TABLE ollaya_decisions ADD COLUMN state_truncated INTEGER;
ALTER TABLE ollaya_decisions ADD COLUMN input_tokens INTEGER;
CREATE INDEX idx_oll_subsystem ON ollaya_decisions(subsystem, created_at);
CREATE INDEX idx_oll_ref ON ollaya_decisions(ref_type, ref_id);

-- identical (model, preset, state) asks are answered once: stable reruns, zero marginal cost
CREATE TABLE decision_cache (
  cache_key TEXT PRIMARY KEY,
  preset TEXT NOT NULL,
  preset_version TEXT NOT NULL,
  model TEXT,
  answers TEXT NOT NULL,
  hits INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  last_hit_at TEXT
);

-- what a gate concluded, whether it was allowed to act, and (later) what verified evidence said it should have been
CREATE TABLE gate_findings (
  finding_id TEXT PRIMARY KEY,
  subsystem TEXT NOT NULL,
  ref_type TEXT,
  ref_id TEXT,
  mode TEXT NOT NULL,                 -- shadow | enforce
  verdict TEXT NOT NULL,
  would_block INTEGER NOT NULL,       -- 1 = the gate objected
  enforced INTEGER NOT NULL,          -- 1 = the objection changed behaviour
  deterministic TEXT NOT NULL DEFAULT '{}',
  semantic TEXT NOT NULL DEFAULT '{}',
  preset TEXT,
  preset_version TEXT,
  decision_ids TEXT NOT NULL DEFAULT '[]',
  outcome TEXT,                       -- verified truth, JSON, set later
  outcome_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX idx_gate_subsystem ON gate_findings(subsystem, created_at);
CREATE INDEX idx_gate_ref ON gate_findings(ref_type, ref_id);
