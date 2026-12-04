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

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::db::{DbError, LocalNodeRow, SelectionMode, StateDb};
use crate::naming::{IgnoreKind, classify_ignore};
use crate::planner::{PlanContext, SyncPlan, TreeState, plan};
use crate::safety::SafetyGate;
use crate::stubs::is_drive_folder;
use crate::traits::{FsError, LocalFs};
use crate::types::{
    AccountId, Depth, EntryKind, FileId, ItemTag, OpId, ProfileId, RelPath, RemoteItem,
};

#[derive(Debug, Error)]
pub enum SelectiveError {
    #[error("simulated selective-sync crash at {0:?}")]
    InjectedCrash(SelectiveCrashPoint),
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("filesystem error: {0}")]
    Fs(#[from] FsError),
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
    let by_id: HashMap<&FileId, &RemoteItem> = remote_items.iter().map(|r| (&r.id, r)).collect();
    let synced_name: HashMap<&FileId, &str> = synced_rows
        .iter()
        .map(|s| (&s.file_id, s.agreed_local_name.as_str()))
        .collect();

    let mut segments = Vec::new();
    let mut cur = folder_id;
    let mut guard = 0usize;
    while cur != root_folder_id {
        let item = by_id.get(cur)?;
        let local_seg = synced_name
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

/// Computes recursive file counts and byte sizes for each top-level folder directly under
/// `root_folder_id` using cached `remote_node` metadata (zero Drive API calls).
pub fn compute_top_level_folder_sizes(
    remote_items: &[RemoteItem],
    root_folder_id: &FileId,
    selection_rules: &HashMap<FileId, SelectionMode>,
) -> Vec<FolderSizeSummary> {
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

    let Some(top_children) = children_by_parent.get(root_folder_id) else {
        return Vec::new();
    };

    let mut summaries = Vec::new();
    for child in top_children {
        if !is_drive_folder(&child.mime_type) {
            continue;
        }
        let mut files = 0u64;
        let mut bytes = 0u64;
        let mut visited = HashSet::new();
        let mut stack = vec![&child.id];
        visited.insert(&child.id);

        while let Some(cur) = stack.pop() {
            if let Some(kids) = children_by_parent.get(cur) {
                for k in kids {
                    if is_drive_folder(&k.mime_type) {
                        if visited.insert(&k.id) {
                            stack.push(&k.id);
                        }
                    } else {
                        files += 1;
                        bytes = bytes.saturating_add(k.size.unwrap_or(0));
                    }
                }
            }
        }

        let effective_rule = selection_rules
            .get(&child.id)
            .copied()
            .unwrap_or(root_default);

        summaries.push(FolderSizeSummary {
            folder_id: child.id.clone(),
            name: child.name.clone(),
            total_files: files,
            total_bytes: bytes,
            effective_rule,
        });
    }

    summaries.sort_by_key(|a| a.name.to_lowercase());
    summaries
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

    build_subtree(
        root_folder_id,
        root_default,
        &children_by_parent,
        selection_rules,
        &mut visited,
    )
    .0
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
    now: DateTime<Utc>,
    db: &StateDb,
    fs: &dyn LocalFs,
    crash_at: Option<SelectiveCrashPoint>,
) -> Result<UncheckOutcome, SelectiveError> {
    let synced_rows = db.list_synced_nodes(account_id)?;
    let synced_by_local: HashMap<_, _> = synced_rows
        .iter()
        .map(|s| (s.local_file_id.clone(), s))
        .collect();

    let Some(folder_entry) = fs.stat(folder_rel_path)? else {
        db.set_selection_rule(account_id, folder_id, SelectionMode::Exclude, None)?;
        remove_subtree_synced_rows(account_id, folder_id, db, fs)?;
        db.record_activity(
            account_id,
            now,
            "selective_exclude",
            Some(folder_id),
            Some(folder_rel_path),
            None,
            "ok",
            Some("excluded (already absent locally)"),
        )?;
        return Ok(UncheckOutcome::ExcludedAlreadyAbsent);
    };

    // 1. Verify every local descendant is clean & synced (ignoring disposable OS metadata).
    let scan = fs.scan(folder_rel_path, Depth::Infinite)?;
    if !scan.complete {
        return Ok(UncheckOutcome::BlockedDirty {
            dirty_paths: vec![folder_rel_path.clone()],
        });
    }

    let mut dirty_paths = Vec::new();
    let mut synced_descendant_ids = Vec::new();

    if let Some(s) = synced_by_local.get(&folder_entry.fingerprint.local_file_id) {
        synced_descendant_ids.push(s.file_id.clone());
    }

    for entry in &scan.entries {
        let name = entry
            .rel_path
            .segments()
            .last()
            .map(String::as_str)
            .unwrap_or("");
        match classify_ignore(name) {
            IgnoreKind::DisposableOsMetadata => continue,
            IgnoreKind::TempOrInternal => {
                dirty_paths.push(entry.rel_path.clone());
                continue;
            }
            IgnoreKind::NotIgnored => {}
        }

        if entry.kind == EntryKind::Symlink {
            dirty_paths.push(entry.rel_path.clone());
            continue;
        }

        let Some(synced) = synced_by_local.get(&entry.fingerprint.local_file_id) else {
            dirty_paths.push(entry.rel_path.clone());
            continue;
        };

        if entry.kind == EntryKind::File
            && (entry.fingerprint.size != synced.size
                || entry.fingerprint.mtime_nanos != synced.mtime_nanos)
        {
            dirty_paths.push(entry.rel_path.clone());
            continue;
        }

        synced_descendant_ids.push(synced.file_id.clone());
    }

    if !dirty_paths.is_empty() {
        let preview: Vec<String> = dirty_paths.iter().take(5).map(|p| p.to_string()).collect();
        let detail = format!(
            "blocked by {} dirty/unsynced local item(s): {}",
            dirty_paths.len(),
            preview.join(", ")
        );
        let _ = db.record_activity(
            account_id,
            now,
            "selective_exclude",
            Some(folder_id),
            Some(folder_rel_path),
            None,
            "blocked",
            Some(&detail),
        );
        return Ok(UncheckOutcome::BlockedDirty { dirty_paths });
    }

    // 2. Commit Exclusion to SQLite FIRST (invariant: crash afterwards can never emit remote delete).
    db.set_selection_rule(account_id, folder_id, SelectionMode::Exclude, None)?;
    if crash_at == Some(SelectiveCrashPoint::AfterExcludeCommitted) {
        return Err(SelectiveError::InjectedCrash(
            SelectiveCrashPoint::AfterExcludeCommitted,
        ));
    }

    // 3. Move folder atomically to the holding area.
    let op_id = OpId(db.next_op_id()? as u64);
    let held = fs.hold(folder_rel_path, op_id)?;
    if crash_at == Some(SelectiveCrashPoint::AfterFolderHeldBeforePurge) {
        return Err(SelectiveError::InjectedCrash(
            SelectiveCrashPoint::AfterFolderHeldBeforePurge,
        ));
    }

    // 4. Remove subtree from `synced_node`, mint `PurgePermit` via SafetyGate, and purge held copy.
    for fid in &synced_descendant_ids {
        db.delete_synced_node(account_id, fid)?;
    }
    remove_subtree_synced_rows(account_id, folder_id, db, fs)?;

    let permit = SafetyGate::mint_for_verified_uncheck(db, account_id, folder_id, true)?
        .expect("folder was just excluded and verified clean");
    fs.purge(&held, permit)?;

    let purged_items = scan.entries.len() as u64 + 1;
    db.append_audit_log(
        account_id,
        now,
        "selective_uncheck_purge",
        Some(folder_id),
        Some(folder_rel_path),
        &format!("clean uncheck purged {purged_items} local item(s); Drive untouched"),
    )?;
    db.record_activity(
        account_id,
        now,
        "selective_exclude",
        Some(folder_id),
        Some(folder_rel_path),
        None,
        "ok",
        Some(&format!("removed {purged_items} clean local item(s)")),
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
    now: DateTime<Utc>,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<DetachOutcome, SelectiveError> {
    let maybe_entry = fs.stat(folder_rel_path)?;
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
            folder_rel_path,
            &ItemTag {
                key: "detached".into(),
                value: tag.as_bytes().to_vec(),
            },
        )?;
    }

    // 3. Remove synced rows for the folder and its descendants; local files stay intact.
    let removed = remove_subtree_synced_rows(account_id, folder_id, db, fs)?;

    let detail = if local_copy_present {
        "kept local copies, stopped syncing"
    } else {
        "stopped syncing (no local copy found on disk)"
    };
    db.append_audit_log(
        account_id,
        now,
        "selective_detach",
        Some(folder_id),
        Some(folder_rel_path),
        detail,
    )?;
    db.record_activity(
        account_id,
        now,
        "selective_detach",
        Some(folder_id),
        Some(folder_rel_path),
        None,
        "ok",
        Some(detail),
    )?;

    Ok(DetachOutcome {
        folder_id: folder_id.clone(),
        rel_path: folder_rel_path.clone(),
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

    let state = TreeState {
        remote: db.list_remote_nodes(account_id)?,
        local: local_rows,
        synced: db.list_synced_nodes(account_id)?,
        selection_rules: rules,
    };

    Ok(plan(ctx, &state))
}

fn remove_subtree_synced_rows(
    account_id: &AccountId,
    root_folder_id: &FileId,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, DbError> {
    let remote = db.list_remote_nodes(account_id)?;
    let mut children_by_parent: HashMap<&FileId, Vec<&FileId>> = HashMap::new();
    for r in &remote {
        if let Some(p) = &r.parent_id {
            children_by_parent.entry(p).or_default().push(&r.id);
        }
    }

    let mut to_remove = HashSet::new();
    let mut stack = vec![root_folder_id];
    to_remove.insert(root_folder_id.clone());

    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_by_parent.get(cur) {
            for k in kids {
                if to_remove.insert((*k).clone()) {
                    stack.push(k);
                }
            }
        }
    }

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
    let mut removed = 0u64;
    for s in synced {
        if to_remove.contains(&s.file_id) {
            db.delete_synced_node(account_id, &s.file_id)?;
            removed += 1;
        }
    }
    Ok(removed)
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
}
