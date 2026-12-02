CREATE TABLE workflow_cache (
  signature TEXT PRIMARY KEY,
  project_id TEXT REFERENCES projects(project_id),
  exemplar TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  skills TEXT NOT NULL DEFAULT '[]',
  checks TEXT NOT NULL DEFAULT '[]',
  environment TEXT NOT NULL DEFAULT '{}',
  material TEXT NOT NULL DEFAULT '{}',
  hits INTEGER NOT NULL DEFAULT 0,
  successes INTEGER NOT NULL DEFAULT 0,
  failures INTEGER NOT NULL DEFAULT 0,
  last_used TEXT,
  created_at TEXT NOT NULL,
  invalidated_at TEXT,
  invalid_reason TEXT
);
CREATE INDEX idx_workflow_project ON workflow_cache(project_id, invalidated_at);
