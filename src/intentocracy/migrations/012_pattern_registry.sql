-- DecisionPatternRegistry: immutable, dated versions of each pattern's spec (kind, schema, preset/version, window,
-- threshold/fallback, cache identity, provenance). A change to any of it is a new row, never an edit.
CREATE TABLE pattern_registry (
  pattern_id TEXT NOT NULL,
  registry_version TEXT NOT NULL,
  spec_digest TEXT NOT NULL,
  spec TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (pattern_id, spec_digest)
);
