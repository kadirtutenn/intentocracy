CREATE TABLE agents (
  agent_id TEXT PRIMARY KEY,
  adapter TEXT NOT NULL,
  display_name TEXT NOT NULL,
  provider TEXT,
  model TEXT,
  source TEXT,
  version TEXT,
  capabilities TEXT NOT NULL DEFAULT '[]',
  enforces TEXT NOT NULL DEFAULT '[]',
  privacy TEXT,
  unfiltered INTEGER NOT NULL DEFAULT 0,
  healthy INTEGER NOT NULL DEFAULT 0,
  last_seen TEXT,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);

CREATE TABLE models (
  model_id TEXT PRIMARY KEY,
  provider TEXT,
  runtime TEXT,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);

CREATE TABLE projects (
  project_id TEXT PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  stage TEXT,
  dominant_language TEXT,
  git_sha TEXT,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE intents (
  intent_id TEXT PRIMARY KEY,
  raw_request TEXT NOT NULL,
  desired_outcome TEXT NOT NULL,
  constraints TEXT NOT NULL DEFAULT '[]',
  priorities TEXT NOT NULL DEFAULT '[]',
  success_criteria TEXT NOT NULL DEFAULT '[]',
  risk TEXT NOT NULL CHECK (risk IN ('low','medium','high','critical')),
  project_id TEXT REFERENCES projects(project_id),
  time_horizon TEXT,
  reversibility TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE missions (
  mission_id TEXT PRIMARY KEY,
  intent_id TEXT NOT NULL REFERENCES intents(intent_id),
  project_id TEXT REFERENCES projects(project_id),
  state TEXT NOT NULL,
  budget TEXT NOT NULL DEFAULT '{}',
  blackboard TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE tasks (
  task_id TEXT PRIMARY KEY,
  mission_id TEXT NOT NULL REFERENCES missions(mission_id),
  parent_task_id TEXT REFERENCES tasks(task_id),
  bucket TEXT,
  description TEXT NOT NULL,
  acceptance TEXT NOT NULL DEFAULT '[]',
  fingerprint TEXT NOT NULL DEFAULT '{}',
  state TEXT NOT NULL DEFAULT 'NEW',
  created_at TEXT NOT NULL
);

CREATE TABLE mandates (
  mandate_id TEXT PRIMARY KEY,
  task_id TEXT NOT NULL REFERENCES tasks(task_id),
  body TEXT NOT NULL,
  digest TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE runs (
  run_id TEXT PRIMARY KEY,
  mission_id TEXT NOT NULL REFERENCES missions(mission_id),
  task_id TEXT NOT NULL REFERENCES tasks(task_id),
  mandate_id TEXT REFERENCES mandates(mandate_id),
  agent_id TEXT NOT NULL REFERENCES agents(agent_id),
  model TEXT,
  provider TEXT,
  mode TEXT NOT NULL DEFAULT 'primary' CHECK (mode IN ('primary','shadow','replay','verification')),
  workflow_signature TEXT,
  prompt_version TEXT,
  workdir TEXT,
  started_at TEXT NOT NULL,
  ended_at TEXT,
  status TEXT NOT NULL,
  exit_code INTEGER,
  accepted INTEGER,
  verified INTEGER NOT NULL DEFAULT 0,
  failure_type TEXT,
  worker_return TEXT,
  usage TEXT NOT NULL DEFAULT '{}',
  cost TEXT NOT NULL DEFAULT '{}',
  environment TEXT NOT NULL DEFAULT '{}',
  metadata TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE routing_decisions (
  routing_id TEXT PRIMARY KEY,
  task_id TEXT NOT NULL REFERENCES tasks(task_id),
  selected_agent_id TEXT NOT NULL,
  shadow_agent_id TEXT,
  exploration INTEGER NOT NULL DEFAULT 0,
  fingerprint TEXT NOT NULL DEFAULT '{}',
  candidates TEXT NOT NULL DEFAULT '[]',
  rationale TEXT NOT NULL,
  estimated_total_cost REAL,
  estimated_acceptance_probability REAL,
  policy_version TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE ollaya_decisions (
  decision_id TEXT PRIMARY KEY,
  contract TEXT NOT NULL,
  contract_version TEXT NOT NULL,
  model TEXT,
  input_digest TEXT NOT NULL,
  answers TEXT NOT NULL DEFAULT '{}',
  decision TEXT NOT NULL DEFAULT '{}',
  latency_ms INTEGER,
  intent_id TEXT,
  task_id TEXT,
  verified_outcome TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE evaluations (
  eval_id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL REFERENCES runs(run_id),
  evaluator_type TEXT NOT NULL,
  evaluator_id TEXT,
  passed INTEGER NOT NULL,
  score REAL,
  evidence TEXT NOT NULL DEFAULT '{}',
  failure_type TEXT,
  counts_for_merit INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);

CREATE TABLE failures (
  failure_id TEXT PRIMARY KEY,
  run_id TEXT REFERENCES runs(run_id),
  failure_type TEXT NOT NULL,
  root_cause TEXT,
  recovery TEXT,
  lesson TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE events (
  event_id TEXT PRIMARY KEY,
  ts TEXT NOT NULL,
  kind TEXT NOT NULL,
  intent_id TEXT,
  mission_id TEXT,
  task_id TEXT,
  run_id TEXT,
  agent_id TEXT,
  payload TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE permissions (
  permission_id TEXT PRIMARY KEY,
  subject TEXT NOT NULL,
  capability TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT '*',
  granted_by TEXT NOT NULL,
  expires_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE config_versions (
  version_id TEXT PRIMARY KEY,
  key TEXT NOT NULL,
  value TEXT NOT NULL,
  previous TEXT,
  reason TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  created_at TEXT NOT NULL
);

CREATE INDEX idx_runs_agent ON runs(agent_id);
CREATE INDEX idx_runs_mission ON runs(mission_id);
CREATE INDEX idx_runs_task ON runs(task_id);
CREATE INDEX idx_tasks_mission ON tasks(mission_id);
CREATE INDEX idx_missions_state ON missions(state);
CREATE INDEX idx_eval_run ON evaluations(run_id);
CREATE INDEX idx_events_mission ON events(mission_id, ts);
CREATE INDEX idx_events_kind ON events(kind, ts);
CREATE INDEX idx_routing_task ON routing_decisions(task_id);
CREATE INDEX idx_perm_subject ON permissions(subject, capability);
CREATE INDEX idx_config_key ON config_versions(key, status);
