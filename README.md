# Gdrox

**Sync only the Google Drive folders you choose, down to any subfolder, as real files on your Mac, without ever losing a file.**

Google Drive for desktop offers two choices for My Drive: mirror all of it, or stream it on demand. Gdrox adds the option in between, the way Dropbox's Selective Sync works:

- **Pick any folder or subfolder.** Tick a whole folder, or only the three subfolders you need from a 200 GB one. Everything else stays on Drive and never takes space on your Mac.
- **Real local files.** Selected folders are fully downloaded, so they open offline, work with any app, and show up in Spotlight and backups. They're not placeholders.
- **Safe to change your mind.** Changes are staged and only applied when you click **Save**. Excluding a folder removes the local copy only if every change in it has already uploaded; otherwise Gdrox lists what's blocking it. Including a folder is refused if it wouldn't fit on disk, keeping 1 GiB spare.
- **Add to excluded folders without downloading them.** Create a local folder with the same name in the same place and drop files in: they upload into the Drive folder, and the rest of that folder stays in the cloud.

![Gdrox Folders tab: selective sync down to any subfolder](docs/images/folders.png)

Gdrox lives in the macOS menu bar and uploads your local edits once you opt in to Write Mode. Every step is built around data safety: Gdrox never permanently deletes anything on Google Drive, keeps files it removes from your Mac for 30 days, and pauses for your review before mass deletions, ransomware-like bursts of changes, or anything it isn't sure about.

| Menu bar | Dashboard |
| --- | --- |
| ![Gdrox menu bar popover](docs/images/menu-bar.png) | ![Gdrox Dashboard, Status & Queue tab](docs/images/status-queue.png) |

The sync engine is written in Rust and runs as a background agent; the app is native SwiftUI. A Finder Sync extension (badges, copy link, save offline copy) is written but not yet shipped in the app bundle: its Xcode signing target is still pending. macOS first; Linux and Windows are planned. See the [User Guide](docs/user-guide.md) for a tour.

**Works on:** Apple silicon and Intel Macs with macOS 14 (Sonoma) or later.

## Core Safety Invariants

1. **No byte destroyed without recovery:** Never calls Google Drive `files.delete` or `emptyTrash` (`trashed=true` only); local removals move to a 30-day Holding area and unlinks require an unbypassable `SafetyGate`-minted `PurgePermit`.
2. **Uncertainty pauses or merges — never deletes:** Unmounted roots, incomplete listings, expired change tokens, revoked OAuth (`invalid_grant`), or corrupt databases pause or rebuild in union mode with zero inferred deletions.
3. **Drive file ID is identity:** Paths and local names are projections; duplicate/case/Unicode collisions receive stable local suffixes and are never pushed back as Drive renames.

## Key Features

- **Selective sync** down to any subdirectory with tri-state folder checkboxes, staged **Save / Cancel** apply, per-folder file counts and sizes, live upward-propagated pending-change indicators, disk-space checks, and merging of new local folders into excluded Drive folders (`Detach` / `Inherit` also available via CLI)
- **One Google account in the Mac app** (the command line can run several isolated profiles), with both one-click browser OAuth 2.0 (PKCE) and headless Google Cloud Service Account JSON keys (stored in macOS Keychain)
- **Dry-run review & opt-in Write Mode** before any local or remote writes occur
- **Bidirectional Safety Gate** (mass-delete thresholds, top-level folders, Workspace stubs, ransomware extension-burst guard) & **30-day Holding area** (automatic purge of expired items is suspended while sync is paused or a Safety Gate hold waits for you; restore or confirmation-gated permanent delete)
- **Google Workspace stubs** (`.gdoc`, `.gsheet`, `.gslides`, `.gdraw`, `.gform`, `.gsite`, `.gmap`, `.gshortcut`, `.glink`) with browser opening, account hints, and on-demand offline export (PDF, DOCX, XLSX, PPTX)
- **Conflicts view** keeping both versions of a file changed on both sides, with **Open Both**, **Keep Both**, **Keep Remote**, **Keep Local** and, for edit-versus-delete, **Delete Again**
- **Google Shared Drives** with isolated per-drive change feeds and adaptive quiet-drive polling
- **Native macOS integration:** APFS atomic swaps & CoW snapshots, `NSFileCoordinator`, FSEvents, `NWPathMonitor` metered-network pause, battery-aware polling, `SMAppService` Login Item, and a Finder Sync controller (extension packaging pending)

> [!CAUTION]
> **Early-stage software — test thoroughly before relying on it for important data.**
> Many features (such as several command-line profiles running concurrently, Shared Drives, conflict resolution, macOS document packages, Finder Sync, and notarized updates) have not yet been battle-tested end-to-end against real-world workloads. Start with a dedicated test folder and Read-Only mode, keep independent backups, and verify behavior thoroughly before enabling Write Mode on critical files.

## Build & Install

To build `Gdrox.app` yourself, follow [Build and Run Gdrox on Your Mac](docs/build-from-source.md). It covers everything step by step, from installing the tools to the code-signing certificate that keeps Keychain access across rebuilds.

## Documentation

- [User Guide](docs/user-guide.md) — getting started, selective sync, Safety Gate, duplicates, journal, and settings (with screenshots)
- [Build and Run Gdrox on Your Mac](docs/build-from-source.md) — step-by-step build, install and update, for non-developers too
- [How Gdrox Started](docs/origin.md) — motivation, multi-model architecture bake-off, and (initially) 100% Antigravity implementation story
- [Development, CLI & Release Workflow](docs/development.md) — running from source, full CLI reference, testing, and Developer ID notarization
- [OAuth Client Setup](docs/oauth-setup.md) — configuring Desktop OAuth credentials for self-builds & releases
- [Privacy Policy](docs/privacy-policy.md) and [Terms of Service](docs/terms-of-service.md)
- [Trademark Policy](TRADEMARKS.md) — how the Gdrox name and logo may be used
- [Architecture Specification](specs/Gdrox%20architecture.md)
- [User Stories](specs/Gdrox%20user%20stories.md)

## License

Copyright 2026 The Gdrox Contributors

Licensed under the Apache License, Version 2.0 (the "License"); you may not use this project except in compliance with the License. You may obtain a copy of the License in [LICENSE](LICENSE) or at http://www.apache.org/licenses/LICENSE-2.0.

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and limitations under the License.

## Trademarks

The Apache License covers the code, not the Gdrox name or logo. You may fork and change the code, but a fork you distribute must use another name and icon. See [TRADEMARKS.md](TRADEMARKS.md).

Gdrox is not affiliated with Google LLC. Google and Google Drive are trademarks of Google LLC.
