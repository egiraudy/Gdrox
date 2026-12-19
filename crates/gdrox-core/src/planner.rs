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

//! Pure, deterministic sync planner.
//!
//! Takes the three state trees (`remote_node`, `local_node`, `synced_node`), selective-sync
//! rules, and an explicit [`PlanContext`] (no I/O, no system clock, no platform calls).
//! Produces both an ordered operation list and a [`SyncPlanReport`] for dry-run review.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::db::{LocalNodeRow, SelectionMode, SyncedNodeRow};
use crate::naming::{
    AssignedName, CYCLE_TEMP_PREFIX, IgnoreKind, SiblingCandidate, classify_ignore,
    local_name_to_drive_name, name_key, resolve_sibling_names, sanitize_drive_name,
    truncate_with_suffix,
};
use crate::profile::ProfileSyncMode;
use crate::stubs::{StubKind, is_drive_folder};
use crate::types::{
    EntryKind, FileId, LocalFileId, QueueSnapshot, RelPath, RemoteItem, RevisionId, SyncPlanReport,
    VolumeRules,
};

/// Minimum seconds a locally disappeared synced item is held before emitting a remote trash
/// operation (prevents cross-folder moves or slow saves from being treated as delete + create).
pub const LOCAL_DISAPPEARANCE_HOLD_SECS: i64 = 30;

#[derive(Debug, Clone)]
pub struct PlanContext {
    pub now: Timestamp,
    pub device_name: String,
    pub account_email: String,
    pub volume_rules: VolumeRules,
    pub sync_mode: ProfileSyncMode,
    pub root_folder_id: FileId,
}

#[derive(Debug, Clone, Default)]
pub struct TreeState {
    pub remote: Vec<RemoteItem>,
    pub local: Vec<LocalNodeRow>,
    pub synced: Vec<SyncedNodeRow>,
    pub selection_rules: HashMap<FileId, SelectionMode>,
    /// Persisted local file IDs of `Detached` folders (`StateDb::list_detached_local_ids`),
    /// so a detached rule follows its folder across local renames/moves or missing xattrs (#221).
    pub detached_local_ids: HashMap<FileId, LocalFileId>,
    /// Items in a Shared Drive (`StateDb::list_shared_drive_item_ids`); everything else is My
    /// Drive. Who may trash an item depends on it (#246).
    pub shared_drive_items: HashSet<FileId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlannedOp {
    /// Existing local directory matches a remote directory; record in `synced_node` without disk writes.
    AdoptDir {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        local_file_id: LocalFileId,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
    },
    /// Existing local file has the same content hash as remote; record in `synced_node` with zero transfer.
    AdoptFile {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        local_file_id: LocalFileId,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        sha256: Option<String>,
        md5: Option<String>,
        revision_id: Option<RevisionId>,
        size: u64,
        mtime_nanos: i128,
    },
    /// Ensures a `Detached` bridge directory exists on disk above an explicitly `Include`d
    /// descendant (never creates a `synced_node` row). When `bind_detached_rule` is true, persists
    /// the directory's `local_file_id` on its `Detached` selection rule and writes its `detached`
    /// tag so Drive renames never split children or upload a duplicate folder (#221).
    EnsureDetachedBridge {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        bind_detached_rule: bool,
    },
    CreateLocalDir {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        /// An unsynced local item already at `rel_path` moves here first; Drive keeps the
        /// name (#151).
        conflicted_copy_path: Option<RelPath>,
    },
    WriteLocalStub {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        stub_kind: StubKind,
        resource_key: Option<String>,
        shortcut_target_id: Option<FileId>,
        replacing_existing: bool,
        /// As for `CreateLocalDir`.
        conflicted_copy_path: Option<RelPath>,
    },
    DownloadNew {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        revision_id: RevisionId,
        expected_sha256: Option<String>,
        expected_md5: Option<String>,
        size: u64,
        modified_time: Option<Timestamp>,
    },
    DownloadReplace {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        revision_id: RevisionId,
        expected_sha256: Option<String>,
        expected_md5: Option<String>,
        base_sha256: Option<String>,
        base_md5: Option<String>,
        size: u64,
        modified_time: Option<Timestamp>,
    },
    /// Non-empty local directory had a different file at the same path as remote:
    /// preserve local bytes under a conflicted-copy name, then download remote to original path.
    ResolveInitialConflict {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        conflicted_copy_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        revision_id: RevisionId,
        expected_sha256: Option<String>,
        expected_md5: Option<String>,
        size: u64,
        modified_time: Option<Timestamp>,
    },
    RenameLocal {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        from: RelPath,
        to: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
    },
    /// Move locally-synced item into the 30-day holding area (never unlinks user data directly).
    HoldLocal {
        file_id: FileId,
        rel_path: RelPath,
        size: u64,
        #[serde(default)]
        is_dir: bool,
        reason: String,
    },
    /// Local deletion propagated to Google Drive Trash (`trashed = true`, never permanent delete).
    /// Must pass `SafetyGate` (`LocalToRemote`) before execution.
    TrashRemote {
        file_id: FileId,
        rel_path: RelPath,
        size: u64,
        is_dir: bool,
        is_stub: bool,
    },
    /// Create a new Drive folder for a local-only directory (executed only in `ReadWrite` mode).
    CreateRemoteDir {
        rel_path: RelPath,
        local_file_id: LocalFileId,
        parent_file_id: Option<FileId>,
        parent_rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
    },
    /// Local-only file discovered on disk; included in dry-run report, executed only in `ReadWrite` mode.
    UploadNew {
        rel_path: RelPath,
        local_file_id: LocalFileId,
        parent_file_id: Option<FileId>,
        parent_rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        size: u64,
        is_dir: bool,
    },
    /// Local edit to an already-synced file when remote has not changed (executed only in `ReadWrite` mode).
    UploadUpdate {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        local_file_id: LocalFileId,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        base_revision_id: Option<RevisionId>,
        size: u64,
    },
    /// Local move or rename (including case-only renames preserving `file_id`) when remote did not move.
    MoveOrRenameRemote {
        file_id: FileId,
        rel_path: RelPath,
        local_file_id: LocalFileId,
        old_parent_file_id: Option<FileId>,
        new_parent_file_id: Option<FileId>,
        new_parent_rel_path: RelPath,
        old_drive_name: String,
        new_drive_name: String,
        new_local_name: String,
        name_key: String,
        is_stub: bool,
        is_case_only: bool,
    },
    /// Both local and remote edited the same file with different content hashes:
    /// remote keeps original name; local becomes `name (conflicted copy, device, date).ext`
    /// and uploads as a new file in `ReadWrite` mode.
    ResolveEditConflict {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        conflicted_copy_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        remote_revision_id: RevisionId,
        expected_sha256: Option<String>,
        expected_md5: Option<String>,
        remote_size: u64,
        remote_modified_time: Option<Timestamp>,
        local_file_id: LocalFileId,
        local_size: u64,
    },
    /// Local file was edited while its Drive copy was trashed/deleted remotely:
    /// edit wins — keep local file, upload as new file in `ReadWrite` mode, record conflict.
    ResolveEditVsDelete {
        original_file_id: FileId,
        parent_file_id: Option<FileId>,
        parent_rel_path: RelPath,
        rel_path: RelPath,
        local_file_id: LocalFileId,
        drive_name: String,
        local_name: String,
        name_key: String,
        local_size: u64,
    },
    /// Local symlink skipped (never followed).
    SkipSymlink { rel_path: RelPath },
    /// Local folder shares a name with a detached Drive folder: leave unsynced and report why (#221).
    SkipDetachedCollision {
        rel_path: RelPath,
        folder_id: FileId,
    },
    /// A new local folder merges into the same-named excluded Drive folder `folder_id` (#79): its
    /// contents upload into it. Marks the merge so the Safety Gate can hold large ones (#81).
    /// `same_name_files` counts uploads sharing a name with an excluded file already there.
    MergeIntoExcluded {
        rel_path: RelPath,
        folder_id: FileId,
        same_name_files: u64,
    },
    /// Synced item moved locally into a detached folder: drop its `synced_node` row (and record a
    /// `Detached` selection rule without a local file ID when `set_detached_rule` is true so Drive
    /// never re-downloads it while moving the copy back out still uploads as new), leave Drive
    /// untouched, and record a Journal notice (#221).
    DetachSyncedItem {
        file_id: FileId,
        rel_path: RelPath,
        set_detached_rule: bool,
    },
    /// Both remote item (trashed/excluded) and local inode are already gone; remove the stale
    /// `synced_node` row so its `(parent, name_key)` slot never triggers UNIQUE constraint errors.
    PruneOrphanSynced { file_id: FileId },
}

#[derive(Debug, Clone)]
pub struct SyncPlan {
    pub ops: Vec<PlannedOp>,
    pub report: SyncPlanReport,
    pub queue_preview: QueueSnapshot,
}

#[derive(Debug, Clone)]
struct ProjectedRemote {
    item: RemoteItem,
    parent_file_id: Option<FileId>,
    rel_path: RelPath,
    assigned: AssignedName,
    is_dir: bool,
    stub_kind: Option<StubKind>,
    /// An excluded folder projected only because an included item lies below it.
    is_bridge: bool,
}

/// Pure planning function: computes the ordered operation plan and dry-run diff report.
pub fn plan(ctx: &PlanContext, state: &TreeState) -> SyncPlan {
    let synced_by_file: HashMap<&FileId, &SyncedNodeRow> =
        state.synced.iter().map(|s| (&s.file_id, s)).collect();
    let synced_by_local: HashMap<&LocalFileId, &SyncedNodeRow> =
        state.synced.iter().map(|s| (&s.local_file_id, s)).collect();
    let remote_by_id: HashMap<&FileId, &RemoteItem> =
        state.remote.iter().map(|r| (&r.id, r)).collect();
    let local_by_id: HashMap<&LocalFileId, &LocalNodeRow> = state
        .local
        .iter()
        .filter(|l| l.disappeared_at.is_none())
        .map(|l| (&l.local_file_id, l))
        .collect();
    let local_by_key_path: HashMap<Vec<String>, &LocalNodeRow> = state
        .local
        .iter()
        .filter(|l| l.disappeared_at.is_none())
        .map(|l| (normalized_path_key(&l.rel_path, &ctx.volume_rules), l))
        .collect();
    // Content match for moves that change the inode (copy then delete, another volume): new
    // unsynced files, and synced files whose inode is gone, by (SHA-256, size). Only a pair that
    // is unique on both sides counts as a move (#192). Ignored names (`report.pdf~`) never sync,
    // so they're never where a file went (#248).
    let mut new_by_content: HashMap<(&str, u64), Vec<&LocalNodeRow>> = HashMap::new();
    for l in local_by_id.values() {
        if l.kind == EntryKind::File
            && !synced_by_local.contains_key(&l.local_file_id)
            && l.rel_path
                .segments()
                .iter()
                .all(|seg| classify_ignore(seg) == IgnoreKind::NotIgnored)
            && let Some(sha) = l.sha256.as_deref()
        {
            new_by_content.entry((sha, l.size)).or_default().push(l);
        }
    }
    let mut gone_by_content: HashMap<(&str, u64), usize> = HashMap::new();
    for s in &state.synced {
        if !s.is_stub
            && !local_by_id.contains_key(&s.local_file_id)
            && let Some(sha) = s.content_sha256.as_deref()
        {
            *gone_by_content.entry((sha, s.size)).or_default() += 1;
        }
    }
    let disappeared_by_id: HashMap<&LocalFileId, Timestamp> = state
        .local
        .iter()
        .filter_map(|l| l.disappeared_at.map(|ts| (&l.local_file_id, ts)))
        .collect();

    // Folders marked on disk with a `detached=` xattr stay detached even after a database rebuild
    // (empty `selection_rules`), unless an explicit `Include` rule overrides them (#221).
    // Also resolve the current on-disk path of each detached folder (by persisted
    // `detached_local_file_id`, falling back to `detached=` tags) so detached bridge folders
    // follow local renames/moves for any explicitly `Include`d subfolders below them.
    let mut tag_detached_folder_ids: HashSet<FileId> = HashSet::new();
    let mut detached_local_path_by_id: HashMap<FileId, RelPath> = HashMap::new();
    for (folder_id, lid) in &state.detached_local_ids {
        if state.selection_rules.get(folder_id) != Some(&SelectionMode::Include)
            && let Some(loc) = local_by_id.get(lid)
        {
            detached_local_path_by_id.insert(folder_id.clone(), loc.rel_path.clone());
        }
    }
    for l in &state.local {
        if l.disappeared_at.is_none()
            && let Some(fid) = l.item_tag.as_deref().and_then(parse_detached_tag_folder_id)
            && state.selection_rules.get(&fid) != Some(&SelectionMode::Include)
        {
            detached_local_path_by_id
                .entry(fid.clone())
                .or_insert_with(|| l.rel_path.clone());
            tag_detached_folder_ids.insert(fid);
        }
    }

    // 1. Project effective included remote tree from root_folder_id.
    let (projected, detached_bridge_list) = project_remote_tree(
        ctx,
        state,
        &synced_by_file,
        &tag_detached_folder_ids,
        &detached_local_path_by_id,
    );
    let detached_bridges: HashMap<FileId, Vec<String>> = detached_bridge_list
        .iter()
        .map(|b| (b.file_id.clone(), b.path_key.clone()))
        .collect();
    let projected_by_id: HashMap<&FileId, &ProjectedRemote> =
        projected.iter().map(|p| (&p.item.id, p)).collect();

    // Explicitly `Include`d projected items (folders and files) override any `detached=` tag on
    // disk, and both they and projected `Exclude` bridges override any detached ancestor prefix
    // (e.g., an Included subfolder/file or Exclude bridge inside a Detached parent, #221).
    let explicitly_included_paths: HashSet<Vec<String>> = projected
        .iter()
        .filter(|p| state.selection_rules.get(&p.item.id) == Some(&SelectionMode::Include))
        .map(|p| normalized_path_key(&p.rel_path, &ctx.volume_rules))
        .collect();
    let mut included_override_prefixes: Vec<Vec<String>> = projected
        .iter()
        .filter(|p| {
            p.is_bridge || state.selection_rules.get(&p.item.id) == Some(&SelectionMode::Include)
        })
        .map(|p| normalized_path_key(&p.rel_path, &ctx.volume_rules))
        .collect();
    let tracked_detached_keys: Vec<Vec<String>> = detached_local_path_by_id
        .values()
        .map(|p| normalized_path_key(p, &ctx.volume_rules))
        .collect();
    // Pre-populate live local paths of explicitly `Include`d synced items and projected `Exclude`
    // bridges that stayed under their agreed detached parent (e.g. locally renamed, moved/renamed
    // on Drive, or under an intermediate `Detached`-inheriting bridge that Drive renamed/moved).
    // Computing these before Step 2 avoids BFS depth-order races when an inherited child moves to
    // a shallower Drive path in the same cycle (#221).
    for node in &projected {
        if !node.is_bridge
            && state.selection_rules.get(&node.item.id) != Some(&SelectionMode::Include)
        {
            continue;
        }
        let Some(synced) = synced_by_file.get(&node.item.id) else {
            continue;
        };
        let Some(loc) = local_by_id.get(&synced.local_file_id) else {
            continue;
        };
        let Some(pid) = synced.agreed_parent_file_id.as_ref() else {
            continue;
        };
        let loc_path_key = normalized_path_key(&loc.rel_path, &ctx.volume_rules);
        let loc_parent_key = &loc_path_key[..loc_path_key.len().saturating_sub(1)];
        let matched = detached_folder_local_key(
            pid,
            ctx,
            &remote_by_id,
            &detached_bridges,
            &detached_local_path_by_id,
        )
        .as_deref()
            == Some(loc_parent_key)
            || (!synced_by_file.contains_key(pid)
                && !detached_local_path_by_id.contains_key(pid)
                && ((projected_by_id.contains_key(pid)
                    && loc_parent_key.len()
                        > longest_prefix_match(loc_parent_key, &tracked_detached_keys)
                    && remote_by_id.get(pid).is_some_and(|r| {
                        let sanitized =
                            sanitize_drive_name(&r.name, None, &r.id, &ctx.volume_rules);
                        loc_parent_key.last() == Some(&name_key(&sanitized, &ctx.volume_rules))
                    }))
                    || nearest_tracked_detached_ancestor_key(
                        pid,
                        ctx,
                        &remote_by_id,
                        &detached_local_path_by_id,
                    )
                    .is_some_and(|anc_key| {
                        loc_parent_key.len() > anc_key.len()
                            && loc_parent_key.starts_with(&anc_key)
                            && longest_prefix_match(loc_parent_key, &tracked_detached_keys)
                                == anc_key.len()
                    })));
        if matched {
            included_override_prefixes.push(loc_path_key);
        }
    }

    // Collect normalized path keys of all detached local directories (from persisted
    // `detached_local_file_id`, detached bridge folders above explicitly `Include`d children, and
    // on-disk `detached=` tags, ignoring tags when the folder has an explicit `Include` rule) so
    // neither they nor items moved into them sync (#221). Skip a bridge path still occupied on
    // disk by a live synced entry so its pending `RenameLocal` can vacate the path first.
    let mut detached_prefixes_set: HashSet<Vec<String>> = detached_bridge_list
        .iter()
        .filter(|b| {
            !local_by_key_path
                .get(&b.path_key)
                .is_some_and(|l| synced_by_local.contains_key(&l.local_file_id))
        })
        .map(|b| b.path_key.clone())
        .collect();
    for path in detached_local_path_by_id.values() {
        detached_prefixes_set.insert(normalized_path_key(path, &ctx.volume_rules));
    }
    for l in &state.local {
        if l.disappeared_at.is_some() {
            continue;
        }
        let Some(tag) = l.item_tag.as_deref() else {
            continue;
        };
        if !tag.starts_with("detached=") {
            continue;
        }
        if parse_detached_tag_folder_id(tag)
            .is_some_and(|fid| state.selection_rules.get(&fid) == Some(&SelectionMode::Include))
        {
            continue;
        }
        let path_key = normalized_path_key(&l.rel_path, &ctx.volume_rules);
        if explicitly_included_paths.contains(&path_key) {
            continue;
        }
        detached_prefixes_set.insert(path_key);
    }
    let detached_prefixes: Vec<Vec<String>> = detached_prefixes_set.into_iter().collect();

    // Map normalized path -> FileId for all known projected & synced directories so we can
    // resolve parent FileIds for local moves and new uploads.
    let mut dir_id_by_path_key: HashMap<Vec<String>, FileId> = HashMap::new();
    dir_id_by_path_key.insert(Vec::new(), ctx.root_folder_id.clone());
    for node in &projected {
        if node.is_dir {
            dir_id_by_path_key.insert(
                normalized_path_key(&node.rel_path, &ctx.volume_rules),
                node.item.id.clone(),
            );
        }
    }
    for s in &state.synced {
        if projected_by_id.contains_key(&s.file_id)
            && let Some(loc) = local_by_id.get(&s.local_file_id)
            && is_dir_like(loc.kind)
        {
            dir_id_by_path_key.insert(
                normalized_path_key(&loc.rel_path, &ctx.volume_rules),
                s.file_id.clone(),
            );
        }
    }

    // Track excluded remote folders by (parent, name key) so a newly created local folder
    // colliding with one merges into it (its contents upload into the excluded Drive folder).
    // Detached Drive folders are tracked separately so a same-named local folder neither merges
    // into them nor creates a duplicate Drive folder (#221).
    // Also track every remote folder that has ANY excluded or detached non-trashed descendant
    // so we NEVER trash a remote parent containing unseen descendants.
    let mut excluded_folder_keys: HashMap<(FileId, String), FileId> = HashMap::new();
    let mut detached_remote_folder_keys: HashMap<(FileId, String), FileId> = HashMap::new();
    let mut excluded_file_keys: HashSet<(FileId, String)> = HashSet::new();
    let mut folders_with_unseen_descendants: HashSet<FileId> = HashSet::new();
    for item in &state.remote {
        if !item.trashed && !projected_by_id.contains_key(&item.id) {
            if is_drive_folder(&item.mime_type)
                && let Some(parent) = &item.parent_id
            {
                let eff = effective_folder_mode(
                    &item.id,
                    &remote_by_id,
                    &state.selection_rules,
                    &tag_detached_folder_ids,
                    &ctx.root_folder_id,
                );
                let key = (parent.clone(), name_key(&item.name, &ctx.volume_rules));
                if eff == SelectionMode::Detached {
                    detached_remote_folder_keys.insert(key, item.id.clone());
                } else {
                    excluded_folder_keys.insert(key, item.id.clone());
                }
            } else if let Some(parent) = &item.parent_id {
                excluded_file_keys
                    .insert((parent.clone(), name_key(&item.name, &ctx.volume_rules)));
            }
            let mut cur_parent = item.parent_id.as_ref();
            let mut guard = 0usize;
            while let Some(pid) = cur_parent {
                if !folders_with_unseen_descendants.insert(pid.clone()) || guard > 256 {
                    break;
                }
                cur_parent = remote_by_id.get(pid).and_then(|r| r.parent_id.as_ref());
                guard += 1;
            }
        }
    }

    let mut dir_creates = Vec::new();
    for bridge in &detached_bridge_list {
        let has_live_detached_id = state
            .detached_local_ids
            .get(&bridge.file_id)
            .is_some_and(|lid| local_by_id.contains_key(lid));
        let bind_detached_rule = state.selection_rules.get(&bridge.file_id)
            == Some(&SelectionMode::Detached)
            && !has_live_detached_id;
        let exists_as_dir = local_by_key_path.get(&bridge.path_key).is_some_and(|l| {
            is_dir_like(l.kind) && !synced_by_local.contains_key(&l.local_file_id)
        });
        if !exists_as_dir || bind_detached_rule {
            dir_creates.push(PlannedOp::EnsureDetachedBridge {
                file_id: bridge.file_id.clone(),
                parent_file_id: bridge.parent_file_id.clone(),
                rel_path: bridge.rel_path.clone(),
                bind_detached_rule,
            });
        }
    }
    let mut remote_dir_creates = Vec::new();
    let mut adoptions = Vec::new();
    let mut renames = Vec::new();
    let mut remote_moves = Vec::new();
    let mut transfers = Vec::new();
    let mut holds = Vec::new();
    let mut remote_trashes = Vec::new();
    let mut uploads = Vec::new();
    let mut skips = Vec::new();

    let mut matched_local_ids: HashSet<LocalFileId> = HashSet::new();
    // Remote IDs being detached in this cycle because their local copy moved into a detached
    // folder; used so children inherit the parent's new `Detached` rule instead of adding
    // redundant per-child rules or downloading concurrent remote additions (#221).
    let mut detaching_moved_ids: HashSet<FileId> = HashSet::new();
    let mut report = SyncPlanReport {
        generated_at: Some(ctx.now),
        ..SyncPlanReport::default()
    };

    // 2. Plan Drive <-> Local operations (and union adoptions on non-empty local roots).
    for node in &projected {
        let parent_detaching = node
            .parent_file_id
            .as_ref()
            .is_some_and(|p| detaching_moved_ids.contains(p));
        if node.assigned.was_disambiguated {
            report.disambiguation_count += 1;
        }
        let path_key = normalized_path_key(&node.rel_path, &ctx.volume_rules);

        if let Some(synced) = synced_by_file.get(&node.item.id) {
            matched_local_ids.insert(synced.local_file_id.clone());
            let mut inode_replaced = false;
            let current_local = match local_by_id.get(&synced.local_file_id).copied() {
                Some(loc) => Some(loc),
                None => {
                    // Save-by-rename detection: old inode gone, new file lives at exact same path
                    // and is not already owned by another synced item -> same Drive file!
                    if let Some(candidate) = local_by_key_path.get(&path_key).copied()
                        && !synced_by_local.contains_key(&candidate.local_file_id)
                        && ((node.is_dir && is_dir_like(candidate.kind))
                            || (!node.is_dir && candidate.kind == EntryKind::File))
                    {
                        matched_local_ids.insert(candidate.local_file_id.clone());
                        inode_replaced = true;
                        Some(candidate)
                    } else if let Some(key) = synced
                        .content_sha256
                        .as_deref()
                        .map(|sha| (sha, synced.size))
                        .filter(|_| !node.is_dir && node.stub_kind.is_none() && !synced.is_stub)
                        && gone_by_content.get(&key) == Some(&1)
                        && let Some([candidate]) = new_by_content.get(&key).map(Vec::as_slice)
                        && !matched_local_ids.contains(&candidate.local_file_id)
                    {
                        // Same bytes elsewhere: the planner below sees a local move (#192).
                        matched_local_ids.insert(candidate.local_file_id.clone());
                        Some(*candidate)
                    } else {
                        None
                    }
                }
            };

            // Determine remote move/rename vs local move/rename.
            let remote_moved = node.parent_file_id != synced.agreed_parent_file_id
                || node.item.name != synced.agreed_drive_name;

            let mut local_moved = false;
            // Where the file ends up after a move planned on this Mac: (parent, Drive name,
            // local name, name key, disambiguated). Follow-on ops record these, not the old ones.
            let mut post_move: Option<(Option<FileId>, String, String, String, bool)> = None;
            if let Some(loc) = current_local {
                let loc_path_key = normalized_path_key(&loc.rel_path, &ctx.volume_rules);
                if is_in_detached_subtree(
                    &loc_path_key,
                    &detached_prefixes,
                    &included_override_prefixes,
                ) {
                    detaching_moved_ids.insert(node.item.id.clone());
                    let set_detached_rule = !parent_detaching
                        || state.selection_rules.get(&node.item.id)
                            == Some(&SelectionMode::Include);
                    adoptions.push(PlannedOp::DetachSyncedItem {
                        file_id: node.item.id.clone(),
                        rel_path: loc.rel_path.clone(),
                        set_detached_rule,
                    });
                    continue;
                }

                // A cycle-breaking temp name left by a crash is our own half-done rename, not
                // the user's: finish it toward Drive's path instead of pushing it to Drive (#170).
                let in_cycle_temp = loc.disk_name.starts_with(CYCLE_TEMP_PREFIX);
                let loc_parent_rel = loc.rel_path.parent().unwrap_or_else(RelPath::root);
                let loc_parent_key = normalized_path_key(&loc_parent_rel, &ctx.volume_rules);
                let exp_parent_key = &path_key[..path_key.len().saturating_sub(1)];
                // An unprojected detached bridge parent (e.g. an intermediate `Detached`-inheriting
                // folder renamed or moved on Drive) has no `synced_node` of its own, so its synced
                // explicitly-Included child must move locally to the new projected path (#221).
                let unprojected_parent_moved = loc_parent_key != exp_parent_key
                    && is_under_prefix(&loc_parent_key, &detached_prefixes)
                    && node
                        .parent_file_id
                        .as_ref()
                        .is_some_and(|pid| !synced_by_file.contains_key(pid));
                if remote_moved || unprojected_parent_moved || in_cycle_temp {
                    // Remote wins move-vs-move (or remote-only move). The same path is not the
                    // same place when another folder sits there now: folders swapping names
                    // while their children swap folders must still move the children (#285).
                    let other_parent = dir_id_by_path_key
                        .get(&loc_parent_key)
                        .is_some_and(|id| Some(id) != node.parent_file_id.as_ref());
                    if loc_path_key != path_key
                        || loc.disk_name != node.assigned.local_name
                        || other_parent
                    {
                        renames.push(PlannedOp::RenameLocal {
                            file_id: node.item.id.clone(),
                            parent_file_id: node.parent_file_id.clone(),
                            from: loc.rel_path.clone(),
                            to: node.rel_path.clone(),
                            drive_name: node.item.name.clone(),
                            local_name: node.assigned.local_name.clone(),
                            name_key: node.assigned.name_key.clone(),
                            was_disambiguated: node.assigned.was_disambiguated,
                        });
                    } else if !in_cycle_temp && !synced.is_stub {
                        // Already where Drive has it: both sides renamed alike, or a crash came
                        // before the rename was recorded. Record it, or the stale row keeps
                        // making Drive "win" and undoes the next rename made here (#188).
                        // Content stays as last agreed, so a local edit is still seen.
                        adoptions.push(if node.is_dir {
                            PlannedOp::AdoptDir {
                                file_id: node.item.id.clone(),
                                parent_file_id: node.parent_file_id.clone(),
                                local_file_id: loc.local_file_id.clone(),
                                rel_path: node.rel_path.clone(),
                                drive_name: node.item.name.clone(),
                                local_name: node.assigned.local_name.clone(),
                                name_key: node.assigned.name_key.clone(),
                                was_disambiguated: node.assigned.was_disambiguated,
                            }
                        } else {
                            PlannedOp::AdoptFile {
                                file_id: node.item.id.clone(),
                                parent_file_id: node.parent_file_id.clone(),
                                local_file_id: loc.local_file_id.clone(),
                                rel_path: node.rel_path.clone(),
                                drive_name: node.item.name.clone(),
                                local_name: node.assigned.local_name.clone(),
                                name_key: node.assigned.name_key.clone(),
                                was_disambiguated: node.assigned.was_disambiguated,
                                sha256: synced.content_sha256.clone(),
                                md5: synced.content_md5.clone(),
                                revision_id: synced.revision_id.clone(),
                                size: synced.size,
                                mtime_nanos: synced.mtime_nanos,
                            }
                        });
                    }
                } else {
                    let loc_parent_file_id = dir_id_by_path_key
                        .get(&loc_parent_key)
                        .cloned()
                        .or_else(|| {
                            synced
                                .agreed_parent_file_id
                                .as_ref()
                                .filter(|pid| {
                                    detached_bridges
                                        .get(*pid)
                                        .is_some_and(|pk| pk == &loc_parent_key)
                                })
                                .cloned()
                        });
                    let parent_changed = loc_parent_file_id.is_some()
                        && loc_parent_file_id != synced.agreed_parent_file_id;
                    let name_changed = loc.disk_name != synced.agreed_local_name;

                    if parent_changed || name_changed {
                        local_moved = true;
                        let is_case_only = !parent_changed
                            && name_changed
                            && name_key(&loc.disk_name, &ctx.volume_rules) == synced.name_key;
                        // A pure move keeps the agreed Drive name: the local name may carry a
                        // disambiguation suffix or sanitized characters Drive never had (#127).
                        let new_drive_name = if name_changed {
                            local_name_to_drive_name(
                                &loc.disk_name,
                                if synced.is_stub { node.stub_kind } else { None },
                                &ctx.volume_rules,
                            )
                        } else {
                            synced.agreed_drive_name.clone()
                        };
                        post_move = Some((
                            if parent_changed {
                                loc_parent_file_id.clone()
                            } else {
                                synced.agreed_parent_file_id.clone()
                            },
                            new_drive_name.clone(),
                            loc.disk_name.clone(),
                            name_key(&loc.disk_name, &ctx.volume_rules),
                            !name_changed && synced.was_disambiguated,
                        ));
                        remote_moves.push(PlannedOp::MoveOrRenameRemote {
                            file_id: node.item.id.clone(),
                            rel_path: loc.rel_path.clone(),
                            local_file_id: loc.local_file_id.clone(),
                            old_parent_file_id: synced.agreed_parent_file_id.clone(),
                            new_parent_file_id: loc_parent_file_id,
                            new_parent_rel_path: loc_parent_rel,
                            old_drive_name: synced.agreed_drive_name.clone(),
                            new_drive_name,
                            new_local_name: loc.disk_name.clone(),
                            name_key: name_key(&loc.disk_name, &ctx.volume_rules),
                            is_stub: synced.is_stub,
                            is_case_only,
                        });
                    }
                }
            }

            // Determine remote vs local content edits for files, and handle missing/replaced items.
            // Only the owner may trash a My Drive item; in a Shared Drive nobody owns it and
            // canTrash decides. The executor applies the same rule to live metadata (#197, #246);
            // an item that may not be trashed is restored locally instead.
            let can_trash_remotely = ctx.sync_mode == ProfileSyncMode::ReadWrite
                && if state.shared_drive_items.contains(&node.item.id) {
                    node.item.can_trash
                } else {
                    node.item.owned_by_me
                };
            let disappearance_pending = ctx.sync_mode == ProfileSyncMode::ReadWrite
                && disappeared_by_id
                    .get(&synced.local_file_id)
                    .is_some_and(|since| {
                        ctx.now.duration_since(*since).as_secs() < LOCAL_DISAPPEARANCE_HOLD_SECS
                    });

            if node.is_dir {
                match current_local {
                    None if disappearance_pending => {
                        // Hold local disappearance for 30s so moves don't become delete + create.
                    }
                    None if can_trash_remotely
                        && !folders_with_unseen_descendants.contains(&node.item.id) =>
                    {
                        remote_trashes.push(PlannedOp::TrashRemote {
                            file_id: node.item.id.clone(),
                            rel_path: node.rel_path.clone(),
                            size: 0,
                            is_dir: true,
                            is_stub: false,
                        });
                    }
                    None => {
                        // ReadOnly, non-owner/non-trashable, or folder contains excluded/detached
                        // descendants (user never saw them): keep Drive folder alive and restore locally.
                        dir_creates.push(PlannedOp::CreateLocalDir {
                            file_id: node.item.id.clone(),
                            parent_file_id: node.parent_file_id.clone(),
                            rel_path: node.rel_path.clone(),
                            drive_name: node.item.name.clone(),
                            local_name: node.assigned.local_name.clone(),
                            name_key: node.assigned.name_key.clone(),
                            was_disambiguated: node.assigned.was_disambiguated,
                            conflicted_copy_path: None,
                        });
                        report.download_count += 1;
                    }
                    Some(loc) if inode_replaced => {
                        // Directory exists at the expected path under a new inode: adopt it so
                        // `synced_node.local_file_id` stays in sync with disk.
                        adoptions.push(PlannedOp::AdoptDir {
                            file_id: node.item.id.clone(),
                            parent_file_id: node.parent_file_id.clone(),
                            local_file_id: loc.local_file_id.clone(),
                            rel_path: node.rel_path.clone(),
                            drive_name: node.item.name.clone(),
                            local_name: node.assigned.local_name.clone(),
                            name_key: node.assigned.name_key.clone(),
                            was_disambiguated: node.assigned.was_disambiguated,
                        });
                        report.adopt_count += 1;
                    }
                    Some(_) => {}
                }
            } else {
                let effective_rel_path = if local_moved && !remote_moved {
                    current_local
                        .map(|l| l.rel_path.clone())
                        .unwrap_or_else(|| node.rel_path.clone())
                } else {
                    node.rel_path.clone()
                };

                if let Some(stub_kind) = node.stub_kind {
                    if current_local.is_none() && disappearance_pending {
                        // Hold disappearance for 30s before trashing Drive document.
                    } else if current_local.is_none()
                        && can_trash_remotely
                        && synced.agreed_drive_name == node.item.name
                    {
                        remote_trashes.push(PlannedOp::TrashRemote {
                            file_id: node.item.id.clone(),
                            rel_path: node.rel_path.clone(),
                            size: synced.size,
                            is_dir: false,
                            is_stub: true,
                        });
                    } else {
                        let stub_tampered = current_local
                            .map(|l| l.size != synced.size || l.mtime_nanos != synced.mtime_nanos)
                            .unwrap_or(true);
                        if !synced.is_stub
                            || synced.agreed_drive_name != node.item.name
                            || stub_tampered
                        {
                            transfers.push(PlannedOp::WriteLocalStub {
                                file_id: node.item.id.clone(),
                                parent_file_id: node.parent_file_id.clone(),
                                rel_path: effective_rel_path,
                                drive_name: node.item.name.clone(),
                                local_name: node.assigned.local_name.clone(),
                                name_key: node.assigned.name_key.clone(),
                                was_disambiguated: node.assigned.was_disambiguated,
                                stub_kind,
                                resource_key: node.item.resource_key.clone(),
                                shortcut_target_id: node.item.shortcut_target_id.clone(),
                                replacing_existing: current_local.is_some(),
                                conflicted_copy_path: None,
                            });
                            report.download_count += 1;
                        }
                    }
                } else {
                    let (op_parent, op_drive_name, op_local_name, op_name_key, op_disamb) =
                        post_move.clone().unwrap_or_else(|| {
                            (
                                node.parent_file_id.clone(),
                                node.item.name.clone(),
                                node.assigned.local_name.clone(),
                                node.assigned.name_key.clone(),
                                node.assigned.was_disambiguated,
                            )
                        });
                    let remote_changed = content_differs_from_synced(&node.item, synced);
                    let local_changed = current_local
                        .map(|loc| local_content_differs_from_synced(loc, synced))
                        .unwrap_or(false);

                    match (current_local, local_changed, remote_changed) {
                        (None, _, _) if disappearance_pending => {
                            // Hold local disappearance for 30s before trashing on Drive.
                        }
                        (None, _, false) if can_trash_remotely => {
                            remote_trashes.push(PlannedOp::TrashRemote {
                                file_id: node.item.id.clone(),
                                rel_path: node.rel_path.clone(),
                                size: synced.size,
                                is_dir: false,
                                is_stub: false,
                            });
                        }
                        (None, _, _) => {
                            // ReadOnly, non-owner/non-trashable, or Delete vs Edit (edit wins):
                            // restore/re-download from Drive.
                            let rev = node
                                .item
                                .head_revision_id
                                .clone()
                                .unwrap_or_else(|| RevisionId("head".into()));
                            let size = node.item.size.unwrap_or(0);
                            transfers.push(PlannedOp::DownloadNew {
                                file_id: node.item.id.clone(),
                                parent_file_id: op_parent.clone(),
                                rel_path: node.rel_path.clone(),
                                drive_name: op_drive_name.clone(),
                                local_name: op_local_name.clone(),
                                name_key: op_name_key.clone(),
                                was_disambiguated: op_disamb,
                                revision_id: rev,
                                expected_sha256: node.item.sha256.clone(),
                                expected_md5: node.item.md5.clone(),
                                size,
                                modified_time: node.item.modified_time,
                            });
                            report.download_count += 1;
                            report.download_bytes += size;
                        }
                        (Some(loc), true, true) => {
                            if hashes_match(&node.item, loc) {
                                // Same hash on both sides: record synced, transfer nothing.
                                adoptions.push(PlannedOp::AdoptFile {
                                    file_id: node.item.id.clone(),
                                    parent_file_id: op_parent.clone(),
                                    local_file_id: loc.local_file_id.clone(),
                                    rel_path: effective_rel_path,
                                    drive_name: op_drive_name.clone(),
                                    local_name: op_local_name.clone(),
                                    name_key: op_name_key.clone(),
                                    was_disambiguated: op_disamb,
                                    sha256: node.item.sha256.clone().or(loc.sha256.clone()),
                                    md5: node.item.md5.clone().or(loc.md5.clone()),
                                    revision_id: node.item.head_revision_id.clone(),
                                    size: loc.size,
                                    mtime_nanos: loc.mtime_nanos,
                                });
                                report.adopt_count += 1;
                            } else {
                                // Edit vs Edit (different hash): remote keeps name, local becomes conflicted copy.
                                let conflict_path = conflicted_copy_path(
                                    &effective_rel_path,
                                    &ctx.device_name,
                                    ctx.now,
                                    ctx.volume_rules.max_name_bytes,
                                );
                                let rev = node
                                    .item
                                    .head_revision_id
                                    .clone()
                                    .unwrap_or_else(|| RevisionId("head".into()));
                                let remote_size = node.item.size.unwrap_or(0);
                                transfers.push(PlannedOp::ResolveEditConflict {
                                    file_id: node.item.id.clone(),
                                    parent_file_id: op_parent.clone(),
                                    rel_path: effective_rel_path,
                                    conflicted_copy_path: conflict_path,
                                    drive_name: op_drive_name.clone(),
                                    local_name: op_local_name.clone(),
                                    name_key: op_name_key.clone(),
                                    was_disambiguated: op_disamb,
                                    remote_revision_id: rev,
                                    expected_sha256: node.item.sha256.clone(),
                                    expected_md5: node.item.md5.clone(),
                                    remote_size,
                                    remote_modified_time: node.item.modified_time,
                                    local_file_id: loc.local_file_id.clone(),
                                    local_size: loc.size,
                                });
                                report.conflict_count += 1;
                                report.download_count += 1;
                                report.download_bytes += remote_size;
                                report.upload_count += 1;
                                report.upload_bytes += loc.size;
                            }
                        }
                        (Some(_), false, true) => {
                            let rev = node
                                .item
                                .head_revision_id
                                .clone()
                                .unwrap_or_else(|| RevisionId("head".into()));
                            let size = node.item.size.unwrap_or(0);
                            transfers.push(PlannedOp::DownloadReplace {
                                file_id: node.item.id.clone(),
                                parent_file_id: op_parent.clone(),
                                rel_path: effective_rel_path,
                                drive_name: op_drive_name.clone(),
                                local_name: op_local_name.clone(),
                                name_key: op_name_key.clone(),
                                was_disambiguated: op_disamb,
                                revision_id: rev,
                                expected_sha256: node.item.sha256.clone(),
                                expected_md5: node.item.md5.clone(),
                                base_sha256: synced.content_sha256.clone(),
                                base_md5: synced.content_md5.clone(),
                                size,
                                modified_time: node.item.modified_time,
                            });
                            report.download_count += 1;
                            report.download_bytes += size;
                        }
                        (Some(loc), true, false) => {
                            if hashes_match(&node.item, loc) {
                                // Only mtime/inode changed; content matches remote -> adopt with zero transfer.
                                adoptions.push(PlannedOp::AdoptFile {
                                    file_id: node.item.id.clone(),
                                    parent_file_id: op_parent.clone(),
                                    local_file_id: loc.local_file_id.clone(),
                                    rel_path: effective_rel_path,
                                    drive_name: op_drive_name.clone(),
                                    local_name: op_local_name.clone(),
                                    name_key: op_name_key.clone(),
                                    was_disambiguated: op_disamb,
                                    sha256: node.item.sha256.clone().or(loc.sha256.clone()),
                                    md5: node.item.md5.clone().or(loc.md5.clone()),
                                    revision_id: node.item.head_revision_id.clone(),
                                    size: loc.size,
                                    mtime_nanos: loc.mtime_nanos,
                                });
                                report.adopt_count += 1;
                            } else {
                                uploads.push(PlannedOp::UploadUpdate {
                                    file_id: node.item.id.clone(),
                                    parent_file_id: op_parent.clone(),
                                    rel_path: effective_rel_path,
                                    local_file_id: loc.local_file_id.clone(),
                                    drive_name: op_drive_name.clone(),
                                    local_name: op_local_name.clone(),
                                    name_key: op_name_key.clone(),
                                    was_disambiguated: op_disamb,
                                    base_revision_id: synced.revision_id.clone(),
                                    size: loc.size,
                                });
                                report.upload_count += 1;
                                report.upload_bytes += loc.size;
                            }
                        }
                        (Some(loc), false, false) if inode_replaced => {
                            adoptions.push(PlannedOp::AdoptFile {
                                file_id: node.item.id.clone(),
                                parent_file_id: op_parent.clone(),
                                local_file_id: loc.local_file_id.clone(),
                                rel_path: effective_rel_path,
                                drive_name: op_drive_name.clone(),
                                local_name: op_local_name.clone(),
                                name_key: op_name_key.clone(),
                                was_disambiguated: op_disamb,
                                sha256: node.item.sha256.clone().or(loc.sha256.clone()),
                                md5: node.item.md5.clone().or(loc.md5.clone()),
                                revision_id: node.item.head_revision_id.clone(),
                                size: loc.size,
                                mtime_nanos: loc.mtime_nanos,
                            });
                            report.adopt_count += 1;
                        }
                        (Some(_), false, false) => {}
                    }
                }
            }
            continue;
        }

        // Skip downloading new remote children inside a folder being detached in this cycle (#221).
        if parent_detaching {
            if node.is_dir {
                detaching_moved_ids.insert(node.item.id.clone());
            }
            continue;
        }

        // Not yet in `synced_node`: check if an existing file/dir already lives at this path (non-empty local dir!).
        // A local entry a synced item still owns is not a candidate: Drive renamed that item and
        // reused its old name, and the rename below frees the path (#244).
        let unowned_local = local_by_key_path
            .get(&path_key)
            .copied()
            .filter(|l| !synced_by_local.contains_key(&l.local_file_id));
        if let Some(existing_local) = unowned_local {
            matched_local_ids.insert(existing_local.local_file_id.clone());
            if node.is_dir && is_dir_like(existing_local.kind) {
                adoptions.push(PlannedOp::AdoptDir {
                    file_id: node.item.id.clone(),
                    parent_file_id: node.parent_file_id.clone(),
                    local_file_id: existing_local.local_file_id.clone(),
                    rel_path: node.rel_path.clone(),
                    drive_name: node.item.name.clone(),
                    local_name: node.assigned.local_name.clone(),
                    name_key: node.assigned.name_key.clone(),
                    was_disambiguated: node.assigned.was_disambiguated,
                });
                report.adopt_count += 1;
                continue;
            }

            if !node.is_dir
                && node.stub_kind.is_none()
                && existing_local.kind == EntryKind::File
                && hashes_match(&node.item, existing_local)
            {
                adoptions.push(PlannedOp::AdoptFile {
                    file_id: node.item.id.clone(),
                    parent_file_id: node.parent_file_id.clone(),
                    local_file_id: existing_local.local_file_id.clone(),
                    rel_path: node.rel_path.clone(),
                    drive_name: node.item.name.clone(),
                    local_name: node.assigned.local_name.clone(),
                    name_key: node.assigned.name_key.clone(),
                    was_disambiguated: node.assigned.was_disambiguated,
                    sha256: node.item.sha256.clone().or(existing_local.sha256.clone()),
                    md5: node.item.md5.clone().or(existing_local.md5.clone()),
                    revision_id: node.item.head_revision_id.clone(),
                    size: existing_local.size,
                    mtime_nanos: existing_local.mtime_nanos,
                });
                report.adopt_count += 1;
                continue;
            }

            // Different content at the same path on initial merge -> conflict (never overwrite!).
            if !node.is_dir && node.stub_kind.is_none() {
                let conflict_path = conflicted_copy_path(
                    &node.rel_path,
                    &ctx.device_name,
                    ctx.now,
                    ctx.volume_rules.max_name_bytes,
                );
                let rev = node
                    .item
                    .head_revision_id
                    .clone()
                    .unwrap_or_else(|| RevisionId("head".into()));
                let size = node.item.size.unwrap_or(0);
                transfers.push(PlannedOp::ResolveInitialConflict {
                    file_id: node.item.id.clone(),
                    parent_file_id: node.parent_file_id.clone(),
                    rel_path: node.rel_path.clone(),
                    conflicted_copy_path: conflict_path,
                    drive_name: node.item.name.clone(),
                    local_name: node.assigned.local_name.clone(),
                    name_key: node.assigned.name_key.clone(),
                    was_disambiguated: node.assigned.was_disambiguated,
                    revision_id: rev,
                    expected_sha256: node.item.sha256.clone(),
                    expected_md5: node.item.md5.clone(),
                    size,
                    modified_time: node.item.modified_time,
                });
                report.conflict_count += 1;
                report.download_count += 1;
                report.download_bytes += size;
                continue;
            }
        }

        // Fresh remote item. An unsynced local item still at its path here is a folder-vs-file
        // or Google-file-vs-file clash: it moves to a conflicted copy and Drive keeps the name,
        // as for two files (#151).
        let conflicted_copy = unowned_local.is_some().then(|| {
            conflicted_copy_path(
                &node.rel_path,
                &ctx.device_name,
                ctx.now,
                ctx.volume_rules.max_name_bytes,
            )
        });
        if conflicted_copy.is_some() {
            report.conflict_count += 1;
        }
        if node.is_dir {
            dir_creates.push(PlannedOp::CreateLocalDir {
                file_id: node.item.id.clone(),
                parent_file_id: node.parent_file_id.clone(),
                rel_path: node.rel_path.clone(),
                drive_name: node.item.name.clone(),
                local_name: node.assigned.local_name.clone(),
                name_key: node.assigned.name_key.clone(),
                was_disambiguated: node.assigned.was_disambiguated,
                conflicted_copy_path: conflicted_copy,
            });
            report.download_count += 1;
        } else if let Some(stub_kind) = node.stub_kind {
            transfers.push(PlannedOp::WriteLocalStub {
                file_id: node.item.id.clone(),
                parent_file_id: node.parent_file_id.clone(),
                rel_path: node.rel_path.clone(),
                drive_name: node.item.name.clone(),
                local_name: node.assigned.local_name.clone(),
                name_key: node.assigned.name_key.clone(),
                was_disambiguated: node.assigned.was_disambiguated,
                stub_kind,
                resource_key: node.item.resource_key.clone(),
                shortcut_target_id: node.item.shortcut_target_id.clone(),
                replacing_existing: false,
                conflicted_copy_path: conflicted_copy,
            });
            report.download_count += 1;
        } else {
            let rev = node
                .item
                .head_revision_id
                .clone()
                .unwrap_or_else(|| RevisionId("head".into()));
            let size = node.item.size.unwrap_or(0);
            transfers.push(PlannedOp::DownloadNew {
                file_id: node.item.id.clone(),
                parent_file_id: node.parent_file_id.clone(),
                rel_path: node.rel_path.clone(),
                drive_name: node.item.name.clone(),
                local_name: node.assigned.local_name.clone(),
                name_key: node.assigned.name_key.clone(),
                was_disambiguated: node.assigned.was_disambiguated,
                revision_id: rev,
                expected_sha256: node.item.sha256.clone(),
                expected_md5: node.item.md5.clone(),
                size,
                modified_time: node.item.modified_time,
            });
            report.download_count += 1;
            report.download_bytes += size;
        }
    }

    // 3. Plan HoldLocal OR ResolveEditVsDelete for synced items that disappeared / were trashed / excluded remotely.
    for synced in &state.synced {
        if !projected_by_id.contains_key(&synced.file_id) {
            // Save-by-rename: the old inode is gone but an unclaimed file sits where this one was
            // (its synced parent's local path + agreed name), so it is the same file (#148).
            let saved_by_rename = || {
                let parent_path = match &synced.agreed_parent_file_id {
                    Some(p) if *p == ctx.root_folder_id => RelPath::root(),
                    Some(p) => {
                        let parent = synced_by_file.get(p)?;
                        local_by_id.get(&parent.local_file_id)?.rel_path.clone()
                    }
                    None => RelPath::root(),
                };
                let key = normalized_path_key(
                    &parent_path.join(&synced.agreed_local_name),
                    &ctx.volume_rules,
                );
                local_by_key_path.get(&key).copied().filter(|c| {
                    c.kind == EntryKind::File
                        && !synced_by_local.contains_key(&c.local_file_id)
                        && !matched_local_ids.contains(&c.local_file_id)
                })
            };
            if let Some(local) = local_by_id
                .get(&synced.local_file_id)
                .copied()
                .or_else(saved_by_rename)
            {
                // Mark as matched so Step 4 never treats a remotely-trashed/excluded synced item
                // (or one waiting on Safety Gate review) as a brand-new local file/folder to re-upload.
                matched_local_ids.insert(local.local_file_id.clone());
                let loc_path_key = normalized_path_key(&local.rel_path, &ctx.volume_rules);
                if is_in_detached_subtree(
                    &loc_path_key,
                    &detached_prefixes,
                    &included_override_prefixes,
                ) {
                    adoptions.push(PlannedOp::DetachSyncedItem {
                        file_id: synced.file_id.clone(),
                        rel_path: local.rel_path.clone(),
                        set_detached_rule: false,
                    });
                    continue;
                }
                let remotely_trashed_or_gone =
                    trashed_or_gone(&remote_by_id, &synced.file_id, &ctx.root_folder_id);
                let locally_edited = local.kind == EntryKind::File
                    && !synced.is_stub
                    && local_content_differs_from_synced(local, synced);

                if remotely_trashed_or_gone && locally_edited {
                    // Edit vs Delete: edit wins -> preserve local file, upload as new file in ReadWrite mode,
                    // and record conflict so user knows edit won and can delete again if desired.
                    let parent_rel = local.rel_path.parent().unwrap_or_else(RelPath::root);
                    let parent_key = normalized_path_key(&parent_rel, &ctx.volume_rules);
                    // A parent trashed on Drive is created again in step 4; the executor then
                    // finds it by path.
                    let parent_file_id =
                        dir_id_by_path_key.get(&parent_key).cloned().or_else(|| {
                            synced
                                .agreed_parent_file_id
                                .clone()
                                .filter(|p| !trashed_or_gone(&remote_by_id, p, &ctx.root_folder_id))
                        });
                    let drive_name =
                        local_name_to_drive_name(&local.disk_name, None, &ctx.volume_rules);
                    uploads.push(PlannedOp::ResolveEditVsDelete {
                        original_file_id: synced.file_id.clone(),
                        parent_file_id,
                        parent_rel_path: parent_rel,
                        rel_path: local.rel_path.clone(),
                        local_file_id: local.local_file_id.clone(),
                        drive_name,
                        local_name: local.disk_name.clone(),
                        name_key: name_key(&local.disk_name, &ctx.volume_rules),
                        local_size: local.size,
                    });
                    report.conflict_count += 1;
                    report.upload_count += 1;
                    report.upload_bytes += local.size;
                } else {
                    let shared_revoked = remotely_trashed_or_gone
                        && remote_by_id
                            .get(&synced.file_id)
                            .map(|r| !r.owned_by_me)
                            .unwrap_or(false);
                    let reason = if shared_revoked {
                        "shared_access_revoked"
                    } else {
                        "remote_deleted_or_excluded"
                    };
                    holds.push(PlannedOp::HoldLocal {
                        file_id: synced.file_id.clone(),
                        rel_path: local.rel_path.clone(),
                        size: local.size,
                        is_dir: is_dir_like(local.kind),
                        reason: reason.into(),
                    });
                }
            } else {
                // Both remote (trashed/excluded) and local inode are gone: prune the stale
                // `synced_node` row before any uploads so `(parent, name_key)` stays clean.
                adoptions.push(PlannedOp::PruneOrphanSynced {
                    file_id: synced.file_id.clone(),
                });
            }
        }
    }
    // A folder on the way to an edit-vs-delete conflict stays on this Mac and is created again on
    // Drive by step 4, so the winning edit isn't swept into Holding with it (#148).
    let conflict_keys: Vec<Vec<String>> = uploads
        .iter()
        .filter_map(|op| match op {
            PlannedOp::ResolveEditVsDelete { rel_path, .. } => {
                Some(normalized_path_key(rel_path, &ctx.volume_rules))
            }
            _ => None,
        })
        .collect();
    holds.retain(|op| {
        let PlannedOp::HoldLocal {
            file_id,
            rel_path,
            is_dir: true,
            ..
        } = op
        else {
            return true;
        };
        let key = normalized_path_key(rel_path, &ctx.volume_rules);
        if !conflict_keys
            .iter()
            .any(|c| c.len() > key.len() && c.starts_with(&key))
        {
            return true;
        }
        if let Some(loc) = local_by_key_path.get(&key) {
            matched_local_ids.remove(&loc.local_file_id);
        }
        adoptions.push(PlannedOp::PruneOrphanSynced {
            file_id: file_id.clone(),
        });
        false
    });
    // Sort holds bottom-up (deepest path first).
    holds.sort_by(|a, b| {
        let da = op_depth(a);
        let db = op_depth(b);
        db.cmp(&da)
    });

    // 4. Discover local-only files & folders (non-empty local directory / new local files).
    // Newly created local items directly inside the sync root are always eligible for upload
    // even when `root_folder_id` carries an `Exclude` rule for selective sync (which prevents
    // unselected remote top-level folders from downloading). When uploaded under an excluded
    // parent, the executor persists `SelectionMode::Include` on the newly created Drive item so
    // subsequent sync cycles keep it synced.
    let mut pending_new_dir_keys: HashSet<Vec<String>> = HashSet::new();
    // Excluded folder id -> index of its `MergeIntoExcluded` marker in `skips`.
    let mut merge_markers: HashMap<FileId, usize> = HashMap::new();
    let bridges: HashSet<&FileId> = projected
        .iter()
        .filter(|p| p.is_bridge)
        .map(|p| &p.item.id)
        .collect();

    let mut local_only: Vec<&LocalNodeRow> = state
        .local
        .iter()
        .filter(|l| l.disappeared_at.is_none() && !matched_local_ids.contains(&l.local_file_id))
        .collect();
    local_only.sort_by(|a, b| {
        a.rel_path
            .segments()
            .len()
            .cmp(&b.rel_path.segments().len())
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    for loc in local_only {
        if loc
            .rel_path
            .segments()
            .iter()
            .any(|seg| classify_ignore(seg) != IgnoreKind::NotIgnored)
        {
            report.skipped_count += 1;
            continue;
        }
        let loc_path_key = normalized_path_key(&loc.rel_path, &ctx.volume_rules);
        if is_in_detached_subtree(
            &loc_path_key,
            &detached_prefixes,
            &included_override_prefixes,
        ) {
            report.skipped_count += 1;
            continue;
        }
        if loc.kind == EntryKind::Symlink {
            skips.push(PlannedOp::SkipSymlink {
                rel_path: loc.rel_path.clone(),
            });
            report.skipped_count += 1;
            continue;
        }

        let orig_parent_rel = loc.rel_path.parent().unwrap_or_else(RelPath::root);
        let orig_parent_key = normalized_path_key(&orig_parent_rel, &ctx.volume_rules);
        // Upload items whose parent is the sync root, a known synced/projected folder,
        // or a newly created local directory queued for upload in this same pass.
        let parent_included = orig_parent_key.is_empty()
            || dir_id_by_path_key.contains_key(&orig_parent_key)
            || pending_new_dir_keys.contains(&orig_parent_key);
        if !parent_included {
            report.skipped_count += 1;
            continue;
        }

        let parent_file_id = dir_id_by_path_key.get(&orig_parent_key).cloned();
        // New items in a bridge still go into a folder the user unchecked: count them for the
        // merge guard like the first merge was (#174).
        if let Some(pid) = &parent_file_id
            && bridges.contains(pid)
            && !merge_markers.contains_key(pid)
        {
            merge_markers.insert(pid.clone(), skips.len());
            skips.push(PlannedOp::MergeIntoExcluded {
                rel_path: orig_parent_rel.clone(),
                folder_id: pid.clone(),
                same_name_files: 0,
            });
        }
        let parent_rel = orig_parent_rel;
        let local_name = loc.disk_name.clone();
        let rel_path = loc.rel_path.clone();

        // A new local folder sharing a name with a detached Drive folder is left unsynced (neither
        // merged into the detached Drive folder nor uploaded as a duplicate Drive folder, #221).
        if is_dir_like(loc.kind)
            && let Some(ref pid) = parent_file_id
            && let Some(detached_id) = detached_remote_folder_keys
                .get(&(pid.clone(), name_key(&local_name, &ctx.volume_rules)))
        {
            skips.push(PlannedOp::SkipDetachedCollision {
                rel_path,
                folder_id: detached_id.clone(),
            });
            report.skipped_count += 1;
            continue;
        }

        // Selective sync merge: a new local folder created where an excluded Drive folder lives
        // maps onto that folder, so its contents upload into it (each upload is granted an
        // `Include` rule by the executor) without downloading the folder's excluded contents.
        if is_dir_like(loc.kind)
            && let Some(ref pid) = parent_file_id
            && let Some(excluded_id) =
                excluded_folder_keys.get(&(pid.clone(), name_key(&local_name, &ctx.volume_rules)))
        {
            dir_id_by_path_key.insert(loc_path_key, excluded_id.clone());
            merge_markers.insert(excluded_id.clone(), skips.len());
            skips.push(PlannedOp::MergeIntoExcluded {
                rel_path: rel_path.clone(),
                folder_id: excluded_id.clone(),
                same_name_files: 0,
            });
            continue;
        }

        let drive_name = local_name_to_drive_name(&local_name, None, &ctx.volume_rules);
        let nk = name_key(&local_name, &ctx.volume_rules);

        if is_dir_like(loc.kind) {
            pending_new_dir_keys.insert(loc_path_key);
            remote_dir_creates.push(PlannedOp::CreateRemoteDir {
                rel_path,
                local_file_id: loc.local_file_id.clone(),
                parent_file_id,
                parent_rel_path: parent_rel,
                drive_name,
                local_name,
                name_key: nk,
            });
            report.upload_count += 1;
        } else {
            // Drive keeps both files; the excluded one stays in the cloud, so report it (#81).
            if let Some(pid) = &parent_file_id
                && let Some(&idx) = merge_markers.get(pid)
                && excluded_file_keys.contains(&(pid.clone(), nk.clone()))
                && let PlannedOp::MergeIntoExcluded {
                    same_name_files, ..
                } = &mut skips[idx]
            {
                *same_name_files += 1;
            }
            uploads.push(PlannedOp::UploadNew {
                rel_path,
                local_file_id: loc.local_file_id.clone(),
                parent_file_id,
                parent_rel_path: parent_rel,
                drive_name,
                local_name,
                name_key: nk,
                size: loc.size,
                is_dir: false,
            });
            report.upload_count += 1;
            report.upload_bytes += loc.size;
        }
    }

    // Dependency order: local parents first (top-down), adoptions, cycle-broken local renames
    // new remote dirs, remote moves, holds & remote trashes bottom-up, downloads & conflicts,
    // uploads. Deletions go before transfers so an approved Safety Gate hold runs in the next
    // slice instead of waiting behind a long download backlog (the agent re-plans every slice,
    // which used up the approval and re-opened the hold), and a name freed by a deletion is
    // free before a transfer reuses it.
    dir_creates.sort_by_key(op_depth);
    remote_dir_creates.sort_by_key(op_depth);
    // Group macOS bundle/package child operations contiguously so a package's changes apply as one group.
    transfers.sort_by_key(package_group_key);
    uploads.sort_by_key(package_group_key);
    remote_trashes.sort_by_key(|a| std::cmp::Reverse(op_depth(a)));
    let renames = break_local_rename_cycles(renames, &ctx.volume_rules);
    // A hold that frees a rename's target runs just before that rename; other holds stay after
    // the renames, so a held folder never sweeps up a child that is being moved out (#151).
    let rename_targets: HashSet<Vec<String>> = renames
        .iter()
        .filter_map(|op| match op {
            PlannedOp::RenameLocal { to, .. } => Some(normalized_path_key(to, &ctx.volume_rules)),
            _ => None,
        })
        .collect();
    let (freeing_holds, holds): (Vec<PlannedOp>, Vec<PlannedOp>) =
        holds.into_iter().partition(|op| match op {
            PlannedOp::HoldLocal { rel_path, .. } => {
                rename_targets.contains(&normalized_path_key(rel_path, &ctx.volume_rules))
            }
            _ => false,
        });
    let freed: HashSet<Vec<String>> = freeing_holds
        .iter()
        .filter_map(|op| match op {
            PlannedOp::HoldLocal { rel_path, .. } => {
                Some(normalized_path_key(rel_path, &ctx.volume_rules))
            }
            _ => None,
        })
        .collect();
    // A rename into a freed name waits for the hold, and so does every rename into a name that
    // one of those waiting renames vacates, transitively (a chain `c -> b`, `b -> a`, #247).
    // A rename out of a held path never waits: it must leave before the hold sweeps it (#151).
    let held: Vec<Vec<String>> = freed.iter().cloned().collect();
    let mut waits = vec![false; renames.len()];
    let mut targets_to_free = freed;
    let mut changed = true;
    while changed {
        changed = false;
        for (i, op) in renames.iter().enumerate() {
            if let PlannedOp::RenameLocal { from, to, .. } = op
                && !waits[i]
                && targets_to_free.contains(&normalized_path_key(to, &ctx.volume_rules))
                && !is_under_prefix(&normalized_path_key(from, &ctx.volume_rules), &held)
            {
                waits[i] = true;
                targets_to_free.insert(normalized_path_key(from, &ctx.volume_rules));
                changed = true;
            }
        }
    }
    let (mut ordered, mut renames_into_freed) = (Vec::new(), Vec::new());
    for (idx, (wait, op)) in waits.into_iter().zip(renames).enumerate() {
        // Out of a held path into a name a hold frees: leave through a temp name before the
        // holds, and take the freed name after them (#284).
        let needs_both = matches!(&op, PlannedOp::RenameLocal { to, .. }
            if !wait && targets_to_free.contains(&normalized_path_key(to, &ctx.volume_rules)));
        if needs_both {
            let (first, second) = via_temp_name(op, idx, &ctx.volume_rules);
            ordered.push(first);
            renames_into_freed.push(second);
        } else if wait {
            renames_into_freed.push(op);
        } else {
            ordered.push(op);
        }
    }
    let before_holds = ordered.len();
    // Rebase on the final order, holds aside: they don't move anything a rename depends on.
    ordered.append(&mut renames_into_freed);
    let mut renames = rebase_nested_renames(ordered, &ctx.volume_rules);
    let renames_into_freed = renames.split_off(before_holds);

    let mut ops = Vec::with_capacity(
        dir_creates.len()
            + remote_dir_creates.len()
            + adoptions.len()
            + renames.len()
            + remote_moves.len()
            + transfers.len()
            + uploads.len()
            + holds.len()
            + remote_trashes.len()
            + skips.len(),
    );
    ops.extend(dir_creates);
    ops.extend(adoptions);
    ops.extend(renames);
    ops.extend(freeing_holds);
    ops.extend(renames_into_freed);
    // Moves into existing folders go first, so a name they free is free before a new folder takes
    // it (#186); moves into a folder created in this plan wait for it.
    let (moves_into_new, moves_into_existing): (Vec<PlannedOp>, Vec<PlannedOp>) =
        remote_moves.into_iter().partition(|op| {
            matches!(
                op,
                PlannedOp::MoveOrRenameRemote {
                    new_parent_file_id: None,
                    ..
                }
            )
        });
    ops.extend(moves_into_existing);
    ops.extend(remote_dir_creates);
    ops.extend(moves_into_new);
    ops.extend(holds);
    ops.extend(remote_trashes);
    ops.extend(transfers);
    ops.extend(uploads);
    ops.extend(skips);

    let queue_preview = QueueSnapshot {
        paused: false,
        queued_downloads: report.download_count,
        queued_download_bytes: report.download_bytes,
        queued_uploads: if ctx.sync_mode == ProfileSyncMode::ReadWrite {
            report.upload_count
        } else {
            0
        },
        queued_upload_bytes: if ctx.sync_mode == ProfileSyncMode::ReadWrite {
            report.upload_bytes
        } else {
            0
        },
        queued_metadata_ops: if ctx.sync_mode == ProfileSyncMode::ReadWrite {
            ops.iter()
                .filter(|o| matches!(o, PlannedOp::MoveOrRenameRemote { .. }))
                .count() as u64
        } else {
            0
        },
        active_transfers: 0,
        bytes_per_sec_down: 0,
        bytes_per_sec_up: 0,
        max_download_workers: crate::executor::DEFAULT_CONCURRENT_DOWNLOADS,
        max_upload_workers: crate::executor::DEFAULT_CONCURRENT_UPLOADS,
        active_workers: Vec::new(),
        ..QueueSnapshot::default()
    };

    SyncPlan {
        ops,
        report,
        queue_preview,
    }
}

struct DetachedBridge {
    file_id: FileId,
    parent_file_id: Option<FileId>,
    rel_path: RelPath,
    path_key: Vec<String>,
}

fn project_remote_tree(
    ctx: &PlanContext,
    state: &TreeState,
    synced_by_file: &HashMap<&FileId, &SyncedNodeRow>,
    tag_detached_folder_ids: &HashSet<FileId>,
    detached_local_path_by_id: &HashMap<FileId, RelPath>,
) -> (Vec<ProjectedRemote>, Vec<DetachedBridge>) {
    let mut children_by_parent: HashMap<&FileId, Vec<&RemoteItem>> = HashMap::new();
    let mut parent_by_id: HashMap<&FileId, &FileId> = HashMap::new();
    for item in &state.remote {
        if item.trashed {
            continue;
        }
        if let Some(parent) = &item.parent_id {
            children_by_parent.entry(parent).or_default().push(item);
            parent_by_id.insert(&item.id, parent);
        }
    }

    // Compute the set of folders that are ancestors of any explicitly included folder,
    // so an excluded root (or excluded parent) can still traverse down to reach included folders
    // without projecting excluded siblings or loose root files.
    let mut ancestors_of_included: HashSet<FileId> = HashSet::new();
    for (folder_id, mode) in &state.selection_rules {
        if *mode == SelectionMode::Include {
            let mut cur = folder_id;
            let mut guard = 0usize;
            while let Some(parent) = parent_by_id.get(cur) {
                if !ancestors_of_included.insert((*parent).clone()) || guard > 256 {
                    break;
                }
                cur = parent;
                guard += 1;
            }
        }
    }

    let root_mode = state
        .selection_rules
        .get(&ctx.root_folder_id)
        .copied()
        .unwrap_or(SelectionMode::Include);

    let local_disk_name_by_id: HashMap<&LocalFileId, &str> = state
        .local
        .iter()
        .filter(|l| l.disappeared_at.is_none())
        .map(|l| (&l.local_file_id, l.disk_name.as_str()))
        .collect();

    let mut projected = Vec::new();
    let mut detached_bridges: Vec<DetachedBridge> = Vec::new();
    let mut visited_folders: HashSet<FileId> = HashSet::new();
    let mut queue: std::collections::VecDeque<(FileId, RelPath, SelectionMode)> =
        std::collections::VecDeque::new();
    visited_folders.insert(ctx.root_folder_id.clone());
    queue.push_back((ctx.root_folder_id.clone(), RelPath::root(), root_mode));

    while let Some((folder_id, parent_rel, parent_mode)) = queue.pop_front() {
        let Some(children) = children_by_parent.get(&folder_id) else {
            continue;
        };

        let mut candidates = Vec::new();
        let mut active_children: Vec<(&RemoteItem, SelectionMode)> = Vec::new();
        for child in children {
            let is_dir = is_drive_folder(&child.mime_type);
            let effective_mode = match state.selection_rules.get(&child.id) {
                Some(mode) => *mode,
                None if is_dir && tag_detached_folder_ids.contains(&child.id) => {
                    SelectionMode::Detached
                }
                None if !is_dir && folder_id == ctx.root_folder_id => {
                    crate::selective::root_file_mode(&state.selection_rules, &ctx.root_folder_id)
                }
                None => parent_mode,
            };

            let needed_as_bridge = is_dir
                && effective_mode != SelectionMode::Include
                && ancestors_of_included.contains(&child.id);

            if effective_mode != SelectionMode::Include && !needed_as_bridge {
                continue;
            }

            let stub_kind = StubKind::from_mime_type(&child.mime_type);
            let existing = synced_by_file.get(&child.id).copied();
            candidates.push(SiblingCandidate {
                file_id: child.id.clone(),
                drive_name: child.name.clone(),
                stub_kind,
                created_time: child.created_time,
                // A cycle-breaking temp name is never kept: the item moves on to its real name (#247).
                existing_local_name: existing
                    .map(|s| s.agreed_local_name.clone())
                    .filter(|n| !n.starts_with(CYCLE_TEMP_PREFIX)),
                existing_drive_name: existing.map(|s| s.agreed_drive_name.clone()),
                renamed_locally: existing.is_some_and(|s| {
                    child.name == s.agreed_drive_name
                        && local_disk_name_by_id
                            .get(&s.local_file_id)
                            .is_some_and(|n| *n != s.agreed_local_name)
                }),
            });
            active_children.push((child, effective_mode));
        }

        let assigned_map = resolve_sibling_names(&candidates, &ctx.volume_rules);
        // Sort deterministically by assigned local name for reproducible plan ordering.
        active_children.sort_by(|(a, _), (b, _)| {
            assigned_map[&a.id]
                .local_name
                .cmp(&assigned_map[&b.id].local_name)
        });

        for (child, effective_mode) in active_children {
            let assigned = assigned_map[&child.id].clone();
            let rel_path = parent_rel.join(&assigned.local_name);
            let is_dir = is_drive_folder(&child.mime_type);
            let stub_kind = StubKind::from_mime_type(&child.mime_type);

            if effective_mode == SelectionMode::Detached {
                let bridge_rel_path = detached_local_path_by_id
                    .get(&child.id)
                    .cloned()
                    .unwrap_or(rel_path);
                if visited_folders.insert(child.id.clone()) {
                    let path_key = normalized_path_key(&bridge_rel_path, &ctx.volume_rules);
                    detached_bridges.push(DetachedBridge {
                        file_id: child.id.clone(),
                        parent_file_id: Some(folder_id.clone()),
                        rel_path: bridge_rel_path.clone(),
                        path_key,
                    });
                    queue.push_back((child.id.clone(), bridge_rel_path, effective_mode));
                }
            } else {
                if is_dir && visited_folders.insert(child.id.clone()) {
                    queue.push_back((child.id.clone(), rel_path.clone(), effective_mode));
                }

                projected.push(ProjectedRemote {
                    item: child.clone(),
                    parent_file_id: Some(folder_id.clone()),
                    rel_path,
                    assigned,
                    is_dir,
                    stub_kind,
                    is_bridge: is_dir && effective_mode == SelectionMode::Exclude,
                });
            }
        }
    }

    (projected, detached_bridges)
}

fn normalized_path_key(path: &RelPath, rules: &VolumeRules) -> Vec<String> {
    path.segments()
        .iter()
        .map(|seg| name_key(seg, rules))
        .collect()
}

fn hashes_match(remote: &RemoteItem, local: &LocalNodeRow) -> bool {
    if let (Some(r), Some(l)) = (&remote.sha256, &local.sha256) {
        return r.eq_ignore_ascii_case(l);
    }
    if let (Some(r), Some(l)) = (&remote.md5, &local.md5) {
        return r.eq_ignore_ascii_case(l);
    }
    false
}

fn content_differs_from_synced(remote: &RemoteItem, synced: &SyncedNodeRow) -> bool {
    if let (Some(r_rev), Some(s_rev)) = (&remote.head_revision_id, &synced.revision_id)
        && r_rev != s_rev
    {
        return true;
    }
    if let (Some(r), Some(s)) = (&remote.sha256, &synced.content_sha256) {
        return !r.eq_ignore_ascii_case(s);
    }
    if let (Some(r), Some(s)) = (&remote.md5, &synced.content_md5) {
        return !r.eq_ignore_ascii_case(s);
    }
    false
}

pub fn conflicted_copy_path(
    original: &RelPath,
    device_name: &str,
    now: Timestamp,
    max_name_bytes: usize,
) -> RelPath {
    numbered_conflicted_copy_path(original, device_name, now, max_name_bytes, 1)
}

/// The `n`th conflicted-copy name for `original` on one day: `n` = 1 is the plain name, later
/// ones end `…, <date>, <n>)` so a second conflict on the same day gets its own name (#168).
pub fn numbered_conflicted_copy_path(
    original: &RelPath,
    device_name: &str,
    now: Timestamp,
    max_name_bytes: usize,
    n: u32,
) -> RelPath {
    let segs = original.segments();
    let Some((last, prefix)) = segs.split_last() else {
        return original.clone();
    };
    let date = jiff::tz::TimeZone::UTC.to_datetime(now).date();
    let suffix = if n <= 1 {
        format!(" (conflicted copy, {device_name}, {date})")
    } else {
        format!(" (conflicted copy, {device_name}, {date}, {n})")
    };
    let new_name = truncate_with_suffix(last, &suffix, max_name_bytes);
    let mut out = prefix.to_vec();
    out.push(new_name);
    RelPath::new(out)
}

fn local_content_differs_from_synced(local: &LocalNodeRow, synced: &SyncedNodeRow) -> bool {
    if let (Some(l), Some(s)) = (&local.sha256, &synced.content_sha256) {
        return !l.eq_ignore_ascii_case(s);
    }
    if let (Some(l), Some(s)) = (&local.md5, &synced.content_md5) {
        return !l.eq_ignore_ascii_case(s);
    }
    local.size != synced.size || local.mtime_nanos != synced.mtime_nanos
}

/// True if the item or any folder above it is trashed or gone from the remote index (trashed or
/// unshared on Drive): trashing a folder is one change event, its children keep their own rows
/// (#148).
fn trashed_or_gone(
    remote_by_id: &HashMap<&FileId, &RemoteItem>,
    file_id: &FileId,
    root_id: &FileId,
) -> bool {
    let mut id = file_id;
    // The depth bound stops a parent cycle in corrupt metadata.
    for _ in 0..4096 {
        if id == root_id {
            return false;
        }
        let Some(item) = remote_by_id.get(id) else {
            return true;
        };
        if item.trashed {
            return true;
        }
        match &item.parent_id {
            Some(parent) => id = parent,
            None => return false,
        }
    }
    false
}

fn is_under_prefix(path_key: &[String], prefixes: &[Vec<String>]) -> bool {
    prefixes
        .iter()
        .any(|p| !p.is_empty() && path_key.len() >= p.len() && path_key[..p.len()] == p[..])
}

/// Longest non-empty prefix in `prefixes` that matches `path_key` (0 if none).
fn longest_prefix_match(path_key: &[String], prefixes: &[Vec<String>]) -> usize {
    prefixes
        .iter()
        .filter(|p| !p.is_empty() && path_key.starts_with(p))
        .map(Vec::len)
        .max()
        .unwrap_or(0)
}

/// True if `path_key` lies inside a detached directory and not inside a deeper (or equal)
/// explicitly `Include`d directory (#221).
fn is_in_detached_subtree(
    path_key: &[String],
    detached_prefixes: &[Vec<String>],
    included_override_prefixes: &[Vec<String>],
) -> bool {
    let max_det = longest_prefix_match(path_key, detached_prefixes);
    if max_det == 0 {
        return false;
    }
    max_det > longest_prefix_match(path_key, included_override_prefixes)
}

/// Extracts `<folder_id>` from a `detached=<profile>:<folder_id>:<local_hex>` tag value.
fn parse_detached_tag_folder_id(tag: &str) -> Option<FileId> {
    let val = tag.strip_prefix("detached=")?;
    let (_, rest) = val.split_once(':')?;
    let (folder_id, _) = rest.rsplit_once(':')?;
    (!folder_id.is_empty()).then(|| FileId(folder_id.to_string()))
}

/// Effective selection mode for a remote folder by walking explicit rules up to `root_folder_id`.
fn effective_folder_mode(
    folder_id: &FileId,
    remote_by_id: &HashMap<&FileId, &RemoteItem>,
    rules: &HashMap<FileId, SelectionMode>,
    tag_detached_folder_ids: &HashSet<FileId>,
    root_folder_id: &FileId,
) -> SelectionMode {
    let mut cur = folder_id;
    for _ in 0..256 {
        if let Some(mode) = rules.get(cur) {
            return *mode;
        }
        if tag_detached_folder_ids.contains(cur) {
            return SelectionMode::Detached;
        }
        let Some(parent) = remote_by_id.get(cur).and_then(|r| r.parent_id.as_ref()) else {
            break;
        };
        cur = parent;
    }
    rules
        .get(root_folder_id)
        .copied()
        .unwrap_or(SelectionMode::Include)
}

/// Resolves the normalized local path key of an agreed detached parent folder, following projected
/// detached bridge paths and persisted `detached_local_file_id` / `detached=` tag paths, and
/// walking up Drive ancestors if needed (#221).
fn detached_folder_local_key(
    folder_id: &FileId,
    ctx: &PlanContext,
    remote_by_id: &HashMap<&FileId, &RemoteItem>,
    detached_bridges: &HashMap<FileId, Vec<String>>,
    detached_local_path_by_id: &HashMap<FileId, RelPath>,
) -> Option<Vec<String>> {
    let mut tail: Vec<String> = Vec::new();
    let mut cur = folder_id;
    for _ in 0..256 {
        let base = if cur == &ctx.root_folder_id {
            Some(Vec::new())
        } else if let Some(pk) = detached_bridges.get(cur) {
            Some(pk.clone())
        } else {
            detached_local_path_by_id
                .get(cur)
                .map(|p| normalized_path_key(p, &ctx.volume_rules))
        };
        if let Some(mut full) = base {
            tail.reverse();
            full.extend(tail);
            return Some(full);
        }
        let item = remote_by_id.get(cur)?;
        let sanitized = sanitize_drive_name(&item.name, None, &item.id, &ctx.volume_rules);
        tail.push(name_key(&sanitized, &ctx.volume_rules));
        cur = item.parent_id.as_ref()?;
    }
    None
}

/// Walks Drive ancestors of an untracked intermediate detached folder to find the normalized
/// local path key of its nearest tracked detached ancestor (`detached_local_file_id` or tag, #221).
fn nearest_tracked_detached_ancestor_key(
    folder_id: &FileId,
    ctx: &PlanContext,
    remote_by_id: &HashMap<&FileId, &RemoteItem>,
    detached_local_path_by_id: &HashMap<FileId, RelPath>,
) -> Option<Vec<String>> {
    let mut cur = remote_by_id.get(folder_id)?.parent_id.as_ref()?;
    for _ in 0..256 {
        if let Some(p) = detached_local_path_by_id.get(cur) {
            return Some(normalized_path_key(p, &ctx.volume_rules));
        }
        cur = remote_by_id.get(cur)?.parent_id.as_ref()?;
    }
    None
}

fn is_dir_like(kind: EntryKind) -> bool {
    matches!(kind, EntryKind::Directory | EntryKind::Package)
}

/// Checks whether a filename represents a macOS document/application bundle package.
pub fn is_macos_package_name(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "pages" | "key" | "numbers" | "app" | "rtfd" | "bundle"
            )
        })
        .unwrap_or(false)
}

/// Grouping key that clusters operations inside the same macOS package contiguously.
fn package_group_key(op: &PlannedOp) -> (String, String) {
    let rel = match op {
        PlannedOp::DownloadNew { rel_path, .. }
        | PlannedOp::DownloadReplace { rel_path, .. }
        | PlannedOp::WriteLocalStub { rel_path, .. }
        | PlannedOp::UploadNew { rel_path, .. }
        | PlannedOp::UploadUpdate { rel_path, .. } => rel_path,
        _ => return (String::new(), String::new()),
    };
    let segs = rel.segments();
    for (idx, seg) in segs.iter().enumerate() {
        if is_macos_package_name(seg) {
            return (segs[..=idx].join("/"), rel.to_string());
        }
    }
    (String::new(), rel.to_string())
}

/// Splits a local rename in two through a unique temporary sibling name, in the target's folder
/// rather than the source's: a source folder being held would sweep the file up while it waits
/// under the temp name (#247).
fn via_temp_name(op: PlannedOp, idx: usize, rules: &VolumeRules) -> (PlannedOp, PlannedOp) {
    let PlannedOp::RenameLocal {
        file_id,
        parent_file_id,
        from,
        to,
        drive_name,
        local_name,
        name_key: nk,
        was_disambiguated,
    } = op
    else {
        unreachable!("via_temp_name takes a local rename");
    };
    let tmp_name = format!("{CYCLE_TEMP_PREFIX}{idx}-{}", file_id.0);
    let tmp_nk = name_key(&tmp_name, rules);
    let mut tmp_segs = to
        .parent()
        .map(|p| p.segments().to_vec())
        .unwrap_or_default();
    tmp_segs.push(tmp_name.clone());
    let tmp_path = RelPath::new(tmp_segs);
    (
        PlannedOp::RenameLocal {
            file_id: file_id.clone(),
            parent_file_id: parent_file_id.clone(),
            from,
            to: tmp_path.clone(),
            drive_name: drive_name.clone(),
            local_name: tmp_name,
            name_key: tmp_nk,
            was_disambiguated,
        },
        PlannedOp::RenameLocal {
            file_id,
            parent_file_id,
            from: tmp_path,
            to,
            drive_name,
            local_name,
            name_key: nk,
            was_disambiguated,
        },
    )
}

/// Breaks rename cycles (e.g. `a.txt -> b.txt` and `b.txt -> a.txt`) by routing one edge
/// through a unique temporary sibling name first.
fn break_local_rename_cycles(renames: Vec<PlannedOp>, rules: &VolumeRules) -> Vec<PlannedOp> {
    if renames.len() < 2 {
        return renames;
    }
    let from_keys: HashSet<Vec<String>> = renames
        .iter()
        .filter_map(|op| match op {
            PlannedOp::RenameLocal { from, .. } => Some(normalized_path_key(from, rules)),
            _ => None,
        })
        .collect();

    let mut stage1 = Vec::new();
    let mut stage2 = Vec::new();
    let mut stage3 = Vec::new();

    for (idx, op) in renames.into_iter().enumerate() {
        let into_a_source = matches!(&op, PlannedOp::RenameLocal { from, to, .. } if {
            let to_key = normalized_path_key(to, rules);
            to_key != normalized_path_key(from, rules) && from_keys.contains(&to_key)
        });
        if into_a_source {
            let (first, second) = via_temp_name(op, idx, rules);
            stage1.push(first);
            stage3.push(second);
        } else {
            stage2.push(op);
        }
    }

    let mut out = Vec::with_capacity(stage1.len() + stage2.len() + stage3.len());
    out.extend(stage1);
    out.extend(stage2);
    out.extend(stage3);
    out
}

/// Rewrites local rename paths so each op is valid when it runs: a `from` under a folder renamed
/// earlier follows that folder, and a `to` under a folder renamed later points at that folder's
/// current place (the later rename then carries it) (#151).
fn rebase_nested_renames(mut ops: Vec<PlannedOp>, rules: &VolumeRules) -> Vec<PlannedOp> {
    fn paths(op: &mut PlannedOp) -> Option<(&mut RelPath, &mut RelPath)> {
        match op {
            PlannedOp::RenameLocal { from, to, .. } => Some((from, to)),
            _ => None,
        }
    }
    // `path` moved from under `old` to under `new`, or None if it isn't strictly under `old`.
    let rebase = |path: &RelPath, old: &RelPath, new: &RelPath| -> Option<RelPath> {
        let (pk, ok) = (
            normalized_path_key(path, rules),
            normalized_path_key(old, rules),
        );
        (pk.len() > ok.len() && pk.starts_with(&ok)).then(|| {
            let mut segs = new.segments().to_vec();
            segs.extend_from_slice(&path.segments()[old.segments().len()..]);
            RelPath::new(segs)
        })
    };
    // shortcut: O(n^2) in local renames per plan; fine for the few a cycle carries, revisit if
    // a plan ever holds tens of thousands of them.
    // A cycle temp path an earlier rename in this plan moves its item to is already in the
    // folder's new name, so an earlier rename of the old folder at that name must not move it
    // (#283).
    let made_here: Vec<bool> = (0..ops.len())
        .map(|j| {
            let Some((from, _)) = paths(&mut ops[j]) else {
                return false;
            };
            let from = normalized_path_key(from, rules);
            from.last()
                .is_some_and(|s| s.starts_with(CYCLE_TEMP_PREFIX))
                && (0..j).any(|i| {
                    paths(&mut ops[i]).is_some_and(|(_, to)| normalized_path_key(to, rules) == from)
                })
        })
        .collect();
    for j in 0..ops.len() {
        if made_here[j] {
            continue;
        }
        for i in 0..j {
            let Some((ifrom, ito)) = paths(&mut ops[i]).map(|(f, t)| (f.clone(), t.clone())) else {
                continue;
            };
            if let Some((from, _)) = paths(&mut ops[j])
                && let Some(moved) = rebase(from, &ifrom, &ito)
            {
                *from = moved;
            }
        }
    }
    for j in (0..ops.len()).rev() {
        for i in j + 1..ops.len() {
            let Some((ifrom, ito)) = paths(&mut ops[i]).map(|(f, t)| (f.clone(), t.clone())) else {
                continue;
            };
            if let Some((_, to)) = paths(&mut ops[j])
                && let Some(current) = rebase(to, &ito, &ifrom)
            {
                *to = current;
            }
        }
    }
    ops
}

fn op_depth(op: &PlannedOp) -> usize {
    op_rel_path(op).map_or(0, |p| p.segments().len())
}

/// The path an op works on (a rename's destination).
fn op_rel_path(op: &PlannedOp) -> Option<&RelPath> {
    match op {
        PlannedOp::EnsureDetachedBridge { rel_path, .. }
        | PlannedOp::CreateLocalDir { rel_path, .. }
        | PlannedOp::CreateRemoteDir { rel_path, .. }
        | PlannedOp::HoldLocal { rel_path, .. }
        | PlannedOp::TrashRemote { rel_path, .. }
        | PlannedOp::DownloadNew { rel_path, .. }
        | PlannedOp::DownloadReplace { rel_path, .. }
        | PlannedOp::WriteLocalStub { rel_path, .. }
        | PlannedOp::AdoptDir { rel_path, .. }
        | PlannedOp::AdoptFile { rel_path, .. }
        | PlannedOp::ResolveInitialConflict { rel_path, .. }
        | PlannedOp::ResolveEditConflict { rel_path, .. }
        | PlannedOp::ResolveEditVsDelete { rel_path, .. }
        | PlannedOp::UploadNew { rel_path, .. }
        | PlannedOp::UploadUpdate { rel_path, .. }
        | PlannedOp::MoveOrRenameRemote { rel_path, .. }
        | PlannedOp::SkipSymlink { rel_path }
        | PlannedOp::SkipDetachedCollision { rel_path, .. }
        | PlannedOp::MergeIntoExcluded { rel_path, .. }
        | PlannedOp::DetachSyncedItem { rel_path, .. } => Some(rel_path),
        PlannedOp::RenameLocal { to, .. } => Some(to),
        PlannedOp::PruneOrphanSynced { .. } => None,
    }
}

/// The macOS package an item lives in (`Docs/Report.pages`), if any: strictly inside it, so
/// the package folder itself is not counted.
pub(crate) fn package_root(rel: &RelPath) -> Option<String> {
    let segs = rel.segments();
    let idx = segs.iter().position(|s| is_macos_package_name(s))?;
    (idx + 1 < segs.len()).then(|| segs[..=idx].join("/"))
}

pub(crate) fn op_package_root(op: &PlannedOp) -> Option<String> {
    op_rel_path(op).and_then(package_root)
}

/// Human-readable size: `512 B`, `1.5 KiB`, `2.00 MiB`, `1.00 GiB`.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

impl PlannedOp {
    /// One line of a dry-run report, the same in the CLI and the app (#196).
    pub fn describe(&self) -> String {
        match self {
            PlannedOp::AdoptDir { rel_path, .. } => format!("[ADOPT DIR]  {rel_path}"),
            PlannedOp::AdoptFile { rel_path, size, .. } => {
                format!("[ADOPT]      {rel_path} ({})", format_bytes(*size))
            }
            PlannedOp::EnsureDetachedBridge { rel_path, .. } => {
                format!("[BRIDGE DIR] {rel_path}")
            }
            PlannedOp::CreateLocalDir { rel_path, .. } => format!("[MKDIR]      {rel_path}"),
            PlannedOp::WriteLocalStub { rel_path, .. } => format!("[STUB]       {rel_path}"),
            PlannedOp::DownloadNew { rel_path, size, .. } => {
                format!("[DOWNLOAD]   {rel_path} ({})", format_bytes(*size))
            }
            PlannedOp::DownloadReplace { rel_path, size, .. } => {
                format!("[UPDATE]     {rel_path} ({})", format_bytes(*size))
            }
            PlannedOp::ResolveInitialConflict {
                rel_path,
                conflicted_copy_path,
                ..
            } => format!("[CONFLICT]   {rel_path} (local kept as {conflicted_copy_path})"),
            PlannedOp::RenameLocal { from, to, .. } => {
                format!("[RENAME]     {from} -> {to}")
            }
            PlannedOp::HoldLocal { rel_path, .. } => {
                format!("[HOLD 30d]   {rel_path}")
            }
            PlannedOp::TrashRemote { rel_path, .. } => {
                format!("[TRASH REM*] {rel_path} (move to Google Drive Trash)")
            }
            PlannedOp::CreateRemoteDir { rel_path, .. } => {
                format!("[MKDIR REM*] {rel_path}")
            }
            PlannedOp::UploadNew { rel_path, size, .. } => {
                format!("[UPLOAD*]    {rel_path} ({})", format_bytes(*size))
            }
            PlannedOp::UploadUpdate { rel_path, size, .. } => {
                format!("[UP-EDIT*]   {rel_path} ({})", format_bytes(*size))
            }
            PlannedOp::MoveOrRenameRemote {
                rel_path,
                old_drive_name,
                new_drive_name,
                ..
            } => {
                format!("[MV REM*]    {rel_path} ({old_drive_name} -> {new_drive_name})")
            }
            PlannedOp::ResolveEditConflict {
                rel_path,
                conflicted_copy_path,
                ..
            } => format!(
                "[CONFLICT]   {rel_path} (both edited; local kept as {conflicted_copy_path})"
            ),
            PlannedOp::ResolveEditVsDelete { rel_path, .. } => {
                format!("[EDIT>DEL*]  {rel_path} (local edit wins over remote delete)")
            }
            PlannedOp::SkipSymlink { rel_path } => format!("[SKIP LINK]  {rel_path}"),
            PlannedOp::SkipDetachedCollision { rel_path, .. } => {
                format!(
                    "[SKIP DETACH] {rel_path} (same name as detached Drive folder; left unsynced)"
                )
            }
            PlannedOp::MergeIntoExcluded {
                rel_path,
                same_name_files,
                ..
            } => format!(
                "[MERGE]      {rel_path} (into excluded Drive folder; {same_name_files} same-name file(s))"
            ),
            PlannedOp::DetachSyncedItem { rel_path, .. } => {
                format!("[DETACH]     {rel_path} (moved into detached folder; Drive copy kept)")
            }
            PlannedOp::PruneOrphanSynced { file_id } => {
                format!("[PRUNE DB]   stale synced record {}", file_id.0)
            }
        }
    }
}

#[cfg(test)]
mod tests {

    /// #196: the CLI and the app's detailed report share these lines.
    #[test]
    fn report_lines_name_action_path_and_size() {
        let rel = |p: &str| RelPath::new(p.split('/').map(String::from).collect());
        let hold = PlannedOp::HoldLocal {
            file_id: FileId("h".into()),
            rel_path: rel("Docs/a.pdf"),
            size: 3 * 1024 * 1024,
            is_dir: false,
            reason: "remote_deleted".into(),
        };
        assert_eq!(hold.describe(), "[HOLD 30d]   Docs/a.pdf");
        let trash = PlannedOp::TrashRemote {
            file_id: FileId("t".into()),
            rel_path: rel("Old"),
            size: 0,
            is_dir: true,
            is_stub: false,
        };
        assert!(trash.describe().starts_with("[TRASH REM*] Old"));
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(512), "512 B");
    }

    use super::*;
    use crate::types::{AccountId, VolumeId};

    fn ctx(mode: ProfileSyncMode) -> PlanContext {
        PlanContext {
            now: Timestamp::from_second(1_796_169_600).unwrap(),
            device_name: "MacBook".into(),
            account_email: "user@example.com".into(),
            volume_rules: VolumeRules::macos_apfs_default(),
            sync_mode: mode,
            root_folder_id: FileId("root".into()),
        }
    }

    fn remote_file(id: &str, parent: &str, name: &str, sha: &str, size: u64) -> RemoteItem {
        RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent.into())),
            name: name.into(),
            mime_type: "text/plain".into(),
            size: Some(size),
            sha256: Some(sha.into()),
            md5: None,
            head_revision_id: Some(RevisionId("r1".into())),
            version: Some(1),
            trashed: false,
            created_time: Some(Timestamp::from_second(100).unwrap()),
            modified_time: Some(Timestamp::from_second(100).unwrap()),
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        }
    }

    fn local_file(id: u8, path: &[&str], sha: &str, size: u64) -> LocalNodeRow {
        let name = path.last().unwrap().to_string();
        LocalNodeRow {
            account_id: AccountId("a1".into()),
            local_file_id: LocalFileId(vec![id]),
            volume_id: VolumeId(vec![1]),
            parent_local_id: None,
            rel_path: RelPath::new(path.iter().map(|s| (*s).to_string()).collect()),
            disk_name: name.clone(),
            name_key: name.to_lowercase(),
            kind: EntryKind::File,
            size,
            mtime_nanos: 1000,
            sha256: Some(sha.into()),
            md5: None,
            item_tag: None,
            last_scan_gen: 1,
            disappeared_at: None,
        }
    }

    /// #151: each local rename stays valid at the moment it runs, whichever of a folder and its
    /// child is renamed first.
    #[test]
    fn nested_local_renames_are_rebased_to_run_in_any_order() {
        let r = |id: &str, from: &[&str], to: &[&str]| PlannedOp::RenameLocal {
            file_id: FileId(id.into()),
            parent_file_id: None,
            from: RelPath::new(from.iter().map(|s| s.to_string()).collect()),
            to: RelPath::new(to.iter().map(|s| s.to_string()).collect()),
            drive_name: String::new(),
            local_name: String::new(),
            name_key: String::new(),
            was_disambiguated: false,
        };
        let paths = |ops: Vec<PlannedOp>| -> Vec<(String, String)> {
            ops.into_iter()
                .map(|op| match op {
                    PlannedOp::RenameLocal { from, to, .. } => (from.to_string(), to.to_string()),
                    _ => unreachable!(),
                })
                .collect()
        };
        let rules = VolumeRules::macos_apfs_default();
        // Folder first: the child's source has already moved with it.
        let parent_first = vec![r("p", &["P"], &["P2"]), r("c", &["P", "c"], &["P2", "c2"])];
        assert_eq!(
            paths(rebase_nested_renames(parent_first, &rules)),
            [("P".into(), "P2".into()), ("P2/c".into(), "P2/c2".into())]
        );
        // Child first: it renames inside the old folder, which the folder rename then carries.
        let child_first = vec![r("c", &["P", "c"], &["P2", "c2"]), r("p", &["P"], &["P2"])];
        assert_eq!(
            paths(rebase_nested_renames(child_first, &rules)),
            [("P/c".into(), "P/c2".into()), ("P".into(), "P2".into())]
        );
    }

    /// A case-only rename on Drive keeps the path key, so only the name tells the planner to
    /// rename the local file rather than adopt it where it is (#285 kept this check).
    #[test]
    fn case_only_rename_on_drive_renames_the_local_file() {
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: vec![remote_file("f-a", "root", "A.txt", "s", 3)],
            local: vec![local_file(2, &["a.txt"], "s", 3)],
            synced: vec![SyncedNodeRow {
                account_id: AccountId("a1".into()),
                file_id: FileId("f-a".into()),
                local_file_id: LocalFileId(vec![2]),
                agreed_parent_file_id: Some(FileId("root".into())),
                agreed_drive_name: "a.txt".into(),
                agreed_local_name: "a.txt".into(),
                name_key: "a.txt".into(),
                is_stub: false,
                was_disambiguated: false,
                content_sha256: Some("s".into()),
                content_md5: None,
                revision_id: Some(RevisionId("r1".into())),
                size: 3,
                mtime_nanos: 1000,
            }],
            selection_rules: HashMap::new(),
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);
        let renames: Vec<(String, String)> = p
            .ops
            .iter()
            .filter_map(|op| match op {
                PlannedOp::RenameLocal { from, to, .. } => Some((from.to_string(), to.to_string())),
                _ => None,
            })
            .collect();
        assert_eq!(renames, [("a.txt".into(), "A.txt".into())], "{:?}", p.ops);
    }

    /// Move-vs-move with the same name: Drive moved `a.txt` into `F` while this Mac moved it into
    /// a new folder `N`. Drive wins, so the file is renamed into `F`, not adopted in `N`.
    #[test]
    fn a_file_moved_on_both_sides_follows_drive_into_its_folder() {
        let mut f = remote_file("dir-f", "root", "F", "", 0);
        f.mime_type = crate::stubs::FOLDER_MIME_TYPE.into();
        let mut f_local = local_file(1, &["F"], "", 0);
        f_local.kind = EntryKind::Directory;
        f_local.sha256 = None;
        let mut n_local = local_file(3, &["N"], "", 0);
        n_local.kind = EntryKind::Directory;
        n_local.sha256 = None;
        let synced = |fid: &str, local: u8, name: &str| SyncedNodeRow {
            account_id: AccountId("a1".into()),
            file_id: FileId(fid.into()),
            local_file_id: LocalFileId(vec![local]),
            agreed_parent_file_id: Some(FileId("root".into())),
            agreed_drive_name: name.into(),
            agreed_local_name: name.into(),
            name_key: name.to_lowercase(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: Some("s".into()),
            content_md5: None,
            revision_id: Some(RevisionId("r1".into())),
            size: 3,
            mtime_nanos: 1000,
        };
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: vec![f, remote_file("f-a", "dir-f", "a.txt", "s", 3)],
            local: vec![f_local, n_local, local_file(2, &["N", "a.txt"], "s", 3)],
            synced: vec![synced("dir-f", 1, "F"), synced("f-a", 2, "a.txt")],
            selection_rules: HashMap::new(),
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);
        let renames: Vec<(String, String)> = p
            .ops
            .iter()
            .filter_map(|op| match op {
                PlannedOp::RenameLocal { from, to, .. } => Some((from.to_string(), to.to_string())),
                _ => None,
            })
            .collect();
        assert_eq!(
            renames,
            [("N/a.txt".into(), "F/a.txt".into())],
            "{:?}",
            p.ops
        );
    }

    /// #148: trashing a folder on Drive is one change event; its children keep their own rows.
    /// An edited child (also one re-saved under a new inode) becomes an edit-vs-delete conflict,
    /// an unedited child is held as before.
    #[test]
    fn edited_child_of_a_folder_trashed_on_drive_is_an_edit_vs_delete_conflict() {
        let mut work = remote_file("dir-w", "root", "Work", "", 0);
        work.mime_type = crate::stubs::FOLDER_MIME_TYPE.into();
        work.trashed = true;
        let mut dir = local_file(1, &["Work"], "", 0);
        dir.kind = EntryKind::Directory;
        dir.sha256 = None;
        let synced =
            |fid: &str, local: u8, parent: &str, name: &str, sha: Option<&str>| SyncedNodeRow {
                account_id: AccountId("a1".into()),
                file_id: FileId(fid.into()),
                local_file_id: LocalFileId(vec![local]),
                agreed_parent_file_id: Some(FileId(parent.into())),
                agreed_drive_name: name.into(),
                agreed_local_name: name.into(),
                name_key: name.to_lowercase(),
                is_stub: false,
                was_disambiguated: false,
                content_sha256: sha.map(Into::into),
                content_md5: None,
                revision_id: Some(RevisionId("r1".into())),
                size: 3,
                mtime_nanos: 1000,
            };
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: vec![
                work,
                remote_file("f-edit", "dir-w", "edit.txt", "old", 3),
                remote_file("f-same", "dir-w", "same.txt", "same", 3),
                remote_file("f-saved", "dir-w", "saved.txt", "old", 3),
            ],
            local: vec![
                dir,
                local_file(2, &["Work", "edit.txt"], "new", 3),
                local_file(3, &["Work", "same.txt"], "same", 3),
                // Re-saved by an app: new inode 4, the synced inode 9 is gone.
                local_file(4, &["Work", "saved.txt"], "new", 3),
            ],
            synced: vec![
                synced("dir-w", 1, "root", "Work", None),
                synced("f-edit", 2, "dir-w", "edit.txt", Some("old")),
                synced("f-same", 3, "dir-w", "same.txt", Some("same")),
                synced("f-saved", 9, "dir-w", "saved.txt", Some("old")),
            ],
            selection_rules: HashMap::new(),
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);

        let conflicts: Vec<(&str, &LocalFileId)> = p
            .ops
            .iter()
            .filter_map(|op| match op {
                PlannedOp::ResolveEditVsDelete {
                    original_file_id,
                    local_file_id,
                    ..
                } => Some((original_file_id.0.as_str(), local_file_id)),
                _ => None,
            })
            .collect();
        assert_eq!(
            conflicts,
            vec![
                ("f-edit", &LocalFileId(vec![2])),
                ("f-saved", &LocalFileId(vec![4]))
            ],
            "{:?}",
            p.ops
        );
        let held: Vec<&str> = p
            .ops
            .iter()
            .filter_map(|op| match op {
                PlannedOp::HoldLocal { file_id, .. } => Some(file_id.0.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(held, vec!["f-same"], "the folder holding the edits stays");
        let pruned: Vec<&str> = p
            .ops
            .iter()
            .filter_map(|op| match op {
                PlannedOp::PruneOrphanSynced { file_id } => Some(file_id.0.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            pruned,
            vec!["dir-w"],
            "the re-saved file is matched, not pruned"
        );
        // The trashed folder is created again and the edits upload into it, not into the Trash.
        let created = p.ops.iter().position(|op| {
            matches!(op, PlannedOp::CreateRemoteDir { rel_path, parent_file_id, .. }
                if rel_path.to_string() == "Work" && *parent_file_id == Some(FileId("root".into())))
        });
        let first_conflict = p
            .ops
            .iter()
            .position(|op| matches!(op, PlannedOp::ResolveEditVsDelete { .. }));
        assert!(created.unwrap() < first_conflict.unwrap());
        assert!(p.ops.iter().all(|op| !matches!(
            op,
            PlannedOp::ResolveEditVsDelete {
                parent_file_id: Some(_),
                ..
            }
        )));
    }

    #[test]
    fn non_empty_local_dir_dry_run_adopts_identical_conflicts_differing_and_reports_uploads() {
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: vec![
                remote_file("f-same", "root", "same.txt", "sha-same", 100),
                remote_file("f-diff", "root", "notes.txt", "sha-remote", 200),
                remote_file("f-new", "root", "cloud.txt", "sha-cloud", 300),
            ],
            local: vec![
                local_file(1, &["same.txt"], "sha-same", 100),
                local_file(2, &["notes.txt"], "sha-local", 250),
                local_file(3, &["local-only.txt"], "sha-loc", 400),
                local_file(4, &[".DS_Store"], "ignored", 12),
            ],
            synced: vec![],
            selection_rules: HashMap::new(),
        };

        let result = plan(&ctx(ProfileSyncMode::DryRunPendingReview), &state);
        assert_eq!(result.report.adopt_count, 1);
        assert_eq!(result.report.conflict_count, 1);
        assert_eq!(result.report.download_count, 2); // notes.txt (conflict remote) + cloud.txt
        assert_eq!(result.report.download_bytes, 500);
        assert_eq!(result.report.upload_count, 1); // local-only.txt
        assert_eq!(result.report.upload_bytes, 400);
        assert_eq!(result.report.skipped_count, 1); // .DS_Store
        assert_eq!(result.queue_preview.queued_uploads, 0); // ReadWrite not enabled yet
    }

    #[test]
    fn root_excluded_with_included_folder_never_syncs_loose_root_files_or_other_folders() {
        let mut work_dir = remote_file("dir-work", "root", "Work", "", 0);
        work_dir.mime_type = crate::stubs::FOLDER_MIME_TYPE.into();
        let mut other_dir = remote_file("dir-other", "root", "Other", "", 0);
        other_dir.mime_type = crate::stubs::FOLDER_MIME_TYPE.into();

        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: vec![
                remote_file("f-root-loose", "root", "loose-at-root.pdf", "sha0", 999),
                work_dir,
                remote_file("f-work-1", "dir-work", "spec.txt", "sha1", 123),
                other_dir,
                remote_file("f-other-1", "dir-other", "secret.txt", "sha2", 456),
            ],
            local: vec![],
            synced: vec![],
            selection_rules: HashMap::from([
                (FileId("root".into()), SelectionMode::Exclude),
                (FileId("dir-work".into()), SelectionMode::Include),
            ]),
        };

        let result = plan(&ctx(ProfileSyncMode::ReadOnly), &state);
        // Only `Work` dir + `Work/spec.txt` should be planned; loose root file & `Other` MUST be absent!
        assert_eq!(result.ops.len(), 2);
        assert_eq!(result.report.download_bytes, 123);
        let paths: Vec<String> = result
            .ops
            .iter()
            .map(|op| match op {
                PlannedOp::CreateLocalDir { rel_path, .. }
                | PlannedOp::DownloadNew { rel_path, .. } => rel_path.to_string(),
                other => panic!("unexpected op {other:?}"),
            })
            .collect();
        assert_eq!(paths, vec!["Work", "Work/spec.txt"]);
    }

    fn r_dir(id: &str, parent: &str, name: &str) -> RemoteItem {
        let mut r = remote_file(id, parent, name, "", 0);
        r.mime_type = crate::stubs::FOLDER_MIME_TYPE.into();
        r.sha256 = None;
        r.size = None;
        r
    }

    fn r_stub(id: &str, parent: &str, name: &str) -> RemoteItem {
        let mut r = remote_file(id, parent, name, "", 0);
        r.mime_type = "application/vnd.google-apps.document".into();
        r.sha256 = None;
        r.size = None;
        r
    }

    fn l_dir(id: u8, path: &[&str]) -> LocalNodeRow {
        let mut l = local_file(id, path, "", 0);
        l.kind = EntryKind::Directory;
        l.sha256 = None;
        l
    }

    fn s_row(
        fid: &str,
        lid: u8,
        parent: &str,
        name: &str,
        sha: Option<&str>,
        size: u64,
    ) -> SyncedNodeRow {
        SyncedNodeRow {
            account_id: AccountId("a1".into()),
            file_id: FileId(fid.into()),
            local_file_id: LocalFileId(vec![lid]),
            agreed_parent_file_id: Some(FileId(parent.into())),
            agreed_drive_name: name.into(),
            agreed_local_name: name.into(),
            name_key: name.to_lowercase(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: sha.map(Into::into),
            content_md5: None,
            revision_id: Some(RevisionId("r1".into())),
            size,
            mtime_nanos: 1000,
        }
    }

    #[test]
    fn pure_helpers_format_bytes_package_root_prefix_and_hash_diffs() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(4096), "4.0 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MiB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.00 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.00 GiB");

        let rel = |p: &str| RelPath::new(p.split('/').map(String::from).collect());
        assert_eq!(package_root(&rel("Report.pages")), None);
        assert_eq!(package_root(&rel("Docs/Report.pages")), None);
        assert_eq!(
            package_root(&rel("Report.pages/index.xml")).as_deref(),
            Some("Report.pages")
        );
        assert_eq!(
            package_root(&rel("Docs/Report.pages/index.xml")).as_deref(),
            Some("Docs/Report.pages")
        );

        // package_group_key clusters macOS package members by package root and leaves other ops ungrouped.
        let pkg_op = PlannedOp::DownloadNew {
            file_id: FileId("p".into()),
            parent_file_id: None,
            rel_path: rel("Docs/Report.pages/index.xml"),
            drive_name: "index.xml".into(),
            local_name: "index.xml".into(),
            name_key: "index.xml".into(),
            was_disambiguated: false,
            revision_id: RevisionId("r1".into()),
            expected_sha256: None,
            expected_md5: None,
            size: 1,
            modified_time: None,
        };
        assert_eq!(
            package_group_key(&pkg_op),
            (
                "Docs/Report.pages".into(),
                "Docs/Report.pages/index.xml".into()
            )
        );
        let plain_op = PlannedOp::UploadNew {
            rel_path: rel("notes.txt"),
            local_file_id: LocalFileId(vec![1]),
            parent_file_id: None,
            parent_rel_path: RelPath::root(),
            drive_name: "notes.txt".into(),
            local_name: "notes.txt".into(),
            name_key: "notes.txt".into(),
            size: 1,
            is_dir: false,
        };
        assert_eq!(
            package_group_key(&plain_op),
            ("".into(), "notes.txt".into())
        );
        assert_eq!(
            package_group_key(&PlannedOp::PruneOrphanSynced {
                file_id: FileId("x".into()),
            }),
            ("".into(), "".into())
        );

        let k = |s: &[&str]| s.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(!is_under_prefix(&k(&["a"]), &[vec![]]));
        assert!(is_under_prefix(&k(&["det"]), &[k(&["det"])]));
        assert!(is_under_prefix(&k(&["det", "sub", "f"]), &[k(&["det"])]));
        assert!(!is_under_prefix(&k(&["det"]), &[k(&["det", "sub"])]));
        assert!(!is_under_prefix(&k(&["other", "f"]), &[k(&["det"])]));

        // MD5 and size/mtime fallback paths in content_differs_from_synced / local_content_differs_from_synced.
        let mut r = remote_file("f", "root", "a.txt", "", 10);
        r.head_revision_id = None;
        r.sha256 = None;
        r.md5 = Some("abc".into());
        let mut s = s_row("f", 1, "root", "a.txt", None, 10);
        s.revision_id = None;
        s.content_md5 = Some("ABC".into());
        assert!(!content_differs_from_synced(&r, &s));
        r.md5 = Some("def".into());
        assert!(content_differs_from_synced(&r, &s));

        let mut l = local_file(1, &["a.txt"], "", 10);
        l.sha256 = None;
        l.md5 = Some("abc".into());
        assert!(!local_content_differs_from_synced(&l, &s));
        l.md5 = Some("def".into());
        assert!(local_content_differs_from_synced(&l, &s));

        l.md5 = None;
        s.content_md5 = None;
        assert!(!local_content_differs_from_synced(&l, &s));
        l.mtime_nanos = 2000;
        assert!(local_content_differs_from_synced(&l, &s));
        l.mtime_nanos = 1000;
        l.size = 20;
        assert!(local_content_differs_from_synced(&l, &s));
    }

    #[test]
    fn rebase_nested_renames_ignores_unrelated_siblings_and_exact_equal_paths() {
        let mk = |id: &str, from: &[&str], to: &[&str]| PlannedOp::RenameLocal {
            file_id: FileId(id.into()),
            parent_file_id: None,
            from: RelPath::new(from.iter().map(|s| s.to_string()).collect()),
            to: RelPath::new(to.iter().map(|s| s.to_string()).collect()),
            drive_name: String::new(),
            local_name: String::new(),
            name_key: String::new(),
            was_disambiguated: false,
        };
        let rules = VolumeRules::macos_apfs_default();
        let ops = vec![
            mk("p", &["P"], &["P2"]),
            mk("u", &["Other", "x"], &["Other", "y"]),
            mk("q", &["Q"], &["P2"]),
        ];
        let got: Vec<(String, String)> = rebase_nested_renames(ops, &rules)
            .into_iter()
            .map(|op| match op {
                PlannedOp::RenameLocal { from, to, .. } => (from.to_string(), to.to_string()),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            got,
            [
                ("P".into(), "P2".into()),
                ("Other/x".into(), "Other/y".into()),
                ("Q".into(), "P2".into()),
            ]
        );
    }

    #[test]
    fn rebase_nested_renames_moves_a_leftover_temp_with_its_folder_but_not_one_made_in_the_plan() {
        let mk = |id: &str, from: &[&str], to: &[&str]| PlannedOp::RenameLocal {
            file_id: FileId(id.into()),
            parent_file_id: None,
            from: RelPath::new(from.iter().map(|s| s.to_string()).collect()),
            to: RelPath::new(to.iter().map(|s| s.to_string()).collect()),
            drive_name: String::new(),
            local_name: String::new(),
            name_key: String::new(),
            was_disambiguated: false,
        };
        let rules = VolumeRules::macos_apfs_default();
        let tmp = format!("{CYCLE_TEMP_PREFIX}1-f");
        // A temp left in the old `P` by an earlier cycle follows `P -> Q` (#283).
        let got = rebase_nested_renames(
            vec![mk("p", &["P"], &["Q"]), mk("f", &["P", &tmp], &["Q", "a"])],
            &rules,
        );
        let PlannedOp::RenameLocal { from, .. } = &got[1] else {
            unreachable!()
        };
        assert_eq!(from.to_string(), format!("Q/{tmp}"));
        // A temp this plan moves a file to in the new `P` does not.
        let got = rebase_nested_renames(
            vec![
                mk("p", &["P"], &["Q"]),
                mk("f", &["R", "b"], &["P", &tmp]),
                mk("f", &["P", &tmp], &["P", "a"]),
            ],
            &rules,
        );
        let PlannedOp::RenameLocal { from, .. } = &got[2] else {
            unreachable!()
        };
        assert_eq!(from.to_string(), format!("P/{tmp}"));
    }

    #[test]
    fn project_remote_tree_bridges_multi_level_excludes_and_caps_ancestor_depth() {
        // Multi-level bridge (`root -> Outer -> Inner -> Leaf`) projects Leaf; an included folder
        // is not marked as a bridge (no MergeIntoExcluded for new local files inside it).
        let state = TreeState {
            remote: vec![
                r_dir("outer", "root", "Outer"),
                r_dir("inner", "outer", "Inner"),
                r_dir("leaf", "inner", "Leaf"),
                remote_file("f1", "leaf", "a.txt", "s1", 10),
                r_dir("inc", "root", "Included"),
            ],
            local: vec![
                l_dir(1, &["Included"]),
                local_file(2, &["Included", "new.txt"], "s2", 20),
            ],
            synced: vec![s_row("inc", 1, "root", "Included", None, 0)],
            selection_rules: HashMap::from([
                (FileId("root".into()), SelectionMode::Exclude),
                (FileId("leaf".into()), SelectionMode::Include),
                (FileId("inc".into()), SelectionMode::Include),
            ]),
            ..Default::default()
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);
        assert!(
            p.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::DownloadNew { file_id, .. } if file_id.0 == "f1"))
        );
        assert!(
            !p.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::MergeIntoExcluded { .. }))
        );

        // Non-folder remote item with a bogus child in corrupt metadata is not traversed.
        let corrupt = TreeState {
            remote: vec![
                remote_file("not-dir", "root", "doc.txt", "s1", 5),
                remote_file("ghost", "not-dir", "child.txt", "s2", 5),
            ],
            ..Default::default()
        };
        let pc = plan(&ctx(ProfileSyncMode::ReadOnly), &corrupt);
        assert!(
            !pc.ops.iter().any(
                |o| matches!(o, PlannedOp::DownloadNew { file_id, .. } if file_id.0 == "ghost")
            )
        );

        // Ancestor walk guard > 256: 259-folder chain bridges d0 at guard=257; 260 stops before d0.
        let chain = |len: usize| -> Vec<RemoteItem> {
            (0..len)
                .map(|i| {
                    let parent = if i == 0 {
                        "root".into()
                    } else {
                        format!("d{}", i - 1)
                    };
                    r_dir(&format!("d{i}"), &parent, &format!("D{i}"))
                })
                .collect()
        };
        let deep_ok = TreeState {
            remote: chain(259),
            selection_rules: HashMap::from([
                (FileId("root".into()), SelectionMode::Exclude),
                (FileId("d258".into()), SelectionMode::Include),
            ]),
            ..Default::default()
        };
        assert!(plan(&ctx(ProfileSyncMode::ReadOnly), &deep_ok)
            .ops
            .iter()
            .any(|o| matches!(o, PlannedOp::CreateLocalDir { file_id, .. } if file_id.0 == "d258")));
        let deep_stop = TreeState {
            remote: chain(260),
            selection_rules: HashMap::from([
                (FileId("root".into()), SelectionMode::Exclude),
                (FileId("d259".into()), SelectionMode::Include),
            ]),
            ..Default::default()
        };
        assert!(
            plan(&ctx(ProfileSyncMode::ReadOnly), &deep_stop)
                .ops
                .is_empty()
        );
    }

    #[test]
    fn unseen_descendant_ancestor_walk_protects_grandparent_and_caps_at_256() {
        let state = TreeState {
            remote: vec![
                r_dir("outer", "root", "Outer"),
                r_dir("inner", "outer", "Inner"),
                remote_file("secret", "inner", "secret.txt", "s", 10),
            ],
            synced: vec![
                s_row("outer", 1, "root", "Outer", None, 0),
                s_row("inner", 2, "outer", "Inner", None, 0),
            ],
            selection_rules: HashMap::from([(FileId("secret".into()), SelectionMode::Exclude)]),
            ..Default::default()
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);
        assert!(
            !p.ops.iter().any(
                |o| matches!(o, PlannedOp::TrashRemote { file_id, .. } if file_id.0 == "outer")
            )
        );
        assert_eq!(p.report.download_count, 2);

        // Deep chain (260 folders + excluded leaf at d259): guard=257 protects d2, stops before d1.
        let mut remote = Vec::with_capacity(261);
        let mut synced = Vec::with_capacity(260);
        for i in 0..260u32 {
            let parent = if i == 0 {
                "root".into()
            } else {
                format!("d{}", i - 1)
            };
            let name = format!("D{i}");
            remote.push(r_dir(&format!("d{i}"), &parent, &name));
            let mut row = s_row(&format!("d{i}"), 1, &parent, &name, None, 0);
            row.local_file_id = LocalFileId(i.to_be_bytes().to_vec());
            synced.push(row);
        }
        remote.push(remote_file("ex", "d259", "x.txt", "s", 1));
        let deep = TreeState {
            remote,
            synced,
            selection_rules: HashMap::from([(FileId("ex".into()), SelectionMode::Exclude)]),
            ..Default::default()
        };
        let pd = plan(&ctx(ProfileSyncMode::ReadWrite), &deep);
        assert!(
            pd.ops.iter().any(
                |o| matches!(o, PlannedOp::CreateLocalDir { file_id, .. } if file_id.0 == "d2")
            )
        );
        assert!(
            pd.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::TrashRemote { file_id, .. } if file_id.0 == "d1"))
        );
    }

    #[test]
    fn save_by_rename_type_guards_inode_replacement_and_disappearance_boundary() {
        let base_ctx = ctx(ProfileSyncMode::ReadWrite);
        // 1. Type mismatch at same path must never trigger save-by-rename adoption.
        let mismatch = TreeState {
            remote: vec![
                r_dir("d1", "root", "DirName"),
                remote_file("f1", "root", "FileName", "s1", 10),
            ],
            local: vec![
                local_file(10, &["DirName"], "x", 5),
                l_dir(11, &["FileName"]),
            ],
            synced: vec![
                s_row("d1", 1, "root", "DirName", None, 0),
                s_row("f1", 2, "root", "FileName", Some("s1"), 10),
            ],
            ..Default::default()
        };
        let pm = plan(&base_ctx, &mismatch);
        assert!(
            !pm.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::AdoptDir { .. } | PlannedOp::AdoptFile { .. }))
        );

        // 2. Replaced inodes with matching types/content -> AdoptDir + AdoptFile + adopt_count == 2.
        let replaced = TreeState {
            remote: vec![
                r_dir("d1", "root", "Folder"),
                remote_file("f1", "root", "same.txt", "s1", 10),
            ],
            local: vec![
                l_dir(10, &["Folder"]),
                local_file(11, &["same.txt"], "s1", 10),
            ],
            synced: vec![
                s_row("d1", 1, "root", "Folder", None, 0),
                s_row("f1", 2, "root", "same.txt", Some("s1"), 10),
            ],
            ..Default::default()
        };
        let pr = plan(&base_ctx, &replaced);
        assert!(pr.ops.iter().any(|o| matches!(o, PlannedOp::AdoptDir { local_file_id, .. } if *local_file_id == LocalFileId(vec![10]))));
        assert!(pr.ops.iter().any(|o| matches!(o, PlannedOp::AdoptFile { local_file_id, .. } if *local_file_id == LocalFileId(vec![11]))));
        assert_eq!(pr.report.adopt_count, 2);

        // 3. Exact 30s disappearance hold boundary: 29s holds, 30s trashes.
        let mut g29 = local_file(2, &["g29.txt"], "s1", 10);
        g29.disappeared_at =
            Some(base_ctx.now - jiff::SignedDuration::from_secs(LOCAL_DISAPPEARANCE_HOLD_SECS - 1));
        let mut g30 = local_file(3, &["g30.txt"], "s2", 10);
        g30.disappeared_at =
            Some(base_ctx.now - jiff::SignedDuration::from_secs(LOCAL_DISAPPEARANCE_HOLD_SECS));
        let hold_state = TreeState {
            remote: vec![
                remote_file("f29", "root", "g29.txt", "s1", 10),
                remote_file("f30", "root", "g30.txt", "s2", 10),
            ],
            local: vec![g29, g30],
            synced: vec![
                s_row("f29", 2, "root", "g29.txt", Some("s1"), 10),
                s_row("f30", 3, "root", "g30.txt", Some("s2"), 10),
            ],
            ..Default::default()
        };
        let ph = plan(&base_ctx, &hold_state);
        assert!(
            !ph.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::TrashRemote { file_id, .. } if file_id.0 == "f29"))
        );
        assert!(
            ph.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::TrashRemote { file_id, .. } if file_id.0 == "f30"))
        );

        // 4. Content-match move must not match a Drive stub or a synced dir (unique hashes so gone_by_content == 1).
        let mut stub_sync = s_row("st", 4, "root", "Doc", Some("sha-stub"), 10);
        stub_sync.agreed_local_name = "Doc.gdoc".into();
        let content_guard = TreeState {
            remote: vec![r_stub("st", "root", "Doc"), r_dir("d-sha", "root", "DirX")],
            local: vec![
                local_file(20, &["moved-stub.txt"], "sha-stub", 10),
                local_file(21, &["moved-dir.txt"], "sha-dir", 10),
            ],
            synced: vec![
                stub_sync,
                s_row("d-sha", 5, "root", "DirX", Some("sha-dir"), 10),
            ],
            ..Default::default()
        };
        let pcg = plan(&base_ctx, &content_guard);
        assert!(!pcg.ops.iter().any(|o| matches!(o, PlannedOp::MoveOrRenameRemote { file_id, .. } if file_id.0 == "st" || file_id.0 == "d-sha")));
    }

    #[test]
    fn move_flags_post_move_disambiguation_and_detached_effective_path() {
        let base_ctx = ctx(ProfileSyncMode::ReadWrite);
        let mut s_dr = s_row("f-dr", 4, "root", "dup.txt", Some("old"), 10);
        s_dr.agreed_local_name = "dup (2).txt".into();
        s_dr.was_disambiguated = true;
        let mut s_dm = s_row("f-dm", 5, "root", "dup.txt", Some("old"), 10);
        s_dm.agreed_local_name = "dup (3).txt".into();
        s_dm.was_disambiguated = true;

        let state = TreeState {
            remote: vec![
                r_dir("sub", "root", "Sub"),
                remote_file("f-case", "root", "a.txt", "s", 10),
                remote_file("f-ren", "root", "b.txt", "s", 10),
                remote_file("f-mvcase", "root", "c.txt", "s", 10),
                remote_file("f-dr", "root", "dup.txt", "old", 10),
                remote_file("f-dm", "root", "dup.txt", "old", 10),
            ],
            local: vec![
                l_dir(1, &["Sub"]),
                local_file(2, &["A.txt"], "s", 10),
                local_file(3, &["b2.txt"], "s", 10),
                local_file(6, &["Sub", "C.txt"], "s", 10),
                local_file(4, &["unique.txt"], "new1", 15),
                local_file(5, &["Sub", "dup (3).txt"], "new2", 25),
            ],
            synced: vec![
                s_row("sub", 1, "root", "Sub", None, 0),
                s_row("f-case", 2, "root", "a.txt", Some("s"), 10),
                s_row("f-ren", 3, "root", "b.txt", Some("s"), 10),
                s_row("f-mvcase", 6, "root", "c.txt", Some("s"), 10),
                s_dr,
                s_dm,
            ],
            ..Default::default()
        };
        let p = plan(&base_ctx, &state);
        let case_flag = |id: &str| {
            p.ops.iter().find_map(|o| match o {
                PlannedOp::MoveOrRenameRemote {
                    file_id,
                    is_case_only,
                    ..
                } if file_id.0 == id => Some(*is_case_only),
                _ => None,
            })
        };
        assert_eq!(case_flag("f-case"), Some(true));
        assert_eq!(case_flag("f-ren"), Some(false));
        assert_eq!(case_flag("f-mvcase"), Some(false));

        let disamb_flag = |id: &str| {
            p.ops.iter().find_map(|o| match o {
                PlannedOp::UploadUpdate {
                    file_id,
                    was_disambiguated,
                    ..
                } if file_id.0 == id => Some(*was_disambiguated),
                _ => None,
            })
        };
        assert_eq!(disamb_flag("f-dr"), Some(false));
        assert_eq!(disamb_flag("f-dm"), Some(true));

        // File moved locally into a detached folder while edited on Drive drops its synced_node
        // and skips DownloadReplace so the detached copy is never overwritten (#221).
        let mut det = l_dir(10, &["Detached"]);
        det.item_tag = Some("detached=1".into());
        let mut rem_ed = remote_file("f-det", "root", "report.txt", "new-sha", 50);
        rem_ed.head_revision_id = Some(RevisionId("r2".into()));
        let det_state = TreeState {
            remote: vec![rem_ed],
            local: vec![
                det,
                local_file(11, &["Detached", "report.txt"], "old-sha", 10),
            ],
            synced: vec![s_row(
                "f-det",
                11,
                "root",
                "report.txt",
                Some("old-sha"),
                10,
            )],
            ..Default::default()
        };
        let pd = plan(&base_ctx, &det_state);
        assert!(pd.ops.iter().any(|o| matches!(
            o,
            PlannedOp::DetachSyncedItem {
                file_id,
                rel_path,
                set_detached_rule: true,
            } if file_id.0 == "f-det" && rel_path.to_string() == "Detached/report.txt"
        )));
        assert!(
            !pd.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::DownloadReplace { .. }))
        );

        // #221: synthetic `detached=` tag on a folder with NO explicit Include rule (only
        // inherited from root) still blocks uploads; equal-length Include override beats Detached.
        let mut det_inh = l_dir(20, &["NoRuleDet"]);
        det_inh.item_tag = Some("detached=1".into());
        let inh_state = TreeState {
            remote: vec![r_dir("d-nr", "root", "NoRuleDet")],
            local: vec![
                det_inh,
                local_file(21, &["NoRuleDet", "stay.txt"], "sha", 5),
            ],
            ..Default::default()
        };
        let p_inh = plan(&base_ctx, &inh_state);
        assert!(
            !p_inh
                .ops
                .iter()
                .any(|o| matches!(o, PlannedOp::UploadNew { .. })),
            "inherited root Include must not override a detached= tag without an explicit Include rule"
        );
        assert!(!is_in_detached_subtree(
            &["d".into(), "f".into()],
            &[vec!["d".into()]],
            &[vec!["d".into()]],
        ));
        assert!(is_in_detached_subtree(
            &["d".into(), "f".into()],
            &[vec!["d".into()]],
            &[vec![]],
        ));
    }

    #[test]
    fn synced_stub_tampering_rename_and_same_name_stub_skip_adoption() {
        let mk_s = |fid: &str, lid: u8, name: &str, is_stub: bool| {
            let mut s = s_row(fid, lid, "root", name, None, 120);
            s.agreed_local_name = format!("{name}.gdoc");
            s.name_key = s.agreed_local_name.to_lowercase();
            s.is_stub = is_stub;
            s
        };
        let mk_l = |lid: u8, name: &str, size: u64, mtime: i128| {
            let mut l = local_file(lid, &[name], "", size);
            l.sha256 = None;
            l.mtime_nanos = mtime;
            l
        };
        let state = TreeState {
            remote: vec![
                r_stub("s-clean", "root", "Clean"),
                r_stub("s-size", "root", "BadSize"),
                r_stub("s-mtime", "root", "BadMtime"),
                r_stub("s-ren", "root", "Renamed"),
                r_stub("s-conv", "root", "Converted"),
            ],
            local: vec![
                mk_l(1, "Clean.gdoc", 120, 1000),
                mk_l(2, "BadSize.gdoc", 999, 1000),
                mk_l(3, "BadMtime.gdoc", 120, 9999),
                mk_l(4, "Renamed.gdoc", 120, 1000),
                mk_l(5, "Converted.gdoc", 120, 1000),
            ],
            synced: vec![
                mk_s("s-clean", 1, "Clean", true),
                mk_s("s-size", 2, "BadSize", true),
                mk_s("s-mtime", 3, "BadMtime", true),
                mk_s("s-ren", 4, "OldName", true),
                mk_s("s-conv", 5, "Converted", false),
            ],
            ..Default::default()
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);
        let written: HashSet<&str> = p
            .ops
            .iter()
            .filter_map(|o| match o {
                PlannedOp::WriteLocalStub { file_id, .. } => Some(file_id.0.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            written,
            HashSet::from(["s-size", "s-mtime", "s-ren", "s-conv"])
        );
        assert!(
            !p.ops
                .iter()
                .any(|o| matches!(o, PlannedOp::AdoptFile { .. }))
        );
        assert_eq!(p.report.download_count, 4);
    }

    #[test]
    fn report_counters_and_queue_preview_cover_every_branch() {
        let base_ctx = ctx(ProfileSyncMode::ReadWrite);
        let r2 = |id: &str, name: &str, sha: &str, sz: u64| {
            let mut r = remote_file(id, "root", name, sha, sz);
            r.head_revision_id = Some(RevisionId("r2".into()));
            r
        };
        let mut s_touch = s_row("f-touch", 4, "root", "touch.txt", None, 40);
        s_touch.mtime_nanos = 500;
        let mut det = l_dir(20, &["Det"]);
        det.item_tag = Some("detached=1".into());
        let mut sym = local_file(22, &["link"], "", 0);
        sym.kind = EntryKind::Symlink;

        let state = TreeState {
            remote: vec![
                r2("f-rest", "rest.txt", "sha-new", 111),
                r2("f-same", "same.txt", "sha-both", 20),
                r2("f-conf", "conf.txt", "sha-rem", 200),
                r2("f-dl", "dl.txt", "sha-r2", 300),
                remote_file("f-touch", "root", "touch.txt", "sha-t", 40),
                remote_file("f-up", "root", "up.txt", "sha-old", 50),
                remote_file("f-mv", "root", "mv.txt", "sha-mv", 10),
                r_dir("d-new", "root", "NewDir"),
                r_dir("d-clash", "root", "ClashDir"),
                r_stub("s-new", "root", "NewDoc"),
            ],
            local: vec![
                local_file(2, &["same.txt"], "sha-both", 20),
                local_file(3, &["conf.txt"], "sha-loc", 75),
                local_file(12, &["dl.txt"], "sha-r1", 10),
                local_file(4, &["touch.txt"], "sha-t", 40),
                local_file(5, &["up.txt"], "sha-edited", 80),
                local_file(6, &["mv-renamed.txt"], "sha-mv", 10),
                local_file(7, &["ClashDir"], "clash", 12),
                det,
                local_file(21, &["Det", "in-det.txt"], "x", 5),
                sym,
                local_file(23, &[".DS_Store"], "x", 5),
                local_file(24, &["GhostParent", "orphan.txt"], "x", 5),
            ],
            synced: vec![
                s_row("f-rest", 1, "root", "rest.txt", Some("sha-old"), 10),
                s_row("f-same", 2, "root", "same.txt", Some("sha-old"), 10),
                s_row("f-conf", 3, "root", "conf.txt", Some("sha-old"), 10),
                s_row("f-dl", 12, "root", "dl.txt", Some("sha-r1"), 10),
                s_touch,
                s_row("f-up", 5, "root", "up.txt", Some("sha-old"), 50),
                s_row("f-mv", 6, "root", "mv.txt", Some("sha-mv"), 10),
            ],
            ..Default::default()
        };

        let rw = plan(&base_ctx, &state);
        assert_eq!(rw.report.generated_at, Some(base_ctx.now));
        assert_eq!(rw.report.adopt_count, 2);
        assert_eq!(rw.report.conflict_count, 2);
        assert_eq!(rw.report.download_count, 6);
        assert_eq!(rw.report.download_bytes, 611);
        assert_eq!(rw.report.upload_count, 2);
        assert_eq!(rw.report.upload_bytes, 155);
        assert_eq!(rw.report.skipped_count, 5);
        assert_eq!(rw.queue_preview.queued_downloads, 6);
        assert_eq!(rw.queue_preview.queued_download_bytes, 611);
        assert_eq!(rw.queue_preview.queued_uploads, 2);
        assert_eq!(rw.queue_preview.queued_upload_bytes, 155);
        assert_eq!(rw.queue_preview.queued_metadata_ops, 1);
        assert_eq!(
            rw.queue_preview.max_download_workers,
            crate::executor::DEFAULT_CONCURRENT_DOWNLOADS
        );
        assert_eq!(
            rw.queue_preview.max_upload_workers,
            crate::executor::DEFAULT_CONCURRENT_UPLOADS
        );

        let ro = plan(&ctx(ProfileSyncMode::ReadOnly), &state);
        assert_eq!(ro.queue_preview.queued_uploads, 0);
        assert_eq!(ro.queue_preview.queued_upload_bytes, 0);
        assert_eq!(ro.queue_preview.queued_metadata_ops, 0);
    }

    #[test]
    fn step3_root_save_by_rename_guards_and_excluded_non_owned_hold_reason() {
        let trashed = |id: &str, name: &str| {
            let mut r = remote_file(id, "root", name, "old", 10);
            r.trashed = true;
            r
        };
        let mut shared_excl = remote_file("f-shared", "d-ex", "sh.txt", "s", 10);
        shared_excl.owned_by_me = false;
        let mut t_work = r_dir("d-work", "root", "Work");
        t_work.trashed = true;
        let mut t_other = r_dir("d-other", "root", "Other");
        t_other.trashed = true;
        let mut t_freed = remote_file("f-freed", "root", "freed.txt", "s", 10);
        t_freed.trashed = true;

        let state = TreeState {
            remote: vec![
                trashed("f-root", "root.txt"),
                trashed("f-dc", "nowdir"),
                trashed("f-tm", "taken.txt"),
                remote_file("f-winner", "root", "taken.txt", "win", 15),
                r_dir("d-ex", "root", "Ex"),
                shared_excl,
                t_work,
                remote_file("f-we", "d-work", "edit.txt", "old", 10),
                t_other,
                t_freed,
                remote_file("f-into", "root", "freed.txt", "mv", 10),
            ],
            local: vec![
                local_file(10, &["root.txt"], "edited", 42),
                l_dir(11, &["nowdir"]),
                local_file(12, &["taken.txt"], "win", 15),
                local_file(13, &["Ex", "sh.txt"], "s", 10),
                l_dir(14, &["Work"]),
                local_file(15, &["Work", "edit.txt"], "edited2", 18),
                l_dir(16, &["Other"]),
                local_file(17, &["freed.txt"], "s", 10),
                local_file(18, &["src.txt"], "mv", 10),
            ],
            synced: vec![
                s_row("f-root", 1, "root", "root.txt", Some("old"), 10),
                s_row("f-dc", 2, "root", "nowdir", Some("old"), 10),
                s_row("f-tm", 3, "root", "taken.txt", Some("old"), 10),
                s_row("f-shared", 13, "d-ex", "sh.txt", Some("s"), 10),
                s_row("d-work", 14, "root", "Work", None, 0),
                s_row("f-we", 15, "d-work", "edit.txt", Some("old"), 10),
                s_row("d-other", 16, "root", "Other", None, 0),
                s_row("f-freed", 17, "root", "freed.txt", Some("s"), 10),
                s_row("f-into", 18, "root", "src.txt", Some("mv"), 10),
            ],
            selection_rules: HashMap::from([(FileId("d-ex".into()), SelectionMode::Exclude)]),
            ..Default::default()
        };
        let p = plan(&ctx(ProfileSyncMode::ReadWrite), &state);
        assert!(p.ops.iter().any(|o| matches!(o, PlannedOp::ResolveEditVsDelete { original_file_id, local_file_id, .. } if original_file_id.0 == "f-root" && *local_file_id == LocalFileId(vec![10]))));
        assert_eq!(p.report.conflict_count, 2);
        assert_eq!(p.report.upload_count, 4);
        assert_eq!(p.report.upload_bytes, 60);
        assert!(
            p.ops.iter().any(
                |o| matches!(o, PlannedOp::PruneOrphanSynced { file_id } if file_id.0 == "f-dc")
            )
        );
        assert!(
            p.ops.iter().any(
                |o| matches!(o, PlannedOp::PruneOrphanSynced { file_id } if file_id.0 == "f-tm")
            )
        );
        assert!(p.ops.iter().any(|o| matches!(o, PlannedOp::HoldLocal { file_id, reason, .. } if file_id.0 == "f-shared" && reason == "remote_deleted_or_excluded")));
        assert!(
            p.ops.iter().any(
                |o| matches!(o, PlannedOp::HoldLocal { file_id, .. } if file_id.0 == "d-other")
            )
        );
        let into_renames: Vec<_> = p
            .ops
            .iter()
            .filter(
                |o| matches!(o, PlannedOp::RenameLocal { file_id, .. } if file_id.0 == "f-into"),
            )
            .collect();
        assert_eq!(
            into_renames.len(),
            1,
            "plain rename into freed slot must wait directly, not split via temp: {into_renames:?}"
        );
    }
}
