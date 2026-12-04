## What and why

<!-- The change in one or two sentences, and the problem it solves. Link the issue: Fixes #123 -->

## How it was verified

- [ ] `uv run pytest`
- [ ] `cd rust && cargo clippy --all-targets -- -D warnings && cargo test` (if `rust/` or shared behaviour changed)
- [ ] Python and Rust stay in step: a behaviour change in `src/` is ported to `rust/core`, or the gap is stated below

## Risk and rollback

<!-- What could break, and the config switch or revert that undoes it. -->
