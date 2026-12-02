-- 018_agent_alerts.sql: one row per agent group that is down; `dismissed` = the operator said "no problem"
CREATE TABLE agent_alerts (
  group_id TEXT PRIMARY KEY,
  dismissed INTEGER NOT NULL DEFAULT 0,
  last_notified_at TEXT
);
