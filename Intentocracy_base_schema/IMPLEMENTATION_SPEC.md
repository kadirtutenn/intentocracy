# Implementation Specification

## Status

This file describes implementation requirements. It does not prescribe implementation code.

## Implementation philosophy

Begin with the smallest reliable local control plane.

Do not start with:
- Kubernetes;
- Kafka;
- multiple microservices;
- a graph database;
- a mandatory local generative model;
- an agent swarm;
- distributed consensus.

Complexity must be earned.

## Required persistent components

1. Control-plane daemon
2. SQLite database
3. FTS5 lexical index
4. Local embedding interface
5. Hybrid retrieval interface
6. Artifact directory/store
7. Ollaya client
8. Agent/CLI adapter registry
9. Workflow registry/cache
10. Evaluation engine
11. Native macOS control surface
12. Session-start / capability-discovery hook
13. Night Ministry scheduler
14. Audit/event log

## Dynamic project language policy

Intentocracy must not impose one implementation language on child projects.

For existing projects:
- inspect repository facts;
- preserve dominant stack by default;
- avoid migrations unless explicitly justified.

For greenfield projects:
- choose based on deployment target, ecosystem, libraries, performance, iteration speed, interoperability, maintainability and the user's infrastructure.

The language decision belongs to the project, not the Intentocracy core doctrine.

## Required state machine

Mission states:

NEW  
CLASSIFIED  
PLANNED  
BUDGETED  
READY  
RUNNING  
VERIFYING  
ACCEPTED  
LEARNING  
ARCHIVED

Exceptional states:

BLOCKED  
FAILED  
CANCELLED  
QUARANTINED

No hidden mission state should exist outside recorded state.

## Required IDs

Every significant operation must carry:
- intent_id
- project_id
- mission_id
- task_id
- run_id
- agent_id
- workflow_signature where applicable

## Reproducibility metadata

Record:
- agent;
- model/provider;
- prompt/contract version;
- skill versions;
- tool versions;
- repository revision / git SHA when relevant;
- environment fingerprint;
- input artifact hashes;
- output artifacts;
- tests;
- verification;
- cost;
- latency;
- outcome.

## Session start

At session start:
1. load constitution version;
2. identify active project;
3. discover available agents, CLIs, tools and skills;
4. reconcile registry with observed state;
5. health-check Ollaya;
6. retrieve only compact current project state;
7. expose pending missions and constraints;
8. avoid loading full history.

## Circuit breakers

Hard limits must exist for:
- agent count;
- spawn depth;
- retries;
- wall-clock time;
- tokens/cost;
- tool failures;
- provider failures;
- repeated identical strategies.

## Backpressure

Route based on current:
- CPU;
- GPU;
- RAM;
- rate limits;
- queue;
- token/cost budget;
- agent availability;
- coordination load.

Starting more work must never outrank finishing important work.
