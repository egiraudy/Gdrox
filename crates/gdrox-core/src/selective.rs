// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Selective sync operations: cached folder size calculation, crash-safe folder unchecking,
//! detaching ("keep local copies, stop syncing"), and union-merge re-check previews.
//!
//! By design, this module NEVER takes a [`crate::RemoteProvider`]: selective sync operations
//! are structurally incapable of emitting remote deletes.

use std::collections::{HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use thiserror::Error;

use crate::db::{DbError, HeldItemRow, LocalNodeRow, SelectionMode, StateDb};
use crate::executor::HOLDING_RETENTION_DAYS;
use crate::naming::{IgnoreKind, classify_ignore};
use crate::planner::{PlanContext, SyncPlan, TreeState, plan};
use crate::safety::SafetyGate;
use crate::stubs::is_drive_folder;
use crate::traits::{FsError, LocalFs, parent_dir_item};
use crate::types::{
    AccountId, Depth, DurableItem, EntryKind, FileId, ItemTag, LocalizedMessage, OpId, ProfileId,
    RelPath, RemoteItem,
};

// Journal detail codes written here (#366). The English `detail` stays what the CLI prints; the
// macOS app renders the code in the active language. The two `JOURNAL_HELD_UNCHECKED_*` codes
// are also saved as the Holding item's `reason_message`. Folder and file names travel as args
// and are never translated. Keep this list, the `gdrox-ipc` registry and the Swift renderer in
// step (a parity test checks all three).
pub const JOURNAL_SELECTIVE_EXCLUDED_ABSENT: &str = "journal_selective_excluded_absent";
pub const JOURNAL_SELECTIVE_BLOCKED_DIRTY: &str = "journal_selective_blocked_dirty";
pub const JOURNAL_SELECTIVE_REMOVED_CLEAN: &str = "journal_selective_removed_clean";
pub const JOURNAL_SELECTIVE_DETACHED_KEPT_LOCAL: &str = "journal_selective_detached_kept_local";
pub const JOURNAL_SELECTIVE_DETACHED_NO_LOCAL: &str = "journal_selective_detached_no_local";
pub const JOURNAL_SELECTIVE_SAVED: &str = "journal_selective_saved";
pub const JOURNAL_HELD_UNCHECKED_TEMP: &str = "journal_held_unchecked_temp";
pub const JOURNAL_HELD_UNCHECKED_CHANGED: &str = "journal_held_unchecked_changed";

/// Every persisted message code written by `selective.rs` (#366).
pub const SELECTIVE_PERSISTED_MESSAGE_CODES: &[&str] = &[
    JOURNAL_SELECTIVE_EXCLUDED_ABSENT,
    JOURNAL_SELECTIVE_BLOCKED_DIRTY,
    JOURNAL_SELECTIVE_REMOVED_CLEAN,
    JOURNAL_SELECTIVE_DETACHED_KEPT_LOCAL,
    JOURNAL_SELECTIVE_DETACHED_NO_LOCAL,
    JOURNAL_SELECTIVE_SAVED,
    JOURNAL_HELD_UNCHECKED_TEMP,
    JOURNAL_HELD_UNCHECKED_CHANGED,
];

/// Journals that an uncheck was blocked by unsynced local items (best effort: a journal write
/// failure must not hide the blocked outcome).
fn record_blocked_dirty(
    account_id: &AccountId,
    folder_id: &FileId,
    folder_rel_path: &RelPath,
    dirty_paths: &[RelPath],
    now: Timestamp,
    db: &StateDb,
) {
    let preview: Vec<String> = dirty_paths.iter().take(5).map(|p| p.to_string()).collect();
    let detail = format!(
        "blocked by {} dirty/unsynced local item(s): {}",
        dirty_paths.len(),
        preview.join(", ")
    );
    let message = LocalizedMessage::new(JOURNAL_SELECTIVE_BLOCKED_DIRTY)
        .with_arg("count", dirty_paths.len())
        .with_arg("paths", preview.join(", "));
    let _ = db.record_activity_localized(
        account_id,
        now,
        "selective_exclude",
        Some(folder_id),
        Some(folder_rel_path),
        None,
        "blocked",
        Some(&detail),
        Some(&message),
    );
}

#[derive(Debug, Error)]
pub enum SelectiveError {
    #[error("simulated selective-sync crash at {0:?}")]
    InjectedCrash(SelectiveCrashPoint),
    #[error("folder '{}' not found", .0.0)]
    FolderNotFound(FileId),
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("filesystem error: {0}")]
    Fs(#[from] FsError),
    #[error(
        "not enough free space: these folders need about {} to download but only {} is free on this Mac (keeping {} spare)",
        fmt_gb(*.needed), fmt_gb(*.available), fmt_gb(FREE_SPACE_MARGIN)
    )]
    InsufficientSpace { needed: u64, available: u64 },
    #[error("'{}' is not excluded, so its local copy was kept", .0.0)]
    NotExcluded(FileId),
    #[error("{1} folders are named '{0}'; use the folder ID instead")]
    AmbiguousFolderName(String, usize),
    #[error("files at the top of My Drive can't be detached; exclude them instead")]
    CannotDetachRootFiles,
}

/// Selection-rule key for the files directly in My Drive (not in any folder). Stored with the
/// folder rules so the DB, IPC and Save flow are shared; it never names a real Drive item.
pub const ROOT_FILES_RULE_ID: &str = "gdrox:root-files";

/// Name of the row that stands for [`ROOT_FILES_RULE_ID`] in the folder tree.
pub const ROOT_FILES_ROW_NAME: &str = "Files at the top of My Drive";

pub fn root_files_rule_id() -> FileId {
    FileId(ROOT_FILES_RULE_ID.to_string())
}

/// Resolves the target of a one-folder command (`gdrox select`, the `SelectFolder` request): a
/// folder ID, a folder name, or the top-of-My-Drive files row. Files never match, and a name
/// shared by several folders is refused rather than guessed.
pub fn find_selectable_folder(
    remote: &[RemoteItem],
    target: &str,
) -> Result<(FileId, String), SelectiveError> {
    if target == ROOT_FILES_RULE_ID || target == ROOT_FILES_ROW_NAME {
        return Ok((root_files_rule_id(), ROOT_FILES_ROW_NAME.to_string()));
    }
    // Like the folder tree, trashed folders aren't selectable.
    let folders = || {
        remote
            .iter()
            .filter(|r| is_drive_folder(&r.mime_type) && !r.trashed)
    };
    if let Some(f) = folders().find(|r| r.id.0 == target) {
        return Ok((f.id.clone(), f.name.clone()));
    }
    let named: Vec<&RemoteItem> = folders().filter(|r| r.name == target).collect();
    match named.as_slice() {
        [f] => Ok((f.id.clone(), f.name.clone())),
        [] => Err(SelectiveError::FolderNotFound(FileId(target.to_string()))),
        many => Err(SelectiveError::AmbiguousFolderName(
            target.to_string(),
            many.len(),
        )),
    }
}

/// Effective rule for a file directly under the root: its own rule, else the root-files rule,
/// else the root's rule. Folders under the root never use the root-files rule.
pub fn root_file_mode(
    selection_rules: &HashMap<FileId, SelectionMode>,
    root_folder_id: &FileId,
) -> SelectionMode {
    selection_rules
        .get(&root_files_rule_id())
        .or_else(|| selection_rules.get(root_folder_id))
        .copied()
        .unwrap_or(SelectionMode::Include)
}

/// Space left free on the sync volume after a newly selected folder downloads.
pub const FREE_SPACE_MARGIN: u64 = 1 << 30;

fn fmt_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSelectionChangeMode {
    Include,
    Exclude,
    Inherit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSelectionChange {
    pub folder_id: FileId,
    pub mode: FolderSelectionChangeMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplySelectionBatchOutcome {
    Applied {
        changes_applied: usize,
        purged_items: u64,
        /// Never-uploaded temp/backup files moved to Holding instead of purged.
        held_items: u64,
    },
    /// Nothing was changed; every folder that blocks the batch is listed.
    BlockedDirty { blocked: Vec<BlockedFolder> },
}

impl ApplySelectionBatchOutcome {
    /// One-paragraph result for the app and the CLI.
    pub fn summary(&self) -> String {
        match self {
            Self::Applied {
                changes_applied,
                purged_items,
                held_items,
            } => {
                let mut msg = format!("Saved {changes_applied} folder selection change(s).");
                if *purged_items > 0 {
                    msg.push_str(&format!(" Purged {purged_items} clean local item(s)."));
                }
                if *held_items > 0 {
                    msg.push_str(&format!(
                        " Moved {held_items} never-uploaded temp/backup file(s) to Holding (30 days)."
                    ));
                }
                msg
            }
            Self::BlockedDirty { blocked } => {
                let group = |reason: BlockReason| {
                    let items: Vec<_> = blocked.iter().filter(|b| b.reason == reason).collect();
                    let folders = items
                        .iter()
                        .map(|b| b.describe())
                        .collect::<Vec<_>>()
                        .join("; ");
                    (items.len(), folders)
                };
                let mut parts = Vec::new();
                let (n, folders) = group(BlockReason::Dirty);
                if n > 0 {
                    parts.push(format!(
                        "{n} folder(s) hold local items that are not on Google Drive \
                         (unsynced edits or open documents), so unchecking them would lose them. \
                         {folders}. Wait for them to upload, close the apps, or keep those folders selected."
                    ));
                }
                let (n, folders) = group(BlockReason::Moved);
                if n > 0 {
                    parts.push(format!(
                        "{n} folder(s) were moved on this Mac and the move has not synced yet, so \
                         unchecking them would lose them. {folders}. Wait for the move to sync, \
                         or keep those folders selected."
                    ));
                }
                let (n, folders) = group(BlockReason::Unreadable);
                if n > 0 {
                    parts.push(format!(
                        "{n} folder(s) could not be checked because the whole sync folder could not \
                         be read. {folders}. Try again in a moment."
                    ));
                }
                format!("Nothing was saved: {}", parts.join(" "))
            }
        }
    }
}

/// Why an uncheck was refused, so the app can say the right thing (#341).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    /// Unsynced edits, open documents or user-ignored files; `dirty_paths` lists them.
    Dirty,
    /// The folder, or an item in it, was moved on this Mac and the move hasn't synced;
    /// `dirty_paths` lists where it is now.
    Moved,
    /// The local scan couldn't read the whole sync folder, so the folder couldn't be checked;
    /// `dirty_paths` lists where the folder was expected.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedFolder {
    pub folder_name: String,
    pub reason: BlockReason,
    pub dirty_paths: Vec<RelPath>,
}

impl BlockedFolder {
    /// `'name': what blocks it`, worded for the block's reason.
    pub fn describe(&self) -> String {
        let sample = self
            .dirty_paths
            .iter()
            .take(3)
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let more = self.dirty_paths.len().saturating_sub(3);
        let more = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        match self.reason {
            BlockReason::Dirty => format!("'{}': {sample}{more}", self.folder_name),
            BlockReason::Moved => format!("'{}': moved to {sample}{more}", self.folder_name),
            BlockReason::Unreadable => format!(
                "'{}': could not read the whole sync folder (expected at {sample}{more})",
                self.folder_name
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectiveCrashPoint {
    AfterExcludeCommitted,
    AfterFolderHeldBeforePurge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSizeSummary {
    pub folder_id: FileId,
    pub name: String,
    pub total_files: u64,
    pub total_bytes: u64,
    pub effective_rule: SelectionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderTreeNode {
    pub folder_id: FileId,
    pub name: String,
    pub total_files: u64,
    pub total_bytes: u64,
    pub effective_rule: SelectionMode,
    pub has_explicit_rule: bool,
    pub children: Vec<FolderTreeNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UncheckOutcome {
    /// Folder excluded in DB, moved to holding, re-verified clean, and purged via `PurgePermit`.
    ExcludedAndPurged { purged_items: u64 },
    /// Folder excluded in DB only (folder did not exist on local disk).
    ExcludedAlreadyAbsent,
    /// Uncheck refused because dirty, unsynced, or user-ignored files exist locally;
    /// local data untouched and paths reported to the user.
    BlockedDirty { dirty_paths: Vec<RelPath> },
    /// Uncheck refused because the folder, or an item in it, was moved on this Mac and the
    /// move hasn't synced; `moved_to` is where it is now. Local data untouched.
    BlockedMoved { moved_to: RelPath },
    /// Uncheck refused because the local scan couldn't read the whole sync folder, so the
    /// folder couldn't be checked; `path` is where it was expected. Local data untouched.
    BlockedUnreadable { path: RelPath },
    /// Folder excluded, but something in it changed between the safety check and the move to
    /// Holding, so the whole folder stays in Holding (restorable) instead of being purged.
    ExcludedAndKeptInHolding { changed_paths: Vec<RelPath> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachOutcome {
    pub folder_id: FileId,
    pub rel_path: RelPath,
    pub local_copy_present: bool,
    pub tag_value: Option<String>,
    pub detached_synced_entries: u64,
}

/// Resolves a Drive folder's local [`RelPath`] by walking its `parent_id` chain up to
/// `root_folder_id` (preferring `synced_node.agreed_local_name` when present).
pub fn resolve_folder_rel_path(
    remote_items: &[RemoteItem],
    synced_rows: &[crate::db::SyncedNodeRow],
    root_folder_id: &FileId,
    folder_id: &FileId,
) -> Option<RelPath> {
    FolderPathResolver::new(remote_items, synced_rows).resolve(root_folder_id, folder_id)
}

/// Lookup maps for [`resolve_folder_rel_path`], built once so resolving many folders stays
/// linear: rebuilding them per folder made a Save take minutes on large Drives (#49).
struct FolderPathResolver<'a> {
    by_id: HashMap<&'a FileId, &'a RemoteItem>,
    synced_name: HashMap<&'a FileId, &'a str>,
}

/// Resolves the current on-disk entry of a synced item by its `local_file_id` so local renames
/// or moves that have not synced yet are still found (#256). Stats the agreed path first and
/// falls back to a single cached root scan only when the item is missing or another entry now
/// sits at that path.
struct LocalLookup<'a> {
    fs: &'a dyn LocalFs,
    root_scan: Option<RootScan>,
}

struct RootScan {
    by_local_id: HashMap<crate::types::LocalFileId, crate::types::Entry>,
    complete: bool,
}

enum FoundLocal {
    Present(crate::types::Entry),
    Absent,
    IncompleteScan,
}

impl<'a> LocalLookup<'a> {
    fn new(fs: &'a dyn LocalFs) -> Self {
        Self {
            fs,
            root_scan: None,
        }
    }

    fn find_synced(
        &mut self,
        agreed_path: Option<&RelPath>,
        local_id: &crate::types::LocalFileId,
    ) -> Result<FoundLocal, FsError> {
        if let Some(path) = agreed_path
            && let Some(entry) = self.fs.stat(path)?
            && entry.fingerprint.local_file_id == *local_id
        {
            return Ok(FoundLocal::Present(entry));
        }
        let scan = match &self.root_scan {
            Some(s) => s,
            None => {
                let scanned = self.fs.scan(&RelPath::root(), Depth::Infinite)?;
                let by_local_id = scanned
                    .entries
                    .into_iter()
                    .map(|e| (e.fingerprint.local_file_id.clone(), e))
                    .collect();
                self.root_scan.insert(RootScan {
                    by_local_id,
                    complete: scanned.complete,
                })
            }
        };
        if let Some(entry) = scan.by_local_id.get(local_id) {
            Ok(FoundLocal::Present(entry.clone()))
        } else if scan.complete {
            Ok(FoundLocal::Absent)
        } else {
            Ok(FoundLocal::IncompleteScan)
        }
    }
}

/// True when a synced item was found under a different parent than the one Drive knows: a local
/// move, not a rename. Unchecking must not purge it from its new place, which may be a kept
/// (Included or Detached) folder, so the caller blocks until the move syncs.
fn moved_to_other_parent(agreed: &RelPath, found: &RelPath) -> bool {
    let parent = |p: &RelPath| p.segments()[..p.segments().len().saturating_sub(1)].to_vec();
    parent(agreed) != parent(found)
}

/// True when `path` is `dir` or lies under it.
fn is_within(path: &RelPath, dir: &RelPath) -> bool {
    path.segments().starts_with(dir.segments())
}

/// Every Drive item under `folder_id`, the folder itself included.
fn remote_subtree_ids(remote: &[RemoteItem], folder_id: &FileId) -> HashSet<FileId> {
    let mut children_by_parent: HashMap<&FileId, Vec<&FileId>> = HashMap::new();
    for r in remote {
        if let Some(p) = &r.parent_id {
            children_by_parent.entry(p).or_default().push(&r.id);
        }
    }
    let mut ids = HashSet::from([folder_id.clone()]);
    let mut stack = vec![folder_id];
    while let Some(cur) = stack.pop() {
        for k in children_by_parent.get(cur).into_iter().flatten() {
            if ids.insert((*k).clone()) {
                stack.push(k);
            }
        }
    }
    ids
}

/// Returns the first remote ancestor of `start` that belongs to `targets`, if any.
fn find_ancestor_in<'a>(
    remote_by_id: &'a HashMap<&'a FileId, &'a RemoteItem>,
    start: &FileId,
    targets: &HashSet<&FileId>,
) -> Option<&'a FileId> {
    let mut visited = HashSet::new();
    let mut cur = remote_by_id.get(start).and_then(|r| r.parent_id.as_ref());
    while let Some(pid) = cur {
        if targets.contains(pid) {
            return Some(pid);
        }
        if !visited.insert(pid) {
            break;
        }
        cur = remote_by_id.get(pid).and_then(|r| r.parent_id.as_ref());
    }
    None
}

impl<'a> FolderPathResolver<'a> {
    fn new(remote_items: &'a [RemoteItem], synced_rows: &'a [crate::db::SyncedNodeRow]) -> Self {
        Self {
            by_id: remote_items.iter().map(|r| (&r.id, r)).collect(),
            synced_name: synced_rows
                .iter()
                .map(|s| (&s.file_id, s.agreed_local_name.as_str()))
                .collect(),
        }
    }

    fn resolve(&self, root_folder_id: &FileId, folder_id: &FileId) -> Option<RelPath> {
        let mut segments = Vec::new();
        let mut cur = folder_id;
        let mut guard = 0usize;
        while cur != root_folder_id {
            let item = self.by_id.get(cur)?;
            let local_seg = self
                .synced_name
                .get(cur)
                .copied()
                .unwrap_or(item.name.as_str())
                .to_string();
            segments.push(local_seg);
            let Some(parent) = item.parent_id.as_ref() else {
                break;
            };
            cur = parent;
            guard += 1;
            if guard > 256 {
                return None;
            }
        }
        segments.reverse();
        Some(RelPath::new(segments))
    }
}

/// Computes recursive file counts and byte sizes for each top-level folder directly under
/// `root_folder_id` using cached `remote_node` metadata (zero Drive API calls), delegating to
/// [`build_folder_tree`] so top-level and nested calculations stay identical.
pub fn compute_top_level_folder_sizes(
    remote_items: &[RemoteItem],
    root_folder_id: &FileId,
    selection_rules: &HashMap<FileId, SelectionMode>,
) -> Vec<FolderSizeSummary> {
    build_folder_tree(remote_items, root_folder_id, selection_rules)
        .into_iter()
        .map(|node| FolderSizeSummary {
            folder_id: node.folder_id,
            name: node.name,
            total_files: node.total_files,
            total_bytes: node.total_bytes,
            effective_rule: node.effective_rule,
        })
        .collect()
}

/// Builds the full recursive folder tree under `root_folder_id` from cached `remote_node`
/// metadata, computing recursive file counts, byte sizes, and inherited vs. explicit
/// selective-sync rules at every subdirectory level.
pub fn build_folder_tree(
    remote_items: &[RemoteItem],
    root_folder_id: &FileId,
    selection_rules: &HashMap<FileId, SelectionMode>,
) -> Vec<FolderTreeNode> {
    let mut children_by_parent: HashMap<&FileId, Vec<&RemoteItem>> = HashMap::new();
    for item in remote_items {
        if item.trashed {
            continue;
        }
        if let Some(p) = &item.parent_id {
            children_by_parent.entry(p).or_default().push(item);
        }
    }

    let root_default = selection_rules
        .get(root_folder_id)
        .copied()
        .unwrap_or(SelectionMode::Include);

    let mut visited: HashSet<FileId> = HashSet::new();
    visited.insert(root_folder_id.clone());

    let mut nodes = build_subtree(
        root_folder_id,
        root_default,
        &children_by_parent,
        selection_rules,
        &mut visited,
    )
    .0;

    // Files directly under the root get their own row, first, so they can be unchecked alone.
    let root_files: Vec<&RemoteItem> = children_by_parent
        .get(root_folder_id)
        .map(|kids| {
            kids.iter()
                .filter(|i| !is_drive_folder(&i.mime_type))
                .copied()
                .collect()
        })
        .unwrap_or_default();
    let rule_id = root_files_rule_id();
    let explicit = selection_rules.contains_key(&rule_id);
    if !root_files.is_empty() || explicit {
        nodes.insert(
            0,
            FolderTreeNode {
                folder_id: rule_id,
                name: ROOT_FILES_ROW_NAME.to_string(),
                total_files: root_files.len() as u64,
                total_bytes: root_files
                    .iter()
                    .fold(0u64, |acc, i| acc.saturating_add(i.size.unwrap_or(0))),
                effective_rule: root_file_mode(selection_rules, root_folder_id),
                has_explicit_rule: explicit,
                children: Vec::new(),
            },
        );
    }
    nodes
}

fn build_subtree(
    parent_id: &FileId,
    parent_mode: SelectionMode,
    children_by_parent: &HashMap<&FileId, Vec<&RemoteItem>>,
    selection_rules: &HashMap<FileId, SelectionMode>,
    visited: &mut HashSet<FileId>,
) -> (Vec<FolderTreeNode>, u64, u64) {
    let Some(kids) = children_by_parent.get(parent_id) else {
        return (Vec::new(), 0, 0);
    };

    let mut folder_nodes = Vec::new();
    let mut direct_files = 0u64;
    let mut direct_bytes = 0u64;

    for item in kids {
        if is_drive_folder(&item.mime_type) {
            if !visited.insert(item.id.clone()) {
                continue; // Cycle guard
            }
            let explicit = selection_rules.get(&item.id).copied();
            let effective_rule = explicit.unwrap_or(parent_mode);
            let (child_folders, sub_files, sub_bytes) = build_subtree(
                &item.id,
                effective_rule,
                children_by_parent,
                selection_rules,
                visited,
            );
            folder_nodes.push(FolderTreeNode {
                folder_id: item.id.clone(),
                name: item.name.clone(),
                total_files: sub_files,
                total_bytes: sub_bytes,
                effective_rule,
                has_explicit_rule: explicit.is_some(),
                children: child_folders,
            });
            direct_files += sub_files;
            direct_bytes = direct_bytes.saturating_add(sub_bytes);
        } else {
            direct_files += 1;
            direct_bytes = direct_bytes.saturating_add(item.size.unwrap_or(0));
        }
    }

    folder_nodes.sort_by_key(|n| n.name.to_lowercase());
    (folder_nodes, direct_files, direct_bytes)
}

/// Safely unchecks a synced folder (removing its local copy without ever touching Drive):
/// 1. Scans all descendants; refuses if any dirty, unsynced, or non-disposable ignored file exists
///    (disposable OS junk such as `.DS_Store`, `._*`, `Icon\r` does NOT block unchecking).
/// 2. Commits `SelectionMode::Exclude` to SQLite FIRST so a crash can never emit a remote delete.
/// 3. Moves the folder to the same-volume holding area via `LocalFs::hold`.
/// 4. Removes subtree rows from `synced_node`, mints a [`crate::PurgePermit`] via [`SafetyGate`],
///    and purges the held copy.
#[allow(clippy::too_many_arguments)]
pub fn uncheck_folder(
    account_id: &AccountId,
    folder_id: &FileId,
    folder_rel_path: &RelPath,
    now: Timestamp,
    db: &StateDb,
    fs: &dyn LocalFs,
    crash_at: Option<SelectiveCrashPoint>,
) -> Result<UncheckOutcome, SelectiveError> {
    let synced_rows = db.list_synced_nodes(account_id)?;
    let synced_by_local: HashMap<_, _> = synced_rows
        .iter()
        .map(|s| (s.local_file_id.clone(), s))
        .collect();

    let mut local_lookup = LocalLookup::new(fs);
    let folder_entry = if let Some(s) = synced_rows.iter().find(|s| s.file_id == *folder_id) {
        match local_lookup.find_synced(Some(folder_rel_path), &s.local_file_id)? {
            FoundLocal::Present(entry)
                if moved_to_other_parent(folder_rel_path, &entry.rel_path) =>
            {
                return Ok(UncheckOutcome::BlockedMoved {
                    moved_to: entry.rel_path,
                });
            }
            FoundLocal::Present(entry) => Some(entry),
            FoundLocal::Absent => None,
            FoundLocal::IncompleteScan => {
                return Ok(UncheckOutcome::BlockedUnreadable {
                    path: folder_rel_path.clone(),
                });
            }
        }
    } else {
        fs.stat(folder_rel_path)?
    };
    let Some(folder_entry) = folder_entry else {
        if let Some(moved) = find_moved_out(
            &db.list_remote_nodes(account_id)?,
            folder_id,
            folder_rel_path,
            &[],
            &synced_rows,
            &mut local_lookup,
        )? {
            return Ok(blocked_by_find_moved_out(moved));
        }
        db.set_selection_rule(account_id, folder_id, SelectionMode::Exclude, None)?;
        remove_subtree_synced_rows(account_id, folder_id, db, fs)?;
        db.record_activity_localized(
            account_id,
            now,
            "selective_exclude",
            Some(folder_id),
            Some(folder_rel_path),
            None,
            "ok",
            Some("excluded (already absent locally)"),
            Some(&LocalizedMessage::new(JOURNAL_SELECTIVE_EXCLUDED_ABSENT)),
        )?;
        return Ok(UncheckOutcome::ExcludedAlreadyAbsent);
    };
    let folder_rel_path = &folder_entry.rel_path;

    // 1. Verify every local descendant is clean & synced (ignoring disposable OS metadata).
    let scan = fs.scan(folder_rel_path, Depth::Infinite)?;
    if !scan.complete {
        return Ok(UncheckOutcome::BlockedUnreadable {
            path: folder_rel_path.clone(),
        });
    }

    let mut dirty_paths = Vec::new();
    let mut synced_descendant_ids = Vec::new();

    if let Some(s) = synced_by_local.get(&folder_entry.fingerprint.local_file_id) {
        synced_descendant_ids.push(s.file_id.clone());
    }

    let mut temp_paths = Vec::new();
    for entry in &scan.entries {
        check_entry_clean(
            entry,
            &synced_by_local,
            &mut dirty_paths,
            &mut temp_paths,
            &mut synced_descendant_ids,
        );
    }
    // Single-folder uncheck stays strict: temp/backup files block it too.
    dirty_paths.extend(temp_paths);

    if !dirty_paths.is_empty() {
        record_blocked_dirty(
            account_id,
            folder_id,
            folder_rel_path,
            &dirty_paths,
            now,
            db,
        );
        return Ok(UncheckOutcome::BlockedDirty { dirty_paths });
    }
    if let Some(moved) = find_moved_out(
        &db.list_remote_nodes(account_id)?,
        folder_id,
        folder_rel_path,
        &synced_descendant_ids,
        &synced_rows,
        &mut local_lookup,
    )? {
        return Ok(blocked_by_find_moved_out(moved));
    }

    // 2. Commit Exclusion to SQLite FIRST (invariant: crash afterwards can never emit remote delete).
    db.set_selection_rule(account_id, folder_id, SelectionMode::Exclude, None)?;
    if crash_at == Some(SelectiveCrashPoint::AfterExcludeCommitted) {
        return Err(SelectiveError::InjectedCrash(
            SelectiveCrashPoint::AfterExcludeCommitted,
        ));
    }

    // 3. Get the purge permit while nothing has moved yet, then move the folder atomically to
    //    the holding area.
    let permit = SafetyGate::mint_for_verified_uncheck(db, account_id, folder_id, None, true)?
        .ok_or_else(|| SelectiveError::NotExcluded(folder_id.clone()))?;
    let op_id = OpId(db.next_op_id()? as u64);
    let held = fs.hold(folder_rel_path, op_id)?;
    if crash_at == Some(SelectiveCrashPoint::AfterFolderHeldBeforePurge) {
        return Err(SelectiveError::InjectedCrash(
            SelectiveCrashPoint::AfterFolderHeldBeforePurge,
        ));
    }
    fs.make_durable(&[parent_dir_item(folder_rel_path), DurableItem::HoldingDir])?;

    // 4. Remove subtree from `synced_node`, re-verify the held copy, then purge it via a
    //    SafetyGate `PurgePermit`.
    db.delete_synced_nodes_batch(account_id, &synced_descendant_ids)?;
    remove_subtree_synced_rows(account_id, folder_id, db, fs)?;

    let (changed, size) = changed_since_check(fs, &held, &synced_by_local)?;
    if !changed.is_empty() {
        keep_held_after_change(account_id, &held, folder_id, &changed, size, now, db)?;
        return Ok(UncheckOutcome::ExcludedAndKeptInHolding {
            changed_paths: changed,
        });
    }

    fs.purge(&held, permit)?;
    fs.make_durable(&[DurableItem::HoldingDir])?;

    let purged_items = scan.entries.len() as u64 + 1;
    db.append_audit_log(
        account_id,
        now,
        "selective_uncheck_purge",
        Some(folder_id),
        Some(folder_rel_path),
        &format!("clean uncheck purged {purged_items} local item(s); Drive untouched"),
    )?;
    db.record_activity_localized(
        account_id,
        now,
        "selective_exclude",
        Some(folder_id),
        Some(folder_rel_path),
        None,
        "ok",
        Some(&format!("removed {purged_items} clean local item(s)")),
        Some(
            &LocalizedMessage::new(JOURNAL_SELECTIVE_REMOVED_CLEAN).with_arg("count", purged_items),
        ),
    )?;

    Ok(UncheckOutcome::ExcludedAndPurged { purged_items })
}

/// Detaches a folder ("keep local copies, stop syncing"):
/// 1. Commits `SelectionMode::Detached` (with local file ID when present) to SQLite FIRST.
/// 2. If a local folder exists at `folder_rel_path`, writes `com.gdrox.detached` item tag
///    (`<profile>:<folder_id>:<local_id_hex>`) so a DB rebuild never uploads it and Finder
///    duplicates are caught. If no local copy exists on disk, succeeds with `local_copy_present = false`.
/// 3. Removes `synced_node` entries for the folder and its descendants while leaving EVERY file
///    on disk completely untouched.
#[allow(clippy::too_many_arguments)]
pub fn detach_folder(
    profile_id: &ProfileId,
    account_id: &AccountId,
    folder_id: &FileId,
    folder_rel_path: &RelPath,
    now: Timestamp,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<DetachOutcome, SelectiveError> {
    if folder_id.0 == ROOT_FILES_RULE_ID {
        return Err(SelectiveError::CannotDetachRootFiles);
    }
    let maybe_entry = if let Some(s) = db.get_synced_node(account_id, folder_id)? {
        match LocalLookup::new(fs).find_synced(Some(folder_rel_path), &s.local_file_id)? {
            FoundLocal::Present(entry) => Some(entry),
            FoundLocal::Absent => None,
            FoundLocal::IncompleteScan => {
                return Err(SelectiveError::Fs(FsError::Io(format!(
                    "incomplete scan while locating '{folder_rel_path}'"
                ))));
            }
        }
    } else {
        fs.stat(folder_rel_path)?
    };
    let folder_rel_path = maybe_entry
        .as_ref()
        .map(|e| e.rel_path.clone())
        .unwrap_or_else(|| folder_rel_path.clone());
    let (local_copy_present, local_id, tag_value) = if let Some(entry) = maybe_entry {
        let lid = entry.fingerprint.local_file_id;
        let mut local_hex = String::with_capacity(lid.0.len() * 2);
        for b in &lid.0 {
            use std::fmt::Write;
            let _ = write!(&mut local_hex, "{b:02x}");
        }
        let tag = format!("{}:{}:{}", profile_id.as_str(), folder_id.0, local_hex);
        (true, Some(lid), Some(tag))
    } else {
        (false, None, None)
    };

    // 1. Commit detached rule first.
    db.set_selection_rule(
        account_id,
        folder_id,
        SelectionMode::Detached,
        local_id.as_ref(),
    )?;

    // 2. Write item tag (`com.gdrox.detached`) if a local copy exists on disk.
    if let Some(ref tag) = tag_value {
        fs.set_tag(
            &folder_rel_path,
            &ItemTag {
                key: "detached".into(),
                value: tag.as_bytes().to_vec(),
            },
        )?;
    }

    // 3. Remove synced rows for the detached folder and its non-included descendants while
    //    preserving explicitly `Include`d child subtrees; local files stay intact.
    let remote = db.list_remote_nodes(account_id)?;
    let rules = db.list_selection_rules(account_id)?;
    let to_remove = detached_subtree_rows_to_drop(&remote, folder_id, &rules);
    let removed = drop_synced_rows(account_id, &to_remove, db, fs)?;

    let (detail, detail_code) = if local_copy_present {
        (
            "kept local copies, stopped syncing",
            JOURNAL_SELECTIVE_DETACHED_KEPT_LOCAL,
        )
    } else {
        (
            "stopped syncing (no local copy found on disk)",
            JOURNAL_SELECTIVE_DETACHED_NO_LOCAL,
        )
    };
    db.append_audit_log(
        account_id,
        now,
        "selective_detach",
        Some(folder_id),
        Some(&folder_rel_path),
        detail,
    )?;
    db.record_activity_localized(
        account_id,
        now,
        "selective_detach",
        Some(folder_id),
        Some(&folder_rel_path),
        None,
        "ok",
        Some(detail),
        Some(&LocalizedMessage::new(detail_code)),
    )?;

    Ok(DetachOutcome {
        folder_id: folder_id.clone(),
        rel_path: folder_rel_path,
        local_copy_present,
        tag_value,
        detached_synced_entries: removed,
    })
}

/// Generates a union-merge dry-run preview for re-checking an excluded or detached folder
/// (no deletes, identical files adopted, differences flagged as conflicts, local-only files
/// previewed as uploads).
pub fn recheck_folder_preview(
    ctx: &PlanContext,
    account_id: &AccountId,
    folder_id: &FileId,
    local_rows: Vec<LocalNodeRow>,
    db: &StateDb,
) -> Result<SyncPlan, DbError> {
    let mut rules = db.list_selection_rules(account_id)?;
    rules.insert(folder_id.clone(), SelectionMode::Include);
    let mut detached_local_ids = db.list_detached_local_ids(account_id)?;
    detached_local_ids.remove(folder_id);

    let state = TreeState {
        remote: db.list_remote_nodes(account_id)?,
        local: local_rows,
        synced: db.list_synced_nodes(account_id)?,
        selection_rules: rules,
        detached_local_ids,
        shared_drive_items: db.list_shared_drive_item_ids(account_id)?,
    };

    Ok(plan(ctx, &state))
}

/// For a single-folder uncheck: the first synced item under `folder_id` on Drive, other than
/// the folder and the `in_place` rows already found clean inside it, that is still on disk. The
/// scan of the folder found every such item inside it (a dirty one blocks before this), so one
/// found now was moved out before the move synced; dropping its row would upload it again as a
/// new file, so the caller blocks at the returned path until the move syncs (#339). An
/// incomplete scan blocks at `folder_path`.
fn blocked_by_find_moved_out((reason, path): (BlockReason, RelPath)) -> UncheckOutcome {
    match reason {
        BlockReason::Unreadable => UncheckOutcome::BlockedUnreadable { path },
        _ => UncheckOutcome::BlockedMoved { moved_to: path },
    }
}

fn find_moved_out(
    remote: &[RemoteItem],
    folder_id: &FileId,
    folder_path: &RelPath,
    in_place: &[FileId],
    synced_rows: &[crate::db::SyncedNodeRow],
    lookup: &mut LocalLookup<'_>,
) -> Result<Option<(BlockReason, RelPath)>, SelectiveError> {
    let subtree = remote_subtree_ids(remote, folder_id);
    let in_place: HashSet<&FileId> = in_place.iter().collect();
    for s in synced_rows.iter().filter(|s| {
        s.file_id != *folder_id && subtree.contains(&s.file_id) && !in_place.contains(&s.file_id)
    }) {
        match lookup.find_synced(None, &s.local_file_id)? {
            FoundLocal::Present(entry) => return Ok(Some((BlockReason::Moved, entry.rel_path))),
            FoundLocal::Absent => {}
            FoundLocal::IncompleteScan => {
                return Ok(Some((BlockReason::Unreadable, folder_path.clone())));
            }
        }
    }
    Ok(None)
}

fn remove_subtree_synced_rows(
    account_id: &AccountId,
    root_folder_id: &FileId,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, DbError> {
    let to_remove = remote_subtree_ids(&db.list_remote_nodes(account_id)?, root_folder_id);

    // Drop any incomplete staged/planned downloads targeting this excluded/detached subtree
    // so crash recovery never resurrects files into it.
    if let Ok(pending) = db.list_pending_journal_ops(account_id) {
        for op in pending {
            if matches!(op.state.as_str(), "planned" | "staging" | "verified")
                && op
                    .file_id
                    .as_ref()
                    .is_some_and(|fid| to_remove.contains(fid))
            {
                if let Some(sp) = op.staging_path {
                    let _ = fs.discard_staged(&crate::types::Staged {
                        op: OpId(op.op_id as u64),
                        path: std::path::PathBuf::from(sp),
                    });
                }
                let _ = db.remove_journal_op(op.op_id);
            }
        }
    }

    let synced = db.list_synced_nodes(account_id)?;
    let ids_to_delete: Vec<FileId> = synced
        .into_iter()
        .filter(|s| to_remove.contains(&s.file_id))
        .map(|s| s.file_id)
        .collect();
    let removed = db.delete_synced_nodes_batch(account_id, &ids_to_delete)? as u64;
    Ok(removed)
}

/// Bytes that `changes` would download: files under folders that become Included, minus files
/// already synced or already on disk at the same path with the same size (union merge adopts those).
pub fn selection_download_bytes(
    account_id: &AccountId,
    root_folder_id: &FileId,
    changes: &[FolderSelectionChange],
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, SelectiveError> {
    // Unchecking alone never downloads anything.
    if changes
        .iter()
        .all(|c| c.mode == FolderSelectionChangeMode::Exclude)
    {
        return Ok(0);
    }
    let remote = db.list_remote_nodes(account_id)?;
    let synced = db.list_synced_nodes(account_id)?;
    let rules = db.list_selection_rules(account_id)?;
    let mut new_rules = rules.clone();
    for ch in changes {
        match ch.mode {
            FolderSelectionChangeMode::Include => {
                new_rules.insert(ch.folder_id.clone(), SelectionMode::Include);
            }
            FolderSelectionChangeMode::Exclude => {
                new_rules.insert(ch.folder_id.clone(), SelectionMode::Exclude);
            }
            FolderSelectionChangeMode::Inherit => {
                new_rules.remove(&ch.folder_id);
            }
        }
    }
    let before = effective_modes(&remote, root_folder_id, &rules);
    let after = effective_modes(&remote, root_folder_id, &new_rules);
    let newly_included: HashSet<&FileId> = after
        .iter()
        .filter(|(fid, mode)| **mode == SelectionMode::Include && before.get(*fid) != Some(mode))
        .map(|(fid, _)| fid)
        .collect();
    if newly_included.is_empty() {
        return Ok(0);
    }
    let root_files_newly_included = newly_included.contains(&root_files_rule_id());
    let synced_ids: HashSet<&FileId> = synced.iter().map(|s| &s.file_id).collect();
    let paths = FolderPathResolver::new(&remote, &synced);
    let mut needed = 0u64;
    for r in &remote {
        let Some(parent) = r.parent_id.as_ref() else {
            continue;
        };
        let is_root_file = parent == root_folder_id && !new_rules.contains_key(&r.id);
        let in_scope =
            newly_included.contains(parent) || (root_files_newly_included && is_root_file);
        if r.trashed
            || r.mime_type.starts_with("application/vnd.google-apps.")
            || !in_scope
            || synced_ids.contains(&r.id)
        {
            continue;
        }
        let size = r.size.unwrap_or(0);
        let on_disk = paths.resolve(root_folder_id, parent).and_then(|dir| {
            let mut segs = dir.segments().to_vec();
            segs.push(r.name.clone());
            fs.stat(&RelPath::new(segs)).ok().flatten()
        });
        if on_disk.is_some_and(|e| e.kind == EntryKind::File && e.fingerprint.size == size) {
            continue;
        }
        needed += size;
    }
    Ok(needed)
}

/// Refuses a selection whose downloads would not fit with [`FREE_SPACE_MARGIN`] to spare.
pub fn check_selection_fits(
    account_id: &AccountId,
    root_folder_id: &FileId,
    changes: &[FolderSelectionChange],
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<(), SelectiveError> {
    let needed = selection_download_bytes(account_id, root_folder_id, changes, db, fs)?;
    if needed == 0 {
        return Ok(());
    }
    let available = fs.available_bytes()?;
    if needed.saturating_add(FREE_SPACE_MARGIN) > available {
        return Err(SelectiveError::InsufficientSpace { needed, available });
    }
    Ok(())
}

fn effective_modes(
    remote: &[RemoteItem],
    root_folder_id: &FileId,
    rules: &HashMap<FileId, SelectionMode>,
) -> HashMap<FileId, SelectionMode> {
    fn collect(nodes: &[FolderTreeNode], out: &mut HashMap<FileId, SelectionMode>) {
        for n in nodes {
            out.insert(n.folder_id.clone(), n.effective_rule);
            collect(&n.children, out);
        }
    }
    let mut out = HashMap::new();
    collect(&build_folder_tree(remote, root_folder_id, rules), &mut out);
    out
}

/// Atomically validates and applies a batch of folder selection edits (`Include`, `Exclude`, `Inherit`):
/// 1. Simulates the final effective rules across the entire tree so kept subtrees (`Include` or
///    `Detached` descendants under a newly excluded parent) are NEVER dirty-checked or purged.
/// 2. Pre-checks every folder/entry transitioning `Include -> Exclude` for dirty, unsynced, or
///    temp/symlink files BEFORE mutating any SQLite row or holding/purging any local file.
/// 3. Commits all SQLite selection rules first (crash-safety invariant), then holds and purges
///    only the verified-clean excluded items via `SafetyGate::mint_for_verified_uncheck`.
pub fn apply_folder_selection_batch(
    account_id: &AccountId,
    root_folder_id: &FileId,
    changes: &[FolderSelectionChange],
    now: Timestamp,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<ApplySelectionBatchOutcome, SelectiveError> {
    if changes.is_empty() {
        return Ok(ApplySelectionBatchOutcome::Applied {
            changes_applied: 0,
            purged_items: 0,
            held_items: 0,
        });
    }

    let remote = db.list_remote_nodes(account_id)?;
    let synced = db.list_synced_nodes(account_id)?;
    let rules = db.list_selection_rules(account_id)?;
    let detached_local_ids = db.list_detached_local_ids(account_id)?;
    let remote_by_id: HashMap<&FileId, &RemoteItem> = remote.iter().map(|r| (&r.id, r)).collect();

    for ch in changes {
        if ch.folder_id.0 != ROOT_FILES_RULE_ID && !remote_by_id.contains_key(&ch.folder_id) {
            return Err(SelectiveError::FolderNotFound(ch.folder_id.clone()));
        }
    }
    // Spec: "Checking: verify free disk space, then queue downloads" (#32), before any change.
    check_selection_fits(account_id, root_folder_id, changes, db, fs)?;

    fn collect_effective(nodes: &[FolderTreeNode], out: &mut HashMap<FileId, SelectionMode>) {
        for n in nodes {
            out.insert(n.folder_id.clone(), n.effective_rule);
            collect_effective(&n.children, out);
        }
    }

    let old_tree = build_folder_tree(&remote, root_folder_id, &rules);
    let mut prev_effective: HashMap<FileId, SelectionMode> = HashMap::new();
    collect_effective(&old_tree, &mut prev_effective);

    let mut simulated_rules = rules.clone();
    for ch in changes {
        match ch.mode {
            FolderSelectionChangeMode::Include => {
                simulated_rules.insert(ch.folder_id.clone(), SelectionMode::Include);
            }
            FolderSelectionChangeMode::Exclude => {
                simulated_rules.insert(ch.folder_id.clone(), SelectionMode::Exclude);
            }
            FolderSelectionChangeMode::Inherit => {
                simulated_rules.remove(&ch.folder_id);
            }
        }
    }
    let new_tree = build_folder_tree(&remote, root_folder_id, &simulated_rules);
    let mut new_effective: HashMap<FileId, SelectionMode> = HashMap::new();
    collect_effective(&new_tree, &mut new_effective);

    // Folders transitioning Include -> Exclude. Keep every transitioning folder whose direct
    // parent is NOT itself transitioning (handles alternating Include/Exclude nesting cleanly).
    let transitioning: HashSet<FileId> = prev_effective
        .iter()
        .filter(|(fid, prev)| {
            **prev == SelectionMode::Include
                && new_effective.get(*fid) == Some(&SelectionMode::Exclude)
        })
        .map(|(fid, _)| fid.clone())
        .collect();

    let mut top_transitioning: Vec<FileId> = transitioning
        .iter()
        .filter(|fid| {
            let parent_transitioning = remote_by_id
                .get(*fid)
                .and_then(|r| r.parent_id.as_ref())
                .is_some_and(|pid| transitioning.contains(pid));
            !parent_transitioning
        })
        .cloned()
        .collect();
    top_transitioning.sort_by(|a, b| a.0.cmp(&b.0));

    let synced_by_local: HashMap<_, _> = synced
        .iter()
        .map(|s| (s.local_file_id.clone(), s))
        .collect();
    let synced_by_file: HashMap<&FileId, &crate::db::SyncedNodeRow> =
        synced.iter().map(|s| (&s.file_id, s)).collect();

    // Subtrees whose final effective rule is Include or Detached must never be touched on disk.
    let kept_folder_ids: HashSet<FileId> = new_effective
        .iter()
        .filter(|(_, mode)| matches!(mode, SelectionMode::Include | SelectionMode::Detached))
        .map(|(fid, _)| fid.clone())
        .collect();
    let paths = FolderPathResolver::new(&remote, &synced);
    let mut local_lookup = LocalLookup::new(fs);
    let top_transitioning_set: HashSet<&FileId> = top_transitioning.iter().collect();
    let mut kept_paths: HashSet<RelPath> = HashSet::new();
    let mut kept_scan_blocked: HashSet<FileId> = HashSet::new();
    for fid in &kept_folder_ids {
        let agreed = paths.resolve(root_folder_id, fid);
        // Only kept folders under a transitioning folder can be reached by the uncheck walk,
        // so only those need live local-ID resolution if their parent was renamed locally (#256).
        if let Some(anc) = find_ancestor_in(&remote_by_id, fid, &top_transitioning_set)
            && let Some(s) = synced_by_file.get(fid)
        {
            match local_lookup.find_synced(agreed.as_ref(), &s.local_file_id)? {
                FoundLocal::Present(entry) => {
                    kept_paths.insert(entry.rel_path);
                }
                FoundLocal::Absent => {}
                FoundLocal::IncompleteScan => {
                    kept_scan_blocked.insert(anc.clone());
                }
            }
        } else if let Some(p) = agreed {
            kept_paths.insert(p);
        }
    }
    // Every proper ancestor of a kept path, so the descendant check is one lookup.
    let kept_ancestors: HashSet<RelPath> = kept_paths
        .iter()
        .flat_map(|kp| (0..kp.segments().len()).map(|n| RelPath::new(kp.segments()[..n].to_vec())))
        .collect();

    let is_kept_path = |p: &RelPath| -> bool { kept_paths.contains(p) };
    let has_kept_descendant = |p: &RelPath| -> bool { kept_ancestors.contains(p) };

    struct VerifiedPurgeTarget {
        owner_folder_id: FileId,
        owner_name: String,
        path: RelPath,
        synced_ids: Vec<FileId>,
        item_count: u64,
        /// Never-uploaded temp/backup files inside `path`, moved to Holding before the purge.
        temp_paths: Vec<RelPath>,
    }

    let mut purge_targets: Vec<VerifiedPurgeTarget> = Vec::new();
    let mut folders_to_clean_synced: Vec<(FileId, bool)> = Vec::new();
    let mut root_files_to_clean: HashSet<FileId> = HashSet::new();
    // Every local path Phase 1 checked for removal (purged, held, or reported as dirty).
    let mut checked_paths: Vec<RelPath> = Vec::new();

    // Phase 1: Collect every candidate target (splitting around kept subtrees) and verify
    // dirtiness across the ENTIRE batch before mutating any DB row or touching disk.
    let mut blocked: Vec<BlockedFolder> = Vec::new();
    'folders: for fid in &top_transitioning {
        let mut candidate_paths: Vec<(RelPath, bool)> = Vec::new();
        let (item_name, folder_rel) = if fid.0 == ROOT_FILES_RULE_ID {
            // Files directly under the root that follow the root-files rule (no rule of their own).
            for r in remote.iter().filter(|r| {
                !r.trashed
                    && r.parent_id.as_ref() == Some(root_folder_id)
                    && !is_drive_folder(&r.mime_type)
                    && !simulated_rules.contains_key(&r.id)
            }) {
                root_files_to_clean.insert(r.id.clone());
                let Some(s) = synced_by_file.get(&r.id) else {
                    continue;
                };
                let agreed = RelPath::new(vec![s.agreed_local_name.clone()]);
                match local_lookup.find_synced(Some(&agreed), &s.local_file_id)? {
                    FoundLocal::Present(entry) if entry.rel_path.segments().len() == 1 => {
                        candidate_paths.push((entry.rel_path, is_dir_like(entry.kind)));
                    }
                    FoundLocal::Present(_) | FoundLocal::Absent => {}
                    FoundLocal::IncompleteScan => {
                        blocked.push(BlockedFolder {
                            folder_name: ROOT_FILES_ROW_NAME.to_string(),
                            reason: BlockReason::Unreadable,
                            dirty_paths: vec![agreed],
                        });
                        continue 'folders;
                    }
                }
            }
            (ROOT_FILES_ROW_NAME.to_string(), RelPath::root())
        } else {
            let item = remote_by_id[fid];
            let agreed_rel = paths
                .resolve(root_folder_id, fid)
                .unwrap_or_else(|| RelPath::new(vec![item.name.clone()]));
            if kept_scan_blocked.contains(fid) {
                blocked.push(BlockedFolder {
                    folder_name: item.name.clone(),
                    reason: BlockReason::Unreadable,
                    dirty_paths: vec![agreed_rel],
                });
                continue 'folders;
            }
            let root_entry = if let Some(s) = synced_by_file.get(fid) {
                match local_lookup.find_synced(Some(&agreed_rel), &s.local_file_id)? {
                    FoundLocal::Present(entry)
                        if moved_to_other_parent(&agreed_rel, &entry.rel_path) =>
                    {
                        blocked.push(BlockedFolder {
                            folder_name: item.name.clone(),
                            reason: BlockReason::Moved,
                            dirty_paths: vec![entry.rel_path],
                        });
                        continue 'folders;
                    }
                    FoundLocal::Present(entry) => Some(entry),
                    FoundLocal::Absent => None,
                    FoundLocal::IncompleteScan => {
                        blocked.push(BlockedFolder {
                            folder_name: item.name.clone(),
                            reason: BlockReason::Unreadable,
                            dirty_paths: vec![agreed_rel],
                        });
                        continue 'folders;
                    }
                }
            } else {
                fs.stat(&agreed_rel)?
            };
            let folder_rel = root_entry
                .as_ref()
                .map(|e| e.rel_path.clone())
                .unwrap_or(agreed_rel);
            let keep_folder_itself = has_kept_descendant(&folder_rel);
            folders_to_clean_synced.push((fid.clone(), keep_folder_itself));

            let Some(root_entry) = root_entry else {
                continue;
            };
            if !keep_folder_itself {
                candidate_paths.push((folder_rel.clone(), is_dir_like(root_entry.kind)));
            } else {
                let mut stack = vec![folder_rel.clone()];
                while let Some(dir) = stack.pop() {
                    let scan = fs.scan(&dir, Depth::One)?;
                    if !scan.complete {
                        checked_paths.push(dir.clone());
                        blocked.push(BlockedFolder {
                            folder_name: item.name.clone(),
                            reason: BlockReason::Unreadable,
                            dirty_paths: vec![dir],
                        });
                        continue 'folders;
                    }
                    for entry in scan.entries {
                        if entry.rel_path.segments().len() != dir.segments().len() + 1 {
                            continue;
                        }
                        if is_kept_path(&entry.rel_path) {
                            continue;
                        }
                        if is_dir_like(entry.kind) && has_kept_descendant(&entry.rel_path) {
                            stack.push(entry.rel_path);
                            continue;
                        }
                        let name = entry
                            .rel_path
                            .segments()
                            .last()
                            .map(String::as_str)
                            .unwrap_or("");
                        if classify_ignore(name) == IgnoreKind::DisposableOsMetadata {
                            continue;
                        }
                        candidate_paths.push((entry.rel_path, is_dir_like(entry.kind)));
                    }
                }
            }
            (item.name.clone(), folder_rel)
        };

        let mut dirty_paths = Vec::new();
        for (target_path, is_dir) in candidate_paths {
            checked_paths.push(target_path.clone());
            let Some(entry) = fs.stat(&target_path)? else {
                continue;
            };
            let dirty_before = dirty_paths.len();
            let mut temp_paths = Vec::new();
            let mut synced_ids = Vec::new();
            let item_count: u64;

            if is_dir {
                let scan = fs.scan(&target_path, Depth::Infinite)?;
                if !scan.complete {
                    dirty_paths.push(target_path.clone());
                    item_count = 0;
                } else {
                    if let Some(s) = synced_by_local.get(&entry.fingerprint.local_file_id) {
                        synced_ids.push(s.file_id.clone());
                    }
                    for sub in &scan.entries {
                        check_entry_clean(
                            sub,
                            &synced_by_local,
                            &mut dirty_paths,
                            &mut temp_paths,
                            &mut synced_ids,
                        );
                    }
                    item_count = scan.entries.len() as u64 + 1;
                }
            } else {
                check_entry_clean(
                    &entry,
                    &synced_by_local,
                    &mut dirty_paths,
                    &mut temp_paths,
                    &mut synced_ids,
                );
                item_count = 1;
            }

            if dirty_paths.len() == dirty_before {
                purge_targets.push(VerifiedPurgeTarget {
                    owner_folder_id: fid.clone(),
                    owner_name: item_name.clone(),
                    path: target_path,
                    synced_ids,
                    item_count,
                    temp_paths,
                });
            }
        }

        if !dirty_paths.is_empty() {
            record_blocked_dirty(account_id, fid, &folder_rel, &dirty_paths, now, db);
            blocked.push(BlockedFolder {
                folder_name: item_name.clone(),
                reason: BlockReason::Dirty,
                dirty_paths,
            });
        }
    }
    // Rows the Save drops. An item among them still on disk outside every path checked above was
    // moved locally to a place the Save keeps (a kept folder or subfolder, the top level, or a
    // new folder at an unchecked folder's path): once its row is gone it would be uploaded again
    // as a new file, so block at its new path until the move syncs (#339).
    let mut to_remove = root_files_to_clean;
    subtree_rows_to_drop(
        &remote,
        &folders_to_clean_synced,
        &kept_folder_ids,
        &mut to_remove,
    );
    let in_place: HashSet<&FileId> = purge_targets.iter().flat_map(|t| &t.synced_ids).collect();
    let stays_on_disk = |p: &RelPath| !checked_paths.iter().any(|c| is_within(p, c));
    let mut leaving: Vec<&FileId> = to_remove
        .iter()
        .filter(|id| !in_place.contains(id))
        .collect();
    leaving.sort_by(|a, b| a.0.cmp(&b.0));
    for id in leaving {
        let Some(s) = synced_by_file.get(id) else {
            continue;
        };
        let agreed = paths.resolve(root_folder_id, id);
        let (reason, at) = match local_lookup.find_synced(agreed.as_ref(), &s.local_file_id)? {
            FoundLocal::Present(entry) if stays_on_disk(&entry.rel_path) => {
                (BlockReason::Moved, entry.rel_path)
            }
            FoundLocal::Present(_) | FoundLocal::Absent => continue,
            FoundLocal::IncompleteScan => (
                BlockReason::Unreadable,
                agreed.unwrap_or_else(RelPath::root),
            ),
        };
        let owner = if top_transitioning_set.contains(id) {
            Some(id)
        } else {
            find_ancestor_in(&remote_by_id, id, &top_transitioning_set)
        };
        let folder_name = owner.map_or(ROOT_FILES_ROW_NAME, |o| remote_by_id[o].name.as_str());
        match blocked
            .iter_mut()
            .find(|b| b.folder_name == folder_name && b.reason == reason)
        {
            Some(b) => b.dirty_paths.push(at),
            None => blocked.push(BlockedFolder {
                folder_name: folder_name.to_string(),
                reason,
                dirty_paths: vec![at],
            }),
        }
    }
    if !blocked.is_empty() {
        return Ok(ApplySelectionBatchOutcome::BlockedDirty { blocked });
    }

    // Phase 2: Commit ALL SQLite selection rules FIRST (invariant: crash afterwards never emits
    // remote deletes).
    // Collect local paths of every folder becoming `Include` (either explicitly targeted in
    // `changes`—including post-DB-rebuild re-includes—or transitioning from non-`Include` via an
    // ancestor change, such as a descendant that previously went `Detached -> Inherit` under an
    // `Exclude` parent) BEFORE `apply_selection_rules` clears `detached_local_file_id` (#221).
    let mut untag_ids: HashSet<&FileId> = HashSet::new();
    for ch in changes {
        if ch.folder_id.0 != ROOT_FILES_RULE_ID
            && new_effective.get(&ch.folder_id) == Some(&SelectionMode::Include)
        {
            untag_ids.insert(&ch.folder_id);
        }
    }
    for (fid, mode) in &new_effective {
        if fid.0 != ROOT_FILES_RULE_ID
            && *mode == SelectionMode::Include
            && prev_effective.get(fid) != Some(&SelectionMode::Include)
        {
            untag_ids.insert(fid);
        }
    }
    let mut untag_ids_sorted: Vec<&FileId> = untag_ids.into_iter().collect();
    untag_ids_sorted.sort_by(|a, b| a.0.cmp(&b.0));

    let mut untag_paths: Vec<RelPath> = Vec::new();
    let mut untag_seen: HashSet<RelPath> = HashSet::new();
    for fid in untag_ids_sorted {
        let agreed = paths.resolve(root_folder_id, fid);
        let target_path = if let Some(lid) = detached_local_ids.get(fid) {
            match local_lookup.find_synced(agreed.as_ref(), lid)? {
                FoundLocal::Present(entry) => Some(entry.rel_path),
                FoundLocal::Absent | FoundLocal::IncompleteScan => agreed,
            }
        } else {
            agreed
        };
        if let Some(p) = target_path
            && untag_seen.insert(p.clone())
        {
            untag_paths.push(p);
        }
    }

    // One transaction: a failure part-way leaves every rule as it was (#189).
    let rule_changes: Vec<(FileId, Option<SelectionMode>)> = changes
        .iter()
        .map(|ch| {
            let mode = match ch.mode {
                FolderSelectionChangeMode::Include => Some(SelectionMode::Include),
                FolderSelectionChangeMode::Exclude => Some(SelectionMode::Exclude),
                FolderSelectionChangeMode::Inherit => None,
            };
            (ch.folder_id.clone(), mode)
        })
        .collect();
    db.apply_selection_rules(account_id, &rule_changes)?;
    for ch in changes {
        match ch.mode {
            FolderSelectionChangeMode::Include => {
                let rel_path = if ch.folder_id.0 == ROOT_FILES_RULE_ID {
                    RelPath::root()
                } else {
                    paths
                        .resolve(root_folder_id, &ch.folder_id)
                        .unwrap_or_else(|| {
                            RelPath::new(vec![remote_by_id[&ch.folder_id].name.clone()])
                        })
                };
                db.record_activity_localized(
                    account_id,
                    now,
                    "selective_include",
                    Some(&ch.folder_id),
                    Some(&rel_path),
                    None,
                    "ok",
                    Some("saved folder selection"),
                    Some(&LocalizedMessage::new(JOURNAL_SELECTIVE_SAVED)),
                )?;
            }
            FolderSelectionChangeMode::Exclude | FolderSelectionChangeMode::Inherit => {}
        }
    }

    // Hold and purge each verified-clean excluded target via SafetyGate PurgePermit.
    let mut purged_total = 0u64;
    let mut held_total = 0u64;
    for target in purge_targets {
        // Temp/backup files were never uploaded: keep them restorable in Holding, never purge.
        for temp in &target.temp_paths {
            let Some(entry) = fs.stat(temp)? else {
                continue;
            };
            let held = fs.hold(temp, OpId(db.next_op_id()? as u64))?;
            fs.make_durable(&[parent_dir_item(temp), DurableItem::HoldingDir])?;
            let reason = format!(
                "temp/backup file or symlink from unchecked folder '{}'",
                target.owner_name
            );
            let reason_message = LocalizedMessage::new(JOURNAL_HELD_UNCHECKED_TEMP)
                .with_arg("folder", &target.owner_name);
            db.record_held_item(&HeldItemRow {
                id: 0,
                account_id: account_id.clone(),
                file_id: None,
                original_rel_path: temp.clone(),
                held_path: held.path.display().to_string(),
                reason: reason.clone(),
                reason_message: Some(reason_message.clone()),
                size_bytes: entry.fingerprint.size,
                held_at: now,
                expires_at: now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                content_stamp: None,
            })?;
            db.record_activity_localized(
                account_id,
                now,
                "selective_exclude_hold",
                None,
                Some(temp),
                Some(entry.fingerprint.size),
                "held",
                Some(&reason),
                Some(&reason_message),
            )?;
            held_total += 1;
        }
        let item_count = target.item_count - target.temp_paths.len() as u64;
        // A candidate that was itself a temp file is fully handled above.
        if fs.stat(&target.path)?.is_none() {
            continue;
        }
        // Get the permit before anything moves or any row is deleted (#123).
        let permit = SafetyGate::mint_for_verified_uncheck(
            db,
            account_id,
            &target.owner_folder_id,
            Some(root_folder_id),
            true,
        )?
        .ok_or_else(|| SelectiveError::NotExcluded(target.owner_folder_id.clone()))?;
        let op_id = OpId(db.next_op_id()? as u64);
        let held = fs.hold(&target.path, op_id)?;
        fs.make_durable(&[parent_dir_item(&target.path), DurableItem::HoldingDir])?;
        db.delete_synced_nodes_batch(account_id, &target.synced_ids)?;
        let (changed, size) = changed_since_check(fs, &held, &synced_by_local)?;
        if !changed.is_empty() {
            keep_held_after_change(
                account_id,
                &held,
                &target.owner_folder_id,
                &changed,
                size,
                now,
                db,
            )?;
            held_total += 1;
            continue;
        }
        fs.purge(&held, permit)?;
        fs.make_durable(&[DurableItem::HoldingDir])?;
        purged_total += item_count;
        db.append_audit_log(
            account_id,
            now,
            "selective_uncheck_purge",
            Some(&target.owner_folder_id),
            Some(&target.path),
            &format!(
                "clean uncheck of '{}' purged {} local item(s); Drive untouched",
                target.owner_name, item_count
            ),
        )?;
    }

    // Clean any remaining synced_node / staged journal rows for excluded subtrees, skipping
    // kept subtrees and bridge folder rows that remain on disk for kept descendants.
    // Collected from the tables loaded above, then dropped in one pass (#189).
    drop_synced_rows(account_id, &to_remove, db, fs)?;

    // Best-effort tag cleanup after rules, purges and synced-row drops succeed: an explicit
    // `Include` rule already overrides any leftover `detached=` tag in the planner (#221).
    for path in &untag_paths {
        let _ = fs.remove_tag(path, "detached");
    }

    Ok(ApplySelectionBatchOutcome::Applied {
        changes_applied: changes.len(),
        purged_items: purged_total,
        held_items: held_total,
    })
}

/// Re-checks a held item right before purging it (#120). Returns the paths created, saved or
/// unreadable since the first check (empty when everything is still synced and unchanged), so
/// a save racing the move to Holding is never purged, and the held files' total size.
fn changed_since_check(
    fs: &dyn LocalFs,
    held: &crate::types::Held,
    synced_by_local: &HashMap<crate::types::LocalFileId, &crate::db::SyncedNodeRow>,
) -> Result<(Vec<RelPath>, u64), SelectiveError> {
    let scan = fs.scan_held(held)?;
    let size = scan
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.fingerprint.size)
        .sum();
    let (mut changed, mut temp, mut ids) = (Vec::new(), Vec::new(), Vec::new());
    for entry in &scan.entries {
        check_entry_clean(entry, synced_by_local, &mut changed, &mut temp, &mut ids);
    }
    changed.extend(temp);
    if !scan.complete && changed.is_empty() {
        changed.push(held.original_path.clone());
    }
    Ok((changed, size))
}

/// Records a held item that changed during an uncheck, so it stays restorable in Holding.
fn keep_held_after_change(
    account_id: &AccountId,
    held: &crate::types::Held,
    folder_id: &FileId,
    changed: &[RelPath],
    size_bytes: u64,
    now: Timestamp,
    db: &StateDb,
) -> Result<(), SelectiveError> {
    let preview: Vec<String> = changed.iter().take(5).map(|p| p.to_string()).collect();
    let reason = format!(
        "changed while being unchecked, kept in Holding instead of deleting: {}",
        preview.join(", ")
    );
    let reason_message =
        LocalizedMessage::new(JOURNAL_HELD_UNCHECKED_CHANGED).with_arg("paths", preview.join(", "));
    db.record_held_item(&HeldItemRow {
        id: 0,
        account_id: account_id.clone(),
        file_id: None,
        original_rel_path: held.original_path.clone(),
        held_path: held.path.display().to_string(),
        reason: reason.clone(),
        reason_message: Some(reason_message.clone()),
        size_bytes,
        held_at: now,
        expires_at: now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
        content_stamp: None,
    })?;
    db.record_activity_localized(
        account_id,
        now,
        "selective_exclude_hold",
        Some(folder_id),
        Some(&held.original_path),
        Some(size_bytes),
        "held",
        Some(&reason),
        Some(&reason_message),
    )?;
    Ok(())
}

/// A package (`Doc.pages`) is checked like a folder: every file inside it must be synced and
/// unchanged before an uncheck may remove it (#249).
fn is_dir_like(kind: EntryKind) -> bool {
    matches!(kind, EntryKind::Directory | EntryKind::Package)
}

/// Sorts one local entry of a folder being unchecked: synced and unchanged (`synced_ids`),
/// a never-uploaded temp/backup file or symlink that can go to Holding (`temp_paths`), or blocking (`dirty_paths`).
fn check_entry_clean(
    entry: &crate::types::Entry,
    synced_by_local: &HashMap<crate::types::LocalFileId, &crate::db::SyncedNodeRow>,
    dirty_paths: &mut Vec<RelPath>,
    temp_paths: &mut Vec<RelPath>,
    synced_ids: &mut Vec<FileId>,
) {
    let name = entry
        .rel_path
        .segments()
        .last()
        .map(String::as_str)
        .unwrap_or("");
    match classify_ignore(name) {
        IgnoreKind::DisposableOsMetadata => return,
        IgnoreKind::TempOrInternal => {
            // Lock files mean an app has a document open; Gdrox internals are never moved.
            let is_lock_or_internal = name.starts_with("~$")
                || name.starts_with(".~lock.")
                || name.starts_with(".#")
                || name.starts_with(".gdrox-");
            if is_lock_or_internal || !matches!(entry.kind, EntryKind::File | EntryKind::Symlink) {
                dirty_paths.push(entry.rel_path.clone());
            } else {
                temp_paths.push(entry.rel_path.clone());
            }
            return;
        }
        IgnoreKind::NotIgnored => {}
    }
    // Symlinks are never uploaded, so waiting can't clear them: hold them (restorable) instead.
    if entry.kind == EntryKind::Symlink {
        temp_paths.push(entry.rel_path.clone());
        return;
    }
    let Some(synced) = synced_by_local.get(&entry.fingerprint.local_file_id) else {
        dirty_paths.push(entry.rel_path.clone());
        return;
    };
    if entry.kind == EntryKind::File
        && (entry.fingerprint.size != synced.size
            || entry.fingerprint.mtime_nanos != synced.mtime_nanos)
    {
        dirty_paths.push(entry.rel_path.clone());
        return;
    }
    synced_ids.push(synced.file_id.clone());
}

/// Adds to `to_remove` every item under the given excluded folders, skipping kept subtrees and
/// the bridge folders above them, which stay on disk for their kept descendants.
fn subtree_rows_to_drop(
    remote: &[RemoteItem],
    folders: &[(FileId, bool)],
    kept_folder_ids: &HashSet<FileId>,
    to_remove: &mut HashSet<FileId>,
) {
    let mut children_by_parent: HashMap<&FileId, Vec<&RemoteItem>> = HashMap::new();
    for r in remote {
        if let Some(p) = &r.parent_id {
            children_by_parent.entry(p).or_default().push(r);
        }
    }

    // Any ancestor of a kept folder must remain a bridge directory in synced_node.
    let mut bridge_ancestors: HashSet<FileId> = HashSet::new();
    let parent_by_id: HashMap<&FileId, Option<&FileId>> = remote
        .iter()
        .map(|r| (&r.id, r.parent_id.as_ref()))
        .collect();
    for kept in kept_folder_ids {
        let mut cur = parent_by_id.get(kept).copied().flatten();
        let mut depth = 0usize;
        while let Some(pid) = cur {
            depth += 1;
            if depth > 128 {
                break;
            }
            bridge_ancestors.insert(pid.clone());
            cur = parent_by_id.get(pid).copied().flatten();
        }
    }

    let mut stack: Vec<&FileId> = Vec::new();
    let mut visited_bridges: HashSet<&FileId> = HashSet::new();
    for (folder_id, keep_folder_itself) in folders {
        if !keep_folder_itself && !kept_folder_ids.contains(folder_id) {
            to_remove.insert(folder_id.clone());
        }
        stack.push(folder_id);
    }
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_by_parent.get(cur) {
            for k in kids {
                if kept_folder_ids.contains(&k.id) {
                    continue;
                }
                if is_drive_folder(&k.mime_type) && bridge_ancestors.contains(&k.id) {
                    // Bridge folders aren't in `to_remove`, so they need their own visited set
                    // or a parent loop in the index would never end (#240).
                    if visited_bridges.insert(&k.id) {
                        stack.push(&k.id);
                    }
                    continue;
                }
                if to_remove.insert(k.id.clone()) {
                    stack.push(&k.id);
                }
            }
        }
    }
}

/// Collects every item under `folder_id` (including `folder_id` itself) whose effective selection
/// rule under the newly detached `folder_id` is not `Include`, so explicitly `Include`d child
/// subtrees keep their `synced_node` rows and pending downloads (#221).
fn detached_subtree_rows_to_drop(
    remote: &[RemoteItem],
    folder_id: &FileId,
    rules: &HashMap<FileId, SelectionMode>,
) -> HashSet<FileId> {
    let mut children_by_parent: HashMap<&FileId, Vec<&RemoteItem>> = HashMap::new();
    for r in remote {
        if let Some(p) = &r.parent_id {
            children_by_parent.entry(p).or_default().push(r);
        }
    }
    let mut to_remove = HashSet::from([folder_id.clone()]);
    let mut visited = HashSet::from([folder_id]);
    let mut stack = vec![(folder_id, SelectionMode::Detached)];
    while let Some((cur, cur_mode)) = stack.pop() {
        for child in children_by_parent.get(cur).into_iter().flatten() {
            if !visited.insert(&child.id) {
                continue;
            }
            let child_mode = rules.get(&child.id).copied().unwrap_or(cur_mode);
            if child_mode != SelectionMode::Include {
                to_remove.insert(child.id.clone());
            }
            stack.push((&child.id, child_mode));
        }
    }
    to_remove
}

/// Drops pending downloads and `synced_node` rows for items leaving the selection, so crash
/// recovery never resurrects them and the planner never reads their absence as a deletion.
fn drop_synced_rows(
    account_id: &AccountId,
    to_remove: &HashSet<FileId>,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, SelectiveError> {
    if to_remove.is_empty() {
        return Ok(0);
    }
    if let Ok(pending) = db.list_pending_journal_ops(account_id) {
        for op in pending {
            if matches!(op.state.as_str(), "planned" | "staging" | "verified")
                && op
                    .file_id
                    .as_ref()
                    .is_some_and(|fid| to_remove.contains(fid))
            {
                if let Some(sp) = op.staging_path {
                    let _ = fs.discard_staged(&crate::types::Staged {
                        op: OpId(op.op_id as u64),
                        path: std::path::PathBuf::from(sp),
                    });
                }
                let _ = db.remove_journal_op(op.op_id);
            }
        }
    }

    let ids: Vec<FileId> = to_remove.iter().cloned().collect();
    Ok(db.delete_synced_nodes_batch(account_id, &ids)? as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stubs::FOLDER_MIME_TYPE;

    fn folder(id: &str, parent: &str, name: &str) -> RemoteItem {
        RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent.into())),
            name: name.into(),
            mime_type: FOLDER_MIME_TYPE.into(),
            size: None,
            sha256: None,
            md5: None,
            head_revision_id: None,
            version: Some(1),
            trashed: false,
            created_time: None,
            modified_time: None,
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        }
    }

    fn file(id: &str, parent: &str, name: &str, size: u64) -> RemoteItem {
        RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent.into())),
            name: name.into(),
            mime_type: "text/plain".into(),
            size: Some(size),
            sha256: None,
            md5: None,
            head_revision_id: None,
            version: Some(1),
            trashed: false,
            created_time: None,
            modified_time: None,
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        }
    }

    #[test]
    fn build_folder_tree_computes_nested_sizes_and_rule_inheritance() {
        let items = vec![
            folder("work", "root", "Work"),
            folder("archive", "work", "Archive"),
            folder("keep", "archive", "2026"),
            file("f1", "work", "a.txt", 100),
            file("f2", "archive", "old.txt", 200),
            file("f3", "keep", "plan.txt", 300),
        ];
        let rules = HashMap::from([
            (FileId("root".into()), SelectionMode::Exclude),
            (FileId("work".into()), SelectionMode::Include),
            (FileId("archive".into()), SelectionMode::Exclude),
            (FileId("keep".into()), SelectionMode::Include),
        ]);

        let tree = build_folder_tree(&items, &FileId("root".into()), &rules);
        assert_eq!(tree.len(), 1);
        let work = &tree[0];
        assert_eq!(work.name, "Work");
        assert_eq!(work.total_files, 3);
        assert_eq!(work.total_bytes, 600);
        assert_eq!(work.effective_rule, SelectionMode::Include);
        assert!(work.has_explicit_rule);

        let archive = &work.children[0];
        assert_eq!(archive.name, "Archive");
        assert_eq!(archive.total_files, 2);
        assert_eq!(archive.total_bytes, 500);
        assert_eq!(archive.effective_rule, SelectionMode::Exclude);
        assert!(archive.has_explicit_rule);

        let keep = &archive.children[0];
        assert_eq!(keep.name, "2026");
        assert_eq!(keep.total_files, 1);
        assert_eq!(keep.total_bytes, 300);
        assert_eq!(keep.effective_rule, SelectionMode::Include);
        assert!(keep.has_explicit_rule);
    }

    #[test]
    fn symlinks_go_to_holding_but_lock_files_still_block() {
        let entry = |name: &str, kind: EntryKind| crate::types::Entry {
            rel_path: RelPath::new(vec!["Dev".into(), name.into()]),
            kind,
            fingerprint: crate::types::Fingerprint {
                local_file_id: crate::types::LocalFileId(name.as_bytes().to_vec()),
                size: 1,
                mtime_nanos: 0,
            },
            item_tag: None,
        };
        let (mut dirty, mut temp, mut ids) = (vec![], vec![], vec![]);
        for e in [
            entry("prebuild-install", EntryKind::Symlink),
            entry("build.xml~", EntryKind::Symlink),
            entry("~$report.docx", EntryKind::Symlink),
        ] {
            check_entry_clean(&e, &HashMap::new(), &mut dirty, &mut temp, &mut ids);
        }
        let names = |v: &[RelPath]| {
            v.iter()
                .map(|p| p.segments()[1].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&temp), ["prebuild-install", "build.xml~"]);
        assert_eq!(names(&dirty), ["~$report.docx"]);
        assert!(ids.is_empty());
    }

    // ---- #236: path resolver, summaries, leftover synced rows -------------------------------

    fn chain(n: usize) -> Vec<RemoteItem> {
        (1..=n)
            .map(|i| {
                let parent = if i == 1 {
                    "root".into()
                } else {
                    format!("d{}", i - 1)
                };
                folder(&format!("d{i}"), &parent, &format!("d{i}"))
            })
            .collect()
    }

    #[test]
    fn folder_path_prefers_the_synced_name_and_stops_at_256_levels() {
        let remote = chain(3);
        let synced = vec![crate::db::SyncedNodeRow {
            account_id: AccountId("a".into()),
            file_id: FileId("d2".into()),
            local_file_id: crate::types::LocalFileId(vec![2]),
            agreed_parent_file_id: Some(FileId("d1".into())),
            agreed_drive_name: "d2".into(),
            agreed_local_name: "Local d2".into(),
            name_key: "local d2".into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 0,
            mtime_nanos: 0,
        }];
        let root = FileId("root".into());
        assert_eq!(
            resolve_folder_rel_path(&remote, &synced, &root, &FileId("d3".into()))
                .unwrap()
                .to_string(),
            "d1/Local d2/d3"
        );
        let deep = chain(257);
        let at = |n: usize| resolve_folder_rel_path(&deep, &[], &root, &FileId(format!("d{n}")));
        assert_eq!(at(256).unwrap().segments().len(), 256);
        assert_eq!(at(257), None, "too deep");
    }

    #[test]
    fn summaries_mention_only_what_happened() {
        let applied = |purged_items, held_items| {
            ApplySelectionBatchOutcome::Applied {
                changes_applied: 1,
                purged_items,
                held_items,
            }
            .summary()
        };
        assert_eq!(applied(0, 0), "Saved 1 folder selection change(s).");
        assert!(applied(2, 0).contains("Purged 2 clean local item(s)."));
        assert!(applied(0, 1).contains("Moved 1 never-uploaded"));
        let blocked = |n: usize| {
            ApplySelectionBatchOutcome::BlockedDirty {
                blocked: vec![BlockedFolder {
                    folder_name: "Work".into(),
                    reason: BlockReason::Dirty,
                    dirty_paths: (0..n)
                        .map(|i| RelPath::new(vec![format!("f{i}")]))
                        .collect(),
                }],
            }
            .summary()
        };
        assert!(blocked(3).contains("'Work': f0, f1, f2."), "{}", blocked(3));
        assert!(blocked(5).contains("f2 (+2 more)"), "{}", blocked(5));
    }

    #[test]
    fn blocked_summary_words_each_reason_on_its_own() {
        let one = |reason| {
            ApplySelectionBatchOutcome::BlockedDirty {
                blocked: vec![BlockedFolder {
                    folder_name: "D".into(),
                    reason,
                    dirty_paths: vec![RelPath::new(vec!["P".into(), "D".into()])],
                }],
            }
            .summary()
        };
        let dirty = one(BlockReason::Dirty);
        assert!(
            dirty.contains("unsynced edits") && dirty.contains("'D': P/D."),
            "{dirty}"
        );
        assert!(
            !dirty.contains("moved") && !dirty.contains("could not"),
            "{dirty}"
        );
        let moved = one(BlockReason::Moved);
        assert!(moved.contains("moved on this Mac") && moved.contains("'D': moved to P/D."));
        assert!(
            !moved.contains("unsynced edits") && !moved.contains("could not"),
            "{moved}"
        );
        let unreadable = one(BlockReason::Unreadable);
        assert!(
            unreadable.contains("could not read the whole sync folder"),
            "{unreadable}"
        );
        assert!(!unreadable.contains("unsynced edits") && !unreadable.contains("moved on"));
    }

    #[test]
    fn find_moved_out_results_map_to_matching_outcomes() {
        let p = RelPath::new(vec!["P".into()]);
        assert_eq!(
            blocked_by_find_moved_out((BlockReason::Moved, p.clone())),
            UncheckOutcome::BlockedMoved {
                moved_to: p.clone()
            }
        );
        assert_eq!(
            blocked_by_find_moved_out((BlockReason::Unreadable, p.clone())),
            UncheckOutcome::BlockedUnreadable { path: p }
        );
    }

    #[test]
    fn space_error_shows_gigabytes() {
        let e = SelectiveError::InsufficientSpace {
            needed: 5_000_000_000,
            available: 1_250_000_000,
        };
        let msg = e.to_string();
        assert!(msg.contains("about 5.0 GB"), "{msg}");
        assert!(msg.contains("only 1.2 GB is free"), "{msg}");
        assert!(msg.contains("keeping 1.1 GB spare"), "{msg}");
    }

    /// Rows left after a batch: everything under an unchecked folder except kept folders and
    /// the folders leading to them, which stay on disk as their parents.
    #[test]
    fn leftover_rows_spare_kept_folders_and_their_parents() {
        let drop = |remote: &[RemoteItem], folders: &[(&str, bool)], kept: &[&str]| {
            let folders: Vec<_> = folders
                .iter()
                .map(|(id, keep)| (FileId((*id).into()), *keep))
                .collect();
            let kept: HashSet<FileId> = kept.iter().map(|k| FileId((*k).into())).collect();
            let mut out = HashSet::new();
            subtree_rows_to_drop(remote, &folders, &kept, &mut out);
            let mut ids: Vec<String> = out.into_iter().map(|f| f.0).collect();
            ids.sort();
            ids
        };
        let remote = vec![
            folder("work", "root", "Work"),
            folder("active", "work", "Active"),
            folder("deep", "active", "Deep"),
            folder("kept", "deep", "Kept"),
            file("in-kept", "kept", "k.txt", 1),
            folder("plain", "work", "Plain"),
            file("in-plain", "plain", "p.txt", 1),
            file("loose", "work", "l.txt", 1),
            file("in-active", "active", "a.txt", 1),
        ];
        assert_eq!(
            drop(&remote, &[("work", true)], &["kept"]),
            ["in-active", "in-plain", "loose", "plain"]
        );
        assert_eq!(
            drop(&remote, &[("work", false)], &["kept"]),
            ["in-active", "in-plain", "loose", "plain", "work"]
        );
        let empty = [folder("empty", "root", "Empty")];
        assert_eq!(
            drop(&empty, &[("empty", false)], &["empty"]),
            Vec::<String>::new(),
            "a kept folder is never dropped"
        );

        // Parents are spared up to 128 levels above a kept folder.
        let mut deep = chain(130);
        deep.push(file("x", "d1", "x.txt", 1));
        let ids = drop(&deep, &[("d1", true)], &["d130"]);
        assert_eq!(ids, ["x"], "d2..d129 lead to the kept folder");
        let ids = drop(&deep[..], &[("d1", true)], &["d131"]);
        assert!(ids.contains(&"d2".to_string()), "nothing kept below");

        // #240: a parent loop (never on Drive, but the index could briefly hold one) still ends.
        let looped = [
            folder("a", "b", "A"),
            folder("b", "a", "B"),
            folder("k", "a", "K"),
        ];
        assert_eq!(drop(&looped, &[("b", true)], &["k"]), Vec::<String>::new());

        // #256: `find_ancestor_in` also terminates on a parent loop.
        let by_id: HashMap<&FileId, &RemoteItem> = looped.iter().map(|r| (&r.id, r)).collect();
        let target = FileId("other".into());
        let targets = HashSet::from([&target]);
        assert_eq!(
            find_ancestor_in(&by_id, &FileId("k".into()), &targets),
            None
        );
    }
}
