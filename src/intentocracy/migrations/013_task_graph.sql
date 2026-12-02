-- Task graph: development work is a mission of tasks with dependencies, acceptance, risk, scope, executor class,
-- verification and blocker. tasks.state: NEW (todo) | RUNNING | DONE | BLOCKED | FAILED.
ALTER TABLE tasks ADD COLUMN plan_key TEXT;
ALTER TABLE tasks ADD COLUMN deps TEXT NOT NULL DEFAULT '[]';
ALTER TABLE tasks ADD COLUMN risk TEXT;
ALTER TABLE tasks ADD COLUMN scope TEXT;
ALTER TABLE tasks ADD COLUMN executor_class TEXT;
ALTER TABLE tasks ADD COLUMN verification TEXT NOT NULL DEFAULT '[]';
ALTER TABLE tasks ADD COLUMN blocker TEXT;
ALTER TABLE tasks ADD COLUMN value INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN executed_by TEXT;
CREATE UNIQUE INDEX idx_tasks_plan_key ON tasks(mission_id, plan_key) WHERE plan_key IS NOT NULL;
