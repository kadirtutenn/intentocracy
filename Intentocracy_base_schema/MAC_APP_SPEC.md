# macOS Control Surface Specification

## Purpose

Provide a native macOS interface for supervising Intentocracy without requiring terminal use.

The Mac app is not the orchestration brain.

It is a local control and observability client.

## Form

Preferred:
- menu-bar presence;
- expandable dashboard/window.

## Menu-bar minimum

Display:
- control-plane health;
- Ollaya health;
- active mission count;
- running agent count;
- queue size;
- urgent approvals;
- Night Ministry state.

Actions:
- open dashboard;
- pause/resume non-critical work;
- open current mission;
- refresh discovery;
- stop runaway mission.

## Dashboard sections

### Overview
- health
- resource use
- active missions
- budget/cost
- memory/index health

### Missions
- desired outcome
- task DAG
- state
- active agents
- verification state
- artifacts

### Agents
- discovered agents
- runtime/provider/model
- health
- task-specific merit
- mandate class
- current load

### Leaderboards
- task bucket
- verified samples
- first-pass acceptance
- cost/accepted outcome
- latency
- calibration

### Routing
- recent routing decisions
- concise "why"
- shadow/exploration indicator

### Memory
- memory documents
- embedding index health
- retrieval latency
- stale/superseded counts

### Night Ministry
- replay queue
- benchmarks
- maintenance work
- compute budget

### Security
- granted capabilities
- expiring permissions
- pending human approvals
- recent privileged actions

## Interaction philosophy

The user should not be forced to micromanage normal routing.

The UI should surface exceptions, not bureaucracy.
