# Ollaya Decision Plane Specification

## Role

Ollaya is mandatory as a low-cost typed semantic decision plane.

It is not the primary generative reasoner.

## Why Ollaya exists

Many orchestration decisions are bounded:
- choice;
- score;
- boolean.

Using a large generative model for each such decision wastes money, latency and context.

## Mandatory decision contracts

Initial presets should include:
- task-router
- risk-gate
- skill-router
- tool-router
- spawn-controller
- completion-gate
- budget-gate
- project-stage-classifier
- novelty-gate
- scope-drift-gate
- frontier-gate

## Task router outputs

Recommended fields:
- domain
- complexity
- needs_repository
- needs_web
- needs_tools
- needs_rag
- privacy_level
- risk
- project_stage
- parallelizable
- requires_manager

## Spawn controller

Should judge:
- whether another agent adds expected value;
- whether work is truly parallelizable;
- whether specialization is required;
- expected coordination overhead.

## Completion gate

Should receive compact evidence:
- acceptance criteria;
- files/artifacts changed;
- tests;
- build/lint;
- retries;
- cost;
- executor summary.

It must not replace deterministic tests.

## Frontier gate

For difficult multi-agent exploration, score:
- promising;
- novel;
- duplicate;
- evidence-supported;
- dead-end;
- needs-more-compute;
- contradicts-existing.

## Candidate generation vs scoring

Ollaya should not choose directly from the entire global agent pool.

Use:

Registry / Retrieval  
→ candidate generation  
→ historical filters  
→ Pareto candidates  
→ Ollaya semantic suitability  
→ deterministic/economic ranker

Historical performance should dominate model opinion.

## Calibration

Store:
- preset version;
- probabilities;
- decision;
- eventual verified outcome.

Periodically evaluate whether Ollaya confidence is calibrated.

## Failure mode

If Ollaya is unavailable:
- deterministic fallbacks may operate where safe;
- bounded decisions requiring semantic classification may escalate;
- the system should degrade visibly rather than silently invent equivalent behavior.
