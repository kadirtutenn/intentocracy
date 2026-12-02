CREATE TABLE improvements (
  improvement_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('tuning','proposal')),
  key TEXT NOT NULL,
  old_value TEXT,
  new_value TEXT,
  rationale TEXT NOT NULL,
  baseline REAL,
  observed REAL,
  evidence_n INTEGER,
  window INTEGER,
  started_at TEXT NOT NULL,
  decided_at TEXT,
  status TEXT NOT NULL CHECK (status IN ('observing','kept','rolled_back','proposed','approved','rejected'))
);
CREATE INDEX idx_improvements_status ON improvements(status, started_at);
