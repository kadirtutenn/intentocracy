<div align="center">

# Intentocracy

**Human intent governs. Agents receive mandates.**

A local-first control plane for the coding agents on your Mac.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![macOS 14+](https://img.shields.io/badge/macOS-14%2B-black.svg)
![Python 3.11+](https://img.shields.io/badge/python-3.11%2B-3776AB.svg)
![Status: beta](https://img.shields.io/badge/status-beta%200.1-orange.svg)

[Website](https://intentocracy.com) · [Install](#install) · [How it works](#how-it-works) · [Mac app](#the-mac-app-hilren)

<img src="docs/images/hilren-home.jpg" alt="hilren, the Intentocracy Mac app, showing tasks that need attention" width="860">

</div>

You already have Claude Code, Codex, OpenCode or Antigravity. Intentocracy sits above them. You state an intent; Core
picks the agent most likely to get it right, hands it a scoped and expiring mandate, runs the work in a git worktree,
checks the result on your machine, and records why. You accept or reject.

It is not another agent. It decides **which** agent acts, **what** it may touch, and **whether** the result counts.

## Why

- **The right agent per task, by evidence.** Routing learns from verified outcomes on *your* work, per task type, not
  from a single default. Pin an agent per category when you want to.
- **Agents never touch your working tree.** Every write happens on a worktree branch. Nothing lands until you accept it.
- **Results are checked, not claimed.** Your verify command (`npm test`, `cargo test`, …) runs on the host. A run that
  says "done" but fails the check is a failure.
- **Permissions are explicit.** Network, git write and other privileged actions need a grant that is scoped and expires.
  `intentocracy audit` shows who acted, under which mandate.
- **Everything stays on your Mac.** State, memory and records live in `~/.intentocracy/`, readable only by your
  account. No telemetry.

## How it works

```
 intent ──▶ classify ──▶ route ──▶ mandate ──▶ agent runs in a worktree ──▶ verify on host ──▶ you accept / reject
                           ▲                                                                        │
                           └──────────────────── verified outcomes improve routing ◀───────────────┘
```

`intentocracy why <run>` explains any routing decision: who was eligible, who was excluded, and why the winner won.

## Install

Needs macOS 14+, [uv](https://docs.astral.sh/uv/), git, and at least one agent CLI (Claude Code, Codex or OpenCode).

```sh
uv tool install git+https://github.com/kadirtutenn/intentocracy
```

```sh
intentocracy daemon install
```

The daemon starts now and at every login, on `127.0.0.1:7341` only. Its control token is in
`~/.intentocracy/control.token`.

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

Then `intentocracy why`, `accept` or `reject`. Other commands worth knowing:

| Command | What it shows or does |
| --- | --- |
| `status` | What is running, queued and waiting for you |
| `leaderboard` | Agent standings per task type |
| `ledger` | Cost per accepted outcome |
| `permit` / `revoke` | Grant or withdraw a privileged capability |
| `audit` | Who acted, under which mandate and permissions |
| `pause` / `resume` | Hold all non-critical work |

`intentocracy --help` lists the rest.

## The Mac app: hilren

hilren puts Core behind the notch and a workspace window: start tasks, answer approvals, compare agents, tune routing.
It carries Core inside: install the app and it sets Core up by itself, no terminal needed. It is in private beta;
builds are shared directly.

<table>
  <tr>
    <td><img src="docs/images/hilren-task.jpg" alt="A task with its outcome and timeline"></td>
    <td><img src="docs/images/hilren-agents.jpg" alt="Agent families and per-model scores"></td>
  </tr>
  <tr>
    <td align="center">Every task: outcome, files, and a timeline of decisions</td>
    <td align="center">Which agents are reachable and which models win each task type</td>
  </tr>
  <tr>
    <td colspan="2"><img src="docs/images/hilren-router.jpg" alt="Routing policy with spend and per-category pins"></td>
  </tr>
  <tr>
    <td colspan="2" align="center">Routing policy: cost weight, exploration, and pins per category</td>
  </tr>
</table>

<sub>Screenshots use illustrative data.</sub>

## API keys

Agents use their own CLI sign-in by default. To bill a provider API key instead, set one in hilren (Settings → API keys)
or over the local API:

```sh
curl -s -X POST http://127.0.0.1:7341/keys/anthropic -H "Content-Type: application/json" \
  -H "X-Intentocracy-Token: $(cat ~/.intentocracy/control.token)" -d '{"key": "sk-ant-..."}'
```

Providers: `anthropic`, `openai`, `google`, `openrouter`. Keys live in `~/.intentocracy/keys.json` (owner-only), reach
only the agent processes Core starts, and are never returned by the API or written to the database or logs.

Optional: a local [Ollama](https://ollama.com) with `nomic-embed-text` for semantic retrieval. See `.env.example`.

## Security model

- The daemon listens on loopback only and refuses to start on any other address.
- Every endpoint except `/health` needs the control token, compared in constant time. Every request needs a loopback
  `Host` and every POST must be JSON, which blocks cross-site requests and DNS rebinding from web pages.
- The CLI never sends the token to a non-loopback host.
- Agent output and verify output are scrubbed of stored keys and known secret formats before they are saved.

Found a problem? Report it privately to hello@intentocracy.com, not in a public issue.

## What leaves your machine

Core keeps its state, memory and records in `~/.intentocracy/`. The agents it runs still talk to their own providers,
with your accounts or keys and at your cost.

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

## License

[Apache-2.0](LICENSE). Third-party notices: [NOTICE](NOTICE).
