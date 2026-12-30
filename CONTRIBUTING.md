# Contributing to Gdrox

Thanks for helping with Gdrox! This guide is intentionally short and points to the single sources of truth in the repo. If you are working as an AI agent, read [`AGENTS.md`](AGENTS.md) as well.

## Reporting vulnerabilities

**Do not open a public issue, PR or discussion for a security vulnerability.** Follow [`SECURITY.md`](SECURITY.md) to report it privately.

## Before you write code

- **Pick and claim a ticket:** open an issue or pick one labeled `status:ready`, then claim it before starting. Lanes, labels, readiness rules and the full lifecycle live in [`docs/ticket-workflow.md`](docs/ticket-workflow.md).
- **Branch from `origin/main`:** use `<type>/<issue>-<slug>` (for example `fix/244-rename-reuse`). Never commit directly to `main` or force-push a shared branch.
- **Keep safety limits intact:** never run the agent, app or CLI sync commands against a real Google account or profile without explicit go-ahead — use the simulator (`gdrox-sim`). The three data-safety invariants and working limits are in [`AGENTS.md`](AGENTS.md#safety-limits-this-software-touches-peoples-real-files).

## Building and local gates

Setup and platform details (including building the macOS app without Xcode) are in [`docs/development.md`](docs/development.md). Run the checks that CI enforces before opening a PR:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
cd macos && swift build && swift test     # see docs/development.md §7 without Xcode
```

For sync-engine changes in `crates/gdrox-core`, also run the mutation check listed in [`AGENTS.md`](AGENTS.md#local-gates-what-ci-runs).

## Opening a pull request

Use the [PR template](.github/pull_request_template.md). Every PR needs:

- **Title and commit subjects:** `type: summary (#N)` (`fix`, `feat`, `perf`, `test`, `docs` or `chore`).
- **Issue link:** `Fixes #N` (or `Part of #N` if the issue stays open).
- **Tests:** bug fixes start with a test that fails without the fix (a simulator test in `crates/gdrox-sim/tests/` for sync bugs).
- **`Specs:` line:** update `specs/Gdrox user stories.md` or `specs/Gdrox architecture.md` when behavior or design changes, or explain why neither applies.
- **`Changelog:` line:** add your own file in [`changelog.d/`](changelog.d/README.md) with one plain-language line ending in the PR number, and name the file in the PR body.
- **Review before merge:** every PR needs an independent review posted before merging (see [`AGENTS.md`](AGENTS.md#standing-rules) and [`docs/ticket-workflow.md`](docs/ticket-workflow.md)).

Merges use a merge commit and follow the lane rules in [`docs/ticket-workflow.md`](docs/ticket-workflow.md#lane-how-much-an-ai-may-do-on-its-own).
