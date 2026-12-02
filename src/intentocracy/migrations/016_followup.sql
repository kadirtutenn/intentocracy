-- 016_followup.sql: mission-linked follow-up intents, attached ArtifactRefs, intent origin
ALTER TABLE missions ADD COLUMN follow_up_of TEXT REFERENCES missions(mission_id);
ALTER TABLE intents ADD COLUMN origin TEXT;
CREATE TABLE intent_artifacts (
  intent_id TEXT NOT NULL REFERENCES intents(intent_id),
  artifact_id TEXT NOT NULL REFERENCES artifacts(artifact_id),
  name TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (intent_id, artifact_id)
);
