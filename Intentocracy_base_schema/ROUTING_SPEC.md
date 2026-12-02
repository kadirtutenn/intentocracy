# Routing Specification

## Objective

Route each mandate to the cheapest eligible executor expected to satisfy required quality and risk thresholds.

## Routing stages

1. Normalize intent/task.
2. Determine project and project stage.
3. Apply deterministic eligibility filters.
4. Retrieve similar historical tasks and failures.
5. Retrieve relevant skills/tools.
6. Use Ollaya for bounded classification/scoring.
7. Generate candidate agent set.
8. Estimate acceptance probability, cost, latency and verification burden.
9. Rank eligible candidates.
10. Apply exploration policy.
11. Issue mandate.
12. Record decision.

## Eligibility

Candidate must satisfy:
- healthy;
- available;
- capability fit;
- permission fit;
- context fit;
- project compatibility;
- risk threshold;
- required tools;
- required privacy constraints.

## Utility

Do not rank purely by model intelligence.

Approximate expected total cost:

ExecutionCost  
+ RetrievalCost  
+ ContextTransferTax  
+ OrchestrationTax  
+ VerificationCost  
+ P(Failure) × RetryCost  
+ HumanAttentionCost

Then prefer minimum expected cost among candidates meeting quality threshold.

## Contextual merit

Merit is conditioned on:
- task bucket;
- domain;
- project stage;
- risk;
- environment;
- tool requirements.

No universal best agent exists.

## Champion / challenger

Production uses one champion by default.

Challengers are evaluated through:
- low-risk primary exploration;
- shadow execution;
- replay;
- night benchmarks.

## Exploration policy

At cold start:
- under-measured eligible agents must receive bounded opportunities;
- do not duplicate every production task;
- high-risk tasks are not exploration surfaces.

## Sparse activation

The router should choose top-k candidates only.

Installed capacity is not active capacity.

## Locality

Prefer warm context when quality is close.

Include:
- repository familiarity;
- warm index;
- cached workflow;
- loaded tools;
- existing artifacts;
- context transfer cost.

## Escalation

Suggested ladder:

deterministic  
→ Ollaya  
→ cached workflow  
→ inexpensive agent  
→ stronger agent  
→ frontier reasoning  
→ progressive swarm  
→ human

Escalation requires evidence.
