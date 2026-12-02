CREATE TABLE memory_documents (
  memory_id TEXT PRIMARY KEY,
  entity_type TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  project_id TEXT REFERENCES projects(project_id),
  text TEXT NOT NULL,
  content_hash TEXT NOT NULL UNIQUE,
  confidence REAL NOT NULL DEFAULT 0.5,
  source_run_id TEXT,
  created_at TEXT NOT NULL,
  last_verified_at TEXT,
  superseded_by TEXT,
  ttl_days INTEGER,
  uses INTEGER NOT NULL DEFAULT 0,
  metadata TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_memory_scope ON memory_documents(entity_type, project_id);

CREATE VIRTUAL TABLE memory_fts USING fts5(
  text, content='memory_documents', content_rowid='rowid', tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER memory_ai AFTER INSERT ON memory_documents BEGIN
  INSERT INTO memory_fts(rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TRIGGER memory_ad AFTER DELETE ON memory_documents BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
END;
CREATE TRIGGER memory_au AFTER UPDATE OF text ON memory_documents BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
  INSERT INTO memory_fts(rowid, text) VALUES (new.rowid, new.text);
END;

CREATE TABLE memory_embeddings (
  memory_id TEXT NOT NULL REFERENCES memory_documents(memory_id) ON DELETE CASCADE,
  model TEXT NOT NULL,
  dim INTEGER NOT NULL,
  content_hash TEXT NOT NULL,
  vector BLOB NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (memory_id, model)
);

CREATE TABLE lessons (
  lesson_id TEXT PRIMARY KEY,
  memory_id TEXT NOT NULL REFERENCES memory_documents(memory_id),
  scope TEXT NOT NULL,
  source_run_id TEXT REFERENCES runs(run_id),
  status TEXT NOT NULL DEFAULT 'promoted',
  usefulness REAL,
  created_at TEXT NOT NULL
);

CREATE TABLE artifacts (
  artifact_id TEXT PRIMARY KEY,
  path TEXT NOT NULL,
  size INTEGER NOT NULL,
  media_type TEXT NOT NULL,
  run_id TEXT REFERENCES runs(run_id),
  summary TEXT,
  created_at TEXT NOT NULL
);
