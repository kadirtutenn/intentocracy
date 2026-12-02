-- Execution, verification and acceptance are independent dimensions of a run.
ALTER TABLE runs ADD COLUMN execution_status TEXT;      -- completed | unparsed | error | timeout | interrupted | running
ALTER TABLE runs ADD COLUMN verification_status TEXT;   -- passed | failed | not_run
ALTER TABLE runs ADD COLUMN acceptance_source TEXT;     -- deterministic | human | self_report | known_answer | plan_structure | runtime
