# Evaluation Specification

## Principle

The evaluation dataset grows through real usage.

Do not wait for a perfect benchmark suite before using the system.

## Cold-start requirement

Intentocracy must deliberately collect evidence for all eligible agents.

However, it must not run every agent on every task.

## Evaluation channels

### Low-risk live exploration
Under-measured eligible agents may become primary executors.

### Medium-risk shadow execution
A known champion executes production work while one under-measured challenger may produce an unapplied candidate artifact.

### Night replay
Previously verified tasks are replayed against agents with coverage debt.

### Explicit benchmark suites
Known-answer tasks should be maintained for repeatable evaluation.

## Task buckets

Begin coarse:
- planning
- research
- extraction
- code_small_edit
- code_repo_change
- debugging
- testing
- code_review
- architecture
- devops
- authorized_reverse_engineering
- other

Split buckets only when enough evidence exists.

## Metrics

Primary:
- cost per accepted outcome

Secondary:
- first-pass acceptance
- verified success
- total cost
- tokens per accepted outcome
- latency
- retries
- verification cost
- human edits
- rollback
- context consumption
- tool calls
- orchestration tax
- evidence density
- calibration

## Bayesian cold start

Use a non-extreme prior so one success/failure cannot create a permanent champion.

A simple Beta prior is acceptable.

## Verification source hierarchy

Prefer:
1. deterministic tests/build/lint/runtime checks;
2. objective artifact comparison;
3. independent reviewer;
4. human acceptance;
5. semantic model judges as supporting evidence.

## Known-answer tests

Maintain real tasks whose correct outcome is known.

Include tasks where the correct answer is:
- insufficient evidence;
- cannot determine;
- not present in supplied context.

This measures epistemic honesty.

## Promotion

Promotion requires:
- enough verified samples;
- sustained quality;
- acceptable cost;
- acceptable reliability;
- no unresolved safety regression.

## Demotion/restriction

May result from:
- repeated verified failures;
- regression;
- poor calibration;
- policy violations;
- cost explosion;
- tool misuse.

One failure is not sufficient for permanent demotion.
