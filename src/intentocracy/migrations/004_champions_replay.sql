CREATE TABLE champions (
  bucket TEXT PRIMARY KEY,
  agent_id TEXT NOT NULL REFERENCES agents(agent_id),
  since TEXT NOT NULL,
  evidence TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE night_replay_queue (
  replay_id TEXT PRIMARY KEY,
  source_run_id TEXT NOT NULL REFERENCES runs(run_id),
  agent_id TEXT NOT NULL REFERENCES agents(agent_id),
  mode TEXT NOT NULL CHECK (mode IN ('shadow','replay','benchmark')),
  reason TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'queued',
  result_run_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (source_run_id, agent_id, mode)
);
CREATE INDEX idx_replay_status ON night_replay_queue(status, created_at);
