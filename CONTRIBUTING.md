# Contributing

## Setup

```bash
uv sync
uv run pytest
```

The Rust port lives in `rust/` (`cargo test`, `cargo clippy --all-targets -- -D warnings`). The Python Core in `src/` is the one that ships; a behaviour change there is ported to `rust/core` in the same pull request, or the gap is named in its description.

## Branches

`<type>/<short-topic>` from `main`, for example `feat/shared-mission-context`, `fix/service-bootstrap-retry`.

## Commits

[Conventional Commits](https://www.conventionalcommits.org/): `<type>(<scope>): <summary>` in the imperative, at most 72 characters.

| type | for |
|---|---|
| `feat` | a new capability |
| `fix` | a bug fix |
| `perf` | faster or cheaper, same behaviour |
| `refactor` | structure only, same behaviour |
| `test` | tests only |
| `docs` | documentation only |
| `ci` / `build` / `chore` | pipeline, packaging, housekeeping |

Scopes name the area: `router`, `context`, `orchestrator`, `daemon`, `cli`, `rust`, `tests`. The body says why, not what the diff already shows.

## Pull requests

One concern per pull request. CI (`.github/workflows/ci.yml`) must be green. Decisions that change behaviour are recorded as an ADR; routing and acceptance changes say how their effect is measured.

## Security

Never commit tokens, keys or a live `~/.intentocracy` database. Report vulnerabilities privately through GitHub security advisories, not in an issue.
