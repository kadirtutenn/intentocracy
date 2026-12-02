-- 019_lifecycle.sql: an accepted-but-unclassified intent is 'pending', never 'low' (intents.risk is NOT NULL CHECKed,
-- so the placeholder value stays 'low' in storage but every reader must go through classification_status).
-- idempotency_key: a double-submitted intent maps back to the first mission.
ALTER TABLE intents ADD COLUMN classification_status TEXT NOT NULL DEFAULT 'classified'
  CHECK (classification_status IN ('pending','classified'));
ALTER TABLE intents ADD COLUMN idempotency_key TEXT;
CREATE UNIQUE INDEX intents_idempotency ON intents(idempotency_key) WHERE idempotency_key IS NOT NULL;
