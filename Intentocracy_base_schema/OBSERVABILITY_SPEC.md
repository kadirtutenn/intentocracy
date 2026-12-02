# Observability Specification

## Principle

The system must be explainable operationally without exposing hidden reasoning traces.

## Required observability

For every run:
- intent
- project
- selected agent
- selected model/provider
- selected skills
- selected tools
- context size
- retrieval size
- budget
- latency
- retries
- tests
- verification
- artifacts
- cost
- outcome

## Core metrics

- cost_per_accepted_outcome
- tokens_per_accepted_outcome
- first_pass_acceptance
- verified_success
- retry_rate
- rollback_rate
- human_intervention
- verification_failure
- cache_hit_rate
- workflow_cache_hit_rate
- retrieval_latency
- context_tokens
- tool_schema_tokens
- prefill latency when available
- decode latency when available

## Organizational metrics

### Orchestration Tax
Manager + routing + retrieval + handoff + serialization overhead.

### Context Transfer Tax
Extra context/work required to move responsibility across agent/model/node.

### Agent Tax
Marginal coordination cost created by adding another agent.

### Skill Lift
Performance with skill minus comparable baseline without skill.

### Evidence Density
Verified useful findings divided by output volume.

### Human Attention Cost
Interruptions, approvals, clarifications and corrective edits.

## Explainability

The system should support concise explanations such as:
- why this agent;
- why this model;
- why local vs remote;
- why another agent;
- why escalation;
- why this verification level.

Operational rationale is sufficient.

Hidden chain-of-thought is not required.

## Status surface

A command/API/UI should expose:
- active mission;
- task DAG;
- running agents;
- queue;
- budgets;
- recent failures;
- pending approvals;
- memory health;
- Ollaya health;
- agent health;
- current Night Ministry work.
