-- Dependencies are a real DAG (many predecessors per task), not a JSON list.
CREATE TABLE task_deps (
  task_id TEXT NOT NULL REFERENCES tasks(task_id),
  depends_on TEXT NOT NULL REFERENCES tasks(task_id),
  PRIMARY KEY (task_id, depends_on),
  CHECK (task_id <> depends_on)
);
CREATE INDEX idx_task_deps_on ON task_deps(depends_on);
INSERT INTO task_deps SELECT t.task_id, d.task_id FROM tasks t, json_each(t.deps) j
  JOIN tasks d ON d.mission_id=t.mission_id AND d.plan_key=j.value WHERE t.deps <> '[]';
ALTER TABLE tasks DROP COLUMN deps;
