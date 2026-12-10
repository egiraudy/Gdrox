# Gdrox User Guide

Gdrox is a macOS Google Drive sync client built around **Dropbox-style selective sync** (down to any nested subfolder) and **strict data-safety guarantees**—never permanently deleting files from Google Drive and protecting against accidental mass deletions.

> [!CAUTION]
> **Early-stage software:** Start with a dedicated test folder and Read-Only mode, keep independent backups, and verify behavior thoroughly before enabling Write Mode on critical files.

---

## 1. Launching Gdrox

Open `Gdrox.app` from `/Applications` (or `dist/Gdrox.app` if you [built it yourself](build-from-source.md)).

- Launching `Gdrox.app` automatically starts the bundled background sync agent (`gdrox-agent`) for all configured profiles and opens the **Gdrox Dashboard** alongside the **Menu Bar** icon.
- On startup, Gdrox immediately compares your local folders with Google Drive and displays live refresh progress in both the Menu Bar popover and the Dashboard header, where the current status appears just under the app name. Short confirmations (for example, after saving your folder selection) appear in the same place in green for a few seconds.
- To run Gdrox automatically when you log in to macOS, enable **Start Gdrox Supervisor at Login** in the **Status & Queue** or **Settings** tab.

---

## 2. Adding a Google Drive Account

Click **Add Account** in the top-right corner of the Dashboard to add your first account—or additional accounts side by side. Each account runs in an isolated **profile** with its own sync folder, database, lock, and macOS Keychain credentials.

![Add Google Drive Account sheet](images/add-account.png)

### Step 1: Choose Profile ID & Authentication Method

1. Enter a short **Profile ID** (1–16 lowercase letters, digits, `-`, or `_`, such as `personal` or `work`).
2. Choose how you want to authenticate:
   - **Google OAuth (Browser):** Click **Sign in with Google** to open your browser for one-click OAuth 2.0 (PKCE) sign-in. Refresh tokens are stored per profile in macOS Keychain.
   - **Service Account Key (JSON):** Select a Google Cloud Service Account `.json` key file for headless authentication (with an optional Google Workspace **Subject** email for domain-wide delegation). Without delegation, share target Drive folders or Shared Drives with the service account email.

### Step 2: Choose a Local Sync Directory (Dry-Run First)

1. Click **Choose…** to pick an APFS folder on your Mac. The folder **may already contain files**—Gdrox will adopt identical files without re-transferring them and flag differences safely.
2. Gdrox saves the folder as soon as you choose it (or click **Save Folder & Start Agent**). This is quick: Drive is not scanned yet, and the account starts **paused**.
3. On the **Status & Queue** tab, click **Generate Dry-Run Report**. This scans Google Drive and can take a while on a large Drive.
4. **No local or remote writes happen yet.** Review the report, click **Approve Read-Only** (or opt in to Write Mode later), then **Resume Sync**.

---

## 3. Menu Bar Popover

Click the Gdrox icon in the macOS menu bar at any time for a compact view of your active profile. Gdrox lives in the menu bar: it appears in the Dock and the ⌘-Tab switcher only while the Dashboard is open. Opening Gdrox again (from Finder, Spotlight or Launchpad) while it's running opens the Dashboard.

![Gdrox Menu Bar Popover](images/menu-bar.png)

- **Profile switcher** (top-right) lets you jump between multiple accounts.
- **Live activity line** displays the current sync mode (`ReadOnly` or `ReadWrite`), active sync phase (`Refreshing status…`, `Comparing local files with Google Drive…`, `Syncing changes…`, or `Up to date`), and download/upload queue totals.
- **Needs-you list** appears whenever something requires your decision: deletions waiting in the Safety Gate, an expired Google sign-in, a missing or unmounted sync folder, a full disk, or open conflicts. Click **Review** (or **Sign In**) on a line to open the Dashboard on the tab that resolves it. Gdrox also posts a macOS notification titled **Gdrox needs you · ‹profile›** for each new item, and withdraws it once the item is resolved.
- **Quick actions:** **Pause** / **Resume**, **Sync Now**, **Dashboard…** (opens the Dashboard and closes the panel), **Refresh**, and **Quit Gdrox**.

---

## 4. Status & Queue

The **Status & Queue** tab provides a complete overview of the selected profile:

![Status and Queue tab](images/status-queue.png)

- **Sync Mode:** New profiles start in `DryRunPendingReview`; click **Approve Read-Only** to start mirroring Google Drive → Mac only. Click **Enable Write Mode** to also upload local changes to Drive, or **Switch to Read-Only** to stop uploading again.
- **Live Queue Counters:** Shows active transfers, queued downloads/uploads (item count and bytes), open conflicts, 30-day held items, and pending Safety Gate holds.
- **Sync Workers:** One card per download and upload worker showing the file it is transferring (name, folder, and size), plus the current Drive API quota use.
- **Controls:**
  - **Pause Sync / Resume Sync:** Immediately pauses transfers without discarding partial downloads or resumable upload sessions.
  - **Sync Now:** Triggers an immediate Drive check and comparison cycle.
  - **Generate Dry-Run Report** (before approval): scans Google Drive and the sync folder and shows the plan. **Approve Read-Only** appears once a report is shown.
  - **Dry-Run Diff Report** (after approval): computes a fresh read-only preview of pending changes without writing anything.

---

## 5. Selective Sync (`Folders` Tab)

The **Folders** tab lets you pick exactly which Google Drive folders—and nested subfolders—sync to your Mac.

![Folders selective sync treeview](images/folders.png)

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

### Staged Save & Cancel

Checkbox changes are **not applied immediately**:
- Modified folders display a purple **`Unsaved`** badge and a summary bar at the bottom.
- Click **Save** to apply all changes together as a single batch, or **Cancel** to discard your edits.
- **Select All** / **Unselect All** stage every folder at once; they are applied on **Save** like any other edit.
- Saving a large selection can take a moment while Gdrox checks the affected folders; the header shows progress and a green confirmation when it is done.

**Excluding a folder** removes its local copy (the files stay on Google Drive):
- If the folder contains local edits that haven't uploaded yet, or lock files of documents that are still open, Gdrox refuses the Save and lists every blocking folder at once, so no work is ever lost.
- Temporary and backup files (`*~`, `.swp`, `.tmp`, …) and symlinks, which Gdrox never uploads, don't block the Save: they are moved to the **Holding (30d)** area instead, where you can restore them.

**Files at the top of My Drive:** the first row of the tree stands for the files that sit directly in My Drive, outside any folder. Uncheck it to stop syncing them while your folders keep syncing; it is saved and checked for unsynced edits like a folder, and the files stay on Google Drive. Files you create at the top of your sync folder still upload and keep syncing.

**Adding files to an excluded folder:** create (or move in) a local folder with the same name in the same place and put your files in it. Gdrox uploads them into the existing Drive folder and keeps the rest of that folder excluded, so nothing else downloads. The folder then shows as partially synced. If a file has the same name as one already in that Drive folder, both are kept on Drive and the Journal says so. A large batch (over 100 items or 5 GiB) waits in the **Safety Gate** for you to click **Allow Uploads**.

**Including a folder** is refused if its download wouldn't fit on your Mac: Gdrox keeps 1 GiB spare and reports how much space the folders need versus how much is free.

> **Shared Drives:** Google Shared Drives appear in a separate collapsible **Shared Drives** section at the top of the Folders tab (when available for your account) and default to excluded until you explicitly enable them.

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
- Click **Review Full List** to inspect the affected file paths.
- Click **Restore / Keep Files** to cancel the deletion and keep/restore your files (for upload holds, **Keep Paused**).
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

Held items you leave alone expire automatically after 30 days.

### Conflicts (`Conflicts` Tab)
When the same file is modified on both your Mac and Google Drive simultaneously (or edited locally while deleted remotely), Gdrox never overwrites either version. Both copies are preserved (with your local edit saved as `name (conflicted copy, device, date).ext`), and you can resolve them from the **Conflicts** tab using **Keep Both**, **Keep Remote**, **Keep Local**, or **Delete Again**.

---

## 8. Duplicate Names (`Duplicate Names` Tab)

Google Drive allows multiple files with identical names (or names differing only by uppercase/lowercase) inside the same folder, while macOS APFS does not.

![Duplicate Names tab](images/duplicates.png)

- Gdrox keeps every file safely by adding a stable short ID suffix locally (for example, `Gratin Dauphinois (588c).gdoc`) without silently renaming your files on Google Drive.
- Open the **Duplicate Names** tab, click **Rename…** on any item, enter a new name, and click **Rename on Mac & Drive** to give it a clean, unique name in both places.

---

## 9. Google Workspace Files

Google Docs, Sheets, Slides, Drawings, Forms, and Shortcuts appear on your Mac as lightweight stub files (`.gdoc`, `.gsheet`, `.gslides`, `.gdraw`, `.gform`, `.gshortcut`).

- **Double-click** any stub file to open it directly in your browser with the correct Google account selected.
- Deleting a stub locally is guarded by the Safety Gate so you don't accidentally trash a cloud document.
- To save an offline snapshot (PDF, DOCX, XLSX, or PPTX), use **Save Offline Copy** from Finder integration or the `gdrox export` CLI command.

---

## 10. Activity Journal (`Journal (45d)` Tab)

Every sync operation—downloads, uploads, folder selection updates, conflicts, Safety Gate holds, and restores—is recorded for **45 days** with timestamps displayed in your configured timezone (auto-detected on initial setup and adjustable anytime in **Settings**).

![Activity Journal tab](images/journal.png)

Use the **Window** dropdown (`24h`, `7 days`, `45 days`), **Action** filter, and path/detail search box, then click **Filter** to audit exactly what happened to any file. Entries with an explanation show it under the path.

**A file I deleted came back:** in Read-Only mode, Gdrox never changes Google Drive, so a synced file you delete on your Mac is downloaded again. The Journal lists it as **Restored after local delete** (`restore_deleted`) and says why. To move deletions to Drive Trash, enable Write Mode in **Settings**.

---

## 11. Settings, Bandwidth & Updates (`Settings` Tab)

![Settings tab](images/settings.png)

- **Account:** shows the account and its sync folder. **Change Folder…** moves syncing to another folder: sync pauses and you generate and approve a new dry-run report (files stay in the old folder). **Remove Account…** stops syncing it and deletes its settings, history and sign-in; files in the sync folder and on Google Drive are kept.
- **Network & Power Status:** Displays live macOS network connectivity (`Online`, `Metered`, `Offline`) and power source (`AC Power` vs `Battery`). On battery power, Gdrox automatically slows background polling to save energy.
- **Pause on metered / Low Data Mode networks:** Automatically pauses sync on personal hotspots or Low Data Mode connections and resumes when back on an unmetered network.
- **Download / Upload Speed Limits:** Turn on **Limit download speed** or **Limit upload speed** and enter a cap in `KiB/s`. Unchecked means unlimited.
- **Display Timezone:** Auto-detected from your Mac's current timezone during initial setup and configurable to any IANA timezone (or reset with **Use System**). Click **Apply Settings** to apply bandwidth, metered-pause, and timezone changes immediately to the running agent without restarting.
- **macOS Login Item:** Toggle automatic startup of the Gdrox supervisor at macOS login.
- **Signed Software Updates:** Click **Check for Updates** to verify signed release manifests over HTTPS.

---

## 12. Troubleshooting

- **App says "Refreshing initial status…" on startup:** Gdrox runs an initial Drive/local comparison as soon as it launches. Large folders may take a moment to finish scanning before transfers start; live progress appears in the header pill and **Status & Queue** tab.
- **Excluding a folder is blocked:** Gdrox found local edits that haven't uploaded yet, or lock files of documents that are still open. The message lists every blocking folder. Close those documents, wait for uploads to finish (check **Status & Queue** / **Folders**), then save the exclusion again.
- **"Not enough free space" when including a folder:** The selected folders need more space than your Mac has free (Gdrox keeps 1 GiB spare). Free up space or select fewer folders.
- **Disk full / paused:** If the Mac's disk fills up, Gdrox pauses syncing and shows it in the menu bar's needs-you list. Free up space, then click **Resume**.
- **Sync folder missing / paused:** If the sync folder is moved, deleted, or on an unmounted volume, Gdrox pauses instead of treating its files as deleted. Restore or remount the folder, then click **Resume**.
- **Large new folders take a while to appear on Drive:** Gdrox scans new local folders before uploading. Scans run in parallel and skip hashing new files that can't match anything already on Drive, but very large trees still take some time.
- **Sign-in expired / paused (`invalid_grant`):** Gdrox automatically pauses syncing with zero deletions if Google revokes your token. Re-authenticate the profile via **Add Account** (using the same Profile ID) or `gdrox auth login --profile <name>`, then click **Resume**.
- **Multiple profiles overlap error:** Two profiles cannot share or nest inside the same local sync folder. Choose a separate top-level folder per Google account.

---

## 13. Where Gdrox Stores Data

Everything stays on your computer. On macOS:

| Data | Location |
|---|---|
| Google sign-in credentials | macOS Keychain, one entry per profile |
| Profile settings and sync database | `~/Library/Application Support/Gdrox/profiles/<profile>/` |
| Agent logs | `~/Library/Logs/Gdrox/` |
| 30-day Holding area | `.gdrox-internal` inside each sync folder |

To uninstall completely: remove each account (**Settings → Remove Account…**), quit Gdrox, delete the app, then delete `~/Library/Application Support/Gdrox/` and `~/Library/Logs/Gdrox/`. Revoke access in your Google account at [myaccount.google.com/permissions](https://myaccount.google.com/permissions).
