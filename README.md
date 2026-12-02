# Intentocracy Core

> Human intent governs. Agents receive mandates.

A local-first control plane for the coding agents on your Mac (Claude Code, Codex, OpenCode, Antigravity). You state
an intent. Core picks the agent, issues a scoped and expiring mandate, runs the work in a git worktree, verifies the
result on the host, and records why.

It is not another agent: it decides which agent should act, what it may touch, and whether the result counts.

**Status: beta (0.1).** macOS only.

## Install

Needs macOS 14+, [uv](https://docs.astral.sh/uv/), git, and at least one agent CLI already installed (Claude Code,
Codex or OpenCode). Agents use their own CLI sign-in, or a provider API key you give Core (see below).

The Mac app, [hilren](https://github.com/kadirtutenn/hilren), puts all of this behind a menu bar and a workspace window.

```sh
uv tool install git+https://github.com/kadirtutenn/intentocracy
```

```sh
intentocracy daemon install
```

The daemon starts now and at every login, on `127.0.0.1:7341` only. Its control token is in `~/.intentocracy/control.token`.

## First intent

```sh
intentocracy discover
```

```sh
intentocracy run "explain how this project is tested" --project . --read-only
```

```sh
intentocracy run "make the failing date test pass" --project . --allow-write --verify "npm test"
```

Writes go to a worktree branch, never to your working tree. `intentocracy why`, `accept` and `reject` take it from there.

## API keys

Instead of a CLI sign-in, agents can bill a provider API key. Set one in hilren (Settings → API keys) or over the
local API:

```sh
curl -s -X POST http://127.0.0.1:7341/keys/anthropic -H "Content-Type: application/json" \
  -H "X-Intentocracy-Token: $(cat ~/.intentocracy/control.token)" -d '{"key": "sk-ant-..."}'
```

Providers: `anthropic`, `openai`, `google`, `openrouter`. Keys live in `~/.intentocracy/keys.json` (owner-only), reach
only the agent processes Core starts, and are never returned by the API or written to the database or logs.

Optional: a local [Ollama](https://ollama.com) with `nomic-embed-text` for semantic retrieval. See `.env.example` for settings.

## What leaves your machine

Core keeps its state, memory and records in `~/.intentocracy/`. The agents it runs still talk to their own providers,
with your accounts and at your cost.

## Update and uninstall

```sh
uv tool upgrade intentocracy && intentocracy daemon install
```

```sh
intentocracy daemon uninstall && uv tool uninstall intentocracy
```

Your data stays in `~/.intentocracy/`; delete it yourself if you want it gone.

## Development

```sh
uv run pytest
```

`rust/` is an in-progress port; the Python Core in `src/` is the one that ships. Spec: `Intentocracy_base_schema/`.

## Security

Report vulnerabilities privately to hello@intentocracy.com, not in a public issue.

## License

[Apache-2.0](LICENSE). Third-party notices: [NOTICE](NOTICE).
