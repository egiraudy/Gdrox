## User Stories

### Onboarding & Authentication
- As a user, I want to choose between signing in via one-click browser OAuth 2.0 (system browser + PKCE loopback) or connecting headlessly with a Google Cloud Service Account JSON key (optional domain-wide delegation `subject`).
  - Clicking "Sign in with Google" (or running `gdrox auth login`) opens the browser directly to Google's consent screen and automatically completes sign-in.
  - Selecting **Service Account Key (JSON)** in the Add Account sheet (or running `gdrox auth login --service-account-key <path> [--subject <email>]`) validates the RSA key, mints an RS256 JWT Bearer token, and connects without a browser flow.
  - Credentials (OAuth refresh tokens or Service Account JSON keys) are stored in the OS secret store (Keychain on macOS) scoped per profile, and switching a profile's auth method cleanly replaces the previous credential.
  - Supports multiple isolated profiles/accounts side by side.
  - I can remove an account (Settings → **Remove Account…**, or `gdrox profile remove`): its agent stops and its settings, sync database and Keychain credentials are deleted; files in its sync folder and on Google Drive are kept.
  - *(Advanced / self-build optional)* Power users building from source may still supply their own OAuth Client ID via CLI flags/env vars.

### Configuration, Initial Dry-Run & Write Mode
- As a user, I want to configure the local directory and select which directories from my Google Drive will be synced via an expandable folder treeview down to the subdirectory level (with **Detach** and **Inherit** available as advanced CLI options).
  - Each folder row displays a **3-state checkbox on the left** (`Unselected`, `Selected`, `Partially selected`); the `Partially selected` state cannot be toggled directly and is strictly derived from subfolder statuses (selecting or unselecting all subfolders automatically promotes/demotes the parent).
  - The checkbox itself reflects the live sync state color for instant scanning (**teal** when actively syncing, **orange** when changes are pending, **green** when synced, **blue** when partially selected, **gray** when unselected).
  - Selection edits are staged locally (badged `Unsaved`) and applied atomically only when I click **Save** (or discarded via **Cancel**), pre-checking all newly excluded folders for dirty files before mutating disk/DB (listing every blocking folder at once, and moving never-uploaded temp/backup files such as `*~` to Holding instead of blocking) and preserving kept (`Include`) or CLI-`Detached` subfolders untouched.
  - Folders with pending or actively-syncing changes (directly or in any descendant subfolder) display a **live pending-changes indicator** (teal `Syncing (N)` with spinner while transferring, or orange `N pending` while queued) propagated up the folder hierarchy so I can see live activity even when parent folders are collapsed.
  - The local directory can be non-empty (existing matching files are adopted; differences are surfaced without deleting anything).
  - Saving the sync folder during setup is fast and does not scan Drive. The account starts **paused** and in dry-run review.
  - I generate the dry-run report afterwards from the Status tab (**Generate Dry-Run Report**, or `gdrox config` without `--skip-report`), since indexing a large Drive can take long. It lists the diffs and planned synchronization actions (downloads, uploads, adoptions, disambiguations, conflicts, item counts, and byte volumes; the app also lists each planned action, up to 1,000, under **Planned actions**) and keeps the folders picked in the Folders tab. Approval is refused until Drive was indexed.
  - I can change an account's sync folder later (Settings → **Change Folder…**). What was synced is forgotten so the new folder is adopted like a first setup (nothing missing there is taken as a deletion), and the account returns to paused dry-run review.
  - The Folders tab has **Select All** and **Unselect All**, staged like single checkbox edits until **Save**.
  - A **Files at the top of My Drive** row, first in the tree, lets me uncheck the files that sit directly in My Drive (not in any folder) without changing any folder. It shows their count and size and is staged and saved like a folder (dirty-file check, nothing deleted on Drive). Files I create at the top of my sync folder still upload and keep syncing (#112).
  - No write sync events (local or remote) happen before I have reviewed and approved the initial report, and remote writes remain disabled until I explicitly enable write mode.

### Visibility, Logs & Control
- As a user, I want to access a journal log of synchronization actions.
  - The journal retains 45 days of logs (queryable by profile, time range, path, and action type), with timestamps displayed in my configured timezone (auto-detected from the current system timezone during initial setup and configurable live in Settings or CLI).
- As a user, I want to see live info on the synchronization queue, current sync phase (immediate startup status refresh, offline-safe startup that recovers automatically when connectivity returns, checking Google Drive changes, comparing local files with Drive, concurrent active transfers with accurate initial-sync progress text, breakdown by action type, total data volume, and throttling/pause state), and a visual Sync Workers panel in the Dashboard showing each download/upload worker slot and the exact file it is currently syncing, without excessive background CPU/disk polling when the Dashboard is closed or when switching profiles, and I want new local or remote file/folder changes to be discovered promptly even during a large ongoing upload/download backlog.
- As a user, I want to be able to pause synchronization at any time (preserving staged files and resumable upload sessions for clean resume), configure download/upload bandwidth caps, choose my display timezone, and optionally pause automatically on metered / Low Data Mode networks (with reduced polling frequency on battery power).
- As a user, I want to enable a debug log level where all Google Drive API calls (endpoint, method, query, status, latency, errors) are logged with configured-timezone timestamps and tokens/secrets redacted so I can troubleshoot sync behavior. Settings has a **Debug API logging** switch that applies to the running agent without a restart and is kept per profile, and **Show Agent Log** opens the agent log in Console (#196).

### Two-Way Sync, Conflicts & Workspace Files
- As a user, when I create, edit, move, or rename files, folders, and macOS document packages (`.pages`, `.key`, `.numbers`, `.rtfd`, `.bundle`) in my local sync directory (with write mode enabled), I want them automatically synced to Google Drive—including new top-level folders/files I create locally when selective sync is active—while coordinating with open macOS apps via `NSFileCoordinator`.
- As a user, when the same file is modified on both my Mac and Google Drive (or edited on one side and deleted on the other), I want both versions preserved safely and surfaced in a Conflicts view so I can choose **Open both**, **Keep both**, **Keep remote**, **Keep local**, or (for edit-vs-delete) **Delete again**.
  - Discarded copies go through the Holding area and Safety-Gated Drive Trash rather than permanent deletion, and resolution aborts safely if either file changed since it was shown.
- As a user, I want Google Docs, Sheets, Slides, Drawings, Forms, Sites, Maps, and Drive shortcuts represented locally as clickable stub files (`.gdoc`, `.gsheet`, `.gslides`, `.gshortcut`, etc.) that double-click open directly in my default browser with my account hint (`authuser`), protect against tampered JSON or accidental upload of locally duplicated stubs, require Safety Gate confirmation before deleting a stub, and support on-demand **Save offline copy** export (DOCX, XLSX, PPTX, PDF).
- As a user, when Drive contains duplicate sibling names or case/Unicode collisions, I want both items preserved locally with stable disambiguated names, listed in a dedicated **Duplicate Names** view in the Dashboard, and renameable cleanly on both my Mac and Google Drive.

- As a user, I want to discover and selectively enable Google Shared Drives alongside My Drive (excluded by default so team drives never download unexpectedly), with quiet Shared Drives polled less often to conserve API quota, an instant "Poll Now" action when I open one, and automatic quarantine to Holding if my account loses access to a Shared Drive.
- As a user, I want signed and notarized macOS releases with an in-app and CLI update checker that validates HTTPS release manifests against strict host/repository/redirect allowlists, enforces strict SemVer 2.0.0 parsing and ordering (skipping prereleases for stable installs and blocking downgrades), does not offer a release whose `min_macos_version` this Mac does not meet (#197), and verifies SHA-256 checksums before downloading an update.
  - Every build has a build number that rises by one with each change merged into `main`, shown by `gdrox --version` and `gdrox-agent --version`. If the agent still running is from another build than the app, the Dashboard says so and offers **Restart agent** (#272).
- As a user, I want an **About** tab that shows the app's version and build, the agent's (or that it isn't running or reachable), the IPC protocol version, macOS version and architecture, with links to the repository, the user guide and reporting an issue, the license, NOTICE and trademark policy, and **Copy diagnostics**, which copies those versions without my account email or any paths (#235).

### Safety Gate & Deletion Protection
- As a user, I want destructive changes in either direction—large deletions, top-level folder disappearances, or ransomware-like mass changes (extension rewrites, files replaced by renamed copies, or files encrypted in place)—to pause automatically in a **Safety Gate** review screen while non-destructive sync continues.
  - Each safety hold clearly shows its direction (`Mac → Google Drive Trash` vs `Google Drive → Local Holding`), reason, item count, total byte size, and sample paths; **Review Full List** shows every held path (#196).
  - Approving a `Mac → Google Drive Trash` hold moves only those exact items to Google Drive Trash (never permanently deleting them, and never trashing a remote folder containing excluded or detached subfolders).
  - Rejecting / Restoring a hold cancels the deletion and keeps or re-downloads the files.
- As a user, when I delete a file or folder locally, I want a brief grace period (30 s) before Drive Trash is proposed so local moves/renames are recognized as moves rather than delete + re-upload.

### 30-Day Holding Area
- As a user, when a synced file is deleted remotely or displaced locally, I want it moved to a local **30-day Holding Area** instead of being permanently unlinked.
- As a user, I want to browse held items (original path, reason, size, held/expiration times in my configured timezone), **Restore** any held item back to my sync folder, or explicitly **Delete** an entry from Holding permanently after confirmation. I also want to **Empty Holding** in one confirmed step, permanently deleting every held item.
- As a user, I want automatic 30-day expiration purges suspended whenever sync is paused or a Safety Gate hold is pending review.



