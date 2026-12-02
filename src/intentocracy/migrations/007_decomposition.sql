ALTER TABLE intents ADD COLUMN parent_intent_id TEXT REFERENCES intents(intent_id);
ALTER TABLE missions ADD COLUMN parent_mission_id TEXT REFERENCES missions(mission_id);
CREATE INDEX idx_missions_parent ON missions(parent_mission_id);
