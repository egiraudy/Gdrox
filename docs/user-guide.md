# Gdrox User Guide

Gdrox is a macOS Google Drive sync client built around **Dropbox-style selective sync** (down to any nested subfolder) and **strict data-safety guarantees**—never permanently deleting files from Google Drive and protecting against accidental mass deletions.

> [!CAUTION]
> **Early-stage software:** Start with a dedicated test folder and Read-Only mode, keep independent backups, and verify behavior thoroughly before enabling Write Mode on critical files.

---

## 1. Launching Gdrox

Open `Gdrox.app` from `/Applications` (or `dist/Gdrox.app` if built from source).

- Launching `Gdrox.app` automatically starts the bundled background sync agent (`gdrox-agent`) for all configured profiles and opens the **Gdrox Dashboard** alongside the **Menu Bar** icon.
- On startup, Gdrox immediately compares your local folders with Google Drive and displays live refresh progress in both the Menu Bar popover and Dashboard header.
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
2. Click **Generate Dry-Run Report & Start Agent**.
3. **No local or remote writes happen yet.** Review the dry-run summary on the **Status & Queue** tab and approve Read-Only mirroring (or opt in to Write Mode when ready).

---

## 3. Menu Bar Popover

Click the Gdrox icon in the macOS menu bar at any time for a compact view of your active profile:

![Gdrox Menu Bar Popover](images/menu-bar.png)

- **Profile switcher** (top-right) lets you jump between multiple accounts.
- **Live activity line** displays the current sync mode (`ReadOnly` or `ReadWrite`), active sync phase (`Refreshing status…`, `Comparing local files with Google Drive…`, `Syncing changes…`, or `Up to date`), and download/upload queue totals.
- **Safety Gate banner** appears in orange whenever a deletion hold requires your review.
- **Quick actions:** **Pause** / **Resume**, **Sync Now**, **Dashboard…**, **Refresh**, and **Quit Gdrox**.

---

## 4. Status & Queue

The **Status & Queue** tab provides a complete overview of the selected profile:

![Status and Queue tab](images/status-queue.png)

- **Sync Mode:** New profiles start in `DryRunPendingReview`, then move to `ReadOnly` (Google Drive → Mac only) upon approval. Click **Switch to ReadWrite** (or **Switch to Read-Only** to switch back) to enable or disable uploading local changes to Drive.
- **Live Queue Counters:** Shows active transfers, queued downloads/uploads (item count and bytes), open conflicts, 30-day held items, and pending Safety Gate holds.
- **Controls:**
  - **Pause Sync / Resume Sync:** Immediately pauses transfers without discarding partial downloads or resumable upload sessions.
  - **Sync Now:** Triggers an immediate Drive check and comparison cycle.
  - **Dry-Run Diff Report:** Computes a fresh read-only preview of pending changes without writing anything.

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
- If you exclude a folder that has local unsynced edits, Gdrox refuses to remove it and reports the dirty file paths so no work is ever lost.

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

For any **pending** hold:
- Click **Review Full List** to inspect the affected file paths.
- Click **Restore / Keep Files** to cancel the deletion and keep/restore your files.
- Click **Move to Drive Trash** (or **Approve Local Hold** for remote deletions) only if the deletion was intentional.

---

## 7. 30-Day Holding Area & Conflicts

### Holding (`Holding (30d)` Tab)
When files are removed locally due to a remote deletion, Gdrox moves them into an internal **30-day Holding area** rather than permanently unlinking them immediately. From the **Holding (30d)** tab you can:
- **Restore** any held file back to its original location in one click.
- **Delete Permanently** after explicit confirmation (otherwise held items expire automatically after 30 days).

### Conflicts (`Conflicts` Tab)
When the same file is modified on both your Mac and Google Drive simultaneously (or edited locally while deleted remotely), Gdrox never overwrites either version. Both copies are preserved (with your local edit saved as `name (conflicted copy, device, date).ext`), and you can resolve them from the **Conflicts** tab using **Keep Both**, **Keep Remote**, **Keep Local**, or **Delete Again**.

---

## 8. Duplicate Names (`Duplicates` Tab)

Google Drive allows multiple files with identical names (or names differing only by uppercase/lowercase) inside the same folder, while macOS APFS does not.

![Duplicates tab](images/duplicates.png)

- Gdrox keeps every file safely by adding a stable short ID suffix locally (for example, `Gratin Dauphinois (588c).gdoc`) without silently renaming your files on Google Drive.
- Open the **Duplicates** tab and click **Rename…** on any item to give it a clean, unique name on both your Mac and Google Drive.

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

Use the **Window** dropdown (`24h`, `7 days`, `45 days`), **Action** filter, and path/detail search box, then click **Filter** to audit exactly what happened to any file.

---

## 11. Settings, Bandwidth & Updates (`Settings` Tab)

![Settings tab](images/settings.png)

- **Network & Power Status:** Displays live macOS network connectivity (`Online`, `Metered`, `Offline`) and power source (`AC Power` vs `Battery`). On battery power, Gdrox automatically slows background polling to save energy.
- **Pause on metered / Low Data Mode networks:** Automatically pauses sync on personal hotspots or Low Data Mode connections and resumes when back on an unmetered network.
- **Download / Upload Speed Limits:** Cap bandwidth in `KiB/s`.
- **Display Timezone:** Auto-detected from your Mac's current timezone during initial setup and configurable to any IANA timezone (or reset with **Use System**). Click **Apply Settings** to apply bandwidth, metered-pause, and timezone changes immediately to the running agent without restarting.
- **macOS Login Item:** Toggle automatic startup of the Gdrox supervisor at macOS login.
- **Signed Software Updates:** Click **Check for Updates** to verify signed release manifests over HTTPS.

---

## 12. Troubleshooting

- **App says "Refreshing initial status…" on startup:** Gdrox runs an initial Drive/local comparison as soon as it launches. Large folders may take a moment to finish scanning before transfers start; live progress appears in the header pill and **Status & Queue** tab.
- **Excluding a folder is blocked:** Gdrox detected local files that haven't finished syncing or have unsaved edits. Wait for uploads to finish (check **Status & Queue** / **Folders**), then save the exclusion again.
- **Sign-in expired / paused (`invalid_grant`):** Gdrox automatically pauses syncing with zero deletions if Google revokes your token. Re-authenticate the profile via **Add Account** (using the same Profile ID) or `gdrox auth login --profile <name>`, then click **Resume**.
- **Multiple profiles overlap error:** Two profiles cannot share or nest inside the same local sync folder. Choose a separate top-level folder per Google account.
