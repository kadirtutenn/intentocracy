# UI API (additive, ADR-024)

Loopback daemon, header `X-Intentocracy-Token`. Everything below is a GET and read-only. Existing routes and fields are unchanged; new fields are additions.

## Missions

`GET /missions?state=&origin=user|system|all&active=0|1&limit=50&offset=0` (limit max 500). `origin` defaults to `user`.
System = replay/benchmark/eval/night/graph/swarm origins, projects in temp/scratch dirs, legacy missions with no project or a parent intent and no origin, task-graph nodes. Each item keeps its old fields and gains `workflow`:

```json
{"mission_id": "mis_1", "state": "RUNNING", "project": "intentocracy", "title": "Fix X", "agent_id": "claude:default@sonnet",
 "workflow": {"stage": "running", "children": 0,
   "subtasks": {"total": 3, "done": 1, "running": 1, "failed": 0, "queued": 1},
   "steps": [{"task_id": "tsk_1", "bucket": "code_small_edit", "description": "part one", "state": "running",
              "agent_id": "codex:default@gpt-6-luna", "elapsed_s": 41.2}]}}
```

## Running work

`GET /active` – unfinished user missions touched in the last 12h plus every mission the daemon holds a live job for.

```json
{"count": 1, "active": [{"mission_id": "mis_1", "title": "Fix X", "project": "app", "state": "RUNNING", "stage": "running",
  "agent_id": "claude:default@sonnet", "run_id": "run_1", "started_at": "2026-10-27T09:00:00Z", "elapsed_s": 120.4,
  "run_elapsed_s": 95.0, "live": true, "workflow": {"stage": "running", "subtasks": {"total": 0}, "steps": [], "children": 0}}]}
```

## Projects

`GET /projects?origin=all&limit=100` – one entry per real project (ids with the same name merge; scratch/temp projects hidden unless `origin=all`), ordered by last activity. `recent` = the 5 most recently active ids.

```json
{"projects": [{"project_id": "prj_a", "name": "intentocracy", "path": "/Users/me/intentocracy", "stage": "active_development",
  "language": "python", "last_activity": "2026-10-27T09:10:00Z", "temp": false, "missions": 120, "active": 1,
  "aliases": [{"project_id": "prj_b", "path": "/Users/me/intentocracy-link"}]}], "recent": ["prj_a"]}
```

`GET /projects/<id|name|path>/diagram` – architecture/working diagram (max 80 nodes, 240 edges). `source` is `curated` when the project has `docs/architecture.json` (`{"nodes":[{id,label,group,kind}],"edges":[{from,to,label}]}`), else `derived` (Python: top-level modules of the main package by import graph; other stacks: source directories, no edges). 404 for an unknown project.

```json
{"project_id": "prj_a", "name": "intentocracy", "source": "curated", "generated_at": "2026-10-27T09:10:00Z",
 "nodes": [{"id": "router", "label": "Router (router.py, routerpolicy.py, priors.py)", "group": "decide", "kind": "module"}],
 "edges": [{"from": "router", "to": "orchestrator", "label": "selected agent"}]}
```

## Database view

`GET /db/tables?project=<id|name|path>` and `GET /db/rows?table=&project=&limit=&offset=` – `project` scopes every project-linked table, including those that link only via task/run/intent joins (mandates, task_deps, artifacts, context_samples, ollaya_decisions, gate_findings, ...). Each table: `"project_scoped": true|false`, `"scope": "project"|"global"`, `"global_reason": null|"agent registry: shared by every project"`.

## Leaderboard

`GET /leaderboard?bucket=&limit=200&offset=0` – still a list; rows keep `bucket, agent_id, p_accept, verified_samples, runs, accepted, mean_wall_s, mean_tokens` and add the external prior and cost:

```json
{"bucket": "debugging", "agent_id": "claude:default@sonnet", "p_accept": 0.62, "verified_samples": 14, "accepted": 9,
 "external_score": 0.71, "external_metric": "terminal_bench_40", "external_source": "https://artificialanalysis.ai/models",
 "tokens_per_accepted": 41200}
```

`GET /leaderboard/buckets?bucket=&limit=10` – grouped, small (top `limit` models per bucket, max 50) with where the router sends the bucket now:

```json
{"buckets": [{"bucket": "debugging", "metric": "terminal_bench_40", "models_total": 31,
  "routed_to": [{"agent_id": "claude:default@sonnet", "why": "champion"}, {"agent_id": "codex:default@gpt-6-sol", "why": "leader"}],
  "models": [{"agent_id": "claude:default@sonnet", "p_accept": 0.62, "external_score": 0.71, "tokens_per_accepted": 41200}]}]}
```

`GET /leaderboard/model?agent=<agent_id|adapter>&model=<model>&limit=50&offset=0` (limit max 200) – drill-down:

```json
{"agent_id": "claude:default@sonnet", "total": 31, "history": [{"run_id": "run_1", "mission_id": "mis_1", "task": "fix flaky test",
  "bucket": "debugging", "outcome": "done", "accepted": true, "counts_for_merit": true, "tokens": 38000, "mode": "primary", "at": "2026-10-27T08:00:00Z"}]}
```

## Logs

`GET /logs/tail?n=50&after=<cursor>&all=1` – last `n` (max 500) human-readable lines, oldest first; secrets redacted; noisy housekeeping kinds hidden unless `all=1`. `cursor` = resume point.

```json
{"cursor": 5123, "lines": [{"cursor": 5120, "ts": "2026-10-27T09:00:01Z", "kind": "intent.created", "mission_id": null,
  "agent_id": null, "message": "intent received: fix the flaky test"},
 {"cursor": null, "ts": "2026-10-27T09:00:03Z", "kind": "routing", "mission_id": "mis_1", "agent_id": "claude:default@sonnet",
  "message": "routed to claude:default@sonnet: lowest expected cost per accepted outcome"},
 {"cursor": 5123, "ts": "2026-10-27T09:00:05Z", "kind": "mission.transition", "mission_id": "mis_1", "agent_id": null, "message": "executing"}]}
```

`GET /logs/stream` – SSE of the same lines (`event: log`, `id:` = cursor, resume with `Last-Event-ID` or `?after=`, `: heartbeat` when idle). The raw event feed remains `GET /events/stream`.

## Context cap

`GET /context?n=20` (also `context` inside `GET /status`):

```json
{"max_tokens": 120000, "autocompact": true, "compactions": 2,
 "recent": [{"ts": "2026-10-27T09:00:00Z", "run_id": "run_1", "mission_id": "mis_1", "kind": "session", "before_tokens": 167333, "after_tokens": 410}]}
```

Config: `context.max_tokens`, `context.autocompact` (false = measure only), `vault.path`, `vault.notes`; env `INTENTOCRACY_VAULT`.

## Router categories and policy (ADR-025)

Task types group into fixed broad categories (one table, `routerpolicy.CATEGORIES`): coding = code_repo_change, code_small_edit, debugging, testing, devops, code_review, implementation; architecture = architecture, planning; research = research, extraction, data_analysis; writing = writing; security = authorized_reverse_engineering; reasoning = other, verification. New task types `writing` and `data_analysis` are classified by deterministic rules (they win over Ollaya); unknown stays `other`.

`GET /router/categories`:

```json
{"categories": [{"id": "writing", "label": "Writing", "task_types": ["writing"],
   "exclude": {"families": ["claude", "codex"], "agents": []}, "pin": null, "locked": false}],
 "families": [{"id": "claude", "label": "Claude", "agents": 12, "healthy": 9}]}
```

`POST /router/policy` (same auth/validation; unknown categories/families/agents -> 400) additionally accepts `category_exclusions` `{category: {families:[...], agents:[...]}}`, `category_pins` `{category: agent_id}` and `locked_pins` `[bucket-or-category ids]`. The reply is `{"policy": {...}}` plus the same fields at top level. Exclusions are a hard filter before scoring (Thompson, economic and exploration only see survivors); if nothing is left the mission is blocked with gate `category_policy` and a reason. A bucket pin beats its category pin. A pin is soft: when the pinned agent's p_accept trails the best eligible candidate by more than 0.15, or it is unhealthy/excluded, it is not used and the routing rationale says so, unless the bucket/category is in `locked_pins`.

`GET /router/overview` keeps its fields and adds `categories`, `families` and the real pin count:

```json
{"pins": {"count": 11, "bucket_pins": 11, "category_pins": 0, "task_types": 14,
  "status": [{"scope": "bucket", "key": "debugging", "agent_id": "opencode:build@opencode/x", "state": "stale",
              "detail": "p_accept 0.31 trails the best 0.62 by more than 0.15; ignored unless locked",
              "locked": false, "p_accept": 0.31, "best_p_accept": 0.62}]}}
```
`state` = ok | stale | unhealthy | excluded. `GET /leaderboard/buckets` `routed_to` no longer reports a stale pin.

## Projects, defaults

`GET /tree` now hides scratch/temp projects (same rule as `GET /projects`) unless `?include_temp=1`; `GET /projects?include_temp=1` equals `origin=all`. An explicit `GET /tree?project=<id|name>` is unaffected.

## Agent health

`GET /agents` rows and `GET /leaderboard` rows carry `status`, `status_reason` (short human text or null when healthy: `login expired ...`, `API key expired or invalid ...`, `quota exhausted ...`, `model not offered by this CLI ...`, `probe timed out`, `probe stale ...`, `unhealthy: <last error>`), `status_at`, `probe_age_s`; `/agents` also keeps the raw text in `status_reason_raw`. `POST /agents/<id>/reprobe` runs one execution probe (blocks up to the probe timeout) and returns the refreshed row; `POST /discover {"probe":true,"agents":[...]}` is unchanged.

```json
{"agent_id": "claude:default@haiku", "status": "unhealthy", "status_reason": "login expired: sign in again with the CLI (e.g. `claude /login`)",
 "status_at": "2026-10-27T10:47:56Z", "probe_age_s": 3100.2}
```
