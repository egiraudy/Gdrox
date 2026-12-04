# Gdrox

Portable Google Drive sync client in Rust with a native macOS SwiftUI menu bar app & Finder Sync shell (macOS first, Linux & Windows later).

See [specs/Gdrox architecture.md](specs/Gdrox%20architecture.md), [specs/Gdrox user stories.md](specs/Gdrox%20user%20stories.md), and [specs/drive-api-verified.md](specs/drive-api-verified.md).

## Core Safety Invariants

1. **No byte destroyed without recovery:** Never calls Google Drive `files.delete` or `emptyTrash` (`trashed=true` only); local removals go to a 30-day Holding area and unlinks require an unbypassable `SafetyGate`-minted `PurgePermit`.
2. **Uncertainty pauses or merges — never deletes:** Unmounted roots, incomplete listings, expired change tokens, revoked OAuth (`invalid_grant`), or corrupt databases pause or rebuild in union mode with zero inferred deletions.
3. **Drive file ID is identity:** Paths and local names are projections; duplicate/case/Unicode collisions receive stable local suffixes and are never pushed back as Drive renames.

---

## Build & Launch the macOS App (`Gdrox.app`)

`scripts/build-macos-app.sh` builds and bundles `GdroxApp`, `GdroxSupervisor`, `gdrox-agent`, `gdrox` CLI, `Info.plist` (including `.gdoc`/`.gsheet`/`.gslides`/`.gshortcut` stub handlers), `AppIcon.icns`, and the `SMAppService` Login Item plist into a self-contained `dist/Gdrox.app`. Launching `Gdrox.app` automatically starts the bundled `gdrox-agent` for configured profiles.

```zsh
# Optional: embed your Desktop OAuth client ID from .env.local (see docs/oauth-setup.md)
set -a && source .env.local && set +a

# Release build (ad-hoc signed, ready to run locally)
./scripts/build-macos-app.sh
open dist/Gdrox.app

# Install into /Applications
rm -rf /Applications/Gdrox.app && cp -R dist/Gdrox.app /Applications/
open /Applications/Gdrox.app
```

For faster local iteration:

```zsh
BUILD_PROFILE=debug ./scripts/build-macos-app.sh
```

For a **Developer ID signed, Apple notarized** release with `.dmg` and SHA-256 `dist/update-manifest.json`:

```zsh
set -a && source .env.local && set +a
GDROX_VERSION=0.1.0 \
GDROX_CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
GDROX_NOTARY_PROFILE="gdrox-notary" \
GDROX_CREATE_DMG=1 \
./scripts/build-macos-app.sh
```

---

## CLI & Dev Workflow (Phases 0–5)

### 1. Authentication & Initial Dry-Run Configuration
1. *(One-time maintainer/dev setup)* Place your Desktop OAuth credentials in a git-ignored `.env.local` (see [docs/oauth-setup.md](docs/oauth-setup.md)). End users running built binaries never visit Google Cloud Console.
2. Sign in via one-click browser OAuth (PKCE + loopback, refresh token stored per profile in macOS Keychain):
   ```zsh
   cargo run -p gdrox-cli -- auth login --profile personal
   ```
3. Inspect Drive folders, configure a local APFS directory (may be non-empty), review the dry-run report (zero writes), and approve Read-Only mirroring:
   ```zsh
   cargo run -p gdrox-cli -- folders --profile personal --tree
   cargo run -p gdrox-cli -- config --profile personal --root ~/GdroxTest --include <FOLDER_ID> \
     --pause-on-metered true --download-limit-kbps 4096 --upload-limit-kbps 2048
   cargo run -p gdrox-cli -- report --profile personal
   cargo run -p gdrox-cli -- approve --profile personal
   ```

### 2. Bidirectional Write Mode, Conflicts & Sync Controls (Phases 3–4)
Opt in to bidirectional sync (uploads, moves/renames, macOS `.pages`/`.key`/`.numbers` packages, and 30 s grace-period Safety-Gated Drive Trash):

```zsh
cargo run -p gdrox-cli -- mode write --profile personal
cargo run -p gdrox-cli -- sync --profile personal
cargo run -p gdrox-cli -- --debug sync --profile personal   # logs Drive API calls & timings in PST

# Inspect queue, 45-day PST journal, and pause/resume
cargo run -p gdrox-cli -- queue --profile personal
cargo run -p gdrox-cli -- log --profile personal --days 45
cargo run -p gdrox-cli -- pause --profile personal
cargo run -p gdrox-cli -- resume --profile personal

# Review & resolve conflicts (keep-both, keep-remote, keep-local, delete-again)
cargo run -p gdrox-cli -- conflicts list --profile personal
cargo run -p gdrox-cli -- conflicts resolve <ID> keep-local --profile personal
```

### 3. Selective Sync, 30-Day Holding Area, Safety Gate & Workspace Export
When `gdrox-agent` is running, mutating CLI commands forward over IPC automatically (falling back to `ProfileLock` only when offline):

```zsh
# Selective sync at any folder or subdirectory level
cargo run -p gdrox-cli -- folders --profile personal --sizes
cargo run -p gdrox-cli -- select include <FOLDER> --apply --profile personal
cargo run -p gdrox-cli -- select exclude <FOLDER> --profile personal
cargo run -p gdrox-cli -- select detach <FOLDER> --profile personal
cargo run -p gdrox-cli -- select inherit <FOLDER> --profile personal

# 30-day Local Holding area (restore or confirmation-gated permanent delete)
cargo run -p gdrox-cli -- holding list --profile personal
cargo run -p gdrox-cli -- holding restore <ID> --profile personal
cargo run -p gdrox-cli -- holding delete <ID> --profile personal

# Bidirectional Safety Gate (Mac -> Drive Trash, Drive -> Local Holding, Ransomware Guard)
cargo run -p gdrox-cli -- safety list --profile personal
cargo run -p gdrox-cli -- safety approve <ID> --profile personal
cargo run -p gdrox-cli -- safety restore <ID> --profile personal

# On-demand Google Workspace offline export (PDF, DOCX, XLSX, PPTX)
cargo run -p gdrox-cli -- export <DOC_FILE_ID> --format pdf --out ~/Desktop/copy.pdf --profile personal
```

### 4. Google Shared Drives & Signed Auto-Updates (Phase 5)
Shared Drives use isolated per-drive change feeds and cursors, default to **Excluded** on discovery, poll quiet drives less often (every 5 min vs 30 s when active), and quarantine local copies if access is revoked:

```zsh
cargo run -p gdrox-cli -- drives list --profile personal
cargo run -p gdrox-cli -- drives enable <SHARED_DRIVE_ID> --profile personal
cargo run -p gdrox-cli -- drives poll <SHARED_DRIVE_ID> --profile personal
cargo run -p gdrox-cli -- drives disable <SHARED_DRIVE_ID> --profile personal

# Check signed HTTPS release manifest (SemVer + SHA-256 validation)
cargo run -p gdrox-cli -- update check
```

### 5. Running the Background Agent & SwiftUI App Directly in Dev
```zsh
# Terminal 1: per-profile daemon (FSEvents, NSFileCoordinator, NWPathMonitor, IOKit power, Unix IPC)
cargo run -p gdrox-agent -- --profile personal --debug

# Terminal 2: IPC inspection or SwiftUI Menu Bar & Dashboard app
cargo run -p gdrox-cli -- daemon status --profile personal
cargo run -p gdrox-cli -- daemon sync-now --profile personal
cargo run -p gdrox-cli -- daemon stop --profile personal

cd macos && swift run GdroxApp
```

---

## Testing & Verification

```zsh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd macos && swift test
plutil -lint macos/Packaging/*.plist macos/Packaging/*.entitlements
```
