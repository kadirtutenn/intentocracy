# Architecture

## Topology

```text
HUMAN / SOVEREIGN
        |
        v
CHIEF ORCHESTRATOR
        |
        +--------------------+
        |                    |
        v                    v
INTENT COMPILER        CONSTITUTION / POLICY
        |                    |
        +---------+----------+
                  |
                  v
        ORGANIZATIONAL INTELLIGENCE
        |       |       |       |
        |       |       |       +-- Artifact Store
        |       |       +---------- Events / Runs / Evals
        |       +------------------ Skills / Lessons / Failures
        +-------------------------- Registry / Projects / Tools
                  |
                  v
            CONTEXT COMPILER
                  |
                  v
          OLLAYA DECISION PLANE
                  |
                  v
             ECONOMIC ROUTER
        +---------+---------+---------+
        |                   |         |
        v                   v         v
  DIRECT TOOL          SINGLE AGENT  TEMP MANAGER
                                      |
                                      v
                                SPECIALISTS
                  |
                  v
             VERIFICATION
                  |
                  v
             LEARNING LOOP
```

## Always-on control plane

Intentocracy should run as a persistent local control plane on the user's primary Mac.

The control plane owns:
- canonical state;
- registry;
- routing history;
- mandates;
- evaluation history;
- workflow cache;
- permissions;
- event log;
- artifact metadata.

Other machines should act as workers/adapters rather than competing sources of truth unless a future distributed design is explicitly adopted.

## Native Mac interface

A macOS menu-bar/dashboard client should expose:
- daemon health;
- Ollaya health;
- active missions;
- active agents;
- queue;
- current budgets;
- pending approvals;
- leaderboard;
- recent routing reasons;
- self-improvement events;
- Night Ministry activity;
- memory/index health.

The UI is not the orchestration brain.

It is a control and observability surface.

## Internal services

Logical services:
- Intent Compiler
- Project Stage Resolver
- Registry
- Context Compiler
- Retrieval Layer
- Ollaya Decision Plane
- Router
- Treasury / Budget Controller
- Inspector / Verification
- Archivist / Memory Promotion
- Security Authority
- Workflow Cache
- Night Ministry
- Observability

These should begin as logical modules inside one runtime unless measurements justify separate processes.

## Core invariant

A new organizational layer may be added only when:

expected saved execution/coordination cost > expected added organizational cost.
