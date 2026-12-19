Gdrox, Google Drive client: portable core, macOS first

Nov 29, 2026 (updated Dec 4, 2026) · @Etienne

## Summary

Build the sync engine as a portable Rust core with a thin shell per platform: macOS first, Windows and Linux later. It mirrors chosen Drive folders into an ordinary local folder, as classic Dropbox did. Unchecked folders do not exist on disk, unless the user chooses to keep a detached copy. Checked folders are fully local and work offline.

| Option | What you get | Cost | Verdict |
| --- | --- | --- | --- |
| Plain folder + file watcher | Real files on a local volume, full control of sync timing and deletes, the same model on all three platforms | You build change detection, conflict handling and Finder badges | **Choose** |
| [File Provider](https://developer.apple.com/tutorials/data/documentation/fileprovider/replicated-file-provider-extension.md) | Online-only placeholders, system-managed replication | macOS controls eviction and sync pacing; [Dropbox documents](https://help.dropbox.com/installs/macos-support-for-expected-changes) a fixed CloudStorage location and package limitations | Revisit only if placeholders become a requirement |
| FUSE-style virtual disk | Streaming access | Third-party filesystem layer, poor offline behavior | Reject |

Three invariants drive every choice below:

1. No byte of user content is destroyed unless a verified copy exists elsewhere or it is recoverable from a trash.
2. Uncertainty (unmounted disk, partial listing, lost database) pauses or merges. It never deletes.
3. Drive file ID is identity. Paths and local names are only a projection.

Assumed scope: your own multiple accounts first, possibly open-sourced later for single users, each of whom may run several instances. My Drive first, shared drives later. macOS first (current releases, outside the Mac App Store, binaries signed with Developer ID and notarized; `build-macos-app.sh` signs the agent, CLI and Supervisor with the app's entitlements and stamps `CFBundleVersion` into the app and the extension, #197: the build number's leading integer part, overrides included. The build number (#272) comes from `scripts/build-number.sh`: `main`'s first-parent commit count for a clean build of a `main` commit, so every merged PR raises it by one, and `<n>-dev.<sha>` otherwise. A release (#77) is a PR opened by `scripts/release.sh` that bumps the workspace version and `CFBundleShortVersionString` and adds a `CHANGELOG.md` entry, plus a `vX.Y.Z` tag on its merge commit on `main` and a GitHub release with that entry as notes (no binaries until #345). `build-number.sh` computes the build number once per app build, and both `GdroxBuild` in the app's `Info.plist` and `gdrox_ipc::BUILD` in the agent and CLI carry it; updates come from a release `update-manifest.json` signed with Ed25519 into `update-manifest.json.sig` by `gdrox update sign-manifest`, and the app and CLI verify that signature against the public key built into them before trusting the version, download URL or SHA-256, #196); Windows and Linux are long-term targets.

## Components and data model

Per profile, one background agent hosts the Rust core and owns the database and all sync-root and network writes. Shells (a menu bar or tray app, a command-line tool and a file-manager extension) only send it requests, using one versioned newline-delimited JSON protocol (32 MiB bounded frame cap on the JSON, newline not counted, enforced by both sides; a reply in another protocol version is refused, the hard stop for wire-format changes; the status reply also carries the agent's `agent_version` and `agent_build`, which older agents omit, and the app shows a **Restart agent** banner when that build differs from its own `GdroxBuild` or is missing (#272). For UI localization (#264, #363), `ProfileStatusDto` carries an optional `sync_phase_code`, `Response::Message` carries an optional structured `message: {code, args}`, `ResponseEnvelope` carries an optional `error_message: {code, args}`, `ActivityItemDto` carries an optional `detail_message: {code, args}`, and `SafetyHoldDto` and `HeldItemDto` carry an optional `reason_message: {code, args}`, always alongside the English fallback text so the CLI and older agents/apps stay compatible without breaking protocol v1. The Dashboard's **About** tab reads the app's version once (`GdroxBuildInfo`, showing "unknown" outside a built bundle, never a made-up number), asks the selected profile's agent for its status (not running when nothing accepts the connection, not reachable when it connects but gives no good reply in time, or its version), and shows the `NOTICE` and `TRADEMARKS.md` that the build script copies into the app's Resources (#235); the agent drops a connection that sends no request within 30 s, #197; the Swift client retries `EINTR` and gives requests that wait on `sync_lock`, a scan or Drive a 300 s timeout instead of 10 s, #196) over a Unix domain socket (macOS, Linux) with `SO_NOSIGPIPE` enabled on client and agent sockets (#197) or a named pipe (Windows) that accepts only the same OS user. When the agent is running, mutating CLI commands forward over IPC; only when the agent is stopped (no socket, or nothing accepts on it) does the CLI acquire the profile lock (`ProfileLock`) directly; any other IPC failure (a bad frame, a dropped connection, a different user) is an error naming the agent, never a silent offline run (#191). Offline `report` refuses to run before Drive is indexed, like the agent's, and the agent's `Report` holds `sync_lock`, preempting a running cycle. Profiles cache their Drive `root_folder_id` so the agent starts cleanly offline and resolves the root ID lazily on the first online cycle. On macOS the app is SwiftUI (stopping the agents it started when it quits, even if no window ever opened; finishing a long account action without touching whichever account is selected by then; withdrawing a removed account's notifications, #196; gating secondary Dashboard tab polling on window visibility and per-tab counters, and using the lightweight in-memory `GetFolderPending` RPC for live 800 ms folder progress; localizing all UI views, banners, alerts, notifications, and Finder Sync strings via `GdroxIPC`'s `.lproj` string catalogs (`en`, `fr`, `es`, `Localizable.strings` + `Localizable.stringsdict`) bundled into `GdroxMacOS_GdroxIPC.bundle` (resolved from `.app/Contents/Resources/`, `.appex/Contents/Resources/`, or the enclosing host app's `Contents/Resources/` before falling back to SwiftPM `Bundle.module`), defaulting to macOS `Locale.preferredLanguages` with live in-app override in App Group `UserDefaults` (`gdrox.appLanguage`, falling back to `.standard`) and locale-aware byte/timestamp formatting, #264), the extension is Finder Sync (badges, copy link, save offline copy), a lightweight `GdroxSupervisor` spawns/supervises one `gdrox-agent` per profile with clean `SIGTERM`/`SIGINT` child teardown (`SIGKILL` after a 3 s grace period) and crash-loop backoff, and the agent is registered with SMAppService. The Supervisor writes each child's output to `~/Library/Logs/Gdrox/agent-<id>.log`, as the app does. It does not start an agent while the profile's `agent.lock` is held (by the app's own agent or an offline `gdrox` command), or while a fresh `maintenance` file sits in the profile folder: the app writes that file while it has stopped the agent to run an offline `gdrox` command (`config`, `profile remove`, service-account sign-in), and the file covers the moment between the agent exiting and the command taking the lock, and the Supervisor ignores one older than 10 minutes, left over from a crashed app (#152). Service-account sign-in saves the key under the profile lock, so the app stops the agent first, then starts it again and resumes it if it was paused by a revoked sign-in.

Both observers write facts into the database; only journaled, gate-approved operations change either side.

### State database

SQLite in WAL mode, with `synchronous=FULL` and `fullfsync=ON`, stored in the profile's data directory (Application Support on macOS), never inside the synced folder. Bulk writes (remote index pages, incremental changed-only local scans, coalesced `AdoptDir`/`AdoptFile` batches, selective uncheck/detach deletes) commit in batched transactions, and interactive IPC/conflict/upload checks use indexed primary-key / `local_file_id` point queries and `SELECT COUNT(*)` aggregates rather than full-table scans. It keeps three trees, so the planner can tell which side changed.

| Table | Key fields | Meaning |
| --- | --- | --- |
| remote\_node | fileId, parentId, driveName, mimeType, sha256 / md5, size, headRevisionId, version, trashed, capabilities, resourceKey, shortcut target | Last known Drive state, including excluded folders (metadata only). Every Drive endpoint that returns a file, reads and writes alike, asks for the same field list (`FILE_FIELDS`), so items Gdrox just created, uploaded, moved or trashed keep their ownership, capabilities, resource key and shortcut target (#128) |
| local\_node | account, volume ID, local file ID, parent, on-disk name, name key, size, mtime, hash | Last observed disk state |
| synced\_node | account, fileId ↔ local file ID, agreed parent, local name, content hash, revision | The merge base: what both sides last agreed on |
| selection\_rule | account, folderId, include / exclude / detached, local file ID when detached | Selective sync, by ID so renames and moves keep the rule |
| conflict | id, fileId, conflicted-copy fileId and inode, kind, base / local / remote revision, detected time, status | Unresolved conflicts, kept across restarts |
| op\_journal | op id, type, preconditions, state, pre-generated fileId, upload session URI, staging path | Crash recovery (bearer session URIs live here, in the `0700` profile directory, not the keychain: keychain items re-prompt after every rebuild without a Team ID, #82) |
| cursor | account, one changes page token per feed (user and each shared drive), watcher resume token if the platform has one | Resume points |
| shared\_drive | account, drive ID, name, enabled flag, last polled time, last activity time | Per-drive Shared Drive discovery & adaptive quiet-drive polling (schema v2) |
| held\_item / safety\_hold | held paths, expiration, reason (+ optional `reason_message_json` in schema v4); pending/approved/rejected bidirectional safety holds & manifests | 30-day Holding area & unbypassable Safety Gate state |
| activity\_log / audit\_log | 45-day user-facing sync activity journal (a synced file deleted on this computer and downloaded again is logged as `restore_deleted` with the reason, such as Read Only mode; optional `detail_message_json` in schema v4 stores `{code, args}` alongside English `detail`; every `executor.rs` journal entry with a detail writes a code (`journal_*`, listed in `executor_persisted_message_codes()` and mirrored in `PERSISTED_MESSAGE_CODES` and the Swift renderer, with a parity test; file names, paths and raw error text are args, never translated), #365; so does every entry in `conflicts.rs`, `holding.rs` and `selective.rs` (`CONFLICT_`/`HOLDING_`/`SELECTIVE_PERSISTED_MESSAGE_CODES`), and the two `selective.rs` Holding reasons also save the same message as `held_item.reason_message_json`, #366; and so does every entry written by `gdrox-agent` and `gdrox-cli` (`journal_messages.rs`: the builders both use, so the same event has the same code, and `AGENT_CLI_PERSISTED_MESSAGE_CODES`; pauses pass the raw error as an arg), #367; a search by path, detail or action covers the whole 45 days, #171); append-only destructive-action audit trail | Visibility, troubleshooting and forensic safety audit |

Every row is keyed by account, because one file ID can appear in two accounts. Local file and volume IDs are opaque values supplied by the platform layer. The planner is a pure function of these trees: no I/O, no clock, no platform calls. That makes it testable with millions of generated histories.

### Storage-provider interface

The engine reaches Drive only through one trait. The production implementation wraps the API client and quota governor, both in the core; the simulator supplies a fake with scripted failures. This is a test seam, not a promise to support other providers.

```rust
#[allow(async_fn_in_trait)] // statically dispatched
pub trait RemoteProvider: Send + Sync {
    async fn list_shared_drives(&self) -> Result<Vec<SharedDriveInfo>, RemoteError>; // default: none
    async fn start_token(&self, feed: &FeedId) -> Result<PageToken, RemoteError>;
    async fn changes(&self, feed: &FeedId, after: &PageToken) -> Result<ChangePage, RemoteError>;
    async fn list(&self, feed: &FeedId, page: Option<&PageToken>) -> Result<ItemPage, RemoteError>;
    async fn metadata(&self, id: &FileId) -> Result<RemoteItem, RemoteError>;
    async fn revisions(&self, id: &FileId) -> Result<Vec<Revision>, RemoteError>;
    async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, RemoteError>;
    async fn create_folder(&self, reserved_id: &FileId, parent_id: &FileId, name: &str)
        -> Result<RemoteItem, RemoteError>;
    async fn download(&self, id: &FileId, rev: &RevisionId, offset: u64, fs: &dyn LocalFs,
        to: &Staged) -> Result<u64, RemoteError>;
    async fn upload(&self, req: &UploadRequest, fs: &dyn LocalFs, resume: Option<&UploadSession>,
        journal: &dyn SessionJournal) -> Result<RemoteItem, RemoteError>;
    async fn update_metadata(&self, id: &FileId, change: &MetadataChange)
        -> Result<RemoteItem, RemoteError>;
    async fn export(&self, id: &FileId, kind: ExportType, fs: &dyn LocalFs, to: &Staged)
        -> Result<u64, RemoteError>;
    async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), RemoteError>;
}
```

This is the trait in `crates/gdrox-core/src/traits.rs`, without doc comments (#197). The interface has no permanent delete. `download`, `upload` and `export` take `fs: &dyn LocalFs` so staging writes and snapshot reads flow strictly through the filesystem abstraction. `journal` (`DbSessionJournal`) persists the bearer upload session URI in `op_journal` before bytes are sent (#82). `revisions` reads every page of `revisions.list` (1000 per page): Drive lists revisions oldest first, so the newest, which the post-upload race check needs, is on the last page (#129).

## Portable core and platform interfaces

The Rust core holds everything with a decision in it: planner, safety gate, executor, journal, database, Drive client, quota governor, naming policy, conflict rules and the simulator. It sees the platform through three interfaces, written as guarantees rather than as macOS primitives, so a platform that cannot meet a guarantee says so through `probe` and the core refuses that root.

- `LocalFs`: scan, stat, stage, snapshot, create (never clobbers), replace (returns the displaced version), rename, hold and restore, durability, item tags.
- `Watcher`: dirty paths plus an explicit `Lost` event, so overflow always means rescan.
- `Host`: secret store, power and network conditions, opening URLs, data directory.

The core calls `std::fs` directly in only two places, neither of which touches user files:

- **State database files (`crates/gdrox-core/src/db.rs`):** `StateDb::open` creates the database's parent folder, `move_db_aside` renames a corrupt database and its `-wal`/`-shm` sidecars aside, and `migrate_if_needed` manages pre-migration backups (removing stale or failed `.v<ver>.bak.tmp` files and renaming the finished backup over `.v<ver>.bak`). These are portable `std::fs` calls inside Gdrox's own data folder, and SQLite opens the same path itself.
- **Time zone lookups (`crates/gdrox-core/src/timezone.rs`):** reading system TZif files from zoneinfo directories and `/etc/localtime` stays in the core until a port without zoneinfo files needs them behind `Host` (see **Platform matrix** below).

An excerpt of `LocalFs` (the full trait in `traits.rs` adds staging, hashing and snapshot-reading helpers, `create_dir`, `remove_empty_dir` and `available_bytes`):

```rust
pub trait LocalFs: Send + Sync {
    fn probe(&self, root: &Path) -> Result<RootInfo, FsError>; // identity + capabilities
    fn scan(&self, dir: &RelPath, depth: Depth) -> Result<Scan, FsError>; // says if complete
    fn stat(&self, path: &RelPath) -> Result<Option<Entry>, FsError>;
    fn open_staging(&self, op: OpId) -> Result<Staged, FsError>; // same volume as root
    fn snapshot(&self, path: &RelPath, op: OpId) -> Result<Snapshot, FsError>;
    fn create(&self, staged: &Staged, to: &RelPath) -> Result<Installed, FsError>; // never clobbers
    fn replace(&self, staged: &Staged, to: &RelPath, expected: &Fingerprint)
        -> Result<Replaced, FsError>;
    fn rename(&self, from: &RelPath, to: &RelPath, expected: &Fingerprint)
        -> Result<(), FsError>; // never clobbers
    fn hold(&self, path: &RelPath, op: OpId) -> Result<Held, FsError>; // no unlink here
    fn restore(&self, held: &Held, to: &RelPath) -> Result<(), FsError>;
    fn purge(&self, held: &Held, permit: PurgePermit) -> Result<(), FsError>;
    fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError>; // best effort
    fn remove_tag(&self, path: &RelPath, key: &str) -> Result<(), FsError>;
    fn make_durable(&self, items: &[DurableItem]) -> Result<(), FsError>;
}

pub enum Replaced {
    Done { new: Fingerprint, displaced: Held }, // caller must inspect `displaced`; once swapped, never Err
    Stale,                                      // target changed; nothing happened
    Busy,                                       // another process holds it; retry
    Partial { leftovers: Vec<RelPath> },        // stopped midway; recovery examines these
}

pub enum WatchEvent {
    Dirty { path: RelPath, recursive: bool },
    Lost,        // overflow or gap: rescan
    RootChanged, // pause and re-probe
}
```

The signatures compile against stub types (Rust 1.100 or later). `purge` needs a `PurgePermit` that only the safety gate can mint, and no method unlinks user data, so the gate stays unbypassable across platforms. `RelPath` is a sequence of names, not a string, so each platform applies its own separators and length limits. The planner and executor are tested against an in-memory `LocalFs` that can inject `Partial`, `Busy` and `Lost`.

The core is a library with no UI. Three crates sit above it: the agent (core plus the real `LocalFs`, `Watcher` and `Host` for one OS), the command-line shell (the first and reference client) and the per-OS native shells. The command-line shell offers every app control (#197): `gdrox settings` (caps, metered pause, timezone, debug API logging), `gdrox duplicates list|rename`, `gdrox log --path`, `gdrox stubs open` (agent link first, the stub's own link only without an agent), and `--yes` on every permanent Holding delete. It goes through the running agent when there is one; offline it takes the profile lock and applies the same rules: a direct `gdrox sync` honours saved caps, offline and metered pause, journaled upload sessions and the clean-shutdown flag; Shared Drive enable/disable uses the selection Save path (free space, dirty files); `profile remove` stops a running agent first and removes its socket; exports never replace an existing file.

### Platform matrix

| Concern | macOS (first) | Windows | Linux |
| --- | --- | --- | --- |
| Atomic replace | `renameatx_np` swap: exact, keeps both files | [`ReplaceFileW`](https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-replacefilew) with a backup name: several steps, new file ID, can stop midway (errors 1175 to 1177), so return `Partial` | [`renameat2`](https://man7.org/linux/man-pages/man2/rename.2.html) `RENAME_EXCHANGE` where the filesystem supports it, else the same recovery path as Windows |
| Create without clobber | `RENAME_EXCL` | exclusive create then move | `RENAME_NOREPLACE`, filesystem-dependent |
| Change watching | FSEvents with a persisted event ID | [`ReadDirectoryChangesW`](https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-readdirectorychangesw): a buffer overflow discards everything, so rescan; no resume token | inotify: one watch per directory, a user watch limit, [queue overflow loses events](https://lwn.net/Articles/605128/); no resume token |
| File identity | volume UUID + inode | volume serial + file index | device + inode |
| Name rules | Table below | [Reserved characters and device names (CON, NUL, COM1...), no trailing space or dot](https://learn.microsoft.com/windows/win32/FileIO/naming-a-file), path length limits | Only `/` and NUL; case-sensitive by default |
| Snapshot | APFS clone | Copy, discard if the source changed | Reflink where supported, else copy |
| Secrets | Keychain | Credential Manager | Secret Service, with an encrypted file fallback |
| Shell | Finder Sync, menu bar | Explorer overlay handlers, tray | Per file manager, tray |

Core consequences: the naming policy is a core module that takes a per-volume rule set from `probe` (case sensitivity, normalization, reserved names, length) rather than hardcoding macOS. On macOS, `probe` asks the sync root's volume for its case sensitivity (`pathconf(_PC_CASE_SENSITIVE)`), so a case-sensitive APFS volume gets case-sensitive keys (#195). Windows reserved names and trailing dots get the same mapped-and-stored treatment as `:` does today. A Linux volume that is case-sensitive can hold two Drive names differing only by case, but a root that may later be copied to macOS or Windows should still use the strictest key, which is a per-profile option. The rule set keeps two switches apart (#197): `slash_maps_to_colon` (the macOS convention below; elsewhere a Drive `/` becomes `_` and `:` is kept) and `disallow_windows_reserved` (device names, `<>"\|?*`, trailing spaces or dots; in that mode a Drive `/` becomes `_`, since Windows forbids an on-disk `:`). The profile option `portable_strict_names` (config file, default off) turns the second on for any volume; choose it before the first sync, as turning it on later gives affected items new local names. Display timezones read the system TZif files, including the v2+ POSIX footer (`CET-1CEST,M3.5.0,M10.5.0/3`) for times after the last listed transition (2037 in current files); the OS file lookups (zoneinfo directories, `/etc/localtime`) stay in `gdrox-core`'s `timezone.rs` until a port without zoneinfo files needs them behind `Host`. Recovery treats `Partial` as a first-class state, which also covers the macOS crash-after-swap case.

## Sync engine and selective sync

Every cycle runs observe → plan → safety gate → execute → commit. Events only say where to look; the planner acts on state.

### Remote observation

1. Call `changes.getStartPageToken` **before** the first listing, so nothing slips between them.
2. Build the tree with a flat `files.list` (pageSize 1000, narrow `fields`), not one query per folder. Hold nodes whose parent has not arrived yet.
3. Poll `changes.list`. Apply a page and save its next token in one transaction.
4. A folder move or trash can change many effective paths. Derive descendants from the tree; do not expect one change per child.
5. Treat `removed` (deleted or access lost) as a remote deletion, subject to the safety gate.
6. Reconcile My Drive and every enabled Shared Drive with a full listing weekly and after errors; the schedule is stored in the profile database, so restarts don't reset it (#121). Never infer deletion from a partial or `incompleteSearch` result.
7. Shared drives: keep one feed and token per drive (driveId, supportsAllDrives, includeItemsFromAllDrives) beside the user feed, and deduplicate by file ID. Quota grows with each feed: ten shared drives plus the user feed, all polled every 30 s, cost 2,200 units per user per minute. Poll quiet drives less often, and at once when the user opens them in the app.

### Local observation

- Watcher events only mark paths dirty. On overflow, a gap, a changed root or an unusable resume token, rescan. macOS uses FSEvents with file-level flags and a persisted event ID; a platform with no resume token rescans at every start.
- Compare local file ID, size and mtime at the volume's precision; hash only when they differ.
- Editors that save by rename create a new file ID. Same path + old file ID gone = new content of the **same Drive file**, which preserves sharing links.
- Upload after a file has been quiet for a few seconds. Snapshot it (a copy-on-write clone where the volume supports it, otherwise a copy that is discarded if the source changed meanwhile), then hash and upload the snapshot.
- Echo suppression: before a rename or swap, journal the expected path, file ID, mtime and size. An event whose observed state matches all of them is the agent's own write; anything else, including a later save to the same path, is processed normally. Match own uploads in the changes feed by file ID and revision the same way.

**Op order within a plan (#151).** Ops run in phases (local folders, adoptions, local renames, remote folders and moves, holds and trashes, transfers, uploads), with four dependency fixes. Drive moves into existing folders run before new Drive folders are created, so a name a rename frees (folder `A` renamed to `B`, a new `A` made in its place) is free first; moves into a folder created in the same plan run after it is created, and a move into a brand-new local folder is planned on the cycle after that folder is created (#186). A hold that frees the target of a local rename runs just before that rename, and so does every rename that waits on it through a chain (`c` to `b` waits for `b` to move to the freed `a`, #247), except a rename out of the held path, which always runs before the hold. A rename that must do both, leaving a held folder for a name another hold frees (a file taking its trashed folder's name), goes through a temp name: out of the folder before the holds, into the freed name after them (#284). Other holds stay after the renames, so a held folder never sweeps up a child being moved out. Nested local renames are rebased so each is valid when it runs: a source under a folder renamed earlier follows it, and a target under a folder renamed later points at the folder's current place. A rename-cycle temp path that an earlier rename in the plan moves its file to is already in the folder's new name, so an earlier rename of the old folder at that name never moves it (#283). A local rename whose target is still occupied (its hold waiting in the Safety Gate) is deferred to the next cycle instead of failing the cycle. A local rename into a name another synced item still holds (its own rename runs later in the plan, or never in Read Only) moves the file, and its record waits like a held adoption (#296). A download into such a name waits until the rest of the plan has run, then runs if the name is free; otherwise it is deferred without writing the file, with one activity record per file, not repeated while the wait repeats (#299). When two Drive siblings share a name because one is renamed away on this Mac and Drive renamed the other into it, the one renamed on this Mac yields the name, so the folder Drive named keeps it without a disambiguation suffix (#298). A new Drive item never takes over a local file or folder that a synced item still owns: when Drive renames an item and reuses its old name for a new one, the new item is downloaded or created once the path is free, instead of adopting the renamed item's entry (#244). Until then each cycle defers it: a new folder whose path is still occupied waits, and so does everything planned inside it; a download or shortcut write whose path is occupied waits too, rather than failing the cycle, and a new download is not transferred until its path is free (#274). A shortcut is rewritten in place only over its own file (or our crash leftover), never over another file holding its new name while its local rename waits (#273). Rename cycles go through temporary `.gdrox-cycle-*` names, placed in the target's folder so a file moving out of a held folder never waits inside it. After a crash, or when the second stage of a rename had to wait, a synced file found under one is moved on to the path Drive gives it on the next cycle, never renamed on Drive, and a temp name is never kept as the file's local name (#247). An unsynced item with such a name is never uploaded (#170).

### Conflict rules

| Local | Remote | Result |
| --- | --- | --- |
| Edit | Edit, different hash | Remote keeps the name; local becomes `name (conflicted copy, device, date).ext` and uploads as a new file. If that name is taken (an earlier conflict the same day), the next free `name (conflicted copy, device, date, 2).ext`, `…, 3).ext` is used, chosen just before the rename (#168) |
| Same hash | Same hash | Record as synced, transfer nothing |
| Delete | Edit | Edit wins: download again and record an `edit_vs_delete` conflict, whose **Delete again** holds the restored file and moves it to Drive Trash through the Safety Gate (#173). A restore with no Drive edit (Read Only, or not yours to trash) is not a conflict; the activity note explains it |
| Edit | Delete | Edit wins: upload as a new file, tell the user. "Deleted" includes trashed or unshared on Drive through any parent folder, and a file an app re-saved under a new inode at the same path (#148). An edit saved into Holding after the hold (an app kept the document open) wins too: see the Holding rules (#276). In Read Only nothing uploads, so the plan repeats every cycle: the conflict is recorded once, and not again while one is open for that file (#257) |
| Move / rename | Different move / rename | Remote wins; local item follows. This holds when Drive's move lands after the plan was made too: a planned Drive move or rename first checks the file's current Drive name and parent, and is deferred to the next cycle if either changed (#172) |
| Move | Edit | Apply both |
| New file | New file, same name key | Keep both, disambiguate locally |
| New file or folder | New folder or Google file, same path | Remote keeps the name; the local item becomes `name (conflicted copy, device, date)` first and uploads as a new item on the next cycle (#151) |

Drive v3 exposes no ETag for a conditional overwrite ([one client falls back to v2 for it](https://github.com/openclaw/gogcli/pull/929)). So re-read metadata just before an update, then check the revision list afterwards. If an unknown revision landed between your base and your upload, download it as a conflicted copy. If the re-read already shows a newer Drive revision, the local edit moves to a conflicted copy and uploads as a new file, and Drive's version downloads to the original path. Whenever a local edit moves aside to a conflicted copy (here or when resolving an edit-vs-edit conflict), the original's `synced_node` row is dropped before the move, so the copy is never read as a rename of the original Drive file, even if the download fails or the agent crashes in between (#245).

Order operations by dependency: create parents first, apply moves, then deletes bottom-up (local holds and remote trashes), then transfers. Deletes go before transfers so an approved Safety Gate hold runs in the next time slice instead of waiting behind a download backlog, and a freed name is free before a transfer reuses it. Break rename cycles through a temporary name.

**Reviewing conflicts.** Each conflict is saved until resolved. Edit-versus-delete entries record that the edit won and offer to delete the file again, through the safety gate. The app lists them. For two competing versions it offers **Open both**, **Keep both**, **Keep remote** or **Keep local**. Keeping local uploads it as a new revision of the original file. The version not kept goes to the holding area, and its Drive copy to Drive trash through the safety gate. Each resolution is a journaled operation that stops if either version has changed since it was shown. Before changing anything, a resolution checks that neither file changed on disk since it was synced or, for a copy never synced, since it was last scanned; for **Keep local** in Write Mode, that Drive still has the revision the conflict was recorded against. It asks the Safety Gate first whether the discarded Drive copy may go to Trash, and a pause leaves the conflict open. **Keep local** uploads before touching the disk and then runs the post-upload revision check, so a crash in between leaves Drive one revision ahead for the next sync to download, and a Drive edit landing in the gap becomes a conflicted copy (#144).

### Selective sync rules

- A folder tree with **Include** / **Exclude** controls, showing sizes computed from cached metadata and a propagated synchronization indicator rolling up from synced descendants (`Synced` / `Syncing`, `Partial` when an ancestor contains synced subfolders or an included folder has excluded subfolders, `Excluded`). A child inherits its parent unless it has its own rule. Advanced `detach` and `inherit` rules remain supported in the engine and CLI (`gdrox select detach` / `inherit`) without cluttering the end-user Dashboard UI. One-folder changes (`gdrox select include --apply` / `exclude` / `inherit`, and the `SelectFolder` IPC request) go through the same `apply_folder_selection_batch` as the app's Save, so they get the free-space check, kept subfolders and Holding for temp files (#147). The target is a folder ID, a folder name (refused when several folders share it; files never match) or the "Files at the top of My Drive" row (`gdrox:root-files`, which cannot be detached). The CLI uses the root folder ID cached at configure time, so it works offline.
- **Unchecking:** require every local descendant to be clean and uploaded. Commit the exclusion to the database first (all the rules of one Save in a single transaction, so a failure leaves the whole selection as it was, #189), move the folder to the app's holding area, verify it again, then purge. Local folders (and kept subfolders or top-level files being unchecked, as well as detaches) are located by their synced `local_file_id`—checking the agreed path first and falling back to a single root scan—so a folder renamed or moved locally before the change synced is still dirty-checked and held instead of treated as absent and re-uploaded as a duplicate; if the item's local parent path differs from the path Drive agreed on (a local move rather than a rename, a parent folder renamed locally, or a move made on Drive that hasn't synced yet), or the fallback scan is incomplete, the uncheck is blocked until the change syncs, so nothing is purged from a folder it was moved into and no synced rows are dropped (#256). Likewise, a synced item from an unchecked folder (or a top-level file being unchecked) that was moved locally, before the move synced, to a place the Save keeps blocks the Save at its new path. That place is anywhere outside the paths the Save purges, holds or reports as dirty: a kept folder or subfolder, the top level (even when top-level files are unchecked in the same Save, since only files that were at the top on Drive are removed), or a new folder at an unchecked folder's path, because dropping its row would upload it again as a duplicate; once the move syncs, the same Save goes through. This holds for the single-folder uncheck too, including a folder whose local copy is already gone (#339). The second check scans the held copy (`LocalFs::scan_held`); if anything was created, saved or unreadable after the first check, the whole folder stays in Holding for 30 days and is reported instead of being purged (#120). The Safety Gate purge permit is obtained before anything moves or any row is deleted; it resolves the "Files at the top of My Drive" row through the root's rule when the row has none of its own, and if no permit is granted the uncheck returns an error with the files untouched (#123). Never-uploaded temp and backup files (`*~`, `.tmp`, `.swp`, …) and symlinks (never uploaded either) go to Holding for 30 days and are reported, so they don't block the folder forever. Unsynced edits and lock files of open documents block the Save, and every blocking folder is reported at once. This path can never emit a remote delete.
- **Keep local copies, stop syncing:** a second choice when unchecking; removal stays the default. Commit a detached rule first and leave the files in place, preserving explicitly `Include`d child subtrees so they keep syncing (following a locally renamed detached parent via `detached_local_file_id`, creating and binding missing bridge directories on disk via `EnsureDetachedBridge`—recording `detached_local_file_id` and `com.gdrox.detached`—if an explicit detached parent is absent locally, and moving explicitly `Include`d children if an intermediate `Detached`-inheriting bridge is renamed or moved on Drive). `gdrox:root-files` is rejected directly by `detach_folder`. Nothing is uploaded, downloaded or deleted in either direction, and the rule follows the folder's persisted `detached_local_file_id` (loaded into the planner alongside on-disk item tags) if it is renamed or moved inside the sync root or if its xattr is stripped. The conflict rename below does not apply to it, and a new local folder created with the same name as a detached Drive folder is left unsynced with a Journal notice rather than merging into the detached Drive folder or creating a duplicate Drive folder. Moving a synced item into a detached folder emits `DetachSyncedItem`, committing a `Detached` rule (without a local file ID) so Drive never re-downloads it, dropping its `synced_node`, keeping the Drive copy untouched, skipping remote moves and downloads, and recording a Journal notice. Moving an item out into a synced folder uploads it as a new file. Badge the folder as not syncing, and mark it with an item tag (`com.gdrox.detached` extended attribute on macOS) so a database rebuild does not upload it or adopt it (#221).
- **Re-checking a detached folder:** clear the `com.gdrox.detached` tag (`LocalFs::remove_tag`, following `detached_local_file_id` if renamed locally) when a folder becomes `Include` (directly, via `Inherit` under an `Include` parent, or when an ancestor transitions to `Include`), and ignore any leftover `detached=` tag in the planner whenever an explicit `Include` rule is present (so dry-run previews and direct rule changes work, while a database rebuild with no explicit rule still honors the tag) (#221). Merge by relative path and hash, with no deletes. Identical files are adopted, differences become conflicts with the remote version keeping the name, and files found on one side are copied to the other. Preview the uploads first, since some may have been deleted on Drive on purpose.
- **Checking:** verify free disk space, then queue downloads. The estimate counts files under newly included folders that are neither synced nor already on disk at the same path and size, and the Save is refused, with nothing changed, unless it fits with 1 GiB to spare.
- A local folder created where an excluded one lives merges into it: its contents upload into the excluded Drive folder (each new item is granted an `Include` rule, making the folder a bridge), and the folder's excluded contents are not downloaded (#79). The planner emits a `MergeIntoExcluded` marker; a merge over the 10-minute item or byte limit waits in the Safety Gate (`upload_merge_guard`), and files sharing a name with an excluded file there are counted and reported, both copies kept (#81). A brand-new local top-level folder or file that does not collide with any excluded remote item is automatically granted an `Include` rule upon upload when the sync root itself is excluded, so locally created items sync normally.
- **Files at the top of My Drive** (#112) have their own rule, stored in `selection_rule` under the reserved key `gdrox:root-files` (`ROOT_FILES_RULE_ID`), so the database, the `ApplyFolderSelections` IPC and the app's staged Save are shared with folders. A file directly under the root follows its own rule, else this one, else the root's; folders never use it, so new top-level Drive folders still follow the root. `build_folder_tree` adds it as the first top-level row. Unchecking it runs the folder uncheck path on the synced root files only (dirty check, Holding, `PurgePermit`); local files not yet uploaded are left alone and get an `Include` rule when they upload.
- Moving a synced item into an excluded folder on the web removes only the local copy. Moving the sync root's content out locally counts as deletion and goes through the gate.
- **Never trash a remote folder that holds excluded or detached descendants.** The user never saw them. Trash only the synced children and keep the folder.

## API rate limits

With a Cloud project per user, only that user's accounts and instances share it, so the per-user limit is normally the one that binds. Figures are from the [Drive quota page](https://developers.google.com/workspace/drive/api/guides/quotas), updated 2026-11-27.

| Limit | Value |
| --- | --- |
| Per project per minute | 1,000,000 units |
| Per user per project per minute | 325,000 units |
| Egress per project per day | 1 TiB, announced but not yet enforced |
| Upload and copy per Workspace user per day | 750 GB |

| Call | Units | Theoretical maximum per user per minute |
| --- | --- | --- |
| files.get (metadata) | 5 | 65,000 |
| create, update, trash | 50 | 6,500 |
| files.list, changes.list, changes.watch | 100 | 3,250 |
| download, export | 200 | 1,625 |

What this means (derived from the table):

- Polling one feed every 30 s costs 200 units per user per minute, well under 0.1% of the per-user limit. A client shared by many users would be different: about 5,000 idle users would fill one project.
- A first sync of 100,000 files needs 20 million download units: at least 62 minutes for one user (about 88 at the 70% budget below), longer when others share the project.
- Listing 500,000 items at 1,000 per page is only about 50,000 units.

Per-user projects start on the free Standard Tier, which needs no billing account. New [usage tiers](https://developers.google.com/workspace/guides/quota-usage-tiers) matter too. Since November 24, 2026, quota increases require the Scaled Tier or an internal-use exception. From April 1, 2027, unenrolled projects are held to Standard limits and throttled; Scaled Tier projects pay per request above daily allowances.

### Quota governor

Every request passes through one component.

- Token buckets in quota units, per user, set to about 70% of the limit.
- Priority lanes: change polling > user-initiated > metadata writes > small files > bulk transfers. The top three lanes take tokens straight away, going into debt if needed. Small files and bulk transfers leave 10% and 15% of the bucket in reserve; when they wait, one sleep covers the whole gap, debt included, and a request bigger than the space above the reserve lowers the reserve so it can still complete (#149).
- Adaptive concurrency: add slowly on success (one slot per as many successes in a row as the current limit, about one step per round of transfers; a throttle restarts the count, #190) (starting at 8 live transfer slots, up to 12), halve on throttling. Execute independent file downloads and uploads concurrently via bounded workers (default 8 downloads / 6 uploads, interleaved round-robin across parent folders so workers avoid colliding on per-folder write locks), tracking each active 1-based worker slot's direction, relative path, and file size in `QueueSnapshot.active_workers` for the Dashboard's live Sync Workers panel, while keeping structural and destructive operations (`Create*Dir`, `MoveOrRename*`, `HoldLocal`, `TrashRemote`, `SafetyGate`) strictly serial in topological order.
- Pace writes to a few per second, serialized within a folder (acquiring per-folder write locks before taking transfer slots so waiting same-folder writes never hold slots idle; a move locks both its source and destination folder, in ID order so opposite moves cannot deadlock, and a lock nobody holds or waits on is dropped, so the lock table never grows past the folders being written, #197). This is a tunable precaution, not a limit on the current quota page.
- Retry 429, 5xx and rate-limit 403s with `min(2^n s + jitter, 64 s)`. Read the 403 `reason`: rate limits and the project's `quotaExceeded` are retried; permission, storage-full and similar errors are not. 408 is retried; any other 4xx fails at once, since it would fail the same way again (#176). Honor `Retry-After` if present, in seconds or as an HTTP date. Upload IDs are redacted from error messages. A throttling back-off holds every lane until it ends, since Drive limits per user. Resumable upload chunks and offset queries take quota units like every other request; an offset query that finds the session gone (404/410) or the sign-in revoked ends the upload at once (#150). Only `changes.list` reads a 410 as an expired change token, which rebuilds the feed; a 410 from any other endpoint, such as an expired upload session, is a rejected request, so the next attempt starts a fresh upload session (#254).
- Independent discovery & adaptive polling: a dedicated FSEvents watcher task runs independently of `sync_lock` and long transfers (catching `RootChanged` immediately, and the stream is created with `kFSEventStreamCreateFlagWatchRoot` so moving or renaming the root or any folder above it is reported; the profile is then paused with `root_unmounted_paused`, saved so it survives a restart (#121); and signaling active transfer slices via `local_dirty`). Long transfer backlogs yield cleanly every ~15 s, stretched to at least 10× the last scan-and-plan time on large trees so idle workers stay under ~10% of a cycle (or immediately when new local edits settle) so Drive `changes.list` polling and incremental local scans discover new files/folders without waiting for the entire queue to drain. Shared Drive discovery (`drives.list`) runs every 15 minutes, and at once when a change page reports `changeType: "drive"` (a Shared Drive added, renamed or removed for the account, #197). Poll immediately on agent startup, then about 10–30 s while active, minutes when idle, on battery or asleep; poll at once on wake or when the app is opened, reporting live cycle phases (`sync_phase`) and active transfer counts (`active_transfers`) over IPC. Add server-driven jitter so clients do not synchronize.
- Push (`changes.watch`) needs a public HTTPS webhook and channel renewal. Skip it in v1; add a relay that carries only "something changed" pings if polling cost demands it.
- Instances of one user that share a project cannot see each other's request counts. Backoff absorbs the contention.

### Bandwidth controls

- Separate upload and download speed limits: unlimited or fixed. They throttle transfer streams, independently of quota units. In the app, a limit that is on but not a whole number of KiB/s above 0 blocks Apply with a message; it never falls back to unlimited (#197).
- A pause button, plus optional pausing on metered or low-data networks, as reported by the host layer (on macOS by `NWPathMonitor`).
- Speed limits exempt change polling and metadata calls. Pause stops file transfers but keeps staging files and upload sessions for resuming.

## Google Docs and other Workspace files

Yes, handle them as URL pointers: write a tiny JSON stub per document and never sync its contents back. These files have no downloadable bytes or content checksum.

```json
{ "doc_id": "1AbC…", "url": "https://docs.google.com/document/d/1AbC…/edit",
  "resource_key": "", "email": "user@example.com" }
```

| Drive type (`application/vnd.google-apps.*`) | Local item |
| --- | --- |
| document, spreadsheet, presentation | `.gdoc`, `.gsheet`, `.gslides` |
| drawing, form, site, map, other native types | `.gdraw`, `.gform`, `.gsite`, `.gmap`, `.glink` |
| shortcut | `.gshortcut` stub pointing at `targetId`; never follow it, which avoids cycles and double sync |
| folder | Real directory |

The app registers these extensions and opens the URL in the default browser, with the account hint. If Google's Drive app may coexist, use your own extensions or offer the platform's plain link file (`.webloc` on macOS, .url on Windows, .desktop on Linux), which opens without this app. Validate that the host is a Google domain before opening. Inside a sync folder (symlinks resolved, so `/var` and `/private/var` match), the agent's link for the file wins; the stub's own JSON link is used only when the agent can't be reached, and any agent refusal, such as a copied stub, is shown instead. The lookup runs off the main thread (#196).

| Local action on a stub | Sync behavior |
| --- | --- |
| Rename or move | Rename or move the Drive file |
| Delete | Trash it, with confirmation: the stub is tiny but the document is not |
| Edit the JSON | Restore the stub; upload nothing |
| Copy or duplicate | Leave it local and flag it; upload nothing |
| Drag out of the sync root | Counts as delete; warn that the file outside is only a link |

Identity comes from the database and the item tag, never from JSON a user can edit.

### On-demand offline export

A file-manager action, **Save offline copy** (DOCX, XLSX, PPTX or PDF), exports once to a destination the user picks, outside the sync root by default. A copy saved inside the root uploads as an ordinary new file and never updates the original. Nothing refreshes automatically, so each export spends 200 units only when asked. `files.export` [caps output at 10 MB](https://developers.google.com/drive/api/guides/manage-downloads?hl=pt); larger files may need `exportLinks` or the [long-running download method](https://developers.google.com/drive/api/guides/long-running-operations), which Vids requires. Report failures explicitly: Drive's `exportSizeLimitExceeded` is its own error (`RemoteError::ExportTooLarge`), and the message offers the document's Drive link to download it from the browser (#194). Exports are not backups: comments, history and some features are lost.

## Naming: duplicates, special characters, case

Drive names are labels, not paths: siblings may share a name and names may contain `/`. Store both the Drive name and the assigned local name. A local disambiguation is **never** pushed back as a Drive rename. Moving a file to another folder without renaming it keeps its agreed Drive name, so a disambiguation suffix or sanitized character never reaches Drive; and when a move on this computer meets a content change, the content op records the post-move parent and names in `synced_node` (#127).

| Case | Local rule | Upload rule |
| --- | --- | --- |
| Duplicate siblings (file or folder) | Oldest by createdTime (then file ID) first gets the name; others get a short hash of their file ID, e.g. `Budget (a3f9).pdf`, lengthened if two match | Unchanged remotely |
| `Report` vs `report` | Same collision on case-insensitive APFS: suffix | Unchanged |
| Precomposed vs decomposed accents | Same collision after Unicode normalization: suffix | Preserve original bytes; new local names go up as NFC |
| `/` in a Drive name | Write `:` on disk, which Finder displays as `/` | A local `:` maps to `/` |
| Literal `:` in a Drive name | Substitute the look-alike `꞉` (U+A789) | Reverse only through the stored mapping |
| NUL, control characters, `.`, `..`, empty | Replace with `_` | Unchanged |
| Over 255 UTF-8 bytes | Truncate at a character boundary, add short ID hash, keep extension | Unchanged |
| Stub names | Append extension, then resolve collisions | Strip the added extension on rename, case-insensitively (`Notes.GDOC`, #194) |
| A real Notes.gdoc file beside a Google Doc named Notes | Only items recorded as stubs behave as stubs; whichever arrives second gets the ID suffix | The real file uploads its bytes and keeps .gdoc; only a stub has the extension stripped |
| `.DS_Store`, `._*`, `Icon\r`, editor lock and temp files | Ignore | Never upload |
| Symlinks | Do not follow | Skip and report |
| Named pipes, sockets, devices | Never opened (reading a pipe blocks) | Skip; hashing refuses any non-regular file (#146) |

- **Name key:** derived from the volume's case and normalization rules (on default APFS, normalized to NFD and case-folded). Enforce uniqueness on (parent, name key) in SQLite, and still create files exclusively so the filesystem has the last word.
- **Stability:** once assigned, a local name does not shift when a sibling disappears.
- **User renames:** if the user edits a suffixed name, that new name is an intentional rename and goes to Drive.
- Duplicate names view: the menu bar app lists every disambiguated item with its Drive name and local name, with a rename action. The action renames on this Mac only; the next cycle carries it to Drive through the ordinary local-rename path, so a crash can't leave the two names half changed (#197).
- **Bundles** (`.key`, `.pages` packages, `.app`, matched case-insensitively): sync as folders but apply a package's changes as one group: transfers inside a package are sorted together, and once one op inside a package has started, the executor does not end its time slice until every op inside that package has been reached and every transfer for it dispatched (#193). Phase order (deletes before transfers) is kept. This is macOS-only. Warn that Drive does not preserve all macOS metadata.
- **Parents and limits:** model one parent per item. My Drive allows [100 folder levels and 500,000 items per folder](https://knowledge.workspace.google.com/admin/drive/storage-and-upload-limits-for-google-workspace) (root excepted).
- **Shared with me:** items outside My Drive appear only through a shortcut or an explicitly added virtual root.

## Atomic writes and crash recovery

Every operation is journaled with its preconditions before it touches disk or Drive, and every step is safe to repeat.

**Renames, moves and shortcut writes are repaired by the next plan instead (#188).** A crash after one of these changed disk or Drive, but before the database recorded it, leaves the item already where the other side has it. The planner adopts it there (only when the folder holding it locally is its Drive parent: the same path under another folder, as when two folders swap names while their children swap folders, is still a move, #285; adoptions that trade names, such as an alike swap on both sides, are recorded together without clashing, #294; an adoption whose name another synced item still holds waits until the rest of the plan has run, since a rename, trash or prune there may free it, and is deferred to the next cycle, with one activity record (not repeated while the deferral repeats), if the name is still taken; if a later op such as a download already recorded the item there, that newer row stands, #296), recording the new place with the content as last agreed, so a stale row never makes Drive "win" and undo the next rename made on this Mac. A Google file's shortcut found in the way of the same shortcut is our own leftover: it is rewritten in place, not kept as a conflicted copy. A failed shortcut swap discards its staged copy. Holds to Holding are journaled (`hold_local`): recovery records an item that reached Holding unrecorded, so it is listed, restorable and expires.

### Download and replace

1. Journal the intent: fileId, revision, expected hash, expected current local state.
2. Stream to a hidden staging directory on the **same volume**; resume with HTTP Range, pinned to the same revision. All steps below go through the platform filesystem interface.
3. Verify size and SHA-256 (MD5 if that is all there is). Carry over local metadata from the file being replaced (extended attributes and Finder tags on macOS), then set mtime.
4. Make the staged file durable (`F_FULLFSYNC` on macOS). Batch this for many small files, before the journal advances.
5. New file: create without overwriting. Existing file: replace and keep the displaced version, using the platform's method (see the platform matrix). Once the swap has happened, `replace` reports `Done` even if moving the displaced version into the holding area fails: the version then stays at the staging path, where step 6 holds it or restores it as a conflicted copy. An error there would read as "nothing installed", and launch recovery would discard the staging file, which by then is the old version (#311).
6. Inspect the displaced file. If its content is not the expected base, someone saved during the race: keep it as a conflicted copy. If only its tags or attributes changed, carry them over.
7. Make every affected parent folder durable (`F_FULLFSYNC` on macOS) before SQLite commits (#350): the destination parent folder, both parent folders for a move, all created ancestor folders on a restore, the staging folder when a create/replace/recovery touches it, and the holding folder for `replace`, `hold`, `restore` and `purge`. When a batch of downloads or folder creates lands in the same folders, sync each affected folder once per batch before the batched database commit so a large first sync does not pay an `F_FULLFSYNC` per file.
8. Commit displaced `held_item`/`conflict` rows, then commit `synced_node`, the journal removal and the activity record in one transaction (batched for download batches), followed by any edit-vs-delete conflict row. Keep the old version in the holding area for a grace period, since an app may still have it open and write to it.

**Power-cut durability guarantee (#350).** Once SQLite commits a folder change (`create`, `create_dir`, `replace`, `rename`, `hold`, `restore` or `purge`), every directory entry that commit depends on has already been flushed via `make_durable`, so a power cut after the commit cannot roll the folder back behind the database and cause the next sync cycle to trash a new file or push an old version back to Drive. If power cuts before that flush and commit, `op_journal` still holds the unfinished row (or, for unjournaled renames and folder creates, the next plan adopts the disk state). **What is still not guaranteed:** storage hardware or external enclosures that ignore drive cache-flush commands; OS or filesystem bugs in `RENAME_SWAP` or crash-consistent rename ordering (such as FSKit volumes); best-effort item tags (`com.gdrox.file_id`, `com.gdrox.detached`) if the OS does not flush extended attributes with the parent directory; and temporary duplication or loss of an uncommitted cross-folder move if power fails *before* both parent folders flush and the OS does not make cross-directory rename atomic across power loss.

**File coordination (macOS).** Take upload snapshots inside an `NSFileCoordinator` coordinated read using `.withoutChanges`, so it does not force apps to save, rejecting non-regular files and passing `CLONE_NOFOLLOW` / `O_NOFOLLOW` so symlinks are never followed into staging. Do replacements, renames and moves into Holding inside a coordinated write (re-checking the expected fingerprint inside the block), off the main thread, with a bounded cancellation timeout (clamped to `1..=300_000` ms) backed by an ARC-managed heap flag so async GCD timer callbacks never touch freed stack memory. If the coordinator itself fails, the write is not done uncoordinated: it reports `Busy` and the op is retried next cycle (#195). `purge` deletes only inside the holding folder or the staging folder (an old version a failed move into Holding left there, #317), never those folders themselves, whatever path it is given. Coordination only reaches apps that take part, so snapshots, replacement that keeps the old version and the inspection afterwards remain the safeguards.

Probe each root at setup and require local storage with exclusive create; version 1 on macOS also requires APFS and tests swap support. A developer has [reported `RENAME_SWAP` losing data on FSKit volumes](https://developer.apple.com/forums/thread/842736) in a macOS 27 beta. Rename durability across power loss is [a subtle area](https://developer.apple.com/forums/thread/849633), so recovery verifies the disk rather than trusting the journal.

### Idempotent uploads

- Create: get an ID from `files.generateIds` and journal it first. A retry of a successful create returns [409 instead of a duplicate](https://developers.google.com/drive/api/guides/manage-uploads); verify the checksum.
- Large files: [resumable upload](https://developers.google.com/drive/api/guides/manage-uploads) in multiples of 256 KiB: 2 MiB chunks, or about one second of the upload cap when one is set (at least 256 KiB), so a low cap shows steady progress instead of a long wait per chunk (#197). Persist the session URI in `op_journal` (#82); it expires after a week. Strip URLs (`without_url()`) and redact `upload_id=` from both debug logs and transport errors so resumable upload tokens never reach logs or UI; the only copy is the `op_journal` row. Retry transient and transport errors (preserving journaled sessions and snapshots across offline drops and launch recovery), never advance offset when `308` reports no `Range` progress, and truncate/recreate staging when a ranged download falls back to `200 OK`. On restart, ask for the received range; start a new session only if the old one actually expired. A resumed or crash-recovered update upload runs the same post-upload revision check as a normal one, so a Drive edit that landed in the gap becomes a conflicted copy (#138). The session is journaled for every upload, whether or not a host is attached, and a resumed new-file upload that gets `409` for its reserved ID commits that existing file when its hashes match, never uploading a duplicate (#126). An upload of new content for an existing file sends the file's Drive `mimeType` (from `remote_node`) as `X-Upload-Content-Type`, or no type when it is unknown, so edits never turn a PDF or Office file into `application/octet-stream` (#124).
- If the source changed mid-upload, the clone keeps this upload consistent; queue the newer version next.

### Recovery on launch

| Found state | Action |
| --- | --- |
| Journal planned, nothing staged | Re-check preconditions, re-plan |
| Partial staging file | Keep intact if offline/transient; resume if the revision still matches (truncating on `200 OK` fallback; a staging file that is gone restarts from 0) and inspect any displaced file on swap, else discard |
| Staged and verified | Re-check the destination, then install exactly as a normal download does: set file metadata (xattrs, Drive modified time), create or swap and inspect any displaced file (conflict vs Holding) before DB commit. A stale or busy destination drops the row for re-planning; a partial replace moves the row to `partial`; a filesystem error drops only that row, so one bad row never blocks the others (#138) |
| Swapped, not committed | Identify both files by hash (hashing installed MD5-only files directly so `content_sha256` is never empty); commit only if the installed file still matches the downloaded hash and size, otherwise drop the journal row so the planner sees the local edit against the Drive change and keeps both (#126). The download commit writes `synced_node` and removes the journal row in one transaction |
| Remote write sent, no reply | `files.get` by ID; compare hash, parent, name |
| Move or trash pending | Compare current state; apply only if preconditions still hold |
| Database corrupt or missing | Rebuild by matching paths and hashes in **union mode**: no deletes either way; mismatches become conflicts. Only real corruption (`SQLITE_CORRUPT`, `SQLITE_NOTADB`, a failing `quick_check`) triggers it; the old file moves aside with its `-wal`/`-shm` files, never deleted (#118) |
| Database busy, unreadable, disk full, or from a newer Gdrox | Keep the file untouched and fail to start the profile with the error; a newer schema version is refused, never downgraded (#118) |

A replacement that stopped midway, possible on Windows, is resolved by examining the target, the backup and the staged file; nothing is removed until each is identified. One lock per profile, a daily `PRAGMA quick_check` (scheduled in the database, so restarts don't reset it), and a database backup before each schema migration (`VACUUM INTO`, so rows still in the WAL are included). After any unclean shutdown, rescan the tree before planning.

## Mass-delete protection

The safety gate sits between planner and executor, covers both directions, and cannot be bypassed by any code path.

### 1. Preconditions before any delete is believed

- Sync root exists with the same volume ID, folder ID and marker file, and the marker names this instance and account. If not, pause and ask the user to locate it.
- The latest scan or listing completed with no permission or I/O errors.
- The signed-in account matches the database.
- No rebuild or first-time merge is in progress.

### 2. Classify before counting

- Hold local disappearances 30–60 s and match them by file ID, then hash, so moves are not delete + create. A synced file whose inode is gone matches a new, unsynced local file with the same SHA-256 and size (never an ignored name such as `report.pdf~`, #248), and becomes a Drive move keeping the file ID, only when that pair is unique on both sides; otherwise it is a trash plus an upload (#192).
- Selective sync removals are a separate operation type and never reach Drive.
- Count every descendant. Trashing one folder is one API call but may remove 40,000 files.

### 3. Thresholds (starting values, tune in beta)

| Trigger | Response |
| --- | --- |
| More than 100 items, more than 5 GB, or more than 10% of synced items (minimum 20), in a rolling 10 minutes | Pause deletes in that direction and ask |
| A top-level folder disappears | Ask |
| More than 500 items or 25% in 24 hours | Ask, catching slow drips |
| Burst of suspicious changes in a cycle (default: ≥20), counting: renames that change an extension; new files named after a synced file recorded as gone from disk, with an extension added or swapped (`doc.pdf` → `doc.pdf.locked`); re-uploads whose first 4 KiB look encrypted (near-random bytes, no known file signature; files under 1 KiB aren't judged, and content is read only when a cycle's re-uploads, extension renames and new files together reach the burst) (#187). The three kinds add up toward the same burst (#241, #362) | Pause uploads and trashes on Drive (`upload_ransomware_guard`); possible ransomware. Drive keeps the originals until approval, so encrypted copies stay matched to them and held |
| Upload into an excluded Drive folder over the 10-minute item or byte limit (default: 100 items or 5 GiB) | Pause those uploads (`upload_merge_guard`). This holds after the first merge made the folder a bridge too: new items in a bridge count the same way (#174). The hold's manifest lists the merged folders and every item going into them (not items under a folder the user already keeps inside), so an approval, **Keep Paused** and **Review list** all cover that exact set: a file added later prompts again (#252) |
| Account loses access to a shared drive or folder | Quarantine local copies and explain |

The dialog offers **Restore files**, **Delete as shown** and **Review list**, with counts, sample paths and the origin (this computer or Drive). The hold stores every path; listings carry the first 10 and **Review list** fetches the rest on demand (`safety_hold_paths`, #196). Approval covers that exact set only. An approval is used up, and the batch added to the rolling delete counts, only when the first of its deletes runs; a sync slice that ends on earlier work leaves both untouched, and deletes that have started run to the end of the batch (#160). Approved upload guards (ransomware burst, merge into an excluded folder) work the same way: the approval is used up when the first upload or rename it covers runs, never in Read Only mode where those are deferred, and a plan carrying one runs without slice yields so the approved set completes together (#175). Non-destructive work keeps syncing. An unanswered prompt stays paused. Only a pending hold can be approved or restored, and **Restore** ends the hold for good (#125): for a deletion from this computer, nothing is trashed on Drive and the files download again; for a deletion from Drive, the local copies stay and are no longer tracked (uploaded again in Write Mode); for an upload guard (shown as **Keep Paused**), that exact set of files stays paused without a new prompt, and a changed set prompts again. The button's tooltip says which.

### 4. Reversibility

- Remote: only `trashed=true`. The client contains no call to `files.delete` or `emptyTrash`. Drive [purges trash after 30 days](https://developers.google.com/workspace/drive/api/guides/delete).
- Only an owner can trash a My Drive file, even if Drive reports `canTrash`. In a Shared Drive nobody owns items, so `canTrash` decides. The planner applies the same rule to the index, knowing which items are in a Shared Drive, and the executor checks it again on live metadata just before trashing (#197, #246). A local delete that may not go to Drive restores the file on the next cycle instead of being retried; if ownership changed after indexing, the refused trash updates the index and the file comes back the cycle after.
- Pull changes immediately before trashing a folder, so newly added remote files are not swept up. The pull fails closed (#119): with no cursor it re-lists the feed; if that listing is incomplete the folder is kept, and if the pull errors the trash op fails and is retried on a later cycle, never run on stale metadata.
- Local: remote-initiated removals move to the app's holding area for 30 days, with a Restore view and an explicit confirmation-gated **Delete permanently** action (which still mints a `PurgePermit` through `SafetyGate` and logs to `audit_log`). Never unlink directly. Never purge automatically while a pause or pending safety hold is active. The automatic expiry purge counts an item already gone from disk as purged; an item it can't remove stays listed for the next pass without stopping the others, and the failure is logged without failing the sync cycle (#169). A hold made because the item was deleted on Drive (`HoldLocal`) stores a stamp of what it held (`held_item.content_stamp`, schema v3: a hash of every file's path, kind, identity, size and mtime and every folder's path, from `scan_held`; names sync ignores, such as `.DS_Store` and `~$` lock files, are left out, so Finder or an app closing is not an edit). Apps follow an open document into Holding (the move is coordinated and they are told where it went), so `return_edited_held_items` compares the stamp (the agent every 10 minutes, on its `holding_edit_check` timer, since each check rescans every watched item; the CLI after each sync): an item that changed is restored to its path (or a `(restored <date>)` name beside it), its held row removed, and an `edit_vs_delete` conflict recorded on the trashed file with the restored copy's local id; the next plan uploads it as a new file (Write Mode only). Expiry never purges a stamped item whose stamp no longer matches or can't be read. Folders and packages come back whole. Holds of other kinds, and holds recorded before v3, have no stamp and are not watched (#276).
- Rejecting / restoring a `LocalToRemote` safety hold cancels the Drive trash and re-downloads the missing local files/folders from Google Drive.
- Keep an append-only audit log of every destructive operation and its cause.

## Accounts, instances and open source

The unit of isolation is a **profile**: one OS user, one Google account, one sync root, one database, one lock, one secret-store namespace and one agent. Your several accounts are several profiles, not one process juggling accounts, so a failure, pause or safety-gate hold in one cannot touch another. A single user running several instances of the app is the same thing. The command-line shell lists and controls profiles, and the app shows them side by side.

Two profiles may never share a sync root or be nested. Setup refuses a folder that equals, contains or sits inside another profile's folder (comparing resolved paths, case-insensitively, against every saved profile), and the marker check refuses a nested root and a root it can't resolve, because two agents writing one folder would defeat the single-writer rule (#145).

For open source, the constraint is Google's, not technical. Google's [API terms](https://developers.google.com/terms/2020) say developer credentials may not be embedded in open source projects, and for an installed app [the client secret is not treated as a secret](https://developers.google.com/identity/protocols/oauth2). Therefore the open-source repository commits **no client ID or secret**:
- **Distributed / personal builds** inject an app-owned Desktop OAuth Client ID (and client secret, if required) at build time via `GDROX_OAUTH_CLIENT_ID` / `GDROX_OAUTH_CLIENT_SECRET`, enabling one-click browser OAuth without the end user ever visiting Google Cloud Console (matching [Gdrox user stories.md](Gdrox%20user%20stories.md) and [docs/oauth-setup.md](../docs/oauth-setup.md)).
- **Self-builders from source** may supply their own Cloud project Desktop OAuth Client ID via runtime env vars or `--client-id` CLI flags. Quota is then the user's own on the free Standard Tier, and Google's [verification help](https://support.google.com/cloud/answer/13464323) allows an app used only by its owner (or a small testing group up to 100 users) to run without public verification.

Two traps to document in setup: refresh tokens for an external app left in Testing status [expire after 7 days](https://developers.google.com/identity/protocols/oauth2), so move the app out of Testing (or use an Internal Workspace app); and Workspace accounts may have an admin policy that blocks unverified apps, which only that admin can lift. A hosted multi-tenant relay/service that stores user data is out of scope.

## Threat and security model

Gdrox runs entirely on the user's computer with no developer-operated backend, telemetry or relay server. File content and credentials travel only between the local host and Google over HTTPS; the only other outbound connections are fetching the Ed25519-signed release manifest and, when requested by the user, the verified release archive from allowed release hosts.

### Assets and trust boundaries

- **Protected assets:** (1) user files on disk (sync root, Holding) and in Google Drive / Shared Drives; (2) authentication secrets (OAuth refresh/access tokens, Service Account RSA private keys) and short-lived resumable upload session URIs; (3) profile state and metadata (`state.db`, `profile.json`, activity and audit logs); (4) local host integrity (preventing synced files, stubs or updates from triggering untrusted navigation or code execution).
- **In scope (defended against):** active network attackers (MITM on Wi-Fi or proxies); malicious or compromised remote Drive collaborators (hostile names, path traversal, tampered stubs, mass remote deletes, revoked access); other local OS users on a shared Mac; accidental or ransomware-driven mass destruction; tampered or downgraded software updates. A compromised Google account wiping Drive remotely is partially mitigated on disk by the Safety Gate and 30-day local Holding, though confidentiality of files already in Drive is outside Gdrox's control.
- **Trusted / out of scope:** the OS kernel, macOS Keychain, Apple Gatekeeper/notarization, Google's OAuth and Drive infrastructure, and **processes running as the same OS user**. Today the main app, agent and CLI are not App Sandboxed (#223), and IPC authenticates only the effective UID: malware already running under the user's account can read or modify the sync root, `state.db` and the IPC socket directly. Physical theft of an unlocked Mac or a volume without FileVault is likewise outside Gdrox's boundary.

### Threats, controls and residual risks

| Threat | Attack surface | Implemented controls | Residual risks and known gaps |
| --- | --- | --- | --- |
| **Credential theft or account mix-up** | OAuth redirect hijacking, forged Service Account `token_uri`, cross-account sign-in, secret leakage into logs or errors | Desktop OAuth uses 48-byte PKCE (`S256`), 24-byte `state` and an ephemeral `127.0.0.1:0` loopback listener; Service Account RS256 `token_uri` is pinned to `https://oauth2.googleapis.com/token` or `https://accounts.google.com/o/oauth2/token` at load and before every assertion (#153); both flows check `about.get` `permissionId` against the profile before writing credentials (#153); tokens and RSA keys live per profile in macOS Keychain (`com.gdrox.profile.<id>`); custom `Debug` impls redact secrets and upload sessions, `without_url()` + `upload_id=` scrubbing strip bearer upload IDs from logs and errors; `invalid_grant` pauses (`auth_revoked_paused`) with no deletes (#122) | Uses legacy login Keychain defaults (no explicit `kSecAttrAccessible` or Data Protection Keychain), requiring Developer ID or a stable `Gdrox Local Signing` certificate to avoid rebuild prompts; resumable upload session URIs (~1-week bearer URLs) are stored in plaintext SQLite `op_journal` inside the `0700` profile dir (#82); runtime cycles rely on `.gdrox-marker` rather than re-querying `about.get` |
| **Unauthorized local IPC & cross-profile corruption** | Other OS users or rogue processes invoking mutating RPCs (`SetWriteMode`, `ApproveSafetyHold`, `EmptyHolding`, `ExportOfflineCopy`), or two agents writing one folder | Unix socket lives in a `0700` directory with `0600` permissions; server and Rust/Swift clients enforce same-UID peers (`getpeereid` on macOS, `SO_PEERCRED` on Linux), failing closed on OS errors; 32 MiB frame cap, 30 s server idle read timeout, `SO_NOSIGPIPE`, and `PROTOCOL_VERSION` check; exclusive `flock` (`agent.lock`) plus 10-minute `maintenance` sentinel (#152); canonicalized case-insensitive overlap check (#145) and `.gdrox-marker` ancestor check block shared or nested roots | Peer check verifies UID only (no code-signature or audit-token check), so any same-UID process can drive IPC; Swift client decodes but does not enforce `ResponseEnvelope.version`; Rust client sets no socket timeout and the agent does not cap concurrent IPC connections |
| **Path traversal, symlink escape & special-file DoS** | Hostile Drive names (`..`, `/`, NUL, control chars), symlinks escaping the sync root or Holding, FIFOs/devices blocking sync | `LocalFs::resolve` rejects empty, `.`, `..`, `/` and NUL segments; `sanitize_drive_name` normalizes special/reserved/overlong names; `lstat` (`symlink_metadata`) everywhere, symlinks skipped and never followed, `CLONE_NOFOLLOW`/`O_NOFOLLOW` on upload snapshots and `XATTR_NOFOLLOW` on xattrs; FIFOs, sockets and devices skipped and hashing opens with `O_NONBLOCK` + `fstat` regular-file check (#146); `purge` requires a `SafetyGate`-minted `PurgePermit` and checks containment inside `holding_dir` or `staging_dir` (#195, #317); `ExportOfflineCopy` uses `RENAME_EXCL` (no overwrite) | Narrow local-race TOCTOU windows: `hash_file_dual` and `read_head` omit `O_NOFOLLOW`, `create_dir_all` does not reject intermediate symlinks inside the root, and `purge`'s containment check is lexical rather than canonicalized |
| **Workspace stub spoofing & phishing** | Collaborator or local edit altering `.gdoc`/`.gshortcut` JSON to launch a phishing site or non-HTTPS scheme (`file:`, `javascript:`) | Stub edits are never uploaded; identity comes from `synced_node` (by inode), not JSON; opening a stub queries the agent over IPC first (`DriveLink`), refuses untracked/copied stubs, and falls back to stub JSON only when no agent is running (#196); Rust and Swift enforce `https://` and an exact allowlist of 9 Google hosts (`accounts`, `drive`, `docs`, `sheets`, `slides`, `forms`, `sites`, `drawings`, `mymaps` `.google.com`); launches `/usr/bin/open` directly (no shell) or `NSWorkspace` | Stub URL validation does not yet explicitly reject userinfo (`@`) or non-443 ports on allowed Google hosts |
| **Network interception & API downgrade** | Active MITM on untrusted networks intercepting tokens or tampering with transfers | Rust uses `reqwest` with pure-Rust `rustls` on `ring` and only the bundled WebPKI roots, never the OS trust store (every client is built via `gdrox_drive::http_client_builder`); macOS app uses `URLSession` with default ATS and no `NSAppTransportSecurity` exceptions; all Drive API endpoints are hardcoded `https://` constants | No certificate pinning (relies on WebPKI / macOS CA trust); Drive `reqwest::Client` does not explicitly set `.https_only(true)` or restrict redirects, and `op_journal` upload `session_uri` values are not re-validated for HTTPS/Google host before resume `PUT`s |
| **Update & dependency supply-chain tampering** | Compromised GitHub release asset, rogue redirect, version downgrade, vulnerable crate | `update-manifest.json` must verify against `update-manifest.json.sig` via an embedded Ed25519 public key (`ring` / `CryptoKit`) before parsing (#196); HTTPS-only allowlist (no userinfo, port 443, `github.com/egiraudy/gdrox/`, GitHub asset hosts, `releases.gdrox.app`) enforced on initial URL and every redirect hop; strict SemVer 2.0.0 blocks downgrades and stable-to-prerelease jumps; SHA-256 verified before saving to `~/Downloads` without overwriting, with no silent auto-install (user installs a Hardened Runtime Developer ID signed, Apple-notarized bundle); CI runs `cargo deny check` (advisories, yanked, crates.io-only, permissive licenses) and Swift has zero third-party packages | Compromise of both the offline Ed25519 manifest key and Developer ID signing key would defeat client verification |
| **Ransomware & destructive sync abuse** | Local ransomware encrypting/renaming files, compromised collaborator deleting shared trees, unmounted disk appearing empty | Each cycle probes the sync root and checks `.gdrox-marker` before planning, pausing on an unmounted or foreign root (`root_unmounted_paused`, `root_marker_mismatch`); the `SafetyGate` precondition flags are set after those checks, and only `rebuild_in_progress` is evaluated live; rolling 10-minute and 24-hour delete thresholds, top-level folder and stub-deletion confirmations, `upload_merge_guard` (#81) and `upload_ransomware_guard` (extension changes, vanished-file rewrites, >7.5 bits/byte Shannon entropy, #187/#241); no `files.delete` or `emptyTrash` calls (`trashed=true` only); 30-day Holding with `content_stamp` edit recovery (#276); append-only `audit_log`; Read Only + dry-run default | Slow-drip deletion below thresholds or ransomware that preserves extensions with low-entropy encoding (e.g. Base64) can evade heuristics; `audit_log` immutability is application-enforced, not tamper-evident |
| **Local data-at-rest & metadata exposure** | Disclosure of file trees, sync history or paths in local databases and logs | Profile directories are `0700` and `profile.json` is `0600`; About's **Copy diagnostics** omits email and paths (#235); tokens, private keys and `upload_id=` are redacted from logs and errors | `state.db` (trees, 45-day `activity_log`, `audit_log`, `op_journal`) is plaintext SQLite inside the `0700` dir, relying on FileVault for at-rest encryption; `~/Library/Logs/Gdrox/agent-<id>.log` uses default umask (`0644`) with no rotation, and debug/warn logs can include relative paths or Drive error text |

### Platform signing and sandboxing

Release builds (`scripts/build-macos-app.sh`) sign `gdrox-agent`, `gdrox`, `GdroxSupervisor`, optional Finder Sync `.appex` and `Gdrox.app` inside-out with Developer ID, Hardened Runtime (`--options runtime`) and Apple notarization. The Finder Sync extension carries `com.apple.security.app-sandbox`, while the main app and helpers run unsandboxed (`network.client`, `network.server`, `application-groups`) so the user can choose arbitrary sync roots and run the CLI; sandboxing and signing trade-offs are tracked in #223. Local development builds fall back to a self-signed `Gdrox Local Signing` certificate (preserving Keychain ACLs across rebuilds) or ad-hoc signing without Hardened Runtime.

## Auth, testing, build plan and open risks

Profiles support two selectable authentication methods stored per profile in the OS secret store (Keychain on macOS):
1. **Desktop OAuth 2.0 (PKCE + loopback):** Uses build-time injected OAuth client credentials for distributed builds, or the user's own OAuth client via env vars / CLI flags when building from source (see Accounts, instances and open source).
2. **Google Cloud Service Account JSON key (headless RS256 JWT bearer):** Signs short-lived RS256 JWT assertions (`urn:ietf:params:oauth:grant-type:jwt-bearer`) against one of exactly two token URIs, `https://oauth2.googleapis.com/token` or `https://accounts.google.com/o/oauth2/token` (no other host, port, userinfo, path or query; checked when the key is loaded and again before every assertion, #153) with optional Google Workspace domain-wide delegation (`sub` claim). Works headlessly for Shared Drives, folders explicitly shared with the service account email, or delegated Workspace accounts. Switching a profile between OAuth and Service Account cleanly replaces the stored secret.

- Sync needs the full `drive` scope; `drive.file` covers only files the app created or the user picked. `drive` is restricted and needs [restricted-scope verification](https://developers.google.com/identity/protocols/oauth2/production-readiness/restricted-scope-verification). That matters if you ever ship one shared client. An annual security assessment also applies when restricted data passes through or is stored on your servers.
- [Desktop OAuth flow](https://developers.google.com/accounts/docs/OAuth2InstalledApp): system browser, PKCE, loopback redirect. Refresh tokens and Service Account private keys go only in the OS secret store, under the profile's own namespace. Both sign-in paths ask Drive which account the credentials reach (`about.get`) and refuse a different account than the profile already syncs before writing the secret store or the profile (#153). On `invalid_grant`, pause; never treat it as an empty Drive.
- Redact tokens, Service Account private keys and upload session URIs from logs and errors, and omit account email and file paths from **Copy diagnostics** (#235); note that agent debug logs and some I/O warnings can still include local paths or Drive error text (see [Threat and security model](#threat-and-security-model)).

### Testing

- Deterministic simulator with a fake Drive and fake filesystem: random concurrent edits, reordering, throttling, partial listings. Assert the three invariants and eventual convergence. **Current status:** `crates/gdrox-sim/tests/randomized_invariants.rs` (#424) generates seeded random sequences of local and Drive changes, crashes at the named crash points, restarts, power cuts and sync cycles, and checks no loss, no purge outside the Safety Gate, stable Drive file IDs and settling. A failure prints its seed for replay; CI runs seeds 0 to 199 and `GDROX_SIM_SEEDS` or `GDROX_SIM_SEED` runs more or one. Reordering, throttling and partial listings are not generated yet.
- `kill -9` and power-loss injection between every journal state.
- Real-filesystem suite for names, packages, editor save patterns, disk full, unmounted volumes, run on each supported platform and filesystem.
- **Current status:** GitHub CI runs on every PR and every push to `main` (#262): format, clippy and the portable crates' tests on Ubuntu; the whole Rust workspace, clippy and the Swift package build and tests on macOS; and `cargo deny check`. A newer push cancels the run still going. CodeQL (`.github/workflows/codeql.yml`) also runs static security scanning on GitHub Actions and Rust on every PR and push to `main` (non-required during trial; Swift omitted for now). Mutation testing stays local, as it takes about 50 minutes. The local checks (#227, #228): `cargo deny check` (`deny.toml`: advisories, yanked crates, permissive licenses only, crates.io only; passes with no ignored advisories after the `chrono` to `jiff` migration in #232) and mutation testing with `cargo mutants -p gdrox-core` (`.cargo/mutants.toml` runs the core and simulator tests per mutant; the first full run caught 72% of viable mutants, and its gaps are listed in #228; the Safety Gate's rolling windows, approval scope, Holding expiry permit and launch recovery now have tests that catch every non-equivalent mutant there). The remaining gaps are tracked by area: #236 Safety Gate, selective sync and conflicts; #237 planner; #238 executor run loop; #239 database, naming and time zones. CI on Windows is deferred until that port starts (build step 6).

### Mandatory failure scenarios

Each scenario is a release blocker for the build step that introduces the behavior.

| Scenario | Expected behavior |
| --- | --- |
| Crash during download | Resume or discard the staging file; destination untouched |
| Crash after swap, before database commit | Identify both files by hash and finish or preserve |
| Upload succeeds but the reply is lost | No duplicate file |
| Disk fills during download | Existing file intact; pause with `disk_full_paused` and report. A full disk while writing downloaded bytes is a typed `RemoteError::DiskFull`, never retried as a network error (#122) |
| API returns 429 or a rate-limit 403 | Back off with no busy loop |
| OAuth access revoked | Pause with `auth_revoked_paused`; local data intact; no deletes. Detected at any layer of any sync step (root resolution, My Drive and Shared Drive polling, transfers) (#122) |
| Change token rejected | Rebuild the index with no inferred deletes |
| Sync root disappears or volume unmounts | Pause; no remote deletes |
| 5,000 files disappear locally | Safety gate holds every remote trash |
| Large remote deletion | Safety gate holds every local removal |
| Parent with excluded or detached subfolders deleted locally | Those remote folders survive |
| Folder unchecked or detached, including a crash midway | No remote delete |
| Shared access revoked | Quarantine local copies and explain. A Shared Drive the account can no longer see gets its own Safety Gate reason ("this account lost access to Shared Drive 'X'"), not "a top-level folder disappeared" (#197) |
| File changes during upload | Upload the clone, then queue the newer version |
| Remote file deleted during upload | Preserve the edit and record a conflict |
| App saves during a download swap | Both versions preserved |
| Case-only rename | Same file ID |
| Duplicate or normalization-colliding names | Both files exist; no overwrite |

### Build order & current status

1. **[Done]** Portable core, platform interfaces, simulator and command-line shell, and read-only macOS mirror: multiple accounts and profiles (with cached `root_folder_id` for offline startup), batched transactional SQLite writes & indexed point queries, metadata, naming, stubs (with `file_id` xattr tags, UTI document registration, and IPC-backed browser opening with `authuser` & `resourcekey` hints), atomic downloads with cached staged file descriptors (`pwrite`), macOS `NSFileCoordinator` (`.withoutChanges` read, coordinated write/move with cancellation timeout), FSEvents dispatch-queue watcher (`FSEventStreamSetDispatchQueue` ignoring `HistoryDone`/sentinel event IDs), `NWPathMonitor` + IOKit battery sensing & adaptive polling, HTTP 401 single-refresh retry with stale-token deduplication, `changes.list` timestamp preservation & MyDrive/Shared Drive isolation, quota governor (negative-debt token & bandwidth buckets, monotonic write pacing, pinned-`Notify` transfer slots, live adaptive concurrency, transport error retries), live bandwidth limits & pause-on-metered, echo suppression, corrupt-DB union rebuild, and dry-run approval gate.
2. **[Done — core, CLI, SwiftUI, `SMAppService` & `.app` bundle script; Xcode `.appex` Finder Sync signing target pending]** Selective sync (recursive folder tree with left-aligned tri-state checkboxes where `Partially selected` is derived solely from subfolders, atomic staged **Save / Cancel** batch apply via `ApplyFolderSelections` IPC pre-checking dirty files upfront and preserving kept/detached subtrees, live upward-propagated per-folder `pending_changes` / `active_syncing` indicators tracked in `SyncController` and polled via lightweight in-memory `GetFolderPending` RPC with visibility- and counter-gated Dashboard polling; Include/Exclude/Detach/Inherit in CLI), bidirectional Safety Gate (including stub-deletion confirmation, ransomware extension-burst guard, shared-access revocation quarantine, and full-list review UI), 30-day Holding area (Restore + confirmation-gated permanent delete), macOS `.pages`/`.key`/`.numbers`/`.rtfd`/`.bundle` package sync, Duplicate Names view with inline Mac+Drive rename, filterable 45-day Journal, live Settings/Bandwidth/Timezone panel (auto-detecting the host IANA timezone on initial setup and formatting timestamps with DST-aware TZif resolution across Journal, Status, Conflicts, Holding, Safety Gate, Shared Drives, and logs), guided Add-Account onboarding sheet (OAuth 2.0 + Service Account JSON key, deadlock-free subprocess output capture, profile-switch stale-callback guards, `SO_NOSIGPIPE` IPC sockets), opaque non-translucent panels, auto-started bundled agent, and Finder Sync controller + indexed IPC endpoints for badges, Open in Drive, Copy Link, and Save Offline Copy.
3. **[Done]** Uploads (pre-generated IDs, resumable upload sessions journaled in `op_journal` across transient/offline failures, chunk retries with offset re-query and strict `308` `Range` progress verification), moves/renames (including case-only and cycle-breaking), conflicts and resolution UI/CLI (`Open both`, `Keep both`, `Keep remote`, `Keep local`, `Delete again`, journaled with stale-modification guard and Safety-Gated Drive trash), and live upload/download speed limits.
4. **[Done]** Remote trash propagation (`trashed=true` only, 30 s local disappearance grace period, feed-aware pre-trash change pull, excluded/detached parent preservation, bidirectional Safety Gate approval & Drive restore).
5. **[Done]** Shared drives (per-drive `FeedId::SharedDrive` feeds & cursors preserved across uploads, edits, renames, conflict resolution, and folder trash, `drives.list` discovery defaulting to excluded, `supportsAllDrives=true` across API ops, quiet-drive adaptive polling with on-demand immediate poll, `shared_access_revoked` quarantine on access loss, CLI `gdrox drives` & SwiftUI controls), Hardened Runtime Developer ID inside-out signing (expanded `$(TeamIdentifierPrefix)` entitlements, no `--deep`) & notarized/stapled DMG packaging ([build-macos-app.sh](../scripts/build-macos-app.sh)), and HTTPS release manifest update checking (Ed25519-signed manifest) with strict URL/host/repository/redirect allowlists, SemVer 2.0.0 precedence and prerelease filtering, and SHA-256 verification (`gdrox update check` & SwiftUI Settings; the app follows redirects only to allowed hosts, and **Download and Verify** saves the release to ~/Downloads only once its SHA-256 matches the signed manifest, leaving installation to the user, #196).
6. **[Not started]** Later: Linux, command-line first, then Windows. Each port ships read-only first and repeats the steps above.

### Open risks

- [x] Verify live behavior: change events for descendants of moved or trashed folders, idempotent `files.generateIds` `409 Conflict`, revision list & checksums, and HTTP `206` Range downloads on `revisions.get?alt=media` (verified Dec 2, 2026 against Drive API v3).
- [x] Confirm the sign-in setup with a real personal account (`egiraudy@gmail.com`); Workspace admin restriction check remains applicable per Workspace tenant.
- [ ] Portability: Windows replacement is not a single atomic swap, Linux guarantees depend on the filesystem, and interfaces designed against one platform tend to leak its assumptions. Build a small Linux implementation of the filesystem interface early, as a test of the design. *(Not started; no Linux build exists yet.)*
- [ ] Finder Sync extension: the controller and IPC endpoints exist, but the Xcode `.appex` signing target is still pending. `build-macos-app.sh` embeds the extension only when a pre-built `.appex` is passed via `GDROX_FINDERSYNC_APPEX`, so default builds have no Finder badges, Copy Link or Save Offline Copy.
- [ ] Out of scope for v1: LAN sync, block-level deltas (Drive re-uploads whole files), online-only placeholders, syncing file tags or OS permissions to Drive (local tags and attributes survive replacement).

Facts were originally checked Nov 29, 2026; implementation status and Phase 0 verification were updated Dec 3, 2026. Numbers such as thresholds, polling intervals and concurrency are proposed defaults.
