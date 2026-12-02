# Database Specification

## Principle

SQLite is the authoritative operational source of truth.

Vector indices are retrieval accelerators and must be rebuildable.

## Required logical tables

### agents
Stores discovered agent identities, adapters, provider/model metadata, capabilities, health and source.

### models
Stores model/provider/runtime metadata independently of agent identity.

### skills
Stores skill manifests, version, source path, digest, dependencies and measured Skill Lift.

### tools
Stores tool/MCP manifests, permissions, health and schema references.

### projects
Stores project identity, path, stage, dominant language, constraints and metadata.

### intents
Stores normalized human intent.

Required fields:
- intent_id
- raw_request_ref
- desired_outcome
- constraints
- priorities
- risk
- created_at

### missions
Stores execution-level mission state and budget.

### tasks
Stores DAG nodes and acceptance criteria.

### runs
Stores concrete agent executions.

### routing_decisions
Stores candidate set, selected candidate, rationale, exploration/shadow status and estimates.

### ollaya_decisions
Stores typed Ollaya outputs, probabilities, latency, preset version and input digest.

### artifacts
Stores metadata for large externalized outputs.

### evaluations
Stores independent or deterministic verification results.

### failures
Stores failure taxonomy, root cause, recovery and lessons.

### workflow_cache
Stores successful reusable workflow signatures and performance data.

### lessons
Stores promoted reusable lessons.

### decisions
Stores architecture/project decision records.

### permissions
Stores scoped, expiring capabilities granted to subjects.

### events
Append-oriented operational event history.

### night_replay_queue
Stores evaluation/replay work for under-measured agents.

### config_versions
Stores versioned mutable configuration.

### memory_documents
Stores semantic-memory projections.

### memory_embeddings
Stores local embedding vectors or references to rebuildable vector index entries.

## SQLite requirements

- WAL mode
- foreign keys enabled
- migrations versioned
- backup/restore tested
- no opaque JSON-only database design where queryable fields are important
- important timestamps UTC
- indices for common mission/run/agent/task lookups

## Why SQLite is sufficient initially

The system is single-owner and local-first.

SQLite is appropriate for:
- authoritative state;
- metrics;
- audit;
- leaderboards;
- budgets;
- permissions;
- configuration;
- FTS5.

A separate vector database is not required initially.

## When to reconsider

Consider a separate vector engine only if observed needs include:
- very large vector corpora;
- multimodal vector workloads;
- many concurrent remote nodes;
- retrieval latency that SQLite-local indexing cannot satisfy.

Do not migrate based on hypothetical scale.
