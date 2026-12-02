-- 015_admission.sql: Bounded priority admission and backpressure columns
ALTER TABLE ollaya_decisions ADD COLUMN queue_wait_ms INTEGER;
ALTER TABLE ollaya_decisions ADD COLUMN priority TEXT;
