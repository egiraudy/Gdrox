# Changelog

## Unreleased

### Safety Gate, Holding and data protection
- Deletions run before transfers, keep plan order, and an approved deletion finishes before a time slice yields, so an approved hold is not re-opened (#103, #105).
- Repeated deletions fold into the pending Safety Gate hold (#59). An approved hold or upload guard is used up only once its deletes or uploads actually run (#161, #181). Restore ends the hold for every hold type (#137).
- The ransomware guard catches in-place encryption, renamed copies, mixed bursts, and rewrites that arrive together with renames or new files (#199, #243, #402).
- Temp, backup and symlink items are held instead of blocking a folder uncheck (#44, #48). A held folder records its content size (#54). The Holding area can be emptied and shows its real on-disk size (#52).
- A stuck Holding item no longer stops the expiry purge or fails the cycle (#178). An item edited in Holding after a Drive delete comes back (#308). Recovery keeps the old version when moving it to Holding fails after a swap (#312). An item edited in Holding still gets its conflict and Journal entry when reading it back fails (#459).
- The purge permit is taken before files are held on uncheck, and the held folder is re-checked before purging (#132, #135).
- A revoked Shared Drive is explained in its Safety Gate hold (#214).
- Leftover `.gdrox-cycle-*` names are finished, never pushed or uploaded (#179).
- Sync pauses on a full disk, whichever layer hits it, and on a revoked sign-in from any sync step (#45, #134).
- Safety Gate hold reasons and their Journal entries now show in the active macOS app language (English, French, and Spanish) with locale-formatted counts and sizes (#430).
- Journal entries written while syncing (downloads, uploads, renames, deletions, conflicts, crash recovery) now show their detail in the active macOS app language; older entries and the CLI keep the English text (#365).
- Journal entries for resolved conflicts, Holding (restore, delete, edit brought back) and folder selection (uncheck, detach, save) now show their detail in the active macOS app language, and so do the two Holding reasons written when a folder is unchecked; older entries and the CLI keep the English text (#437).
- Journal entries about sync mode, saved settings and configuration, renames that settle a name clash, offline-copy exports and automatic pauses now show their detail in the active macOS app language, whether the agent or the CLI wrote them; older entries and CLI output keep the English text (#438).
- Hygiene bundle from #226: record replaced stubs in Holding, write migration backups via a temp file before replacing the old backup, avoid re-logging already-trashed Shared Drive revocations, create agent logs `0600` append-only, loop on extended 429 rate-limit deadlines, drop unused `download_file_range`, and fix `--yes`, `delete-again`, and upload-session docs/help (#448).
- Approving a large merge into an excluded Drive folder now covers only the files it listed: a file added afterwards asks again, and Review list shows every file (#252, #458).

- An old version kept at the staging path when moving it into Holding fails can now be deleted, emptied and expired like any held item (#317, #457).

### Sync engine: planner, renames and conflicts
- A file edited or renamed after Gdrox was killed right after downloading it, or right after renaming it on Drive, now syncs as an ordinary change instead of leaving a conflicted copy, a second file or an undone rename (#503, #532).
- In Read Only, a file edited here and deleted on Drive is recorded as one conflict, not a new one every cycle (#257, #462).
- A pause, a revoked sign-in or a full disk while uploading the conflicted copy of an edit conflict now stops or fails the sync instead of being ignored; the conflict is still recorded (#258, #475).
- A pause or revoked sign-in while checking for a Drive edit that landed during an upload now stops the sync and keeps the journal entry, instead of being ignored and losing that edit's conflicted copy (#472, #485).
- A conflicted copy whose download or upload fails right after the local edit is moved aside now still appears in the Conflicts list (#278, #483).
- A file edited on this Mac and renamed on Drive in the same sync no longer leaves sync planning a no-op rename on every cycle (#449, #454).
- Local and remote discovery are decoupled from transfers, with bounded concurrent workers (#25).
- A planned Drive rename never overwrites a newer Drive move; Drive names are kept on moves, and the post-move location is recorded on edits (#183, #140).
- Rename handling: chains into a freed name, folders swapping names, adopted items that trade names, an adoption waiting for the op that frees its name, and renaming a folder then recreating its old name all converge (#282, #293, #295, #297, #198). A file moved out of a trashed folder into a freed name lands (#292). Downloads and local moves wait for a name another synced item holds (#307).
- A folder renamed on Drive into the name another folder was just renamed away from on this Mac keeps that name instead of getting a disambiguation suffix (#298).
- Files swapping names inside a folder that takes a renamed folder's old name now land in one cycle instead of keeping their temporary names for a cycle (#283, #460).
- A new Drive item never takes over a renamed item's local entry, and a conflicted copy never takes over the original's row (#271, #277).
- A file moved under a new inode stays the same Drive file; move detection ignores ignored names such as `report.pdf~` (#204, #305).
- Dependent planner ops are ordered, and both sides of new/new clashes are kept (#165).
- Conflicts: same-day conflicts get their own conflicted-copy name (#177); resolution checks Drive, the Safety Gate and unsynced copies first (#154); edits inside a folder trashed on Drive raise an edit-vs-delete conflict (#162); a local delete vs a Drive edit records a conflict with Delete again (#184).
- The Journal explains when a deleted file is downloaded again (#157).
- Only the owner may trash a My Drive item, in the planner and the Drive client (#213, #281).
- Special files (named pipes and similar) are skipped; macOS packages are case-insensitive and a time slice never ends inside one (#158, #205).
- A blocked new download is not fetched again every cycle (#275).
- Discarding a conflict copy on Drive marks it trashed in the local index right away, so it can't be downloaded again before Drive reports the trash (#486).

### Crash recovery and durability
- Crash-recovered downloads are verified and installed like a normal download, with a race check on resume and no duplicate on a 409 resume (#139, #143).
- Crashes during renames, holds and shortcut writes converge (#200). The old file is kept after a crash mid-swap (#88).
- Affected folders are made durable before database commits (#378).
- The database is rebuilt only when it is corrupt (#130).
- Sync-root moves are reported and persisted; periodic jobs stay on schedule (#133).
- Upload session URIs are journaled in the state DB, not the keychain (#83).
- An update upload cut short and then trashed on Drive is no longer resumed into the trashed file on launch: the next sync records an edit-vs-delete conflict and keeps your edit (#251, #476).
- A revoked sign-in during launch recovery pauses sync and keeps unfinished uploads, downloads, Drive trashes and folder creates for after sign-in, instead of dropping them (#250, #470).

### Selective sync and folder rules
- A blocked uncheck now says why: a folder moved on this Mac asks you to sync the move first, and an unreadable sync folder says so, instead of the unsynced-edits text (#341, #484).
- A folder-selection Save commits all its rules at once and stays visible if refused (#201, #43). The CLI `select` and `SelectFolder` use the same checked batch path (#159).
- Selections whose downloads won't fit on disk are refused (#56).
- Excluded folders: a new local folder merges into a same-named excluded Drive folder, large merges are held, and same-name files are reported (#80, #85). Uploads into a bridged excluded folder still go through the merge guard (#185). Files at the top of My Drive can be excluded (#113).
- Unchecking a folder while keeping a subfolder checks a package such as `Doc.pages` like a folder, so an unsynced edit inside it blocks the Save instead of going to Holding (#422).
- Unchecking: a Drive folder is trashed only after a successful pre-trash pull (#131); locally renamed folders are found by `local_file_id` (#327); an uncheck is blocked when an item was moved into a kept folder (#355); the cleanup walk ends on a parent loop (#243); detached tags are cleared on re-include and moved-in items are no longer tracked (#371).

### Drive client, quota and uploads
- Drive error classification covers quota, `Retry-After` dates and 4xx (#182). Every Drive write requests the full file field list (#141). Every page of `revisions.list` is read (#142).
- Upload chunks go through the quota governor and stop on fatal errors; reserved quota lanes wait out the full gap and cannot livelock; concurrency grows one step per round (#164, #163, #202).
- An edit upload keeps the file's Drive MIME type (#136).
- Drive edge cases: change events, move locks, cap-sized chunks, strict versions (#216).
- Service accounts: exact token URIs, key sign-in checks the account first (#167). Upload sessions' IDs are redacted in logs (#21).
- Early audit batches fixed selective sync batch atomicity, HTTP 401 refresh, Shared Drive feeds, flaky-network recovery and quota pacing (#21, #22, #24).
- A 410 from an expired upload session, or from any Drive call but the change list, is no longer reported as an expired change token; the upload fails as rejected and the next attempt starts a fresh session (#463).
- A broken OAuth client or service-account key now pauses sync and asks to sign in again instead of retrying forever (#466).
- The folder list in `gdrox folders` and profile setup now reads every page from Drive, so a My Drive with more than 1000 top-level folders shows all of them (#259, #478).

### Performance
- A Read Only profile with a file edited locally and deleted on Drive checks for its open conflict with one lookup instead of loading every open conflict each cycle (#487).
- Upload workers stay busy on large backlogs (~9x faster) and quota state is shown (#36). Workers raised to 8 download / 6 upload (#28).
- Rescans between full scans cover only watcher-reported paths (#39). New local files are hashed in parallel, and hashing is skipped when no Drive file could match (#62, #63).
- Folder path lookups are built once per selection Save (#50). Indexes for per-cycle queries and for the deferral check (#206, #300). SQLite batching and lighter IPC polling (#24). Hot UI/CLI paths are cached (#26).

### macOS app
- You can sign out of Google from Settings and keep your setup: folder choices, history and files stay, nothing syncs until you sign in again with the same account (#544, #550).
- The app now works with one Google account: no profile names, Profile ID field or switcher, and Add Account only while no account is set up. Installs that already have several accounts keep the switcher until one is left (#548).
- **Setup and accounts:** fresh installs are guided to set up instead of showing a connect error; unfinished setup is guided to a sync folder, and setup finishes with the agent running (#87, #90). A revoked profile can sign back in from the app, and sign-in no longer undoes changes made while it waited (#88, #89). Paused setup, dry-run outside setup, remove account, change folder and select all (#96). A sync folder that overlaps another profile's is refused (#155).
- Gdrox supports Intel Macs as well as Apple silicon: signed builds are one universal app, and CI tests both (#516).
- A downloaded Gdrox.app no longer crashes at launch: its icon was looked up in the build folder of the Mac that made it (#516).
- **Dry run:** the report can always be reviewed and approved, with a busy state per account; it says "Waiting for dry-run review" instead of an endless refresh; the detailed report is shown (#98, #101, #211).
- **Notifications and status:** anything waiting on the user raises a notification (#40). Sync status sits under the app name and confirmations use the header status row, so the header and tabs stop jumping (#67, #70). The menu bar panel closes when it opens the Dashboard (#69). The Dock icon shows only while the Dashboard is open (#86). Live Sync Workers panel on the Dashboard (#28).
- **Settings and Journal:** Settings scrolls and rejects bad speed limits; search keeps Save (#217). Journal search covers the whole period, not the newest 500 rows (#180).
- **New:** an About tab with the app and agent versions (#280), a build number raised by every merge to main, and a restart banner for an older agent (#279). The full hold list is shown (#211).
- **Localization:** English, French and Spanish with a language selector (#338).
- The menu bar panel shows the app's version and build under "Gdrox"; clicking it opens the Dashboard on the About tab (#515, #529).
- **Stability:** repeated keychain prompts at launch stop (#58); IPC waits longer for sync-locked requests and explains timeouts (#51); lifecycle and IPC client hardening (#208); the stub opener trusts the agent and handles symlinked roots (#210); the file layer follows the volume and its own safety rules (#207); bundle versions and helper entitlements fixed (#217).

### Agent, CLI and IPC
- Schema v4 and IPC DTOs now store optional translatable `{code, args}` messages alongside persisted Journal details, Safety Gate hold reasons, and Holding item reasons for localized rendering in the macOS app (#420).
- The CLI works offline only when no agent is listening (#203), and has parity with the app (#212). The Supervisor no longer races the app's agent, and switching service account works while syncing (#166). Holding operations resume sync (#215).
- `gdrox config --root` saves a relative folder as an absolute path, and a failed service-account sign-in in the app starts the account's agent again instead of leaving it stopped (#260, #480).
- Startup step timings are logged in the agent's `started` line (#65).
- Rust IPC hardening and a safe duplicate rename (#215). Portability prep: slash mapping separated from Windows names, `portable_strict_names`, TZif footer (#218).

### Security, updates and release
- Gdrox now lives at `gdrox-app/Gdrox`: update checks, links and docs use that address, and the updater refuses downloads from the old one (#531, #537).
- The update check targets the official Gdrox repository and the manifest requires an Ed25519 signature (#75, #76). The updater checks redirects, checksums and versions (#209).
- Audit batch 1 fixed the Safety Gate, NSFileCoordinator use, symlink snapshots, `upload_id` redaction, the updater and the StateDb mutex (#21); batch 3 added release signing (#24).
- A threat and security model joins the architecture spec (#322).
- `scripts/release.sh` creates release PRs and tags (#348).
- A release tag now builds, signs and notarizes the app in GitHub Actions after the owner approves it, and uploads it to a draft release (#514).
- OAuth branding: logo, privacy policy, terms of service and home page (#107). Trademark policy and NOTICE (#111).

### Removed
- The Phase 0 spike, a hand-written MD5, dead code, the unused `files.copy` path and unbuilt spec items (#29, #66, #26).
- The `fix-gdrox-issues` skill, keeping its safety invariants (#369).

### Tests
- A test checks that Keep Local refuses to resolve a conflict when reading the synced row fails, instead of skipping the "modified since shown" check (#320, #489).
- A test-only build feature, `test-endpoints`, can point the Drive client, downloads and token refresh at a local fake server on `127.0.0.1` or `localhost`; a release build ignores it, and CI checks that the agent's release build does not turn it on (#425, #473, #482).
- A seeded random-sequence simulator test checks that no file is lost, no purge bypasses the Safety Gate, Drive file IDs survive renames and sync settles, and replays any failure from its seed (#424, #452).
- A local fake of the Drive v3 API, served over HTTP on `127.0.0.1` for tests, answers the token, account, change feed, file listing, revision, ranged download and export calls Gdrox makes, and refuses and reports any delete or empty-trash call; uploads and file changes come next (#474, #497).
- The local fake Drive also creates, renames, moves and trashes files and takes resumable uploads (new files and updates, chunks, progress query), so the real Drive client can be tested end to end, including an interrupted upload that resumes; a delete or empty-trash call still fails the test (#425, #474, #498).
- Simulator tests cover a new-file upload that finds its reserved Drive ID already created with the same bytes, and the counts reported when Drive changes a file just before its edit uploads (#467).
- Simulator tests cover the concurrent download and upload pools: a failed transfer stops new launches, the pools yield for a refresh only after a transfer and with work left, a package transfers whole before a yield, deferred uploads are counted, and the app sees the running upload's worker (#479).
- The simulator can inject a full Drive disk (`RemoteErrorKind::DiskFull`), and a simulator test checks that a full disk during the conflicted-copy upload fails the cycle and still records the conflict (#477, #499).
- Unit tests cover the executor's worker tracking, package tracking, upload interleaving, resumable-session check and shared-drive polling cadence (#501).
- Simulator tests check that a sync op that fails for good leaves no folder shown as active but keeps the op counted as pending in its folder, and that a finished op is no longer counted (#238, #504).
- Tests check that the profile record and clean-shutdown flag are written to the database, and that activity search finds paths with a backslash or control character, and matches on path, detail or action alone (#239, #500).
- A test opens version 1 and version 2 databases and checks they upgrade to the current schema and keep their Holding rows (#309, #488).
- A macOS test starts the real `gdrox-agent` on a throwaway home and profile against the local fake Drive, kills it with `SIGKILL` at random moments over 24 rounds of new files, renames, edits and Drive-side files, restarts it each time, and checks that nothing is lost or deleted, renamed files keep their Drive ID, and both sides end up identical; a failure prints its seed. A test-only secret store (`GDROX_TEST_SECRET_DIR`, only in `test-endpoints` builds) stands in for the Keychain (#425, #502).
- Wire fixtures: JSON for every request and response is generated from the `gdrox-ipc` types and decoded by the Swift tests, so a protocol change that the app cannot read fails a test (#426, #492).
- A simulator test checks that launch recovery records the new staging path on its journal row after a swap, so a second recovery still finds the old version (#507).
- Simulator tests check the sync summary counts each finished or deferred op once (Read Only, a missing Drive parent, a file gone or trashed on Drive), that deletes held by the Safety Gate stay counted as pending in their folder, that a file which only starts with a Google Doc shortcut is kept, and that a merge into an excluded folder with no shared names reports none (#238, #509).
- A simulator test checks that launch recovery resumes a new file's interrupted download, even when the same bytes were put at its path, instead of keeping the partial transfer as an old version of the file (#238, #510).
- Simulator tests check that the ransomware guard reads file contents only when a plan could reach its burst: never for one rewrite, and never for renames that keep the extension (#238, #530).
- The simulator's hash-check fault hook has a doc comment, and the comment on the launch-recovery staging-path test reads as one paragraph (#508, #511).

### Documentation
- The website is served at `gdrox.app` (#541, #542).
- The OAuth setup guide uses `gdrox.app` for the home page, privacy policy and terms that Google checks (#531, #539).
- The architecture spec now says the kill -9 agent test accepts a duplicate kept as a "conflicted copy" (tracked in #503) and lists what its workload does not generate: deletes, folder renames and a second rename of an unrecorded file (#505, #506).
- Documented the core's two direct `std::fs` exceptions (`db.rs` state database files and `timezone.rs` TZif lookups) in `specs/Gdrox architecture.md` (#453).
- Clarified in the architecture spec that unchecking blocks whenever an item's local parent path differs from the path Drive agreed on, including a locally renamed parent folder or an unsynced Drive move (#450).
- A contributor guide (`CONTRIBUTING.md`) links new contributors to the ticket workflow, local gates, PR requirements, safety limits and security policy, with links back from `AGENTS.md` and `docs/ticket-workflow.md` (#451).
- Corrected the `ProfileConfig` doc comment to note that upload session URIs are stored in `op_journal`, not the OS secret store (#447).
- The `review-pr` skill now says the `Reviewer:` line must be a single id token, made up if the session has none, because the merge gate ignores a review whose `Reviewer:` line has spaces or notes (#469).
- `AGENTS.md` and the `review-pr` skill now say that a posted review must carry a `Reviewed: <head sha>` line and one `Verdict:` line, which `/ponytail-review` output lacks (#445).
- User guide refreshed for the current app, with screenshots retaken in one style, plus a new menu bar popover screenshot (#71, #72, #220). README leads with selective sync (#84); README claims, CLI example, spec placeholders and signing notes corrected (#219).
- Step-by-step guide to build and run Gdrox locally (#116). Crash recovery spec drops the copy search by operation ID (#304).

- A security policy (`SECURITY.md`) explains how to report a vulnerability privately, what is in scope and what to expect (#429).
- The ticket workflow doc now describes how the workflow runs today, with diagrams for the flow, lifecycle, scheduled runs and merge gate; the archived phase 0 snapshot is removed (#435).

### Tests
- Simulator and unit coverage for: local delete of a file the user doesn't own, the `incompleteSearch` guard (#60, #64); Safety Gate windows, approval scope and trash/folder-create recovery (#230); launch recovery of uploads, downloads and holds (#231); swapped-download size checks (#234); Safety Gate, selective sync and conflict gaps (#242, #313); planner and executor mutation gaps (#347, #356); StateDb counters, Shared Drive flags and selection rule removal (#403). Audit batch 4 expanded runtime coverage (#26).
- Tests for the sync controller's pause, shutdown and preemption flags and the per-folder pending and active counts the app shows (#423).
- `cargo-deny` and `cargo-mutants` are set up (#229).
- Tests for how Drive names become local names (control and Windows-reserved characters, dot names, byte-limit cuts that keep the extension and whole characters) and for Google Workspace stub kinds, links and extensions (#464).
- Tests for Shared Drive feed ids, the root path, the macOS slash mapping in older saved volume rules, malformed version numbers, and what a platform gets from the filesystem and host defaults it does not override (#471).
- Tests for which scanned local changes are written to the database, how local and Drive rows read back, which journal steps a new sync folder discards, how a Drive change page is applied and counted, and which database errors count as damage (#239, #481).

### Dependencies
- `rusqlite` and `serde` updated (#233), then `rusqlite` 0.44 (#389); `reqwest` 0.13 keeping the bundled TLS roots (#390); `sha2` and `md-5` 0.11 (#387); `base64` 0.23 and `rand` 0.10 (#386).
- `gdrox-core` and then the rest of the workspace move from `chrono` to `jiff` (#353, #380).
- `Cargo.lock` refreshed (#109, #376). `actions/checkout` upgraded to v7 (#375).

### Project tooling and ticket workflow
- Agents end what they write on GitHub with a note saying which agent did it on behalf of the maintainer (#563, #564).
- The skills, the scheduled-run files and `docs/ticket-workflow.md` hold only general rules now: Gdrox's values come from `.ticket-flow.json` and its own rules from `.agents/project.md`. The run files moved to `.agents/scheduled/`, with a link left in `.claude/scheduled/` (#521, #562).
- The merge gate and the ticket automation read their paths, checks, veto window and tracker issue from `.ticket-flow.json`; if that file is missing or invalid, nothing merges by itself, and it can never unprotect itself, the workflows, the scripts or the agent rules (#520, #561).
- Agents that build or review read only issues and comments the owner wrote, in desktop sessions as well as scheduled runs, and never build an issue someone else opened (#545, #560).
- The ticket workflow's project settings (areas, protected paths, checks, spec files, tracker issue) are in one checked file, `.ticket-flow.json`; `scripts/labels.sh` is the first to read it, and a PR that changes it always waits for a person (#519, #559).
- The rules that decide whether a PR may merge itself moved out of the merge gate workflow into a tested script, `scripts/merge-eligibility.sh`; missing or malformed data always leaves the PR to a person (#518, #558).
- The merge gate and ticket scripts no longer drop the text after a code block whose closing fence is longer than its opening one, or after a line that starts with inline triple backticks, so a second verdict there is seen (#555, #557).
- The maintainer-login test no longer searches other checkouts under `.claude/worktrees`, and a workflow step whose `OWNER=` line is commented out now fails it (#547, #556).
- The merge gate no longer reads an example review inside an indented code block as a real one: the gate and every ticket script now share one rule for ignoring examples, `scripts/strip-markdown.sh` (#517, #554).
- CI lints the workflows with actionlint and the shell scripts with ShellCheck, both pinned, and the `| grep -q` checks under `pipefail`, the merge gate's included, can no longer miss a match by racing (#536, #553).
- A PR that changes only docs or specs no longer waits for builds, tests or CodeQL: the checks report success without running them (#551, #552).
- The maintainer-login test checks each workflow step on its own, so a step that uses the login without reading it from `scripts/maintainer` fails the test even when another step in the same file reads it (#535, #546).
- The merge gate also waits for the Intel macOS check, `check-macos-intel` (#516).
- The merge gate, ticket automation, skills and scheduled runs recognize the owner by the login in `scripts/maintainer` instead of by who holds the repo, so they keep working when Gdrox moves to an organization (#531, #533).
- A fork PR that names a ticket no longer keeps it in review after a `Part of #N` slice merges; only open PRs from this repository count (#493, #494).
- A merged `Part of #N` PR returns its ticket to `status:ready` and unassigns it, so the next slice can be picked up without waiting for the triage run (#490, #491).
- The merge gate now closes the issues a PR fixes after it merges one, since GitHub leaves them open for a merge made with the workflow token (#455, #456).
- A ticket whose last blocker closes now goes straight to `status:ready` when it passes the mechanical readiness checks, instead of waiting in triage for the next run, and an umbrella ticket marked by a "Split into" comment closes itself once its sub-issues close, unblocking what waits on it (#441).
- CI is back on with a faster workflow and `cargo-deny`, installs the `cargo-deny` binary and pins `macos-15` (#263, #382).
- Ticket workflow: labels, issue forms and PR template (#267); triage, `work-next` and `review-pr` skills (#270); PR gate checks and status labels (#287); sweeps re-check labels, fail on a failed list, and strip status labels from closed issues (#291, #289); blocked issues unblock when blockers close (#352); `status:backlog` copied to GitHub's native status (#373).
- Scheduled runs: instructions, REST access to GitHub, and a split of the daily run into triage and owner-only work (#302, #303, #354). Feature tickets are built only after the owner approves them (#315). `lane:auto` PRs auto-merge behind a review gate (#328); the ruleset and auto-merge are on (#337).
- Dependabot checks Cargo and GitHub Actions weekly with grouped updates, and the PR title and body checks skip its PRs (#428).
- Triage and review hardening: strangers' text kept out of owner issues, review-pr guards against stranger and fork PRs, pending checks and non-main PRs are skipped, PRs with merge conflicts are flagged and fixed, PRs whose review says "fix first" are revisited, unmerged or draft PR issues are returned and fenced `Fixes` ignored, the Status tracker is found by number (#379, #395, #396, #392, #383, #398, #393). PR reviews start in their own session from `work-next` (#400).
- Every PR adds a line to this changelog: the rule, a `Changelog:` line in the PR template checked by `scripts/check-pr.sh`, a review gate, and `scripts/release.sh` turning *Unreleased* into the version entry (#411).
- A review written by the session that built the PR no longer turns `review-gate` green: the PR body names its `Builder:` session and a review needs a `Reviewer:` line naming another one (#443, #446).
- Reviews wait for CI: `work-next` no longer starts or offers a review until the required checks have finished, and `review-pr` posts nothing while checks run, even when started from `/ponytail-review` (#440).
- The work run's quota check is documented, and the conflict sweep job runs with its own `pull-requests: write` permission (#405, #409).
- Every agent is told to claim a ticket before writing code (#385). Workflow lanes, area lists and bundle rollup aligned, Phase 0 table archived, and phase 3 documented (#397, #306). Skills moved to `.agents/skills` with Claude Code links (#394).
- Merge-gate tripwires: post-merge CI failures on main pause auto-merge, open a revert PR and alert #269, and a weekly digest summarizes auto-merges, follow-up fixes and failures (#412).
- Pure SwiftUI views extracted into `macos/Sources/GdroxApp/Views/` and allowlisted in the merge gate so UI-only `area:mac-app` fixes can auto-merge via `lane:auto` (#413).
- Merge gate now enforces a hard-stop list of invariant-enforcing, security, and governance files, allowing `size:S`, simulator-tested, mutation-clean fixes in other data-safety crate files to auto-merge via `lane:auto` with mechanical `cargo-mutants` CI enforcement (#414).
- CI jobs run with a read-only token (#418).
- Merge gate now runs an hourly sweep and applies a 24-hour veto auto-merge window (with a `hold` label and owner comment/review vetoes) for eligible `sev:P2`/`P3` `lane:agent-pr` PRs while keeping `sev:P0`/`P1`, features, auth, IPC, updater, and hard-stop files approve-first (#417).
- CodeQL security scanning runs on GitHub Actions and Rust on every PR, push to `main`, and weekly schedule as a non-required check (#421).
- A complete issue the owner files, with its labels and Goal, Fix and Done when sections in place, goes straight to `status:ready` instead of waiting for the daily triage run (#433).

