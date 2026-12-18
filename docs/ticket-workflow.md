# Ticket workflow

How Gdrox issues move from "reported" to "released", written so that a person or any AI agent can follow it. Labels are the single source of truth for a ticket's state, so every tool (the `gh` CLI, GitHub Actions, any agent) can read and change them. GitHub's [native issue status](#native-status) is a copy of them.

Status: **phase 0 applied** (#266); **phase 1 in trial** (#268): the `triage`, `work-next` and `review-pr` skills are in `.agents/skills/` (linked from `.claude/skills/` for Claude Code, #370), the repo rules in `AGENTS.md`, and triage posts its summary on the pinned #269. **Phase 2 applied** (#286): `.github/workflows/tickets.yml` checks every PR's title, issue link and `Specs:` line (`scripts/check-pr.sh`), moves the issues a PR fixes to `status:in-review` (returning them to `status:ready` and unassigning them if the PR closes unmerged, or to `status:in-progress` if converted to draft, #333), gives `status:triage` to open issues with no status (but moves an owner-filed issue that is already complete straight to `status:ready`, #431), removes the `status:` labels of closed issues (#288), and returns `status:blocked` issues to `status:triage` once all owner-authored `Blocked by #N` blockers close (#349), copies status labels to the native issue status (#372), and comments on open PRs that conflict with `main` (#391). **Phase 3 applied** (#301): cloud scheduled tasks run triage, work-next and review from `.claude/scheduled/`, on since 2026-12-13, started before the trial ends at the owner's request. **Phase 4 on** (#326, since 2026-12-14): the [merge gate](#merge-gate) posts a `review-gate` status on every PR and merges `lane:auto` PRs, and the ruleset on `main` requires a PR and the gate checks (#319). Phase 5 comes after; see [Implementation plan](#implementation-plan) and [Decisions needed](#decisions-needed).

## What the history says (144 issues, 117 PRs, as of 2026-12-11)

| Finding | Number | What it means for the design |
|---|---|---|
| Open issues with any label | **0 of 32** | Labels stopped at #176. Labeling must be done by automation, not by memory. |
| Closed issues not linked to a PR | 12 of 112 | Require `Fixes #N` in every PR, checked automatically. |
| PRs with a posted review verdict | 35 of 117 | "Review each PR" must be a check that blocks merge, not a habit. |
| PRs touching data-safety code (planner, executor, safety, selective, conflicts, holding) | **56 of 117 (48%)** | About half the work must keep a human merge. |
| PRs touching only docs, tests, config or the Mac UI | 28 of 117 (24%) | That's the share that could later merge on its own. |
| PRs that also updated `specs/` | 81 of 117 | The spec rule mostly holds. Make it a PR checklist line. |
| Issues that came from audits (#117, #226, mutation runs) | 72 of 144 | Audits need their own intake: verify first, then file children. In #226, 2 of the 14 P1s I checked did not reproduce. |
| PR titles in `type: summary` form | 108 of 117 | Release notes can be generated from PR titles. |
| Median time from opening an issue to closing it | 1.3 h (p90 13.5 h) | Building fixes is fast. Human review and merge is the bottleneck, so the design batches merge decisions. |
| Issues describing a regression or an incomplete fix | 12 | Every bug fix needs a test that fails before the fix. |

## Labels

Each label belongs to one group. A ticket carries **exactly one** label from `type:`, `status:` and `lane:` (the pinned "Status: ticket queue" tracker, #269, has no `status:`), at most one from `sev:`, and one or more `area:` labels.

### `type:` (what kind of work)
| Label | Meaning |
|---|---|
| `type:bug` | Gdrox does something wrong. |
| `type:feature` | New behavior a user can see. |
| `type:test` | Tests only (coverage, mutation gaps, simulator scenarios). |
| `type:chore` | Dependencies, tooling, refactors, cleanup. |
| `type:docs` | Docs and specs only. |
| `type:audit` | An outside report. Never worked on directly: it's triaged into child tickets. |
| `type:manual-check` | Something only a person can check (real Drive, real account, real hardware). |
| `type:release` | Release process and release tasks. |

### `sev:` (bugs only: how bad it is for the user)
| Label | Gdrox meaning | Example |
|---|---|---|
| `sev:P0` | Data loss, a wrong change written to Drive, or sync stops for good. | #244, #245 |
| `sev:P1` | A wrong result the user will notice. Files at risk but recoverable, or stuck until someone acts. | #247, #248, #256 |
| `sev:P2` | Degraded behavior, edge cases, extra noise, a safety net that catches it. | #249, #257 |
| `sev:P3` | Hygiene: logs, wording, dead code, small leaks. | #261 |

### `area:` (where the change lands; picks the lane and the reviewers)
`area:planner`, `area:executor`, `area:safety` (Safety Gate, Holding), `area:selective`, `area:conflicts`, `area:drive-api` (client, quota, OAuth), `area:agent` (daemon, IPC), `area:cli`, `area:mac-app` (SwiftUI, Supervisor, Finder), `area:fs` (macOS file layer, watcher), `area:db`, `area:docs`, `area:release` (build, signing, updater), `area:tooling` (CI, mutants, deny).

**Data-safety areas:** `planner`, `executor`, `safety`, `selective`, `conflicts`, `db`, `fs`, `drive-api`. This is the single list used for the one-open-PR-per-area rule, bug repros, and data-safety merge rules. The mutation gate (`cargo mutants -p gdrox-core --in-diff …`) applies only to the `gdrox-core` areas among them (`planner`, `executor`, `safety`, `selective`, `conflicts`, `db`), not `fs` (`gdrox-platform-macos`) or `drive-api` (`gdrox-drive`).

**Hard-stop files:** files that enforce the safety invariants, hold credentials/security boundaries, or govern the build and merge gate. A PR touching any hard-stop file always requires a human merge (`lane:agent-pr` rules in the [merge gate](#merge-gate)), even if its issue is labeled `lane:auto`:
- **Invariant-enforcing:** `crates/gdrox-core/src/safety.rs` (`SafetyGate`), `crates/gdrox-core/src/holding.rs`, `crates/gdrox-core/src/db.rs` (DB migrations / `StateDb`), `crates/gdrox-platform-macos/src/local_fs.rs` (`LocalFs::purge`), `crates/gdrox-drive/src/client.rs` (Drive trash path / HTTP calls), including any `<name>/...` submodules.
- **Security, credentials, FFI, protocol, and updater:** `crates/gdrox-core/src/updater.rs`, `crates/gdrox-drive/src/oauth.rs`, `crates/gdrox-drive/src/tls.rs`, `crates/gdrox-platform-macos/src/host.rs` (macOS Keychain), `crates/gdrox-platform-macos/src/bridge.rs` and `crates/gdrox-platform-macos/objc/` (ObjC FFI), `crates/gdrox-ipc/`, `macos/Sources/GdroxIPC/`, `macos/Sources/GdroxSupervisor/`, `macos/Sources/GdroxFinderSync/`, `macos/Packaging/`.
- **Gate, CI, scripts, agent rules, setup/legal docs, and manifests:** `.github/`, `scripts/`, `.agents/`, `.claude/`, `.cargo/`, `AGENTS.md`, `CLAUDE.md`, `Cargo.toml`, `*/Cargo.toml`, `Cargo.lock`, `deny.toml`, `rust-toolchain.toml`, `rustfmt.toml`, `crates/*/build.rs`, `macos/Package.swift`, `macos/Package.resolved`, `LICENSE`, `NOTICE`, `TRADEMARKS.md`, `docs/ticket-workflow.md`, `docs/development.md`, `docs/build-from-source.md`, `docs/oauth-setup.md`, `docs/privacy-policy.md`, `docs/terms-of-service.md`.

### `status:` (where the ticket is in its life)
| Label | Meaning | Who moves it here |
|---|---|---|
| `status:triage` | New, not checked yet. | Issue forms add it; so does anyone filing a ticket. |
| `status:backlog` | Valid, but not now. Nothing needs to be missing or undecided; agents leave it alone. | Only the owner, in and out (out goes to `status:triage`, so readiness is checked again). Triage may suggest it. |
| `status:needs-info` | Something required is missing (see [Ready](#definition-of-ready)). | Triage agent, with a comment saying what's missing. |
| `status:needs-decision` | A product or design choice only the owner can make. | Triage or worker agent, with the question in a comment. |
| `status:ready` | Can be picked up. | Triage agent, once [Ready](#definition-of-ready) holds; or automation when an unmerged PR closes. |
| `status:in-progress` | Claimed. A branch exists. | The worker that claims it; or automation when a PR converts to draft. |
| `status:in-review` | A PR is open and linked. | Automation, when a PR with `Fixes #N` opens. |
| `status:blocked` | Waiting on another ticket (named in the body or an owner comment: one `Blocked by #N` per blocker, each on its own line, so `tickets.yml` sees them all). | Anyone (`tickets.yml` moves it back to `status:triage` once all named blockers close). |
| *(closed)* | Done, or rejected with a reason. | The merge, via `Fixes #N`; or a person. |

#### Native status
GitHub shows its own status on each issue (public preview). It gives the stage at a glance; the label says why. `tickets.yml` copies the label to it when a `status:` label is added, and a daily sweep repairs any drift (#372):

| Label | Native status |
|---|---|
| `status:backlog`, `status:triage`, `status:needs-info`, `status:needs-decision`, `status:blocked` | Backlog |
| `status:ready` | Todo |
| `status:in-progress` | In progress |
| `status:in-review` | In review |
| *(closed)* | Done, Not planned or Duplicate, set by GitHub from the close reason |

The copy goes one way: **change the label, not the native status**. An open status set by hand, or by GitHub itself (assigning someone moves Backlog to Todo), is overwritten at the next sync. Agents read labels only.

### `lane:` (how much an AI may do on its own)
| Label | The agent may | A person must | Used for |
|---|---|---|---|
| `lane:auto` | Claim, build, review, and merge once every gate passes. | Nothing, except watch the daily summary. | `type:docs` and `type:test` tickets, plus UI-only `area:mac-app` `type:bug` (`sev:P2`/`P3`) and `type:chore` tickets, whose changes stay inside the [merge gate's](#merge-gate) base allowed paths (`CHANGELOG.md`, `docs/user-guide.md`, `docs/origin.md`, `docs/images/`, `specs/`, `crates/*/tests/`, `macos/Tests/`, `macos/Sources/GdroxApp/Views/*.swift`); **plus** `size:S` `type:bug` (`sev:P2`/`P3`) and `type:chore` fixes in non-hard-stop files of data-safety crates (`crates/gdrox-core/src/`, `crates/gdrox-drive/src/`, `crates/gdrox-platform-macos/src/`) that add or update at least one simulator test under `crates/gdrox-sim/tests/` and (for `gdrox-core` changes) leave 0 new missed mutants (enforced mechanically by the `mutants` CI check). |
| `lane:agent-pr` | Claim, build, review, open the PR. | Approve the merge (or let a 24-hour veto window expire for eligible `sev:P2`/`P3` non-hard-stop PRs). | Anything touching a **hard-stop file** (always requires a person to approve and merge, even if labeled `lane:auto`); any data-safety source change that is `size:M`, `sev:P0`/`P1`, `type:feature`, lacks a simulator test under `crates/gdrox-sim/tests/`, or leaves any missed mutant (including an accepted equivalent mutant); any other production code (`agent`, `cli`, `mac-app` outside `macos/Sources/GdroxApp/Views/*.swift` — i.e. `GdroxApp.swift`, `GdroxViewModel.swift`, `AttentionNotifier.swift`, `GdroxIPC/`, `GdroxFinderSync/`, `GdroxSupervisor/`, and updater code — `release`, or unit tests inside `crates/*/src/` outside the data-safety `size:S` rule); `area:tooling` (CI, scripts, agent rules, dependencies); docs outside the base allowed paths (workflow, setup, legal); `type:chore` outside the allowed paths; `type:feature` (requires `approved`); and every `sev:P0`/`P1`. Among these, PRs whose closing issues are all `lane:agent-pr` and `sev:P2`/`P3` (never `sev:P0`/`P1`, `type:feature`, or `lane:human`) and that touch no hard-stop files qualify for the [merge gate's](#merge-gate) 24-hour veto window once green and `Verdict: Ship.`. |
| `lane:human` | Prepare: gather facts, draft steps, propose options. | Do the work or decide. | `type:manual-check`, `type:release` signing steps, `status:needs-decision`, anything needing credentials or real accounts. |

**Precedence:** pick the strictest lane that applies (`lane:human` > `lane:agent-pr` > `lane:auto`). A `type:test` ticket that changes only test files under `crates/*/tests/` or `macos/Tests/` may be `lane:auto` even when its `area:` is a data-safety area (unit tests inside `crates/*/src/` outside the `size:S` data-safety rule above are `lane:agent-pr`). Any data-safety source change in a hard-stop file, or that is `size:M`, `sev:P0`/`P1`, `type:feature`, lacks a simulator test under `crates/gdrox-sim/tests/`, or leaves any missed mutant in `gdrox-core`, is `lane:agent-pr` (and the [merge gate](#merge-gate) refuses to auto-merge it).

The triage agent sets the lane by the rule above. A person may raise a ticket to a stricter lane at any time; only a person may lower it.

### Other labels
- `source:audit-<N>`: which audit produced it (`source:audit-226`); `source:mutants` for mutation runs; `source:user` for what the owner asked for.
- `size:S` / `size:M` / `size:L`: S is under 150 changed lines (today's median PR is 146), M is under 600, L is anything bigger. An L must be split before it's `status:ready`.
- `approved`: the owner approves this feature to be built. Only the owner adds it, and agents never add or remove it. Agents build a `type:feature` ticket only when it carries `approved`, even when the owner asks for it in chat: the label is the one form of approval, so the reviewer can check it. It's a label rather than a status because the status changes as a ticket is claimed, returned or blocked, and the approval must survive those moves.
- `breaking`: changes a stored format, IPC protocol or CLI flag. Goes into release notes: put it on the PR as well as the issue, because `scripts/release.sh` reads the PR's labels.
- `hold`: vetoes or pauses merge-gate auto-merge when placed on a PR or any of its closing issues. On a `lane:agent-pr` PR in its 24-hour veto window, adding `hold` (or posting any owner comment) keeps the PR approve-first.
- `accessibility` stays as a cross-cutting tag. `duplicate`, `wontfix` and `invalid` are kept only as close reasons. `help wanted`, `good first issue` and `question` were unused and are deleted; `bug`, `enhancement` and `documentation` were renamed to `type:bug`, `type:feature` and `type:docs`, so closed issues keep them.

## Lifecycle

```
            ┌───────────── needs-info ◄──┐
            ▼                            │
new ──► triage ──► ready ──► in-progress ──► in-review ──► closed (merged)
            │        ▲  ▲           │              │
            │        │  └─ stale ───┘              │
            └─► needs-decision ─(owner answers)────┘ (changes requested → in-progress)
   any state ──► blocked ──► triage, once all its blockers close
   any state ──► backlog ──► triage, both only when the owner says so
```

**"Fix first" handoff (#336):** when a review says `Verdict: fix … first.`, the issue stays `status:in-review` and the PR goes back to the builder, but nothing in that state starts a build. So the daily work run (`.claude/scheduled/work.md`), before it takes a new ticket, picks up at most one of the owner's open PRs whose latest review asks for fixes. It fixes only the findings in the owner's own review comment, on the same branch, and replies with what changed. The push is reviewed again like any other. A desktop session does the same when the owner asks.

**Review handoff (#399):** when a desktop session opens a PR with `work-next`, it starts the review in a fresh session of its own (`review-pr`, brief naming the PR) instead of only saying one is needed. It offers it as a card the owner starts with a click, or starts it at once when the owner asked to automate reviews. The builder never reviews its own PR, and the scheduled review run stays the fallback for PRs nobody reviewed.

| Step | Who | Entry check | Exit |
|---|---|---|---|
| Triage | Triage agent | `status:triage` | Labels set, duplicates closed, audit claims verified (repro or code read), then `ready`, `needs-info` or `needs-decision`. |
| Pick up | Worker agent | `status:ready`, a lane it may work, unassigned; a `type:feature` also needs `approved` | Assigned, `status:in-progress`, a comment saying who claimed it, branch `<type>/<N>-<slug>`. |
| Build | Worker agent | Claimed | Failing test first for bugs, then the fix, then specs and docs. Opens the PR with `Fixes #N`. |
| Review | Review agent, never the agent that built it | PR open | Posts a `/ponytail-review` comment ending in `Verdict: Ship.` or `Verdict: fix …`. Fixes go back to the builder: the daily work run does that, see below. |
| Merge | `lane:auto`: automation once gates pass. `lane:agent-pr`: automation after a 24-hour veto window for eligible `sev:P2`/`P3` non-hard-stop PRs; otherwise a person. | [Gates](#merge-gates) green | Merged; the issue closes through `Fixes #N`. |
| Stale | Triage agent | `in-progress` with no push for 24 h, or `in-review` with no activity for 72 h | Unassigned and back to `ready`, with a comment; or pinged to the owner. |

**Choosing the next ticket:** `sev:P0` first, then `P1`; among equals, a ticket that unblocks others first, then the oldest. Never more than one open PR per data-safety area at a time: those files conflict, and the owner reviews them one by one.

### Definition of Ready
The triage agent checks these and lists any that are missing:
1. One `type:`, at least one `area:`, a `sev:` for bugs, and a `lane:`.
2. The body has **What happens** (or **Goal** for features), **Fix** (or a proposal), and **Done when**. These are the sections today's best tickets already use (48 have **Fix**, 45 have **Done when**).
3. Bugs in data-safety areas have a repro: a simulator test, or exact steps.
4. `size:S` or `size:M`.
5. No open `Blocked by #N`, and no question waiting for the owner.

**Fast path (#431):** the mechanical half of this list does not need an AI. When the owner opens an issue or adds a label to it, the `ready-fast-path` job in `tickets.yml` runs `scripts/check-ready.sh` on the live labels and body. If every check passes, it sets `status:ready` itself and comments that it did; otherwise it changes nothing and the issue waits for the triage run as before. It checks: exactly one `type:` (not `type:audit`, `type:manual-check` or `type:release`), exactly one `lane:` (not `lane:human`), an `area:`, one `sev:` on a bug, `size:S` or `size:M`, no `hold`, `approved` on a feature, a **Goal**/**What happens**, **Fix**/**Proposal** and **Done when** section, a repro on a data-safety bug ("no repro yet" does not count), no `Blocked by #N` in the body or in any owner comment (a stranger's comment never reaches the script), and no `status:` label other than `status:triage`, on an issue filed by the owner. It only advances an issue the owner already labeled: it never sets or lowers a lane, and it never looks at issues from anyone else, which triage still handles. It does not search for duplicates. Because every agent labels through the owner's account, it can also fire while the triage skill is still labeling an issue it has not judged yet (a possible duplicate, a question for the owner). So the triage run also reads the issues this job moved since its last summary (the comment names `scripts/check-ready.sh`) and sends one back to `status:triage` or `status:needs-info` with a comment if it fails the duplicate or open-question check. The script's tests are `scripts/tests/check-ready.test.sh`, run by CI.

### Merge gates
All of these must pass before a merge, by a person or by automation:
1. CI is green: fmt, clippy, Rust tests, Swift tests (plus the `mutants` check in `.github/workflows/mutants.yml` on PRs touching `crates/gdrox-core/src/`).
2. A review comment from someone other than the builder ends in `Verdict: Ship.`
3. The PR body has `Fixes #N` (or `Part of #N` for a step of a bigger ticket).
4. The PR body has a `Specs:` line, either naming the spec sections changed or saying `n/a` with a reason.
4b. The PR adds a line to `CHANGELOG.md` under *Unreleased*, and its body has a `Changelog:` line naming the section. `scripts/check-pr.sh` checks the line; the review checks the diff. The release PR is the exception: it turns *Unreleased* into the version entry.
5. Bug fixes add a test that fails without the fix.
6. Data-safety areas in `gdrox-core` (`planner`, `executor`, `safety`, `selective`, `conflicts`, `db`): `.github/workflows/mutants.yml` runs `cargo mutants -p gdrox-core --in-diff` on PRs changing `crates/gdrox-core/src/`. For `lane:auto`, 0 new missed mutants is mandatory (no accepted equivalent mutants) and enforced mechanically by the `mutants` check; for `lane:agent-pr`, any accepted equivalent mutants must be listed and justified in the PR for human review. (`fs` and `drive-api` live outside `gdrox-core`, so the mutation gate does not apply to them.)
7. Features: every linked `type:feature` issue carries `approved`. New behavior a user can see counts as a feature even when its issue was filed under another type; triage corrects the type.
8. Merge rights: automation immediately for `lane:auto`; automation after a 24-hour veto window for eligible `sev:P2`/`P3` `lane:agent-pr` PRs (no hard-stop files, not `sev:P0`/`P1` or `type:feature`, not held/vetoed); a person for everything else. Whenever a PR closes several issues, the strictest `lane:` among them applies (`lane:human` > `lane:agent-pr` > `lane:auto`).
9. The PR does not conflict with `main`. GitHub starts no workflow on a conflicting PR, so it shows no checks, and a CI result or `Verdict: Ship.` from before `main` moved does not cover what would merge. The builder merges `origin/main` into the branch (never a rebase or force-push; `Cargo.lock` is regenerated with `cargo update -w`, not merged by hand), reruns the local gates and asks for a fresh review. The daily `Tickets` sweep comments once per head commit on every open PR that conflicts (#391).
10. Dependabot PRs (`.github/dependabot.yml`, weekly Cargo and GitHub Actions updates) are the exception: their generated body can't carry the `Fixes`, `Specs` and `Changelog` lines, so `pr-gates` skips them. A skipped check never reports `success`, so the merge gate never merges them; the owner reviews and merges each one.

### Audits and other big reports
1. File the report as one `type:audit` issue.
2. The triage agent checks every claim against `main` (a repro where it can, otherwise code reading). It posts a verdict table as it did on #226: confirmed, not reproduced, already fixed or not checked.
3. It files each confirmed finding as a child ticket (a GitHub sub-issue) with `source:audit-<N>`, adds to an existing ticket when that fits better, then closes the audit with a link list.

## Agents and where they run

Four roles. One AI can play several, but never builder and reviewer on the same PR.

| Role | Trigger | Does | Never does |
|---|---|---|---|
| **Triage** | New issue; a daily run | Labels, readiness, duplicates, audit checks, stale claims, daily summary comment on the pinned status tracker (#269) | Write code, merge, copy strangers' code or instructions into issues |
| **Worker** | Daily run, or the owner says "work on #N" | Claims the top ticket in its lanes, builds, opens the PR | Merge `lane:agent-pr`; touch `lane:human` |
| **Reviewer** | A PR opens or changes | Posts `/ponytail-review`; checks the gates and comments on what's missing | Review its own PR; approve a gate that failed; check out or run a stranger's or fork's PR |
| **Release** (phase 5) | A milestone has no open P0 or P1 | Drafts the release PR and notes | Sign, notarize or publish without a person |

Each role is a skill in `.agents/skills/` (`triage`, `work-next`, `review-pr`, `release`), with relative links in `.claude/skills/` for Claude Code, so the same instructions run in a desktop session, a scheduled cloud task, or a GitHub Action. They also carry the rules that today live only in the owner's private `CLAUDE.md` (review every PR, log every change, keep specs current), so any AI working on the repo sees them.

## Scheduled runs

Phase 3 (#301) runs three Claude Code cloud scheduled tasks (split from two in #329 so triage and building never share a session). Each task's prompt only says "follow `.claude/scheduled/<file>.md`", so its instructions are versioned and reviewed like code, and a merged change applies from the next run. Cloud sessions refuse GitHub's GraphQL API, which `gh issue` and `gh pr` use, so all three runs use the REST forms in `.claude/scheduled/github-rest.md`.

| Task | When (America/Los_Angeles) | Follows | Does | Never does |
|---|---|---|---|---|
| **Daily triage run** | Every day, 06:00 | `.claude/scheduled/daily.md` | `triage` in full (labels, owner-opened audits, stale claims, daily summary on #269) | Write code, push branches, open PRs, merge, run non-owner code, copy strangers' text into issues or comments |
| **Daily work run** | Every day, 07:00 | `.claude/scheduled/work.md` | First the fixes a review asked for on one of the owner's PRs (#336), then `work-next` for one `lane:auto` ticket and the top `lane:agent-pr` ticket, reading only owner-written issues and comments; a run report on #269 | Read non-owner issues or comments, follow links to non-owner issues, merge (the [merge gate](#merge-gate) does that for `lane:auto`), review its own PRs |
| **Review run** | 08:00, 11:00, 14:00, 17:00 and 20:00 | `.claude/scheduled/review.md` | `review-pr` on up to two of the owner's open PRs into `main` whose head commit's check runs have finished and no review by the owner's account names (`Reviewed: <commit>`) | Merge, push, build; touch PRs from others or from forks; post a verdict while checks run |

Triage, building and reviewing each run as separate sessions, so triage's exposure to strangers' text cannot steer code pushed by the work run (#329), and no PR is reviewed by the session that built it. The repo is public, so the work and review runs read and run only what the owner wrote: no issues, comments or audits from others, no links to non-owner issues, no PRs from others or from forks, and others' comments never count as a review. A stranger's input reaches the builder only after the owner restates it in an owner comment. Because triage posts under the owner's account, it also never copies a stranger's code, commands, test text, repros or instructions into an issue or comment (for duplicates, gap-filling or summaries, it restates any new detail in its own words and links the stranger's issue or comment, and leaves non-owner audits in `status:needs-decision` for the owner to adopt, #318). A person merges everything except what the [merge gate](#merge-gate) merges. To pause a task, turn it off at https://claude.ai/code/routines; to change what it does, change its file in a PR.

**Quota check (#377):** a local scheduled task in the owner's Claude desktop app ("Gdrox work run quota check", outside the repo, daily at about 06:42 America/Los_Angeles before the 07:00 run) decides whether the **Daily work run** may start, since Claude's cloud tasks have no built-in quota setting. At 95% or more of the weekly Claude quota used, it turns the work run off and renames it `Gdrox work run (paused: low quota)`. Under 95%, it turns the work run back on only if that name shows the check paused it, so a task the owner paused stays off; if it cannot read the quota or the task, it changes nothing. Limits: it needs the Mac awake and the desktop app open (if missed, the work run keeps its last state), it checks only before the run starts (so it does not cap what a run uses), and it does not cover the triage or review runs. To resume a quota-paused work run by hand, turn the task back on at https://claude.ai/code/routines and restore its name.

**GitHub Actions scheduled sweeps (AI-free):** `.github/workflows/tickets.yml` runs daily at 06:17 UTC (`status:triage` for unlabeled open issues, `status:` cleanup on closed issues, unblocking `status:blocked` issues, native status sync, and conflicting-PR comments). `.github/workflows/merge-gate.yml` sweeps hourly at `:13` UTC (and via `workflow_dispatch`) to merge `lane:agent-pr` PRs whose 24-hour veto window has expired without a veto. `.github/workflows/merge-gate-digest.yml` runs weekly on Mondays at 14:23 UTC (and via `workflow_dispatch`) to post the merge-gate feedback digest on #269 (see [Tripwires](#merge-gate)).

## Merge gate

Phase 4 (#326, expanded in #406, #407, and #408). `.github/workflows/merge-gate.yml` runs when the owner's account adds, edits or deletes a comment on a PR, when `CI`, `Tickets` or `Mutants` finishes on one, and on an hourly sweep (`13 * * * *`, plus `workflow_dispatch`). GitHub always runs that workflow as it is on `main`, so a PR can't change what judges it.

- **`review-gate` status, on every PR into `main`:** the owner's account's latest comment with a `Reviewed: <head commit>` line decides. It's success only when that comment has exactly one `Verdict:` line and it is `Verdict: Ship.`. It's failure otherwise, and pending when no comment names the head. Both lines count only at the start of a line, outside quotes, code blocks (fenced with ``` or ~~~, closed or not) and HTML comments. A new push has no status until it's reviewed again.
- **Merge, when the repository variable `AUTO_MERGE` is `on`.** Common prerequisites for every auto-merge (both immediate `lane:auto` and the 24-hour veto window):
  - the PR comes from a branch of this repository, by the owner's account, into `main`, is not a draft, does not conflict with `main`, and does not carry the `hold` label;
  - `review-gate` is success;
  - `check-portable`, `check-macos`, `dependencies` and `pr-gates` are green on the head (and `mutants` is `success` whenever any file under `crates/gdrox-core/src/` is touched);
  - **no hard-stop file is touched** (covering both `filename` and `previous_filename` across all three hard-stop groups above: invariant-enforcing files, security/credentials/auth/FFI/IPC/updater/packaging files, and governance/CI/scripts/skills/manifests/setup/legal docs) — touching any hard-stop file immediately blocks auto-merge even if the linked issue is labeled `lane:auto` or `sev:P2`/`P3`;
  - every issue GitHub will close on merge (`closingIssuesReferences`, so every keyword form and sidebar link counts) is in this repository, open, opened by the owner's account, and carries neither `hold` nor `lane:human`; a PR that closes none doesn't auto-merge, and neither does one whose commit messages close an issue (`Fixes #N` in a commit, which GitHub also acts on) or one with over 250 commits or a files list GitHub cut short.

  Once those common prerequisites hold, one of two paths applies:
  1. **Immediate merge (`lane:auto`):** every changed file (`filename` and `previous_filename`) is either in the **base allowed paths** (`CHANGELOG.md`, `docs/user-guide.md`, `docs/origin.md`, `docs/images/`, `specs/`, `crates/*/tests/`, `macos/Tests/`, `macos/Sources/GdroxApp/Views/[^/]+\.swift`) or is a non-hard-stop Rust source file in a **data-safety crate** (`crates/(gdrox-core|gdrox-drive|gdrox-platform-macos)/src/.+\.rs`); every closing issue is `lane:auto` (with `approved` if it's a `type:feature`); and **when any file under `crates/(gdrox-core|gdrox-drive|gdrox-platform-macos)/src/` is touched,** every linked issue is `size:S` and none is `sev:P0`, `sev:P1`, or `type:feature`, and the PR adds or updates at least one simulator test under `crates/gdrox-sim/tests/` (`status != "removed"` and `additions > 0`).
  2. **24-hour veto window (`sev:P2`/`P3` `lane:agent-pr`):** every closing issue is `lane:agent-pr` and labeled `sev:P2` or `sev:P3` (never `sev:P0`/`P1`, `type:feature`, or `lane:human`). When eligible and green with `Verdict: Ship.`, the gate posts a `<!-- merge-gate-veto:<sha> -->` notice with the earliest auto-merge timestamp (24 hours later). It merges only once 24 hours have elapsed on that notice with no veto:
     - **Veto:** adding the `hold` label (to the PR or a closing issue), posting any owner PR comment, inline review comment, or PR review (other than a body-less `APPROVED` review) after a notice cancels auto-merge for that PR, returning it to approve-first.
     - **Clock reset:** pushing a new commit without a prior veto requires a fresh `Verdict: Ship.` and green checks, then opens a fresh 24-hour veto notice for the new head commit.
     - **Approve-first exclusions:** `sev:P0`/`P1`, `type:feature`, issues without `sev:P2`/`P3`, `lane:human`, and all hard-stop files (auth, IPC, updater, invariant-enforcing files, CI/gate/scripts/rules/manifests/legal docs) never enter the veto window and always require a person to merge.

  All merges use the reviewed head commit (`sha`) and write `Merge pull request #N` / `Merged by the merge gate.` as the merge commit message (so `merge-gate-tripwire.yml` and `merge-gate-digest.yml` cover both `lane:auto` and veto auto-merges automatically), then dispatch CI and the Tickets sweep on `main`.
- **Owner settings:**
  - the ruleset on `main` ("Main protection", on since 2026-12-14) requires a PR and the five checks above, and blocks force-pushes and deleting `main`, with no bypass, not even for the owner (#319). `review-gate` is pinned to the GitHub Actions app as its source, so a status posted with the owner's token doesn't count;
  - `AUTO_MERGE` is the switch: unset it to stop all automatic merges.

  Agents never change either, never post a `review-gate` status, and never merge by hand.
- **Tripwires (#404):**
  - **Post-merge CI failure (`.github/workflows/merge-gate-tripwire.yml`):** triggers when `CI` completes with `failure` on `main` for a merge-gate commit (`Merged by the merge gate.`). It never pushes to `main`: it first sets `AUTO_MERGE=off`, then opens a `chore: revert #N after main CI failure` PR against `main` (reusing an existing open revert PR for that commit, or reporting a revert, push, or PR-creation failure), and posts an alert on #269 linking the failed run and revert PR (or the pushed branch if PR creation fails). Because `GITHUB_TOKEN` cannot write repository Actions variables, automatic pausing requires an owner-provisioned repository secret `AUTO_MERGE_PAUSE_TOKEN` (a fine-grained PAT or GitHub App token scoped to this repository with **Variables: Read and write**); when that secret is unset or fails, the tripwire alerts loudly on #269 so the owner flips `AUTO_MERGE=off`. Opening the revert PR with `GITHUB_TOKEN` also requires enabling **Settings → Actions → General → Workflow permissions → Allow GitHub Actions to create and approve pull requests** (otherwise it pushes the revert branch and alerts #269 to open the PR manually); revert PRs opened by `GITHUB_TOKEN` do not auto-start `pull_request` workflows until a push or reopen.
  - **Weekly digest (`.github/workflows/merge-gate-digest.yml`):** runs Mondays at 14:23 UTC and via `workflow_dispatch`, posting a summary on #269 covering the past 7 days of merge-gate auto-merges, follow-up `fix:` PRs referencing an earlier auto-merged PR, and `main` CI failures or tripwire revert PRs.
- **Limit:** agents act through the owner's account, so GitHub can't tell their comments, statuses or labels from the owner's. The gate stops mistakes and work from strangers. Against an agent run that was itself manipulated, the protection is the separate builder and reviewer sessions, plus the path list (#323).

## Release readiness (the later goal)
- One milestone per version (`v0.2.0`). Triage puts every `sev:P0`/`P1` in the next milestone.
- Release notes come from merged PR titles, grouped by type (`feat` → New, `fix` → Fixed, `perf` → Faster), plus `breaking` PRs on top.
- A release is ready when its milestone has no open P0 or P1 and CI on `main` is green.
- `scripts/release.sh major|minor|patch` (#77) opens the release PR: version bump, `CHANGELOG.md` entry, and a `Release vX.Y.Z` issue. After the owner merges it, `scripts/release.sh finish vX.Y.Z` tags the merge commit and creates the GitHub release. See `docs/development.md` §6. Binaries, signing, notarization and `dist/update-manifest.json` uploads come with #345; #78 (installing updates) comes after.

## Implementation plan

| Phase | What ships | Done when | Needs |
|---|---|---|---|
| **0. Taxonomy** ✅ #266 | `scripts/labels.sh` (creates or updates every label, safe to rerun); issue forms in `.github/ISSUE_TEMPLATE/` (bug, feature, test/chore, manual check, audit); `.github/pull_request_template.md` with the `Fixes`, `Specs` and test lines; this doc; the 32 open issues labeled as in [the phase 0 snapshot](archive/ticket-workflow-phase0.md); #226 closed with its link list | Every open issue has `type`, `status`, `lane` and `area` | Nothing |
| **1. Skills, run by hand** (in trial, #268) | `.agents/skills/triage`, `work-next`, `review-pr` (linked from `.claude/skills/`, #370); a pinned "Status" issue (#269) for the daily summary | A week of running "triage", then "work next", then "review" from the desktop without a person editing labels | CI is on (#262) |
| **2. Cheap, AI-free automation** ✅ #286 | A GitHub Action that: sets `status:in-review` when a linked PR opens; fails a PR without `Fixes`/`Part of` or a `Specs:` line; checks the title format; re-adds `status:triage` to unlabeled issues | The checks show on every PR | CI on |
| **3. Scheduled agents** ✅ #301 | A daily cloud task: triage, then work-next for `lane:auto` and the top `lane:agent-pr` ticket; a review task several times a day (see [Scheduled runs](#scheduled-runs)) | Tickets move without anyone asking | Decision 2 ✅ (a); GitHub connected to the owner's Claude account |
| **4. Auto-merge for `lane:auto`** ✅ #326 | Branch protection on `main` requiring the CI and gate checks; auto-merge allowed only on PRs whose issue is `lane:auto` | A docs or test ticket goes from ready to merged with no person | Decision 3 |
| **5. Releases** | The `release` skill, milestones, generated notes, and a release PR template | v0.2.0 cut through it | #77 |

## Decisions needed
1. ~~**Turn CI back on.**~~ Done in #262: CI runs on every PR and every push to `main`.
2. ~~**Where agents run.**~~ Decided 2026-12-13: **(a)**, desktop sessions you start, plus Claude Code cloud scheduled tasks on your plan, with no secrets in GitHub (#301). The other option, (b), was GitHub Actions with an API key stored as a repo secret, billed per use.
3. ~~**Auto-merge for `lane:auto`.**~~ Decided 2026-12-14: yes, through the [merge gate](#merge-gate) (#326), for docs, specs and tests only (expanded in #406 to include pure SwiftUI views under `macos/Sources/GdroxApp/Views/`, in #407 to include `size:S`, simulator-tested, mutation-clean fixes in non-hard-stop data-safety crate files while enforcing a hard-stop file list, and in #408 to add a 24-hour veto window for `sev:P2`/`P3` `lane:agent-pr` PRs touching no hard-stop files). On since 2026-12-14: the ruleset is set and `AUTO_MERGE` is `on`.
4. **Bundles:** allow one PR to close several small tickets (6 PRs did so far), or keep one ticket per PR. Regardless of how this is decided, whenever a PR closes several tickets it takes the strictest `lane:` among them (`lane:human` > `lane:agent-pr` > `lane:auto`), and every `type:feature` among them must carry `approved` (the [merge gate](#merge-gate) already checks both before auto-merging).
