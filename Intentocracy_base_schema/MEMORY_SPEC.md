# Organizational Memory Specification

## Core model

```text
                   ORGANIZATIONAL MEMORY
                           |
              +------------+------------+
              |            |            |
              v            v            v
         Structured       FTS5      Local Vector
            SQL          Lexical      Semantic
              \            |            /
               \           |           /
                +------ Hybrid Retrieval
                           |
                           v
                    Context Compiler
```

## Roles

### Structured SQL
Use for facts:
- permissions;
- costs;
- agent stats;
- task status;
- project stage;
- health;
- budgets;
- run history.

### FTS5
Use for exact/lexical retrieval:
- error strings;
- code symbols;
- identifiers;
- product names;
- exact terminology.

### Vector retrieval
Use for semantic similarity:
- similar tasks;
- similar failures;
- lessons;
- skill descriptions;
- architecture decisions;
- artifact summaries.

## Local embeddings

Embeddings should be produced locally by default.

Requirements:
- provider abstraction;
- model name/version recorded;
- embedding dimension recorded;
- content hash recorded;
- reindex supported;
- no hard dependency on one runtime.

Potential local providers may include Ollama-compatible or OpenAI-compatible local embedding endpoints.

## What should be embedded

Recommended entity types:
- task_signature
- lesson
- failure_summary
- skill_manifest
- decision_summary
- artifact_summary
- curated project knowledge

## What should not be embedded by default

Do not embed:
- raw event logs;
- token telemetry;
- permissions;
- entire agent chats;
- every tool output;
- every database row.

Raw content may remain archived while compact reusable knowledge is promoted.

## Knowledge promotion pipeline

RAW RUN  
→ extract candidate lesson  
→ deduplicate  
→ classify  
→ verify  
→ usefulness score  
→ promote  
→ embed/index

## Hybrid retrieval

The retriever should:
1. apply structural filters;
2. retrieve FTS candidates;
3. retrieve semantic candidates;
4. merge rankings, initially with a simple method such as reciprocal rank fusion;
5. apply freshness, scope and risk filters;
6. optionally use Ollaya to score a small candidate set;
7. obey a retrieval token budget;
8. return compact items with source references.

## Retrieval budget

Every retrieval call must support:
- max queries;
- max candidates;
- max returned items;
- max context tokens;
- project scope;
- entity-type filters.

## Freshness

Memory entries should support:
- created_at;
- last_verified_at;
- confidence;
- source;
- ttl when appropriate;
- superseded_by.

## Index rebuild

The semantic vector index must be rebuildable from canonical content and stored metadata.

Loss of the vector index must not mean loss of organizational truth.
