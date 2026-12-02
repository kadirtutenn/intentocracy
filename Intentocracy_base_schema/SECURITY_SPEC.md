# Security Specification

## Principle

Reasoning freedom and machine authority are separate.

## Least privilege

Workers receive only mission-required capabilities.

Example capability categories:
- filesystem_read
- filesystem_write
- shell
- network
- git_write
- secrets
- production_write
- deployment
- external_messages
- payments

## Permission lifecycle

Permissions should be:
- scoped;
- explicit;
- auditable;
- time-limited where practical;
- revocable.

## Secrets

Do not place raw secrets in prompts unless unavoidable.

Prefer handles, brokers or delegated operations.

Record secret-capability use.

## Sandboxing

Potential mechanisms:
- git worktrees;
- branches;
- containers;
- OS sandboxing;
- read-only mounts;
- capability brokers.

Parallel coding agents should not silently share mutable workspaces.

## Unfiltered model lane

Unfiltered/uncensored models may be registered as specialist workers.

They must not become:
- policy authorities;
- permission authorities;
- security judges;
- constitutional authorities.

Default unfiltered-worker posture:
- read-only filesystem
- no secrets
- no production writes
- network off unless required
- no privileged shell

## Authorized reverse engineering

A reverse-engineering mandate should record:
- target;
- authorization basis;
- purpose;
- allowed actions;
- prohibited actions.

Useful legitimate outputs:
- strings/symbol indexes;
- imports;
- call graphs;
- protocol structure;
- file formats;
- ABI hypotheses;
- compatibility notes;
- pseudocode;
- evidence-backed findings.

Do not design the system to facilitate unauthorized access, credential theft, DRM bypass or licensing-enforcement bypass.

## Circuit breakers

Security-sensitive stops must exist for:
- recursive agent spawning;
- unexpected privilege expansion;
- unbounded network/tool loops;
- repeated destructive failures;
- abnormal cost spikes;
- cross-project data leakage.

## Audit

Security decisions must create durable events.

The system must support answering:
- who acted;
- under which mandate;
- with which permissions;
- using which tools;
- what changed;
- who verified it.
