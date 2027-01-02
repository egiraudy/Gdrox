# Gdrox in the ticket workflow

[`docs/ticket-workflow.md`](../docs/ticket-workflow.md), the skills in `.agents/skills/` and the run files in `.agents/scheduled/` hold general rules that would fit any project. What is specific to Gdrox is in two places: [`.ticket-flow.json`](../.ticket-flow.json) has the values scripts can read (areas, protected paths, checks, tracker issue), and this page has what needs words. The config names this page in `docs.project_page`.

Gdrox syncs people's files with Google Drive, so a wrong fix in the sync engine can delete or overwrite real data. The three safety invariants, and what never to run, are in [`AGENTS.md`](../AGENTS.md#safety-limits-this-software-touches-peoples-real-files), "Safety limits".

## Severity
The meanings are in `product.severities`; in full, with examples:

| Label | In Gdrox | Example |
|---|---|---|
| `sev:P0` | Data loss, a wrong change written to Drive, or sync stops for good. | #244, #245 |
| `sev:P1` | A wrong result the user will notice. Files at risk but recoverable, or stuck until someone acts. | #247, #248, #256 |
| `sev:P2` | Degraded behavior, edge cases, extra noise, a safety net that catches it. | #249, #257 |
| `sev:P3` | Hygiene: logs, wording, dead code, small leaks. | #261 |

## Areas
The paths and descriptions are in `areas`. What they leave out:
- **`area:executor`** includes launch recovery; **`area:db`** includes migrations, naming and time zones; **`area:fs`** includes the watcher and the Keychain.
- **`area:mac-app`** is the SwiftUI app, the Supervisor and the Finder extension. **`area:release`** is also signing, notarization and `dist/`; **`area:tooling`** is also cargo-mutants, cargo-deny and the agent rules.

**Data-safety areas** are the ones with `risky: true`: `planner`, `executor`, `safety`, `selective`, `conflicts`, `db`, `fs` and `drive-api`. The mutation gate covers only those in `gdrox-core` (the first six), not `fs` (`gdrox-platform-macos`) or `drive-api` (`gdrox-drive`).

**Hard-stop files** are listed in `paths.needs_person`. What the less obvious ones protect:
- **`invariants`:** `safety.rs` is the `SafetyGate`, `holding.rs` the Holding area, `db.rs` the migrations and `StateDb`; `local_fs.rs` has `LocalFs::purge`; the Drive `client.rs` has the trash path and every HTTP call. Submodules of each (`<name>/...`) count too.
- **`security`:** `oauth.rs` and `tls.rs`, the Keychain (`host.rs`), the ObjC FFI (`bridge.rs`, `objc/`), the IPC protocol on both sides, the Supervisor, the Finder extension, the updater and the packaging.
- **`governance`:** the gate, CI, scripts, agent rules, manifests, and the setup and legal docs. `AGENTS.md`, `CLAUDE.md`, `.claude/` and `.mcp.json` count in any folder. Files that would stand in for a protected one count too: `rust-toolchain` (rustup prefers it to `rust-toolchain.toml`), `.rustfmt.toml` and a `rustfmt.toml` or `.rustfmt.toml` in any folder (rustfmt uses the nearest one, and `.rustfmt.toml` before `rustfmt.toml`), `macos/Package@swift-*.swift` and `macos/.swiftpm/`. `docs/CNAME` sets the website's domain.

## Lanes
What the general lane rules mean here:
- **`lane:auto` inside `paths.may_merge_alone`:** docs and test tickets, plus `type:bug` (`sev:P2`/`P3`) and `type:chore` tickets that are UI-only `area:mac-app`, in `macos/Sources/GdroxApp/Views/*.swift`. Any other bug or chore ticket inside those paths is `lane:agent-pr`.
- **`lane:auto` in source that needs a test:** `size:S` fixes in the non-hard-stop files of the data-safety crates (`gdrox-core`, `gdrox-drive`, `gdrox-platform-macos`), with a simulator test added or updated under `crates/gdrox-sim/tests/` and, for `gdrox-core`, 0 new missed mutants.
- **"Any other production code" (`lane:agent-pr`):** `agent`, `cli` and `release`; `mac-app` outside `Views/`, meaning `GdroxApp.swift`, `GdroxViewModel.swift`, `AttentionNotifier.swift`, `GdroxIPC/`, `GdroxFinderSync/`, `GdroxSupervisor/` and updater code; and unit tests inside `crates/*/src/` outside the `size:S` rule above.
- **Test-only tickets** may be `lane:auto`, even in a data-safety area, when they change only files under `crates/*/tests/` or `macos/Tests/`.
- **`lane:human`:** a real Google account or Drive, real hardware, credentials, signing and notarization.

## Building
- **Bug repros:** sync behavior gets a simulator test in `crates/gdrox-sim/tests/`; anything else a unit test next to the code.
- **The Swift build and tests** are needed only when `macos/` changed. Without Xcode, use the Command Line Tools variant in `docs/development.md` (section 7). Say so if you couldn't run it; CI will.
- **`cargo deny check`** is needed when `Cargo.toml` or `Cargo.lock` changed.
- **Mutation check** (`checks.extra`, `mutants`): run `git fetch` first, so it measures the same diff as the reviewer. Every new missed mutant needs a test. On `lane:agent-pr` a line in the PR saying why it is equivalent also does; on `lane:auto` no accepted equivalent mutant is allowed.
- **Conflicts with `main`:** if `Cargo.toml` conflicts, keep both sides' dependency lines. If `Cargo.lock` conflicts, take main's (`git checkout --theirs Cargo.lock`) and run `cargo update -w`; never merge it by hand.
- **Specs:** behavior a user can see is in `specs/Gdrox user stories.md`, the design in `specs/Gdrox architecture.md`.
- **`breaking`** means a changed stored format, IPC protocol or CLI flag.

## Dependency updates
- **Cargo only.** Dependabot's Cargo PRs that change only `Cargo.lock` may merge after the cooldown (`dependency_updates`; the rules are in the workflow page, "dependency cooldown"). The registry is crates.io.
- **GitHub Actions updates stay manual:** they edit workflows, and a tag such as `@v7` can be moved after any cooldown.
- **`.cargo/config.toml`** sets `global-min-publish-age`, so `cargo update` here also skips releases younger than that. Keep it in step with `cooldown_days` and `.github/dependabot.yml`. A security fix younger than that has to be taken by hand.

## Reviewing
- **The real flow** to trace: where data comes in, what is stored (`StateDb`), and what goes out (Drive, the local disk, IPC).
- **Edge cases:** time zones, case-insensitive names, Unicode normalization, a crash between two writes, and Drive changing while a cycle runs.
- **Data loss:** also a local file removed before its replacement is safe, and anything that bypasses the Safety Gate, Holding or the dry-run.
- **Security:** input from Drive or IPC trusted without checks, secrets in logs or URLs.
- **Scale:** thousands of files and many cycles; O(n²) on big trees, the same work repeated each cycle.
- **The mutation gate:** `.github/workflows/mutants.yml` runs it on PRs that change `crates/gdrox-core/src/`. Run it locally when you check a claim that a mutant is equivalent, or when the `mutants` check did not run.
- **Does the test fail without the fix?** Only on an owner's PR from this repository (`review-pr`, step 1):
  ```bash
  # put the modified non-test source files back to main's version; files the PR adds
  # (--diff-filter=M skips them) don't exist on main. xargs: zsh doesn't split variables.
  git diff --name-only --diff-filter=M origin/main...HEAD | grep -E '^crates/.*/src/.*\.rs$|^macos/Sources/' \
    | xargs git checkout origin/main --
  cargo test <the named test>                       # must FAIL here
  git checkout HEAD -- .                            # restore the PR's version
  cargo test <the named test>                       # must pass
  ```

## The cloud container
Scheduled runs work in a Linux container as root, not on the owner's Mac. Install missing tools only from crates.io: `cargo install cargo-mutants cargo-deny --locked`. For the local gates:
- **macOS-only crates:** leave out `gdrox-platform-macos`, `gdrox-agent` and `gdrox-cli`, which don't build on Linux: add `--exclude gdrox-platform-macos --exclude gdrox-agent --exclude gdrox-cli` to `cargo clippy --workspace` and `cargo test --workspace`. CI's `check-macos` covers them; say so in the PR.
- **Root:** `db::tests::unreadable_database_is_not_rebuilt` fails because root reads any file. Skip only that test (`-- --skip unreadable_database_is_not_rebuilt`, and `-- -- --skip …` for cargo-mutants), and say so in the PR.

## Schedule
The three runs are Claude Code cloud scheduled tasks, in America/Los_Angeles time. Turn one off at https://claude.ai/code/routines.

```mermaid
timeline
    title A day of scheduled runs (America/Los_Angeles)
    6.00 am : Triage run
    6.42 am : Quota check (local, may pause the work run)
    7.00 am : Work run
    8.00 am : Review run
    11.00 am : Review run
    2.00 pm : Review run
    5.00 pm : Review run
    8.00 pm : Review run
```

**Quota check:** a local scheduled task in the owner's Claude desktop app ("Gdrox work run quota check", outside the repo, daily at about 06:42) decides whether the work run may start, since cloud tasks have no built-in quota setting. At 95% or more of the weekly quota used, it turns the work run off and renames it `Gdrox work run (paused: low quota)`. Under 95%, it turns the work run back on only if that name shows the check paused it, so a task the owner paused stays off; if it cannot read the quota or the task, it changes nothing. It needs the Mac awake and the desktop app open (if missed, the work run keeps its last state), checks only before the run starts, and does not cover the triage or review runs. To resume a quota-paused work run by hand, turn the task back on and restore its name.

## Releases
- One milestone per version (`v0.2.0`). Triage puts every `sev:P0`/`P1` in the next milestone.
- Release notes come from merged PR titles, grouped by type (`feat` → New, `fix` → Fixed, `perf` → Faster), plus `breaking` PRs on top.
- A release is ready when its milestone has no open P0 or P1 and CI on `main` is green.
- `scripts/release.sh major|minor|patch` opens the release PR: version bump, `CHANGELOG.md` entry, and a `Release vX.Y.Z` issue. After the owner merges it, `scripts/release.sh finish vX.Y.Z` tags the merge commit and creates a draft GitHub release; the Release workflow adds the signed files and the owner publishes it. See `docs/development.md` §6.
