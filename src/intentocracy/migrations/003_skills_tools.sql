CREATE TABLE skills (
  skill_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  source TEXT NOT NULL,
  path TEXT NOT NULL,
  version TEXT,
  digest TEXT NOT NULL,
  description TEXT NOT NULL,
  task_types TEXT NOT NULL DEFAULT '[]',
  permissions TEXT NOT NULL DEFAULT '[]',
  estimated_context_cost INTEGER,
  skill_lift REAL,
  healthy INTEGER NOT NULL DEFAULT 1,
  last_seen TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX idx_skills_name ON skills(name);

CREATE TABLE tools (
  tool_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  source TEXT NOT NULL,
  manifest TEXT NOT NULL DEFAULT '{}',
  permissions TEXT NOT NULL DEFAULT '[]',
  healthy INTEGER NOT NULL DEFAULT 1,
  last_seen TEXT NOT NULL,
  created_at TEXT NOT NULL
);
