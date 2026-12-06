# Gdrox

**Gdrox keeps Google Drive folders in sync with a folder on your Mac, without ever losing a file.**

It lives in the macOS menu bar and mirrors the Drive folders you choose (down to any nested subfolder, Dropbox-style) as real local files, uploading your local edits back once you opt in to Write Mode. Every step is built around data safety: Gdrox never permanently deletes anything on Google Drive, holds files it removes from your Mac for 30 days, and pauses for your review before mass deletions, ransomware-like bursts of changes, or anything it isn't sure about.

| Menu bar | Dashboard |
| --- | --- |
| ![Gdrox menu bar popover](docs/images/menu-bar.png) | ![Gdrox Dashboard, Status & Queue tab](docs/images/status-queue.png) |

The sync engine is written in Rust and runs as a background agent; the app is native SwiftUI with a Finder Sync extension. macOS first; Linux and Windows are planned. See the [User Guide](docs/user-guide.md) for a tour.

## Core Safety Invariants

1. **No byte destroyed without recovery:** Never calls Google Drive `files.delete` or `emptyTrash` (`trashed=true` only); local removals move to a 30-day Holding area and unlinks require an unbypassable `SafetyGate`-minted `PurgePermit`.
2. **Uncertainty pauses or merges — never deletes:** Unmounted roots, incomplete listings, expired change tokens, revoked OAuth (`invalid_grant`), or corrupt databases pause or rebuild in union mode with zero inferred deletions.
3. **Drive file ID is identity:** Paths and local names are projections; duplicate/case/Unicode collisions receive stable local suffixes and are never pushed back as Drive renames.

## Key Features

- **Isolated multi-account profiles** supporting both one-click browser OAuth 2.0 (PKCE) and headless Google Cloud Service Account JSON keys (stored in macOS Keychain)
- **Dry-run review & opt-in Write Mode** before any local or remote writes occur
- **Selective sync** down to any subdirectory with tri-state folder checkboxes, staged **Save / Cancel** apply, and live upward-propagated pending-change indicators (`Detach` / `Inherit` also available via CLI)
- **Bidirectional Safety Gate** (mass-delete thresholds, top-level folders, Workspace stubs, ransomware extension-burst guard) & **30-day Holding area** (restore or confirmation-gated permanent delete)
- **Google Workspace stubs** (`.gdoc`, `.gsheet`, `.gslides`, `.gshortcut`, etc.) with browser opening, account hints, and on-demand offline export (PDF, DOCX, XLSX, PPTX)
- **Google Shared Drives** with isolated per-drive change feeds and adaptive quiet-drive polling
- **Native macOS integration:** APFS atomic swaps & CoW snapshots, `NSFileCoordinator`, FSEvents, `NWPathMonitor` metered-network pause, battery-aware polling, `SMAppService` Login Item, and Finder Sync controller

> [!CAUTION]
> **Early-stage software — test thoroughly before relying on it for important data.**
> Many features (such as multiple accounts/profiles running concurrently, Shared Drives, conflict resolution, macOS document packages, Finder Sync, and notarized updates) have not yet been battle-tested end-to-end against real-world workloads. Start with a dedicated test folder and Read-Only mode, keep independent backups, and verify behavior thoroughly before enabling Write Mode on critical files.

## Build & Install (`Gdrox.app`)

`scripts/build-macos-app.sh` builds and bundles `GdroxApp`, `GdroxSupervisor`, `gdrox-agent`, and `gdrox` CLI into a self-contained `dist/Gdrox.app`. Launching `Gdrox.app` automatically starts the bundled `gdrox-agent` for configured profiles.

```zsh
# Optional: embed your Desktop OAuth client ID from .env.local (see docs/oauth-setup.md)
set -a && source .env.local && set +a

# Build and launch locally
./scripts/build-macos-app.sh
open dist/Gdrox.app

# Or install into /Applications
rm -rf /Applications/Gdrox.app && cp -R dist/Gdrox.app /Applications/
open /Applications/Gdrox.app
```

## Documentation

- [User Guide](docs/user-guide.md) — getting started, selective sync, Safety Gate, duplicates, journal, and settings (with screenshots)
- [How Gdrox Started](docs/origin.md) — motivation, multi-model architecture bake-off, and 100% Antigravity implementation story
- [Development, CLI & Release Workflow](docs/development.md) — running from source, full CLI reference, testing, and Developer ID notarization
- [OAuth Client Setup](docs/oauth-setup.md) — configuring Desktop OAuth credentials for self-builds & releases
- [Architecture Specification](specs/Gdrox%20architecture.md)
- [User Stories](specs/Gdrox%20user%20stories.md)

## License

Copyright 2026 The Gdrox Contributors

Licensed under the Apache License, Version 2.0 (the "License"); you may not use this project except in compliance with the License. You may obtain a copy of the License in [LICENSE](LICENSE) or at http://www.apache.org/licenses/LICENSE-2.0.

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and limitations under the License.
