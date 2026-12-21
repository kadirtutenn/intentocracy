<div align="center">

# Intentocracy

**Human intent governs. Agents receive mandates.**

A local-first control plane for the coding agents on your Mac.

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![macOS 14+](https://img.shields.io/badge/macOS-14%2B-black.svg)
![Python 3.11+](https://img.shields.io/badge/python-3.11%2B-3776AB.svg)
![Status: beta](https://img.shields.io/badge/status-beta%200.1-orange.svg)

[Website](https://intentocracy.com) · [Install](#install) · [How it works](#how-it-works) · [Routing](#routing)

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

## Routing

Routing is arithmetic over evidence, not a prompt. For each intent, per task type (bucket) and risk:

1. **Eligibility.** The mandate, the risk level and write access filter candidates first. An agent whose known
   context window is smaller than the bucket's typical peak (median largest call of past runs) is excluded. Pins and
   category policy apply here, before any scoring.
2. **Merit.** Each agent has a Beta posterior for "this run gets accepted". The prior is an external benchmark score
   (Artificial Analysis, strength 6) when one exists for that model and bucket, else a neutral Beta(3, 3): no family
   gets a head start. Verified outcomes update it, weighted by how close they are to this intent (same bucket and
   risk 1.0, semantically similar task 0.8, same bucket 0.6, any other 0.02) and fading with a 90-day half-life.
3. **Choice.** Unless the risk is high, work starts at the cheapest model tier that clears the quality floor and
   escalates only if that attempt fails or runs out of its time budget. Among candidates within 0.20 of the best
   mean, Core draws one Thompson sample per agent and ranks the draws per unit of measured cost. High-risk work never
   samples: it takes the best mean, then the lowest known cost. An attempt cut by its budget is not counted against
   the agent's merit.
4. **Cost.** Cost dimensions (wall time, fresh input, cache reads, output tokens, known USD) are min-max normalized
   within the candidate set, only over dimensions every candidate has, then weighted. Expected cost per accepted
   outcome is that score divided by the acceptance probability. Unknown stays unknown, never zero.
5. **Exploration.** Bounded and only on low-risk work: an agent with fewer than 3 verified runs in a bucket may be
   tried while exploration stays under 35% of the last 20 low-risk decisions. The frontier tier is an escalation path,
   never an exploration target.

Every decision is stored with its candidates, samples, exclusions and policy version (`router/10`).
`intentocracy why <run>` prints it; `intentocracy leaderboard` shows the posteriors per bucket.

What this routing has and has not been shown to do is in [docs/EVALUATION.md](docs/EVALUATION.md), negative results
included.

## API keys

Agents use their own CLI sign-in by default. To bill a provider API key instead, set one over the local API:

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
