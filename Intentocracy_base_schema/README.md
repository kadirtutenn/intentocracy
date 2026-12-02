# Intentocracy — Canonical Specification Pack

**Agentic Intentocracy: A Constitutional Governance Architecture for Human-Directed Autonomous Agents**

> Agents do not govern. Human intent governs; agents receive mandates.

This repository is a **specification pack**, not an implementation.

Its purpose is to define the architecture, governance model, contracts, storage model, retrieval model, evaluation model, security boundaries, orchestration rules, agent adapters, macOS control surface, and self-improvement constraints of Intentocracy before any implementation agent writes production code.

Intentocracy is designed as a **private, persistent, local-first personal agent operating system**. It is not an MVP, not a public SaaS, and not a chatbot wrapper.

The implementation must be able to:
- discover available agents, CLIs, models, tools, skills and MCPs dynamically;
- use Ollaya as the mandatory low-cost typed decision plane;
- route work empirically across available agents, including OpenCode agents;
- preserve human sovereignty and constitutional constraints;
- keep authority temporary, scoped and revocable through mandates;
- learn from real usage and verified outcomes;
- build its evaluation dataset during normal operation;
- maintain organizational memory through SQLite + FTS5 + local embeddings + hybrid retrieval;
- remain useful even if no local generative model is configured;
- prefer deterministic computation and bounded decision models before expensive reasoning;
- expose a native macOS control surface for status, supervision and approvals;
- continuously improve routing, workflows and skill use without silently rewriting its constitution or privilege model.

Read the files in this order:
1. `GOAL.md`
2. `MASTER_PROMPT.md`
3. `CONSTITUTION.md`
4. `ARCHITECTURE.md`
5. `IMPLEMENTATION_SPEC.md`
6. domain-specific specifications
7. `AGENTS.md`
8. schemas and examples

The implementation language of Intentocracy itself may be chosen during implementation, but child-project implementation language must always be decided from project context rather than globally imposed by Intentocracy.
