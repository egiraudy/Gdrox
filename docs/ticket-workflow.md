# Ticket workflow

How an issue goes from "reported" to "merged", written so that a person or any AI agent can follow it (see [`CONTRIBUTING.md`](../CONTRIBUTING.md) for the short contributor guide). **Labels are the single source of truth** for a ticket's state, so every tool (the `gh` CLI, GitHub Actions, any agent) reads and changes the same thing. GitHub's [native issue status](#native-status) is a copy of them.

The rules on this page are general. What is specific to this project (areas, paths, checks, the tracker issue's number, examples, schedule, releases) is in the [project config](#project-config) and on the project page it names, [`.agents/project.md`](../.agents/project.md).

## The flow at a glance

```mermaid
flowchart LR
    new([Issue filed]) --> triage[Triage agent<br/>labels + readiness]
    triage -->|ready| work[Worker agent<br/>claims, builds, opens PR]
    work --> review[Review agent<br/>posts verdict]
    review -->|Verdict: Ship.| gate{Merge gate}
    review -->|Verdict: fix first| work
    gate -->|lane:auto| merged([Merged, issue closes])
    gate -->|lane:agent-pr, P2/P3,<br/>veto window without veto| merged
    gate -->|everything else| owner[Owner merges] --> merged
    bot([Dependabot lockfile update]) --> review
    gate -->|dependency past its cooldown,<br/>veto window without veto| merged
```

Four things make this safe to run unattended:

- **Lanes** limit what an agent may do alone (`lane:auto`, `lane:agent-pr`, `lane:human`).
- **Separate sessions** build, review and triage, so no PR is reviewed by the session that built it.
- **The merge gate** is a workflow that runs from `main`, so a PR cannot change what judges it.
- **Hard-stop files** (the code that enforces the safety invariants, credentials, the gate itself) always need a person to merge.

## Labels

Each label belongs to one group. A ticket carries **exactly one** label from `type:`, `status:` and `lane:` (the pinned "Status: ticket queue" tracker, `operations.tracker_issue`, has no `status:`), at most one from `sev:`, and one or more `area:` labels.

### `type:` (what kind of work)
| Label | Meaning |
|---|---|
| `type:bug` | The product does something wrong. |
| `type:feature` | New behavior a user can see. |
| `type:test` | Tests only (coverage, mutation gaps, new scenarios). |
| `type:chore` | Dependencies, tooling, refactors, cleanup. |
| `type:docs` | Docs and specs only. |
| `type:audit` | An outside report. Never worked on directly: it's triaged into child tickets. |
| `type:manual-check` | Something only a person can check (a real account, real hardware). |
| `type:release` | Release process and release tasks. |

### `sev:` (bugs only: how bad it is for the user)
`sev:P0` is the worst and `sev:P3` the mildest. What each means in this project is in `product.severities` (`scripts/config.sh .product.severities`); the [project page](#project-config) has examples.

### `area:` (where the change lands)
One `area:` label per entry of `areas` in the [project config](#project-config), with the paths of its code: `scripts/config.sh '.areas | keys[]'` lists them.

**Risky areas** (`risky: true` in the config) hold the code that can harm users most. This is the single list used for the one-open-PR-per-area rule, bug repros and the stricter merge rules. Some paths also need an extra check or a test: `checks.extra`.

**Hard-stop files:** files that enforce the safety invariants, hold credentials or security boundaries, or govern the build and merge gate. A PR touching any of them always needs a human merge, even if its issue is labeled `lane:auto`. The list is `paths.needs_person` in the config, in three groups:
- **`invariants`:** the code that enforces the safety rules (`product.safety_rules`).
- **`security`:** credentials, protocols, native bridges, the updater.
- **`governance`:** the project config, the gate, CI, scripts, agent rules (in any folder) and tool settings, setup and legal docs, the website's domain, and manifests, with any file a tool would read in place of a listed one.

### `status:` (where the ticket is in its life)
| Label | Meaning | Who moves it here |
|---|---|---|
| `status:triage` | New, not checked yet. | Issue forms add it; so does anyone filing a ticket. |
| `status:backlog` | Valid, but not now. Nothing needs to be missing or undecided; agents leave it alone. | Only the owner, in and out (out goes to `status:triage`, so readiness is checked again). Triage may suggest it. |
| `status:needs-info` | Something required is missing (see [Ready](#definition-of-ready)). | Triage agent, with a comment saying what's missing. |
| `status:needs-decision` | A product or design choice only the owner can make. | Triage or worker agent, with the question in a comment. |
| `status:ready` | Can be picked up. | Triage agent, once [Ready](#definition-of-ready) holds; the [fast path](#definition-of-ready) for a complete owner-filed issue; or automation when an unmerged PR closes. |
| `status:in-progress` | Claimed. A branch exists. | The worker that claims it; or automation when a PR converts to draft. |
| `status:in-review` | A PR is open and linked. | Automation, when a PR with `Fixes #N` opens. |
| `status:blocked` | Waiting on another ticket (one `Blocked by #N` per blocker, each on its own line in the body or an owner comment, so `tickets.yml` sees them all). | Anyone. `tickets.yml` moves it out once all named blockers close: to `status:ready` if the mechanical [fast-path](#definition-of-ready) checks pass, else to `status:triage`. |
| *(closed)* | Done, or rejected with a reason. | The merge, via `Fixes #N`; or a person. `tickets.yml` removes the `status:` label. |

#### Native status
GitHub shows its own status on each issue. It gives the stage at a glance; the label says why. `tickets.yml` copies the label to it when a `status:` label is added, and a daily sweep repairs any drift:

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
| `lane:auto` | Claim, build, review, and merge once every gate passes. | Nothing, except watch the daily summary. | `type:docs`, `type:test`, `type:chore` and `sev:P2`/`P3` `type:bug` tickets whose changes stay inside the [merge gate's](#merge-gate) base allowed paths (`paths.may_merge_alone`); **plus** `size:S` `type:bug` (`sev:P2`/`P3`) and `type:chore` fixes in non-hard-stop files that a `checks.extra` entry pairs with a `test` path, when they add or update at least one such test and leave every extra `check` fully green. |
| `lane:agent-pr` | Claim, build, review, open the PR. | Approve the merge (or let the veto window expire for eligible `sev:P2`/`P3` non-hard-stop PRs). | Anything touching a **hard-stop file**; any change to source that `checks.extra` pairs with a test when it is `size:M`, `sev:P0`/`P1` or `type:feature`, lacks that test, or leaves an accepted exception in an extra check; any other production code, and unit tests inside it; CI, scripts, agent rules and dependencies; docs outside the base allowed paths (workflow, setup, legal); `type:chore` outside the allowed paths; `type:feature` (requires `approved`); and every `sev:P0`/`P1`. |
| `lane:human` | Prepare: gather facts, draft steps, propose options. | Do the work or decide. | `type:manual-check`, `type:release` signing steps, `status:needs-decision`, anything needing credentials or real accounts. |

The [project page](#project-config) (**Lanes**) says what these mean for this project's code. It can narrow `lane:auto`, never widen it: where it is stricter, follow it.

**Precedence:** pick the strictest lane that applies (`lane:human` > `lane:agent-pr` > `lane:auto`). A `type:test` ticket that changes only test files inside the base allowed paths may be `lane:auto` even when its `area:` is risky (unit tests inside production source are `lane:agent-pr` unless the `size:S` rule above applies).

The triage agent sets the lane by these rules. A person may raise a ticket to a stricter lane at any time; only a person may lower it.

### Other labels
- `source:audit-<N>`: which audit produced it (`source:audit-<issue number>`); `source:mutants` for mutation runs; `source:user` for what the owner asked for.
- `size:S` / `size:M` / `size:L`: S is under 150 changed lines, M is under 600, L is anything bigger. An L must be split before it's `status:ready`.
- `approved`: the owner approves this feature to be built. Only the owner adds it; agents never add or remove it. Agents build a `type:feature` ticket only when it carries `approved`, even when the owner asks for it in chat: the label is the one form of approval, so the reviewer can check it. It's a label rather than a status because the status changes as a ticket is claimed, returned or blocked, and the approval must survive those moves.
- `tier:light` / `tier:standard` / `tier:deep`: the owner's override of the ticket's [tier](#tiers). Only the owner adds it; agents never add or remove it.
- `breaking`: changes a stored format, a protocol or a command-line flag. Goes into release notes: put it on the PR as well as the issue, because `scripts/release.sh` reads the PR's labels.
- `hold`: vetoes or pauses merge-gate auto-merge when placed on a PR or any of its closing issues.
- `accessibility`: a cross-cutting tag. `duplicate`, `wontfix` and `invalid` are used only as close reasons.

## Lifecycle

```mermaid
stateDiagram-v2
    [*] --> triage: issue filed
    triage --> ready: Ready checks pass
    triage --> needs_info: something missing
    triage --> needs_decision: owner's call
    needs_info --> triage: info added
    needs_decision --> triage: owner answers
    ready --> in_progress: worker claims
    in_progress --> in_review: PR opened with Fixes #N
    in_review --> in_progress: PR converted to draft
    in_review --> ready: PR closed unmerged
    in_review --> ready: Part of PR merged
    in_progress --> ready: stale, no push for too long
    in_review --> ready: stale, no activity for 72 h
    in_review --> [*]: merged, issue closes
    note right of in_review
      "Verdict: fix first" keeps the ticket here;
      the builder pushes fixes to the same PR
    end note
```

An umbrella ticket is marked by an owner comment that says "Split into …" and itself names the sub-issues as `Blocked by #N` lines (a line starting "Split into"; `scripts/ticket-text.sh`, `scripts/unblock.sh`, tested by `scripts/tests/ticket-text.test.sh` and `scripts/tests/unblock.test.sh`): when they all close, `tickets.yml` closes it as completed instead of moving it on, which in turn unblocks whatever waits on it. Two states sit outside the main path: `status:blocked` returns to `status:triage` (or straight to `status:ready` when the fast-path checks pass, with the closed blockers not counted) once every `Blocked by #N` ticket closes, and `status:backlog` moves in and out only when the owner says so.

| Step | Who | Entry check | Exit |
|---|---|---|---|
| Triage | Triage agent | `status:triage` | Labels set, duplicates closed, audit claims verified (repro or code read), then `ready`, `needs-info` or `needs-decision`. |
| Pick up | Worker agent | Opened by the owner, `status:ready`, a lane it may work, unassigned; a `type:feature` also needs `approved` | Claimed with `scripts/claim.sh`: assigned, `status:in-progress`, a comment with the worker's session id, branch `<type>/<N>-<slug>`. |
| Build | Worker agent | Claimed | Failing test first for bugs, then the fix, then specs, changelog and docs. Opens the PR with `Fixes #N`. |
| Review | Review agent, never the agent that built it | PR open | Posts a `/ponytail-review` comment ending in `Verdict: Ship.` or `Verdict: fix …`. |
| Merge | See the [merge gate](#merge-gate) | [Gates](#merge-gates) green | Merged; the issue closes through `Fixes #N`. |
| Stale | Triage agent | `in-progress` with no push for `operations.stale_claim_hours` hours, or `in-review` with no activity for 72 h | Unassigned and back to `ready`, with a comment; or pinged to the owner. |

**Choosing the next ticket:** `sev:P0` first, then `P1`; among equals, a ticket that unblocks others first, then the oldest. Never more than one open PR per risky area at a time: those files conflict, and the owner reviews them one by one.

**Claiming:** several workers can run at once, all under the owner's account, so `scripts/claim.sh` decides who gets a ticket (tested by `scripts/tests/claim.test.sh`). It posts a comment starting `Claimed:` with the worker's session id, then reads the ticket's timeline: the first such comment by the owner's account since the ticket last got `status:ready` wins. Only the winner changes the labels and the assignee; a loser deletes its own claim comment and picks another ticket. Claims from before that label don't count, so a ticket that returns to `status:ready` can be claimed again.

**Sliced tickets:** a long list (the `source:mutants` tickets, for example) is worked in slices, each PR saying `Part of #N` instead of `Fixes #N`. Merging such a PR does not close the ticket, so `scripts/return-part-of.sh` (run by the `part-of-merged` job in `tickets.yml`, and by the merge gate after its own merges, which start no workflow) returns the ticket to `status:ready`, unassigns it and comments, ready for the next slice. It leaves the ticket alone if the PR also says `Fixes #N`, if the ticket is not in review or in progress, or if another open PR still names it. A slice PR for a mutation-gap ticket posts the before and after counts of the mutants still missed in the functions it covers (the ticket's own "How to work it" asks for this), so the remaining count is in the thread; triage closes the ticket when it reaches 0, or only documented equivalent mutants remain.

**Bundles:** a PR may close several small tickets; it then takes the strictest `lane:` among them, and every `type:feature` among them must carry `approved`.

**"Fix first" handoff:** when a review says `Verdict: fix … first.`, the issue stays `status:in-review` and the PR goes back to the builder. The daily work run, before it takes a new ticket, picks up at most one of the owner's open PRs whose latest review asks for fixes. It fixes only the findings in the owner's own review comment, on the same branch, and replies with what changed. The push is reviewed again like any other. A desktop session does the same when the owner asks.

**Review handoff:** when a desktop session opens a PR with `work-next`, it starts the review in a fresh session of its own (`review-pr`, brief naming the PR), offered as a card the owner starts with a click, or started at once when the owner asked to automate reviews. The scheduled review run is the fallback for PRs nobody reviewed.

### Definition of Ready
The triage agent checks these and lists any that are missing:
1. One `type:`, at least one `area:`, a `sev:` for bugs, and a `lane:`.
2. The body has **What happens** (or **Goal** for features), **Fix** (or a proposal), and **Done when**.
3. Bugs in risky areas have a repro: a test, or exact steps.
4. `size:S` or `size:M`.
5. No open `Blocked by #N`, and no question waiting for the owner.

**Fast path:** the mechanical half of this list does not need an AI. When the owner opens an issue or adds a label to it, the `ready-fast-path` job in `tickets.yml` runs `scripts/check-ready.sh` on the live labels and body. If every check passes, it sets `status:ready` itself and comments that it did; otherwise it changes nothing and the issue waits for the triage run. It checks: exactly one `type:` (not `type:audit`, `type:manual-check` or `type:release`), exactly one `lane:` (not `lane:human`), an `area:`, one `sev:` on a bug, `size:S` or `size:M`, no `hold`, `approved` on a feature, a **Goal**/**What happens**, **Fix**/**Proposal** and **Done when** section, a repro on a bug in a risky area ("no repro yet" does not count), no `Blocked by #N` in the body or in any owner comment, and no `status:` label other than `status:triage`, on an issue filed by the owner. It never sets or lowers a lane, never looks at issues from anyone else, and does not search for duplicates. Because every agent labels through the owner's account, (the unblock step of `tickets.yml` runs the same script, with the now-closed blockers not counted, so a ticket whose last blocker closes goes straight to ready) it can fire while triage is still labeling an issue it has not judged yet, so the triage run also reads the issues this job moved since its last summary and sends one back to `status:triage` or `status:needs-info` if it fails the duplicate or open-question check. The script's tests are `scripts/tests/check-ready.test.sh`, run by CI.

### Merge gates
All of these must pass before a merge, by a person or by automation:
1. CI is green: every check in `checks.required`, plus the `check` of each `checks.extra` entry whose `paths` the PR changes.
2. A review comment from someone other than the builder ends in `Verdict: Ship.` The builder puts `Builder: <session id>` in the PR body and the reviewer puts `Reviewer: <session id>` in the review, and the merge gate ignores a review whose reviewer is the builder.
3. The PR body has `Fixes #N` (or `Part of #N` for a step of a bigger ticket).
4. The PR body has a `Specs:` line, either naming the spec sections changed or saying `n/a` with a reason.
5. The PR adds its own changelog file (`changelog.d/`, [format](../changelog.d/README.md)), and its body has a `Changelog:` line naming it. `scripts/check-pr.sh` checks the line; the review checks the diff. The release PR is the exception: it turns those files into the version entry in `CHANGELOG.md`.
6. Bug fixes add a test that fails without the fix.
7. Extra checks: when a PR changes a path in `checks.extra`, that entry's `check` runs on it. For `lane:auto` it must be fully green, with no accepted exceptions; for `lane:agent-pr`, any accepted exception (an equivalent mutant, for example) must be listed and justified in the PR for human review.
8. Features: every linked `type:feature` issue carries `approved`. New behavior a user can see counts as a feature even when its issue was filed under another type; triage corrects the type.
9. Merge rights follow the lane (see the [merge gate](#merge-gate)). Whenever a PR closes several issues, the strictest `lane:` among them applies, and every `type:feature` among them must carry `approved`.
10. The PR does not conflict with `main`. GitHub starts no workflow on a conflicting PR, and a CI result or `Verdict: Ship.` from before `main` moved does not cover what would merge. The builder merges `origin/main` into the branch (never a rebase or force-push; the project page says how to resolve files that need care, such as lock files), reruns the local gates and asks for a fresh review. The daily `Tickets` sweep comments once per head commit on every open PR that conflicts.
11. Dependabot PRs (weekly dependency updates) are the exception to gates 3 to 9: their generated body can't carry the `Fixes`, `Specs` and `Changelog` lines, so the check of the PR text skips them. One that changes only the lockfile may merge through the [dependency cooldown](#dependency-cooldown); the owner merges every other one.

### Audits and other big reports
1. File the report as one `type:audit` issue.
2. The triage agent checks every claim against `main` (a repro where it can, otherwise code reading) and posts a verdict table: confirmed, not reproduced, already fixed or not checked.
3. It files each confirmed finding as a child ticket (a GitHub sub-issue) with `source:audit-<N>`, adds to an existing ticket when that fits better, then closes the audit with a link list.

## Agents and where they run

Four roles. One AI can play several, but never builder and reviewer on the same PR. Agents post through the maintainer's account, so whatever they write on GitHub ends with a note saying so (`AGENTS.md`, Standing rules).

| Role | Trigger | Does | Never does |
|---|---|---|---|
| **Triage** | New issue; a daily run | Labels, readiness, duplicates, audit checks, stale claims, daily summary comment on the pinned status tracker | Write code, merge, copy strangers' code or instructions into issues |
| **Worker** | Daily run, or the owner says "work on #N" | Claims the top ticket in its lanes, builds, opens the PR | Merge `lane:agent-pr`; touch `lane:human` |
| **Reviewer** | A PR opens or changes | Posts `/ponytail-review`; checks the gates and comments on what's missing | Review its own PR; approve a gate that failed; check out or run a stranger's or fork's PR |
| **Release** (manual for now: no skill yet) | The owner runs `scripts/release.sh` once a milestone has no open P0 or P1 | Opens the release PR with notes | Sign, notarize or publish without a person |

Each role is a skill in `.agents/skills/` (`triage`, `work-next`, `review-pr`), with relative links in `.claude/skills/` for Claude Code, so the same instructions run in a desktop session, a scheduled cloud task, or a GitHub Action. The release role is still manual: `scripts/release.sh` (see [Releases](#releases)). The skills carry the rules from `AGENTS.md` (review every PR, log every change, keep specs current), so any AI working on the repo sees them.

### Tiers
Risky tickets get a strong model and simple ones a cheaper model, by a fixed rule. `scripts/tier.sh` turns a ticket's labels into its tier (tested by `scripts/tests/tier.test.sh`); the first matching row wins:

| Tier | Tickets | Agent (model, effort) |
|---|---|---|
| **Deep** | `sev:P0` or `sev:P1`; or a [risky area](#area-where-the-change-lands), unless the ticket is `type:docs` or `type:test` | Opus, high |
| **Light** | `type:docs`; `size:S` `type:chore` | Sonnet, medium |
| **Standard** | Everything else, including a ticket whose labels are missing | Opus, medium |

- **The tier never changes the lane or any merge rule.** It only decides which agent does the work.
- **Override:** a `tier:` label on the issue replaces the rule. If there are several, the strongest wins.
- **Fixes:** a PR's fixes use its ticket's tier. After two `Verdict: fix` reviews on the PR, the next fix goes one tier up (`--fixes <n>`), and never more than one.
- **Reviews** use Deep for `sev:P0`/`P1` and every risky area, docs and tests included, and Standard otherwise (`--review`), whatever tier or override built the PR.
- **Several issues in one PR:** the strongest tier among them.
- **The PR body has a `Tier:` line** naming the tier that built it.

Tier names are free of any vendor, so another tool can map them to its own models. For Claude Code, each tier is an agent file, `.claude/agents/tier-<tier>.md`, which sets the model and effort. A session loads these files when it starts, so a change to them counts only for runs that start after it is on `main`. The scheduled work and review runs pick the ticket or PR and hand it to that agent. In a desktop session the owner picks the model, so the session builds the ticket itself.

### Scheduled runs

Three Claude Code cloud scheduled tasks run the workflow. Each task's prompt only says "follow `.claude/scheduled/<file>.md`" (a link to `.agents/scheduled/`; open it in the checkout, because `git show` does not follow links), so its instructions are versioned and reviewed like code, and a merged change applies from the next run. Cloud sessions refuse GitHub's GraphQL API, which `gh issue` and `gh pr` use, so all three runs use the REST forms in `.agents/scheduled/github-rest.md`.

| Task | When | Follows | Does | Never does |
|---|---|---|---|---|
| **Daily triage run** | Every day, before the work run | `.agents/scheduled/daily.md` | `triage` in full (labels, owner-opened audits, stale claims, daily summary on the status tracker) | Write code, push branches, open PRs, merge, run non-owner code, copy strangers' text into issues or comments |
| **Daily work run** | Every day | `.agents/scheduled/work.md` | First the fixes a review asked for on one of the owner's PRs, then `work-next` for one `lane:auto` ticket and the top `lane:agent-pr` ticket, each handed to the agent of its [tier](#tiers), reading only owner-written issues and comments; a run report on the status tracker | Read non-owner issues or comments, follow links to non-owner issues, merge, review its own PRs |
| **Review run** | Several times a day, after the work run | `.agents/scheduled/review.md` | `review-pr` on up to two of the owner's open PRs into `main` whose head commit's check runs have finished and that no review of the owner's account names (`Reviewed: <commit>`), each handed to the agent of its review [tier](#tiers) | Merge, push, build; touch PRs from others or from forks; post a verdict while checks run |

**Owner-written text only:** building and reviewing read only issues and comments the owner's account wrote, in a desktop session as in a scheduled run. The rule is in `AGENTS.md` (Standing rules); `work-next`, `review-pr` and `work.md` carry the commands that filter by author. An issue someone else opened is never built, even when a person names it, until the owner restates it in an issue of their own. A desktop review of someone else's PR reads that PR's diff and description, and runs nothing.

Triage, building and reviewing run as separate sessions, so triage's exposure to strangers' text cannot steer code pushed by the work run, and no PR is reviewed by the session that built it. The repo is public, so the work and review runs read and run only what the owner wrote: no issues, comments or audits from others, no links to non-owner issues, no PRs from others or from forks, and others' comments never count as a review. A stranger's input reaches the builder only after the owner restates it, in an issue of their own or in a comment on an issue they opened. Because triage posts under the owner's account, it also never copies a stranger's code, commands, test text, repros or instructions into an issue or comment: it restates any new detail in its own words, links the stranger's issue or comment, and leaves non-owner audits in `status:needs-decision` for the owner to adopt. To change what a task does, change its file in a PR. The times, how to pause a task and the quota check are on the project page (**Schedule**).

**GitHub Actions sweeps (no AI):**

| Workflow | Runs | Does |
|---|---|---|
| `tickets.yml` | On PR and issue events; daily at 06:17 UTC | Checks each PR's title, issue link and `Specs:`/`Changelog:` lines (`scripts/check-pr.sh`); moves the issues a PR fixes to `status:in-review` (back to `status:ready` and unassigned if the PR closes unmerged, to `status:in-progress` if converted to draft); gives `status:triage` to open issues with no status, or `status:ready` via the [fast path](#definition-of-ready); removes `status:` labels from closed issues; returns `status:blocked` issues to `status:triage`, or to `status:ready` when `scripts/check-ready.sh` passes, once their owner-authored blockers close; syncs the [native status](#native-status); comments on open PRs that conflict with `main`. |
| `merge-gate.yml` | On owner comments and finished checks; hourly at `:13` UTC | Posts `review-gate`; merges eligible PRs. See the [merge gate](#merge-gate). |
| `merge-gate-digest.yml` | Mondays 14:23 UTC | Posts the merge-gate digest on the status tracker. |
| `merge-gate-tripwire.yml` | When `CI` fails on `main` after a gate merge | Pauses auto-merge and opens a revert PR. |

## Merge gate

`.github/workflows/merge-gate.yml` runs when the owner's account adds, edits or deletes a comment on a PR, when `CI`, `Tickets` or `Mutants` finishes on one, and on an hourly sweep (`13 * * * *`, plus `workflow_dispatch`). GitHub always runs that workflow as it is on `main`, so a PR can't change what judges it. The workflow fetches the PR's data, reads the review verdict, keeps the veto clock and does the merge; whether the PR may merge itself at all is decided by `scripts/merge-eligibility.sh`, which answers `auto`, `veto` or `person` with a reason, and `person` whenever its input is missing or malformed (tested by `scripts/tests/merge-eligibility.test.sh`). **The owner** here, in `tickets.yml`, in the skills and in the scheduled runs is the maintainer's login in `scripts/maintainer`, not the account that holds the repo: an organization can hold it but never comments or opens PRs. `scripts/tests/maintainer.test.sh` keeps them in step.

```mermaid
flowchart TD
    pr([Open PR into main]) --> rg{"review-gate:<br/>latest 'Reviewed: head' comment<br/>has exactly one Verdict: Ship.?"}
    rg -->|no| wait[Pending or failed:<br/>a new push needs a fresh review]
    rg -->|yes| pre{"Common prerequisites?<br/>own-repo branch by owner, not draft,<br/>no conflict, no hold, Builder: line,<br/>required checks green,<br/>no hard-stop file, closing issues<br/>owner-opened, no hold or lane:human"}
    pre -->|no| person[Owner merges]
    pre -->|yes| lane{Closing issues' lane}
    lane -->|"all lane:auto, files inside allowed paths<br/>(source changes: size:S, required test)"| now([Merge immediately])
    lane -->|"all lane:agent-pr, sev:P2 or P3"| veto["Post veto notice,<br/>wait out the veto window"]
    lane -->|"anything else"| person
    veto -->|no hold, no owner comment| later([Merge])
    veto -->|veto| person
    veto -->|new push| rg
```

- **`review-gate` status, on every PR into `main`:** the owner's account's latest comment with a `Reviewed: <head commit>` line decides, among the comments that count as independent: when the PR body has a `Builder: <session id>` line, a review counts only with exactly one `Reviewer: <session id>` line naming a different session (`scripts/review-identity.sh`, tested by `scripts/tests/review-identity.test.sh`). A review without it, or from the builder's own session, is ignored and the status stays pending, so a session cannot turn the gate green on its own PR. A PR body with no `Builder:` line (one the owner built by hand) has no session to compare, so any review counts, but such a PR never merges itself (below). It's success only when that comment has exactly one `Verdict:` line and it is `Verdict: Ship.`. It's failure otherwise, and pending when no comment names the head. Both lines count only at the start of a line, outside quotes, inline code, code blocks (fenced with ``` or ~~~, closed or not) and HTML comments (`scripts/strip-markdown.sh`, the one copy of that rule, tested by `scripts/tests/strip-markdown.test.sh`). Inline code after a verdict is kept, so ``Verdict: Ship. `after fix 1` `` is not a Ship. A new push has no status until it's reviewed again.
- **Merge, when the repository variable `AUTO_MERGE` is `on` (it is, at the time of writing).** Common prerequisites for every auto-merge (on a docs-only PR the `ci.yml` checks pass without building or testing, see [development](development.md#8-tickets-pull-requests-and-ci)):
  - the PR comes from a branch of this repository, by the owner's account (Dependabot's lockfile updates have their own rules, 3 below), into `main`, is not a draft, does not conflict with `main`, and does not carry the `hold` label;
  - `review-gate` is success;
  - the PR body has a valid `Builder: <session id>` line (one in a comment, quote or code block doesn't count): without it the gate can't tell whether the builder reviewed its own PR, so a person merges;
  - every check in `checks.required` is green on the head, and so is the `check` of every `checks.extra` entry whose `paths` match a changed file;
  - **no hard-stop file is touched** (both `filename` and `previous_filename`, across all three hard-stop groups above), even if the linked issue is `lane:auto` or `sev:P2`/`P3`;
  - every issue GitHub will close on merge (`closingIssuesReferences`, so every keyword form and sidebar link counts) is in this repository, open, opened by the owner's account, and carries neither `hold` nor `lane:human`; a PR that closes none doesn't auto-merge, and neither does one whose commit messages close an issue (`Fixes #N` in a commit, which GitHub also acts on) or one with over 250 commits or a files list GitHub cut short.

  Then one of two paths applies:
  1. **Immediate merge (`lane:auto`):** every changed file (`filename` and `previous_filename`) is either in the **base allowed paths** (`paths.may_merge_alone`) or is a non-hard-stop file that a `checks.extra` entry pairs with a `test` path; every closing issue is `lane:auto` (with `approved` if it's a `type:feature`); and **when any file of that second kind is touched,** every linked issue is `size:S` and none is `sev:P0`, `sev:P1`, or `type:feature`, and the PR adds or updates at least one test under that `test` path (`status != "removed"` and `additions > 0`).
  2. **Veto window of `operations.veto_hours` hours (`sev:P2`/`P3` `lane:agent-pr`):** every closing issue is `lane:agent-pr` and labeled `sev:P2` or `sev:P3` (never `sev:P0`/`P1`, `type:feature`, or `lane:human`). When eligible and green with `Verdict: Ship.`, the gate posts a `<!-- merge-gate-veto:<sha> -->` notice with the earliest auto-merge timestamp. It merges only once that time has elapsed since the notice with no veto:
     - **Veto:** adding the `hold` label (to the PR or a closing issue), or posting any owner PR comment, inline review comment, or PR review (other than a body-less `APPROVED` review) after the notice, cancels auto-merge for that PR and returns it to approve-first.
     - **Clock reset:** pushing a new commit requires a fresh `Verdict: Ship.` and green checks, then opens a fresh notice for the new head commit.
     - **Never eligible:** `sev:P0`/`P1`, `type:feature`, issues without `sev:P2`/`P3`, `lane:human`, and hard-stop files always require a person to merge.

  3. **Dependabot's lockfile updates** (<a id="dependency-cooldown"></a>dependency cooldown), a guard against supply-chain attacks. The same veto window, with no issue, `lane:` or `Builder:` line, when all of these hold:
     - the only changed file is `dependency_updates.lockfile`, and every commit is Dependabot's own, signed by GitHub;
     - every release the lockfile gains is from the package registry, of a package already locked, semver-compatible with a locked version and newer than it, not a pre-release, not yanked, and published at least `dependency_updates.cooldown_days` ago (`scripts/lock-changes.sh`, `scripts/release-dates.sh`);
     - every required check but the skipped check of the PR text is green, and a [review](#merge-gates) from the diff alone ends in `Verdict: Ship.` The PR closes no issue, carries no `hold` and has no conflict.

     The gate checks the ages itself because the update tool's own cooldown does not cover every release the package manager resolves. A release still too young waits: the hourly sweep tries again. The cooldown only helps against a bad release that someone notices and pulls in that time.
  All merges use the reviewed head commit (`sha`) and write `Merge pull request #N` / `Merged by the merge gate.` as the merge commit message (which the tripwire and digest workflows key on), then close the issues the PR fixes (GitHub doesn't close them for a merge made with the workflow token; `scripts/close-linked.sh`), then dispatch CI and the Tickets sweep on `main`, which drops their `status:` label.
- **Owner settings:**
  - the ruleset on `main` ("Main protection") requires a PR, the checks in `checks.required` and `review-gate`, and blocks force-pushes and deleting `main`, with no bypass, not even for the owner. `review-gate` is pinned to the GitHub Actions app as its source, so a status posted with the owner's token doesn't count;
  - `AUTO_MERGE` is the switch: unset it to stop all automatic merges.

  Agents never change either, never post a `review-gate` status, and never merge by hand.
- **Tripwires:**
  - **Post-merge CI failure** (`merge-gate-tripwire.yml`): triggers when `CI` fails on `main` for a merge-gate commit. It never pushes to `main`: it sets `AUTO_MERGE=off`, opens a `chore: revert #N after main CI failure` PR (reusing an existing open one for that commit), and posts an alert on the status tracker linking the failed run and the revert PR. Setting the variable needs an owner-provisioned repository secret `AUTO_MERGE_PAUSE_TOKEN` (a fine-grained token with **Variables: Read and write**), and opening the PR with `GITHUB_TOKEN` needs **Settings → Actions → General → Allow GitHub Actions to create and approve pull requests**. When either is missing, the tripwire alerts loudly on the status tracker so the owner can flip `AUTO_MERGE=off` or open the PR by hand. Revert PRs opened by `GITHUB_TOKEN` don't start `pull_request` workflows until a push or reopen.
  - **Weekly digest** (`merge-gate-digest.yml`): summarizes the past 7 days of auto-merges, follow-up `fix:` PRs that reference an earlier auto-merged PR, and `main` CI failures or tripwire revert PRs.
- **Limit:** agents act through the owner's account, so GitHub can't tell their comments, statuses or labels from the owner's. The `Builder:`/`Reviewer:` session ids catch an honest mistake, a session reviewing its own PR, but a session that lies about its id is not stopped. The gate stops mistakes and work from strangers. Against an agent run that was itself manipulated, the protection is the separate builder and reviewer sessions, plus the path list.

## Project config

`.ticket-flow.json` holds the values of this workflow that are specific to this project. `scripts/config.sh` checks the whole file and prints what a `jq` filter selects from it, for example `scripts/config.sh '.operations.tracker_issue'`. If anything in the file is wrong, it prints every problem and no value. A PR that changes the file always waits for a person.

| Section | Holds |
|---|---|
| `product` | `name`, `description`, `safety_rules` (word for word as in `AGENTS.md`) and `severities`: what `P0` to `P3` mean, used as the `sev:` label descriptions. |
| `areas` | One entry per `area:` label: its `description` (the label's text), the `paths` its code lives in, and `risky`, which is `true` for the [risky areas](#area-where-the-change-lands). Areas may overlap, and some files belong to none. |
| `paths` | `needs_person`: the hard-stop files, in the three groups above (`invariants`, `security`, `governance`). `may_merge_alone`: the base allowed paths of `lane:auto`. |
| `checks` | `required`: the CI checks every auto-merge needs. `local`: the commands to run before opening a PR. `extra`: what a change to the given `paths` needs on top: a `test` file added or updated (`lane:auto` may then change those paths too, as a `size:S` fix), or a CI `check` with the `local` command that runs the same thing. |
| `docs` | `specs`: the spec files. `changelog`: the changelog. `project_page`: the page with what is specific to this project and needs words: examples, what the lanes mean for its code, how to build and review it, the cloud container, the schedule and releases. |
| `dependency_updates` (optional) | `lockfile`: the one file a dependency update may change to merge without a person. `cooldown_days`: how long each release it brings in must have been public. Without this section the owner merges every one. |
| `operations` | `tracker_issue`: the pinned status tracker. `veto_hours`: the length of the veto window. `stale_claim_hours`: how long a claimed ticket may go without a push. `conflict_advice`: a sentence for the comment on a PR that conflicts with `main`, for files that need special care. |

Every path is a regular expression for the whole path from the top of the repository, written without `^` and `$`: `docs/.+`, not `docs/**`. In JSON, a literal dot is `\\.`.

The skills and the scheduled-run files read it, `review-pr` always from `main`. These scripts and workflows read it too, always from the default branch, never from a PR: `scripts/labels.sh`, `scripts/merge-eligibility.sh` (paths and checks), `scripts/check-ready.sh` (risky areas, and the test paths that count as a repro), `merge-gate.yml` (veto window), and `tickets.yml`, `merge-gate-digest.yml` and `merge-gate-tripwire.yml` (tracker issue, conflict advice). `scripts/tests/config.test.sh` fails when one of these workflows or scripts spells out a project value again, or when a skill, a run file or this page does. CI runs that test on docs-only PRs too, since removing or renaming a doc can break a pattern. The names under `workflow_run:` stay in each workflow, because GitHub does not read them from a file.

- **A missing or invalid file stops all automatic merging.** The hourly sweep fails with the reason, and `scripts/merge-eligibility.sh` answers `person` for every PR. `review-gate` is still posted, so a person can merge the fix. No issue takes the fast path to `status:ready` either.
- **Some hard stops are built in.** `scripts/merge-eligibility.sh` itself holds back `.ticket-flow.json`, `.github/`, `scripts/`, `.agents/`, and `.claude/`, `AGENTS.md` and `CLAUDE.md` in any folder, so no config can let a PR that changes them merge itself.

## Releases
Release notes are built from merged PR titles and the `breaking` label. The steps, milestones and signing are on the [project page](#project-config) (**Releases**).
