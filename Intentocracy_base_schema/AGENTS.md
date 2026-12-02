# Instructions for Agents Implementing Intentocracy

This repository is a specification source.

Do not treat it as an instruction to invent architecture beyond the written design.

## Priorities

1. Preserve human sovereignty.
2. Preserve constitutional constraints.
3. Implement the smallest coherent control plane first.
4. Prefer deterministic mechanisms over LLM reasoning.
5. Treat Ollaya as the typed decision plane.
6. Discover external agents dynamically.
7. Reuse OpenCode, Codex, Claude Code, MCPs and other existing runtimes rather than reimplementing them.
8. Keep SQLite as canonical operational state.
9. Implement FTS5 + local embeddings + hybrid retrieval behind replaceable interfaces.
10. Do not require a local generative model at initial bootstrap.
11. Keep agent permissions outside model prompts.
12. Implement evaluation collection from day one.
13. Keep verification proportional to risk.
14. Record routing/evaluation data before attempting advanced learned routing.
15. Do not create swarm behavior until single-agent routing is reliable.

## Implementation discipline

Before coding a subsystem:
- read its specification;
- identify contracts;
- define acceptance criteria;
- implement the smallest coherent unit;
- run targeted tests;
- record deviations as explicit architecture decisions.

## Forbidden shortcuts

Do not:
- silently rewrite the constitution;
- make premium models default;
- inject every skill/tool into every prompt;
- store raw conversations as active memory;
- make one global leaderboard;
- treat self-confidence as verification;
- add a graph DB, Kafka or Kubernetes without measured need;
- give unfiltered models unrestricted host privileges;
- hard-code child-project language policy globally.

## When specifications conflict

Precedence:

CONSTITUTION.md  
→ MASTER_PROMPT.md  
→ domain specifications  
→ examples

If ambiguity materially affects architecture, create a decision proposal rather than silently choosing.
