---
name: fix-gdrox-issues
description: >-
  End-to-end Red-to-Green workflow for fixing one or more GitHub issues in
  egiraudy/Gdrox: inspect issues with gh, write failing regression tests, apply
  minimal safety-preserving fixes, run Rust and Swift quality gates with zero
  warnings, update specs, review changes with ponytail-review, commit on a
  feature branch, and open a Draft PR. Use when the user asks to fix Gdrox
  GitHub issues or run an audit fix batch.
---

# Fix Gdrox GitHub Issues

Use this workflow to fix a batch of GitHub issues in `egiraudy/Gdrox` safely and
reproducibly on a feature branch with a Draft PR.

## Inputs

- **Issues**: One or more GitHub issue numbers in `egiraudy/Gdrox` (e.g., `#6, #8, #9`).
- **Branch**: Target branch name (e.g., `fix/audit-batch-2`). If omitted, derive one
  such as `fix/issues-<list>`.

## Non-Negotiable Core Safety Invariants

Every fix must preserve Gdrox's 3 core safety invariants:

1. Never call Google Drive `files.delete` or `emptyTrash` (`trashed=true` only).
2. Never unlink user data outside `LocalFs::purge` guarded by a `SafetyGate`-issued `PurgePermit`.
3. When uncertain, pause or merge — never delete.

## Workflow

### 0. Prepare a Clean Feature Branch

- Ensure `main` is up to date and create `<branch>` from `main` (never commit or merge directly to `main`):
  ```sh
  git checkout -b <branch>
  ```

### 1. Fix Each Issue `<N>` (Red → Green → Verify → Commit)

Repeat steps 1–6 for every issue `<N>` in the batch:

1. **Inspect the issue**
   - Run `gh issue view <N> --repo egiraudy/Gdrox`.
   - Read the referenced files, callers, and existing tests before editing.

2. **Write a failing regression test (Red)**
   - Add a focused test reproducing the exact bug or race described in `#<N>`.
   - Run that test and confirm it fails for the expected reason before changing production code.

3. **Apply the smallest safe fix (Green)**
   - Implement the minimal change that fixes the root cause while preserving all 3 core safety invariants.
   - Re-run the regression test and confirm it passes.

4. **Run the full verification gate (0 failures, 0 warnings)**
   - Run all four checks and iterate until every one passes cleanly with zero warnings:
     ```sh
     cargo fmt --all -- --check
     cargo test --workspace
     cargo clippy --workspace --all-targets -- -D warnings
     cd macos && swift test
     ```
   - *Sandbox note:* Inside a restricted sandbox, use `cargo ... --offline` (when `Cargo.lock` has all dependencies) and `TMPDIR=/tmp CLANG_MODULE_CACHE_PATH=/tmp/swift-module-cache swift test --package-path macos --disable-sandbox --scratch-path /tmp/gdrox-swift-build`.

5. **Update specifications if behavior changed**
   - Update `specs/Gdrox user stories.md` and `specs/Gdrox architecture.md` whenever behavior, safety guarantees, or user-visible wording changes.

6. **Commit on `<branch>`**
   - Create an atomic commit for `#<N>` referencing `Fixes #<N>` in the commit body.

### 2. Review Changes with `ponytail-review`

Before pushing or opening the PR, load and execute the **`ponytail-review`** skill
against the full branch diff (`git diff main..HEAD`) plus all connected callers,
tests, and specs:

1. Check every category in `ponytail-review`: **Bug**, **Risk**, **Scale**,
   **Missing test**, **Speed**, and **Lean** (every finding backed by a concrete case).
2. Fix any valid findings raised by the review.
3. Re-run the full verification gate from Step 4 (`cargo fmt --all -- --check`,
   `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`,
   `cd macos && swift test`) and confirm **0 failures and 0 warnings**.
4. Commit any review refinements cleanly on `<branch>`.

### 3. Push and Open a Draft PR

- Push `<branch>` without merging to `main`:
  ```sh
  git push -u origin <branch>
  ```
- Open a Draft PR against `main`:
  ```sh
  gh pr create --draft --repo egiraudy/Gdrox --base main --head <branch> \
    --title "<concise summary>" \
    --body "<summary with Fixes #<N> for each issue, regression tests, ponytail-review outcomes, and exact verification results>"
  ```

## Completion Checklist

- Every issue `#<N>` has a confirmed Red → Green regression test and `Fixes #<N>` reference.
- `ponytail-review` was executed on `main..HEAD` and all concrete findings were resolved.
- All four verification commands pass with **0 failures and 0 warnings**.
- `specs/Gdrox user stories.md` and `specs/Gdrox architecture.md` reflect any behavior changes.
- Changes live on `<branch>` with an open Draft PR (never merged directly to `main`).
