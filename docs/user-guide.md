# Gdrox User Guide

Gdrox is a macOS Google Drive sync client built around **Dropbox-style selective sync** (down to any nested subfolder) and **strict data-safety guarantees**—never permanently deleting files from Google Drive and protecting against accidental mass deletions.

> [!CAUTION]
> **Early-stage software:** Start with a dedicated test folder and Read-Only mode, keep independent backups, and verify behavior thoroughly before enabling Write Mode on critical files.

**You need** a Mac with Apple silicon or an Intel processor, running macOS 14 (Sonoma) or later. The same download works on both.

---

## 1. Launching Gdrox

Open `Gdrox.app` from `/Applications` (or `dist/Gdrox.app` if you [built it yourself](build-from-source.md)).

- Launching `Gdrox.app` automatically starts the bundled background sync agent (`gdrox-agent`) and opens the **Gdrox Dashboard** alongside the **Menu Bar** icon.
- On startup, Gdrox immediately compares your local folders with Google Drive and displays live refresh progress in both the Menu Bar popover and the Dashboard header, where the current status appears just under the app name. Short confirmations (for example, after saving your folder selection) appear in the same place in green for a few seconds.
- **First launch:** if no account is set up yet, the menu bar icon turns red. Click it and choose **Set Up Gdrox…**, or click **Add Account…** in the Dashboard.
- To run Gdrox automatically when you log in to macOS, turn on **Start Gdrox Supervisor at Login** in the **Status & Queue** tab (or **Start Gdrox Supervisor automatically at Login** in **Settings**).

---

## 2. Adding Your Google Drive Account

Click **Add Account** in the top-right corner of the Dashboard. The app works with one Google account: the button goes away once you're signed in. To use a different account, remove this one first (**Settings → Remove Account…**).

### Step 1: Sign In

Choose how you want to authenticate:

   - **Google OAuth (Browser):** Click **Sign in with Google** to open your browser for one-click OAuth 2.0 (PKCE) sign-in. Refresh tokens are stored in macOS Keychain.
   - **Service Account Key (JSON):** Select a Google Cloud Service Account `.json` key file for headless authentication (with an optional Google Workspace **Subject** email for domain-wide delegation). Without delegation, share target Drive folders or Shared Drives with the service account email.

### Step 2: Choose a Local Sync Directory (Dry-Run First)

1. Click **Choose…** to pick an APFS folder on your Mac. The folder **may already contain files**—Gdrox will adopt identical files without re-transferring them and flag differences safely.
2. Gdrox saves the folder as soon as you choose it (or click **Save Folder & Start Agent**). This is quick: Drive is not scanned yet, and the account starts **paused**.
3. On the **Status & Queue** tab, click **Generate Dry-Run Report**. This scans Google Drive and can take a while on a large Drive.
4. **No local or remote writes happen yet.** Review the report, click **Approve Read-Only** (or opt in to Write Mode later), then **Resume Sync**.

Click **Done** to close the sheet. If you close it before choosing a folder, the account stays unfinished: the menu bar and the **Status & Queue** tab show **Finish Setup…** to pick up where you left off.

### If you already have several accounts

Earlier versions let you add more than one. They all keep syncing, and the top-right **Profile** switcher (in the Dashboard and the menu bar) stays until only one is left. Remove the ones you no longer want with **Settings → Remove Account…**; no new one can be added in the app.

---

## 3. Menu Bar Popover

Click the Gdrox icon in the macOS menu bar at any time for a compact view of your account. Gdrox lives in the menu bar: it appears in the Dock and the ⌘-Tab switcher only while the Dashboard is open. Opening Gdrox again (from Finder, Spotlight or Launchpad) while it's running opens the Dashboard.

![Gdrox Menu Bar Popover](images/menu-bar.png)

- **Red icon:** the menu bar icon turns red when Gdrox needs you, or when an account is not set up yet.
- **Version line** under "Gdrox" shows the app's version and build, as in the **About** tab. Click it to open the Dashboard on **About**.
- **Live activity line** displays the current sync mode (`ReadOnly` or `ReadWrite`), active sync phase (`Refreshing status…`, `Comparing local files with Google Drive…`, `Syncing changes…`, or `Up to date`), and download/upload queue totals.
- **Needs-you list** appears whenever something requires your decision: deletions waiting in the Safety Gate, an expired Google sign-in, a missing or unmounted sync folder, a full disk, or open conflicts. Click **Review** (or **Sign In**) on a line to open the Dashboard on the tab that resolves it. The same list shows at the top of the Dashboard. Gdrox also posts a macOS notification titled **Gdrox needs you** for each new item, and withdraws it once the item is resolved.
- **Quick actions:** **Pause** / **Resume**, **Sync Now**, **Dashboard…** (opens the Dashboard and closes the panel), **Refresh**, and **Quit Gdrox**. An unfinished account shows **Finish Setup…** instead of Pause and Sync Now.

---

## 4. Status & Queue

The **Status & Queue** tab provides a complete overview of your account:

![Status and Queue tab](images/status-queue.png)

- **Sync Mode:** New accounts start in `DryRunPendingReview`; click **Approve Read-Only** to start mirroring Google Drive → Mac only. Click **Enable Write Mode** to also upload local changes to Drive, or **Switch to Read-Only** to stop uploading again.
- **Account & Queue:** Shows the account, sync folder, sync mode, current state (for example `Paused` or `Waiting for dry-run review`), last sync time, active transfers, queued downloads/uploads (item count and bytes), open conflicts, 30-day held items, and pending Safety Gate holds.
- **Sync Workers:** One card per download and upload worker showing the file it is transferring (name, folder, and size), plus the current Drive API quota use. If Google asks Gdrox to slow down, it shows `Rate limited · retry in Ns`; transfers resume on their own.
- **Controls:**
  - **Pause Sync / Resume Sync:** Immediately pauses transfers without discarding partial downloads or resumable upload sessions.
  - **Sync Now:** Triggers an immediate Drive check and comparison cycle.
  - **Generate Dry-Run Report** (before approval): scans Google Drive and the sync folder and shows the plan. **Approve Read-Only** appears once a report is shown.
  - **Dry-Run Diff Report** (after approval): computes a fresh read-only preview of pending changes without writing anything.
- **Dry-Run Plan Report:** lists what the plan would do: identical files adopted, downloads, local-only files (uploaded only in Write Mode), conflicts, renamed duplicates, and ignored items. Open **Planned actions** to see each action.

---

## 5. Selective Sync (`Folders` Tab)

The **Folders** tab lets you pick exactly which Google Drive folders—and nested subfolders—sync to your Mac.

![Folders selective sync treeview](images/folders.png)

Type in **Filter folders or subdirectories…** to find a folder anywhere in the tree.

### 3-State Checkboxes

Each folder displays a **3-state checkbox on the left**:

| Checkbox | Meaning | Clicking behavior |
| --- | --- | --- |
| **Checked** | This folder and all its subfolders are selected to sync. | Stages unselecting this folder and its entire subtree. |
| **Unchecked** | Neither this folder nor its subfolders are synced. | Stages selecting this folder and its entire subtree. |
| **Minus (Partial)** | Some subfolders are synced and others are excluded. | Cannot be changed directly—expand the folder and change individual subfolders instead. Selecting or unselecting all subfolders automatically updates the parent. |

### Color-Coded Live Status

Checkbox colors and right-side badges show live sync activity rolled up from subfolders—even when parent folders are collapsed:

- **Teal checkbox + `Syncing (N)` spinner:** Files inside this folder or its subfolders are actively transferring right now.
- **Orange checkbox + `N pending` badge:** Sync changes are queued in this folder or its subfolders.
- **Green checkbox + `Synced`:** Selected and up to date.
- **Blue checkbox + `Partial` / `N synced subfolders`:** Partially selected and up to date.
- **Gray checkbox + `Excluded`:** Not synced locally.
- **Gray checkbox + `Detached`:** Kept on your Mac but no longer synced in either direction (set with `gdrox select detach`).

### Staged Save & Cancel

Checkbox changes are **not applied immediately**:
- Modified folders display a purple **`Unsaved`** badge, and the bar at the bottom says how many folders changed.
- Click **Save** to apply all changes together as a single batch, or **Cancel** to discard your edits.
- **Select All** / **Unselect All** stage every folder at once; they are applied on **Save** like any other edit.
- Saving a large selection can take a moment while Gdrox checks the affected folders; the header shows progress and a green confirmation when it is done.

**Excluding a folder** removes its local copy (the files stay on Google Drive):
- If the folder contains local edits that haven't uploaded yet, or lock files of documents that are still open, Gdrox refuses the Save and lists every blocking folder at once, so no work is ever lost.
- Temporary and backup files (`*~`, `.swp`, `.tmp`, …) and symlinks, which Gdrox never uploads, don't block the Save: they are moved to the **Holding (30d)** area instead, where you can restore them.

**Files at the top of My Drive:** the first row of the tree (with a documents icon) stands for the files that sit directly in My Drive, outside any folder. Uncheck it to stop syncing them while your folders keep syncing; it is saved and checked for unsynced edits like a folder, and the files stay on Google Drive. Files you create at the top of your sync folder still upload and keep syncing.

**Adding files to an excluded folder:** create (or move in) a local folder with the same name in the same place and put your files in it. Gdrox uploads them into the existing Drive folder and keeps the rest of that folder excluded, so nothing else downloads. The folder then shows as partially synced. If a file has the same name as one already in that Drive folder, both are kept on Drive and the Journal says so. A large batch (over 100 items or 5 GiB) waits in the **Safety Gate** for you to click **Allow Uploads**.

**Including a folder** is refused if its download wouldn't fit on your Mac: Gdrox keeps 1 GiB spare and reports how much space the folders need versus how much is free.

> **Shared Drives:** if your account has Google Shared Drives, a **Google Shared Drives** box appears at the top of the Folders tab. Each drive is off until you turn on its switch. **Poll Now** checks an enabled drive for changes right away; quiet drives are checked less often.

---

## 6. Safety Gate (Deletion Protection)

Gdrox **never calls Google Drive's permanent delete API**—remote removals only move files to Google Drive Trash (`trashed = true`). Before executing high-impact deletions in either direction, the **Safety Gate** pauses them for your approval:

![Safety Gate review tab](images/safety-gate.png)

A Safety Gate hold triggers automatically when:
- A **top-level folder** disappears locally or remotely.
- A **mass deletion** exceeds the safety threshold (item count or percentage of synced files).
- **Google Workspace stub files** (`.gdoc`, `.gsheet`, `.gslides`, etc.) are deleted locally.
- Rapid file-extension mutations resemble **ransomware** activity (pausing uploads immediately).
- A large batch of files (over 100 items or 5 GiB) would upload **into a folder you excluded**.

For any **pending** hold:
- Click **Review Full List** to see every affected path.
- Click **Restore / Keep Files** to cancel the deletion and keep your files (files deleted on your Mac download again). For upload holds the button is **Keep Paused**: those files stay un-uploaded without asking again, and you can still click **Allow Uploads** later.
- Approve only if the deletion was intentional. The button depends on the direction:
  - **Move to Drive Trash** — files deleted on your Mac (`Mac → Google Drive Trash`).
  - **Delete as Shown** — files deleted on Google Drive (`Google Drive → Local Holding`); the local copies go to the 30-day Holding area.
  - **Allow Uploads** — a ransomware-like burst of changed files (`Upload Guard (Ransomware)`), or a large upload into an excluded folder (`Upload into Excluded Folder`).

If more deletions of the same files happen while a hold is pending, Gdrox adds them to that hold instead of creating a new one, so you review them once.

---

## 7. 30-Day Holding Area & Conflicts

### Holding (`Holding (30d)` Tab)
Gdrox never unlinks a local file outright. Files it removes from your Mac go into an internal **30-day Holding area** instead:
- local copies of files deleted on Google Drive;
- temporary/backup files and symlinks found in a folder you excluded (see [Selective Sync](#5-selective-sync-folders-tab)).

![Holding tab](images/holding.png)

The top of the **Holding (30d)** tab shows how much space Holding uses on this Mac and how many items it holds. Each item shows its size, when it was held, when it expires, and why. From this tab you can:
- **Restore** any held file back to its original location in one click.
- **Delete** a single item permanently (confirm with **Delete Permanently**).
- **Empty Holding…** to permanently delete every held item at once (confirm with **Delete All Permanently**).

Held items you leave alone are deleted automatically after 30 days. This cleanup waits while sync is paused or while a Safety Gate hold waits for your decision.

### Conflicts (`Conflicts` Tab)
When the same file is modified on both your Mac and Google Drive simultaneously (or edited locally while deleted remotely), Gdrox never overwrites either version. Both copies are preserved (with your local edit saved as `name (conflicted copy, device, date).ext`). Resolve them from the **Conflicts** tab:

![Conflicts tab](images/conflicts.png)

- **Open Both** opens the two copies so you can compare them.
- **Keep Both**, **Keep Remote**, or **Keep Local** settle the conflict.
- For a file edited on one side and deleted on the other: **Keep Edited File**, or **Delete Again** (the file goes to the Holding area and Drive Trash through the Safety Gate).

A discarded copy is never deleted outright: it goes to the Holding area. From the command line: `gdrox conflicts resolve <ID> --resolution keep-both|keep-remote|keep-local|delete-again`.

---

## 8. Duplicate Names (`Duplicate Names` Tab)

Google Drive allows multiple files with identical names (or names differing only by uppercase/lowercase) inside the same folder, while macOS APFS does not.

![Duplicate Names tab](images/duplicates.png)

- Gdrox keeps every file safely by adding a stable short ID suffix locally (for example, `Gratin Dauphinois (588c).gdoc`) without silently renaming your files on Google Drive.
- Open the **Duplicate Names** tab, click **Rename…** on any item, enter a new name, and click **Rename on Mac & Drive** to give it a clean, unique name in both places.

---

## 9. Google Workspace Files

Google Docs, Sheets, Slides, Drawings, Forms, Sites, My Maps, shortcuts and other Google links appear on your Mac as small stub files: `.gdoc`, `.gsheet`, `.gslides`, `.gdraw`, `.gform`, `.gsite`, `.gmap`, `.gshortcut`, `.glink`.

- **Double-click** any stub file to open it directly in your browser with the correct Google account selected.
- Deleting a stub locally is guarded by the Safety Gate so you don't accidentally trash a cloud document.
- To save an offline snapshot (PDF, DOCX, XLSX, or PPTX), use the `gdrox export` command (the Finder menu comes later, see below).

**Finder:** a Finder extension (badges, **Open in Google Drive**, **Copy Google Drive Link**, **Save Offline Copy**) is written but not yet shipped in the app: its Xcode signing target is still pending. Until then, use `gdrox export`.

---

## 10. Activity Journal (`Journal (45d)` Tab)

Every sync operation—downloads, uploads, folder selection updates, conflicts, Safety Gate holds, and restores—is recorded for **45 days** with timestamps displayed in your configured timezone (auto-detected on initial setup and adjustable anytime in **Settings**).

![Activity Journal tab](images/journal.png)

- **Window** (`24h`, `7 days`, `30 days`, `45 days`) and **Action** apply as soon as you pick them.
- Type in **Filter by path or detail…** and press Return or click **Filter**.
- **Reset** clears all filters. Entries with an explanation show it under the path.

**A file I deleted came back:** in Read-Only mode, Gdrox never changes Google Drive, so a synced file you delete on your Mac is downloaded again. The Journal lists it as **Restored after local delete** (`restore_deleted`) and says why. To move deletions to Drive Trash, click **Enable Write Mode** on the **Status & Queue** tab.

---

## 11. Settings, Bandwidth & Updates (`Settings` Tab)

![Settings tab](images/settings.png)

- **Account:** shows the account and its sync folder. **Change Folder…** moves syncing to another folder: sync pauses and you generate and approve a new dry-run report (files stay in the old folder). **Sign Out…** stops syncing and deletes the sign-in from the Keychain; your folder choices, sync history and files are kept, and nothing syncs until you sign in again, even after a restart. The Dashboard and menu bar then show **Signed out** with a **Sign In** button: sign in with the same account to carry on where you left off (another account is refused). Signing out doesn't remove the permission you gave Gdrox; do that at [myaccount.google.com/permissions](https://myaccount.google.com/permissions). **Remove Account…** stops syncing it and deletes its settings, history and sign-in; files in the sync folder and on Google Drive are kept.
- **Network & Power Status:** Displays live macOS network connectivity (`Online`, `Metered`, `Offline`) and power source (`AC Power` vs `Battery`). On battery power, Gdrox automatically slows background polling to save energy.
- **Pause on metered / Low Data Mode networks:** Automatically pauses sync on personal hotspots or Low Data Mode connections and resumes when back on an unmetered network.
- **Download / Upload Speed Limits:** Turn on **Limit download speed** or **Limit upload speed** and enter a cap in `KiB/s`. Unchecked means unlimited.
- **Display Timezone:** Auto-detected from your Mac's current timezone during initial setup and configurable to any IANA timezone (or reset with **Use System**). Click **Apply Settings** to apply bandwidth, debug logging, metered-pause, and timezone changes immediately to the running agent without restarting.
- **Debug API logging:** records every Google Drive call in the agent log (tokens are hidden). **Show Agent Log** opens that log.
- **macOS Login Item:** Toggle automatic startup of the Gdrox supervisor at macOS login.
- **Signed Software Updates:** Click **Check for Updates** to verify signed release manifests over HTTPS. If a newer release exists, **Download and Verify** saves it to your Downloads folder after checking its checksum.

---

## 12. About (`About` Tab)

The last tab says what you are running, for a bug report:

- **Versions:** the app's version and build number (for example `0.1.0 (build 140)`), the account's agent (or **not running** / **not reachable**), the IPC protocol version, and your macOS version and architecture. A value the app can't know says **unknown**.
- **Another build:** if the agent still running is from another build than the app, for example after an update, it says so. Click **Restart agent** to finish updating. The same message appears above the Dashboard tabs.
- **Copy diagnostics:** copies those versions as plain text to paste into an issue. It never includes your account email or any file paths.
- **Links:** the project repository, this user guide, and **Report an issue**.
- **Legal:** copyright, the Apache License 2.0, the NOTICE and trademark policy, and the licenses Gdrox's third-party components use.

---

## 13. Troubleshooting

- **App says "Refreshing initial status…" on startup:** Gdrox runs an initial Drive/local comparison as soon as it launches. Large folders may take a moment to finish scanning before transfers start; live progress appears in the header pill and **Status & Queue** tab.
- **Excluding a folder is blocked:** Gdrox found local edits that haven't uploaded yet, or lock files of documents that are still open. The message lists every blocking folder. Close those documents, wait for uploads to finish (check **Status & Queue** / **Folders**), then save the exclusion again.
- **"Not enough free space" when including a folder:** The selected folders need more space than your Mac has free (Gdrox keeps 1 GiB spare). Free up space or select fewer folders.
- **Disk full / paused:** If the Mac's disk fills up, Gdrox pauses syncing and shows it in the menu bar's needs-you list. Free up space, then click **Resume**.
- **Sync folder missing / paused:** If the sync folder is moved, deleted, or on an unmounted volume, Gdrox pauses instead of treating its files as deleted. Restore or remount the folder, then click **Resume**.
- **Large new folders take a while to appear on Drive:** Gdrox scans new local folders before uploading. Scans run in parallel and skip hashing new files that can't match anything already on Drive, but very large trees still take some time.
- **Sign-in expired / paused (`invalid_grant`):** Gdrox automatically pauses syncing with zero deletions if Google revokes your token. Click **Sign In** on its line in the menu bar (it opens the sign-in sheet for your account), or run `gdrox auth login --profile <name>`, then click **Resume**.
- **"No Folders Cached" in the Folders tab:** Drive has not been indexed yet. Generate the dry-run report on the **Status & Queue** tab, then click **Refresh**.
- **Multiple profiles overlap error** (command line, or an older install with several accounts): Two profiles cannot share or nest inside the same local sync folder. Choose a separate top-level folder per Google account.

---

## 14. Command Line (`gdrox`)

The app bundles a `gdrox` command at `Gdrox.app/Contents/MacOS/gdrox`. Most commands take `--profile <name>`; without it, Gdrox uses the profile named `default`. Run `gdrox --help` or `gdrox <command> --help` for every option.

| Task | Command |
|---|---|
| Sign in | `gdrox auth login --profile work` |
| List profiles / remove one | `gdrox profile list`, `gdrox profile remove --profile work` |
| Set the sync folder and make a dry-run report | `gdrox config --profile work --root ~/Drive` |
| Show the report / approve it | `gdrox report`, `gdrox approve [--enable-write]` |
| Switch Read-Only / Write Mode | `gdrox mode readonly`, `gdrox mode write` |
| Pause / resume | `gdrox pause`, `gdrox resume` |
| See folders with sizes and rules | `gdrox folders --sizes --tree` |
| Exclude, detach, include a folder | `gdrox select exclude <id>`, `gdrox select detach <id>`, `gdrox select include <id> --apply` |
| Queue and journal | `gdrox queue`, `gdrox log --days 7` |
| Holding, Safety Gate, conflicts | `gdrox holding list`, `gdrox safety list`, `gdrox conflicts list` |
| Shared Drives | `gdrox drives list`, `gdrox drives enable <id>` |
| Speed limits, timezone, debug logging | `gdrox settings` (shows them), `gdrox settings --help` |
| Duplicate names | `gdrox duplicates list`, `gdrox duplicates rename <file-id> <new-name>` |
| Open a Google Doc stub | `gdrox stubs open <path>` |
| Export a Google Doc | `gdrox export <file-id> --format pdf --out ~/Desktop/doc.pdf` |

`gdrox select detach` keeps the local copy and stops syncing that folder in both directions. `gdrox select include` without `--apply` only shows what would change.

---

## 15. Where Gdrox Stores Data

Everything stays on your computer. On macOS:

| Data | Location |
|---|---|
| Google sign-in credentials | macOS Keychain, one entry per profile |
| Profile settings and sync database | `~/Library/Application Support/Gdrox/profiles/<profile>/` |
| Agent logs | `~/Library/Logs/Gdrox/` |
| 30-day Holding area | `.gdrox-internal` inside each sync folder |

To uninstall completely: remove each account (**Settings → Remove Account…**), quit Gdrox, delete the app, then delete `~/Library/Application Support/Gdrox/` and `~/Library/Logs/Gdrox/`. Revoke access in your Google account at [myaccount.google.com/permissions](https://myaccount.google.com/permissions).
