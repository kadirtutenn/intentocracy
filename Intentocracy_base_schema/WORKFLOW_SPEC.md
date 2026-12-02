# Workflow Specification

## Intent-to-execution pipeline

USER INTENT  
→ INTENT MODEL  
→ PROJECT  
→ PROJECT STAGE  
→ TASK SIGNATURE  
→ TASK DAG  
→ PRIORITIES  
→ MANDATE ALLOCATION  
→ SKILL RESOLUTION  
→ TOOL RESOLUTION  
→ CONTEXT COMPILATION  
→ BUDGETING  
→ EXECUTION  
→ VERIFICATION  
→ ACCEPTANCE  
→ LEARNING

## Task atomization

Prefer atomic delegation.

A worker should usually receive:
- one objective;
- one deliverable;
- one acceptance criterion.

Avoid vague tasks such as "fix the whole system."

## Work contract

Every task contract should include:
- mission
- success
- constraints
- inputs
- authority
- permissions
- budget
- return schema

## Output contract

Default compact worker return:
- STATUS
- RESULT
- EVIDENCE
- ARTIFACT_REFS
- TESTS
- RISKS
- COST
- CONFIDENCE
- NEXT_ACTION

Large outputs go to artifacts.

## Artifact-first communication

Agents should exchange references and summaries rather than repeating large payloads through every prompt.

## Shared blackboard

Maintain compact mission state:
- goal
- stage
- decisions
- tasks
- artifacts
- assumptions
- blockers
- test plan
- budget
- cost
- open questions

## Workflow JIT/cache

A repeated task pattern should reuse prior successful workflow structure.

Workflow signature may include:
- task fingerprint;
- project stage;
- skill set;
- tool set;
- agent class;
- verifier;
- environment.

Invalidate on material changes.

## Fused workflow principle

Repeated control-plane hops should become deterministic/fused.

Avoid unnecessary LLM calls for:
- classify;
- retrieve;
- choose skill;
- choose tool;
- route

when one retrieval/filter/Ollaya/ranker pipeline can do the same work.

## Progressive swarm workflow

For frontier tasks only:

proxy problems  
→ seed diverse hypotheses  
→ cheap scoring  
→ frontier selection  
→ compute reallocation  
→ expansion  
→ synthesis node  
→ candidate result  
→ independent verification

## Synthesis packet

Synthesis nodes should output:
- useful findings;
- rejected paths;
- open questions;
- recommended branches;
- artifact refs.

Optimize information circulation, not agent conversation.
