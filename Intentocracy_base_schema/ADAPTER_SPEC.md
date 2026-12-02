# Adapter Specification

## Goal

Intentocracy should reuse existing agent runtimes instead of rebuilding them.

## Initial adapter targets

- OpenCode
- Codex CLI
- Claude Code
- Antigravity / equivalent CLI if installed
- shell/direct tools
- MCP-compatible services
- future local/remote agent runtimes

## Discovery

At session start and on periodic refresh:
- inspect PATH and configured roots;
- probe executable version/help;
- discover agent manifests;
- discover model/provider availability where supported;
- discover project-scoped agents;
- record health and last-seen time.

Do not assume yesterday's capability still exists.

## Common adapter interface

Conceptual interface:

- discover()
- capabilities()
- health()
- estimate(task)
- execute(mandate)
- cancel(run)
- status(run)
- usage(run)
- artifacts(run)

Exact method signatures are implementation-specific.

## OpenCode

OpenCode should be first-class.

Intentocracy should:
- discover global and project OpenCode agents;
- preserve OpenCode as source of truth for their definitions;
- route mandates to specific OpenCode agents/models where supported;
- capture machine-readable execution telemetry;
- avoid copying every OpenCode prompt into persistent hot context.

## Generic CLI adapters

Do not guess CLI invocation syntax.

Probe installed versions and maintain version-aware adapter behavior.

## Tool/MCP adapters

Tool manifests should be globally discoverable but lazily injected.

The worker should see only tools required for the mandate.

## Remote machines

Future secondary machines should register as execution resources while the primary control plane remains authoritative.

Routing may consider:
- GPU/RAM;
- loaded models;
- network latency;
- privacy;
- locality;
- queue depth.
