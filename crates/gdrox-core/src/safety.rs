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

//! Unbypassable Safety Gate & `PurgePermit` capability minting.
//!
//! Sits between the pure planner and the executor, covering both directions:
//! - Enforces preconditions before any deletion is believed.
//! - Enforces rolling 10-minute, top-level folder, and rolling 24-hour mass-delete thresholds
//!   persisted across restarts in `delete_ledger` and `safety_hold`.
//! - Allows non-destructive operations to continue syncing while held deletes await approval
//!   for their exact manifest.
//! - Exclusively mints [`PurgePermit`] for verified clean selective-sync unchecks and
//!   non-paused 30-day holding-area expirations.

use std::collections::{BTreeSet, HashSet};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::db::{DbError, HeldItemRow, StateDb};
use crate::planner::PlannedOp;
use crate::types::{AccountId, FileId, LocalizedMessage};

/// Structured message codes for Safety Gate hold reasons and Journal entries (#364).
pub const SAFETY_REASON_RANSOMWARE_BURST: &str = "safety_reason_ransomware_burst";
pub const SAFETY_REASON_UPLOAD_EXCLUDED_MERGE: &str = "safety_reason_upload_excluded_merge";
pub const SAFETY_REASON_PRECONDITIONS_NOT_MET: &str = "safety_reason_preconditions_not_met";
pub const SAFETY_REASON_TOP_LEVEL_FOLDER: &str = "safety_reason_top_level_folder";
pub const SAFETY_REASON_SHARED_DRIVE_ACCESS_LOST: &str = "safety_reason_shared_drive_access_lost";
pub const SAFETY_REASON_WORKSPACE_STUBS: &str = "safety_reason_workspace_stubs";
pub const SAFETY_REASON_10M_COUNT: &str = "safety_reason_10m_count";
pub const SAFETY_REASON_10M_BYTES: &str = "safety_reason_10m_bytes";
pub const SAFETY_REASON_10M_RATIO: &str = "safety_reason_10m_ratio";
pub const SAFETY_REASON_24H_COUNT: &str = "safety_reason_24h_count";
pub const SAFETY_REASON_24H_RATIO: &str = "safety_reason_24h_ratio";

pub const JOURNAL_SAFETY_HOLD: &str = "journal_safety_hold";
pub const JOURNAL_SAFETY_HOLD_APPROVED: &str = "journal_safety_hold_approved";
pub const JOURNAL_SAFETY_HOLD_RESTORED: &str = "journal_safety_hold_restored";

/// Every persisted message code emitted by `safety.rs` (#364).
pub const SAFETY_PERSISTED_MESSAGE_CODES: &[&str] = &[
    SAFETY_REASON_RANSOMWARE_BURST,
    SAFETY_REASON_UPLOAD_EXCLUDED_MERGE,
    SAFETY_REASON_PRECONDITIONS_NOT_MET,
    SAFETY_REASON_TOP_LEVEL_FOLDER,
    SAFETY_REASON_SHARED_DRIVE_ACCESS_LOST,
    SAFETY_REASON_WORKSPACE_STUBS,
    SAFETY_REASON_10M_COUNT,
    SAFETY_REASON_10M_BYTES,
    SAFETY_REASON_10M_RATIO,
    SAFETY_REASON_24H_COUNT,
    SAFETY_REASON_24H_RATIO,
    JOURNAL_SAFETY_HOLD,
    JOURNAL_SAFETY_HOLD_APPROVED,
    JOURNAL_SAFETY_HOLD_RESTORED,
];

/// Zero-sized capability token required by [`crate::LocalFs::purge`].
///
/// Private field guarantees only [`SafetyGate`] inside `gdrox-core::safety` can mint it.
#[derive(Debug)]
pub struct PurgePermit {
    _private: (),
}

impl PurgePermit {
    fn mint() -> Self {
        Self { _private: () }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteDirection {
    /// Remote deletion / exclusion removing local files (moves to 30-day holding area).
    RemoteToLocal,
    /// Local deletion trashing remote Drive items (Phase 4).
    LocalToRemote,
}

impl DeleteDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RemoteToLocal => "remote_to_local",
            Self::LocalToRemote => "local_to_remote",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafetyPreconditions {
    pub root_verified: bool,
    pub scan_complete: bool,
    pub account_matches: bool,
    pub rebuild_in_progress: bool,
}

impl SafetyPreconditions {
    pub fn all_satisfied(self) -> bool {
        self.root_verified
            && self.scan_complete
            && self.account_matches
            && !self.rebuild_in_progress
    }
}

impl Default for SafetyPreconditions {
    fn default() -> Self {
        Self {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafetyThresholds {
    pub window_10m_max_items: u64,
    pub window_10m_max_bytes: u64,
    pub window_10m_max_percent: u64,
    pub window_10m_min_percent_items: u64,
    pub window_24h_max_items: u64,
    pub window_24h_max_percent: u64,
    pub pause_on_top_level_folder: bool,
    /// Burst of local renames changing file extensions in a single pass (possible ransomware).
    pub ransomware_ext_change_burst: u64,
}

impl Default for SafetyThresholds {
    fn default() -> Self {
        Self {
            window_10m_max_items: 100,
            window_10m_max_bytes: 5 * 1024 * 1024 * 1024, // 5 GiB
            window_10m_max_percent: 10,
            window_10m_min_percent_items: 20,
            window_24h_max_items: 500,
            window_24h_max_percent: 25,
            pause_on_top_level_folder: true,
            ransomware_ext_change_burst: 20,
        }
    }
}

/// How many paths a hold listing shows before Review Full List.
pub const SAMPLE_PATHS: usize = 10;

/// Exact set of items covered by a safety-gate hold/approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyHoldManifest {
    pub file_ids: Vec<String>,
    /// Every held path, despite the name (holds from before #196 kept only 10). Listings show
    /// the first [`SAMPLE_PATHS`]; the app's Review Full List asks for all of them.
    pub sample_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GateDecision {
    /// Non-destructive ops plus any deletes approved by thresholds or explicit user approval.
    pub allowed_ops: Vec<PlannedOp>,
    /// Destructive ops held back pending user review.
    pub held_delete_ops: Vec<PlannedOp>,
    /// Database ID of the pending `safety_hold` if deletes were paused.
    pub hold_id: Option<i64>,
    pub hold_reason: Option<String>,
    /// Delete batches in `allowed_ops`, not yet counted: call [`AllowedDeletes::commit`] when
    /// the first delete of that direction runs.
    pub allowed_deletes: Vec<AllowedDeletes>,
    /// Approved upload-guard holds whose ops are in `allowed_ops`: call
    /// [`ApprovedUploads::commit`] when the first op it covers runs.
    pub approved_uploads: Vec<ApprovedUploads>,
}

/// An approved `upload_ransomware_guard` or `upload_merge_guard` hold. Like [`AllowedDeletes`],
/// it is marked executed only when its first guarded op runs, so a slice that ends before the
/// uploads leaves the approval in place for the next plan (#175).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedUploads {
    hold_id: i64,
    /// `None`: every upload or remote rename (ransomware guard). `Some`: only these exact
    /// uploads, folder creations and merge markers (merge guard, #252): a file added after the
    /// approval is not covered.
    merge_paths: Option<HashSet<Vec<String>>>,
}

impl ApprovedUploads {
    pub fn covers(&self, op: &PlannedOp) -> bool {
        match &self.merge_paths {
            None => matches!(
                op,
                PlannedOp::UploadNew { .. }
                    | PlannedOp::UploadUpdate { .. }
                    | PlannedOp::MoveOrRenameRemote { .. }
            ),
            Some(paths) => match op {
                PlannedOp::UploadNew { rel_path, .. }
                | PlannedOp::CreateRemoteDir { rel_path, .. }
                | PlannedOp::MergeIntoExcluded { rel_path, .. } => {
                    paths.contains(rel_path.segments())
                }
                _ => false,
            },
        }
    }

    pub fn commit(&self, db: &StateDb) -> Result<(), DbError> {
        db.update_safety_hold_status(self.hold_id, "executed")
    }
}

/// A delete batch the gate allowed. Marking its approval executed and adding it to the rolling
/// ledger wait until a delete actually runs, so a slice that yields first leaves both as they
/// were and the next plan is allowed again (#160).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedDeletes {
    pub direction: DeleteDirection,
    approved_hold: Option<i64>,
    items: u64,
    bytes: u64,
}

impl AllowedDeletes {
    pub fn commit(
        &self,
        db: &StateDb,
        account_id: &AccountId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        if let Some(id) = self.approved_hold {
            db.update_safety_hold_status(id, "executed")?;
        }
        db.record_delete_ledger(
            account_id,
            self.direction.as_str(),
            now,
            self.items,
            self.bytes,
        )
    }
}

#[derive(Default)]
pub struct SafetyGate {
    pub thresholds: SafetyThresholds,
    /// Files about to be re-uploaded whose new content looks encrypted ([`looks_scrambled`]);
    /// the executor fills this in, since the gate itself reads no files (#187).
    pub scrambled_rewrites: HashSet<FileId>,
}

impl SafetyGate {
    pub fn new(thresholds: SafetyThresholds) -> Self {
        Self {
            thresholds,
            scrambled_rewrites: HashSet::new(),
        }
    }

    /// Evaluates planned operations through preconditions, persisted rolling thresholds,
    /// and exact-manifest approval checks for BOTH directions (`RemoteToLocal` and `LocalToRemote`).
    /// A rename that changes the extension, or a rewrite whose content looks encrypted: the
    /// two kinds of existing-file change that count toward the ransomware burst.
    fn suspicious_edit(&self, op: &PlannedOp) -> bool {
        match op {
            PlannedOp::MoveOrRenameRemote {
                old_drive_name,
                new_drive_name,
                ..
            } => file_extension_changed(old_drive_name, new_drive_name),
            PlannedOp::UploadUpdate { file_id, .. } => self.scrambled_rewrites.contains(file_id),
            _ => false,
        }
    }

    pub fn evaluate_plan(
        &self,
        db: &StateDb,
        account_id: &AccountId,
        now: Timestamp,
        preconditions: SafetyPreconditions,
        ops: &[PlannedOp],
    ) -> Result<GateDecision, DbError> {
        let mut held_delete_ops = Vec::new();
        let mut first_hold_id = None;
        let mut first_hold_reason = None;
        let mut approved_uploads = Vec::new();

        // #81: a large upload into an excluded Drive folder (a merge, #79) waits for review.
        let (merge_ops, ops) = self.hold_large_merges(
            db,
            account_id,
            now,
            ops,
            &mut first_hold_id,
            &mut first_hold_reason,
            &mut approved_uploads,
        )?;
        held_delete_ops.extend(merge_ops);

        // Ops carry their plan position so the allowed ones keep the planner's dependency order
        // (deletions before transfers); appending them at the end starved approved holds.
        let mut allowed: Vec<(usize, PlannedOp)> = Vec::new();
        let mut remote_to_local_deletes = Vec::new();
        let mut local_to_remote_deletes = Vec::new();
        let mut upload_ops = Vec::new();
        let mut ext_change_count = 0u64;
        let mut ext_change_ids = BTreeSet::new();
        let mut ext_change_samples = Vec::new();
        let mut allowed_deletes = Vec::new();
        let burst = self.thresholds.ransomware_ext_change_burst;
        let new_uploads = ops
            .iter()
            .filter(|op| matches!(op, PlannedOp::UploadNew { .. }))
            .count() as u64;
        // Renames and rewrites count toward the same burst, so look for renamed copies whenever
        // the two together could reach it; the lookup reads every row, so skip it otherwise (#241).
        let other_suspicious = ops.iter().filter(|op| self.suspicious_edit(op)).count() as u64;
        let vanished = if burst > 0 && new_uploads > 0 && new_uploads + other_suspicious >= burst {
            vanished_synced_names(db, account_id)?
        } else {
            VanishedNames::default()
        };
        let mut suspicious = |id: String, rel_path: &crate::types::RelPath| {
            ext_change_count += 1;
            ext_change_ids.insert(id);
            ext_change_samples.push(rel_path.to_string());
        };

        for (idx, op) in ops.iter().enumerate() {
            match op {
                PlannedOp::HoldLocal { .. } => remote_to_local_deletes.push((idx, op.clone())),
                PlannedOp::TrashRemote { .. } => local_to_remote_deletes.push((idx, op.clone())),
                PlannedOp::MoveOrRenameRemote {
                    file_id, rel_path, ..
                } => {
                    if self.suspicious_edit(op) {
                        suspicious(file_id.0.clone(), rel_path);
                    }
                    upload_ops.push((idx, op.clone()));
                }
                // A new file named after a synced file that vanished from disk, with an extension
                // added or swapped (`doc.pdf` -> `doc.pdf.locked`): an encrypted copy replacing it.
                PlannedOp::UploadNew {
                    rel_path,
                    parent_file_id: Some(parent),
                    drive_name,
                    ..
                } => {
                    if vanished.replaced_by(parent, drive_name) {
                        suspicious(format!("new:{rel_path}"), rel_path);
                    }
                    upload_ops.push((idx, op.clone()));
                }
                PlannedOp::UploadUpdate {
                    file_id, rel_path, ..
                } => {
                    if self.suspicious_edit(op) {
                        suspicious(file_id.0.clone(), rel_path);
                    }
                    upload_ops.push((idx, op.clone()));
                }
                PlannedOp::UploadNew { .. } => upload_ops.push((idx, op.clone())),
                _ => allowed.push((idx, op.clone())),
            }
        }

        // Ransomware burst heuristic: sudden mass rewrites/renames changing file extensions pause uploads.
        if self.thresholds.ransomware_ext_change_burst > 0
            && ext_change_count >= self.thresholds.ransomware_ext_change_burst
        {
            let manifest = SafetyHoldManifest {
                file_ids: ext_change_ids.into_iter().collect(),
                sample_paths: ext_change_samples,
            };
            let dir = "upload_ransomware_guard";
            if let Some(approved_id) = find_approved_manifest(db, account_id, dir, &manifest)? {
                approved_uploads.push(ApprovedUploads {
                    hold_id: approved_id,
                    merge_paths: None,
                });
                allowed.extend(upload_ops);
            } else if find_manifest_with_status(db, account_id, dir, &manifest, "restored")?
                .is_some()
            {
                // The user chose "Keep Paused" for exactly these files: stay paused quietly (#125).
                held_delete_ops.extend(upload_ops.into_iter().map(|(_, op)| op));
                held_delete_ops.extend(local_to_remote_deletes.drain(..).map(|(_, op)| op));
            } else {
                let reason = format!(
                    "burst of {ext_change_count} suspicious changes (extensions changed, files replaced by renamed copies, or rewritten with unreadable content): possible ransomware; uploads paused"
                );
                let reason_message = LocalizedMessage::new(SAFETY_REASON_RANSOMWARE_BURST)
                    .with_arg("count", ext_change_count);
                let hold_id = create_or_reuse_hold(
                    db,
                    account_id,
                    dir,
                    &reason,
                    &reason_message,
                    ext_change_count,
                    0,
                    &manifest,
                    now,
                )?;
                if first_hold_id.is_none() {
                    first_hold_id = Some(hold_id);
                    first_hold_reason = Some(reason);
                }
                held_delete_ops.extend(upload_ops.into_iter().map(|(_, op)| op));
                // Trashing the vanished originals would end the match that holds their encrypted
                // copies, and they would then upload: Drive keeps the originals until approval.
                held_delete_ops.extend(local_to_remote_deletes.drain(..).map(|(_, op)| op));
            }
        } else {
            allowed.extend(upload_ops);
        }

        for (direction, batch) in [
            (DeleteDirection::RemoteToLocal, remote_to_local_deletes),
            (DeleteDirection::LocalToRemote, local_to_remote_deletes),
        ] {
            if batch.is_empty() {
                continue;
            }
            let batch_ops: Vec<PlannedOp> = batch.iter().map(|(_, op)| op.clone()).collect();
            match self.evaluate_direction(
                db,
                account_id,
                now,
                preconditions,
                direction,
                &batch_ops,
            )? {
                DirectionOutcome::Allowed(commit) => {
                    allowed.extend(batch);
                    allowed_deletes.push(commit);
                }
                DirectionOutcome::Held { hold_id, reason } => {
                    if first_hold_id.is_none() {
                        first_hold_id = Some(hold_id);
                        first_hold_reason = Some(reason);
                    }
                    held_delete_ops.extend(batch_ops);
                }
            }
        }

        allowed.sort_by_key(|(idx, _)| *idx);
        let allowed_ops = allowed.into_iter().map(|(_, op)| op).collect();
        Ok(GateDecision {
            allowed_ops,
            held_delete_ops,
            hold_id: first_hold_id,
            hold_reason: first_hold_reason,
            allowed_deletes,
            approved_uploads,
        })
    }

    /// Splits off the uploads under `MergeIntoExcluded` markers when they exceed the 10-minute
    /// item or byte limits and the user hasn't approved that exact set of folders yet.
    /// Returns (held ops, ops left to evaluate).
    #[allow(clippy::too_many_arguments)]
    fn hold_large_merges(
        &self,
        db: &StateDb,
        account_id: &AccountId,
        now: Timestamp,
        ops: &[PlannedOp],
        first_hold_id: &mut Option<i64>,
        first_hold_reason: &mut Option<String>,
        approved_uploads: &mut Vec<ApprovedUploads>,
    ) -> Result<(Vec<PlannedOp>, Vec<PlannedOp>), DbError> {
        let mut merges = Vec::new();
        let mut same_name = 0u64;
        for op in ops {
            if let PlannedOp::MergeIntoExcluded {
                rel_path,
                folder_id,
                same_name_files,
            } = op
            {
                merges.push((
                    rel_path.segments(),
                    folder_id.0.clone(),
                    rel_path.to_string(),
                ));
                same_name += same_name_files;
            }
        }
        if merges.is_empty() {
            return Ok((Vec::new(), ops.to_vec()));
        }
        // A folder the user already keeps inside a merged folder (an `Include`d child) is not part
        // of the merge: an item whose parent is an existing Drive folder deeper than the merged
        // folder sits in one, and so does everything below it (#252). Direct children of the
        // merged folder have the folder itself as parent, which `in_merge` never treats as deeper.
        // "Kept" folders: the user already syncs them (an `Include`d child, or a subfolder an
        // earlier merge created, which the executor gave an Include rule), so items inside are
        // normal syncing, not part of the merge. This is a heuristic: it reads no selection
        // rules, so any existing Drive folder deeper than the merged one counts as kept.
        let kept_dirs: Vec<&[String]> = ops
            .iter()
            .filter_map(|op| match op {
                PlannedOp::UploadNew {
                    parent_file_id: Some(_),
                    parent_rel_path,
                    ..
                }
                | PlannedOp::CreateRemoteDir {
                    parent_file_id: Some(_),
                    parent_rel_path,
                    ..
                } => Some(parent_rel_path.segments()),
                _ => None,
            })
            .collect();
        // The marker itself is held too, so a held merge logs nothing until it is approved.
        let in_merge = |op: &PlannedOp| {
            let path = match op {
                PlannedOp::UploadNew { rel_path, .. }
                | PlannedOp::CreateRemoteDir { rel_path, .. }
                | PlannedOp::MergeIntoExcluded { rel_path, .. } => rel_path.segments(),
                _ => return false,
            };
            merges.iter().any(|(m, _, _)| {
                path.starts_with(m)
                    && !kept_dirs
                        .iter()
                        .any(|k| k.len() > m.len() && k.starts_with(m) && path.starts_with(k))
            })
        };
        let (mut items, mut bytes) = (0u64, 0u64);
        let mut item_paths = Vec::new();
        for op in ops.iter().filter(|op| in_merge(op)) {
            match op {
                PlannedOp::UploadNew { size, rel_path, .. } => {
                    items += 1;
                    bytes += size;
                    item_paths.push(rel_path.to_string());
                }
                PlannedOp::CreateRemoteDir { rel_path, .. } => {
                    items += 1;
                    item_paths.push(rel_path.to_string());
                }
                _ => {}
            }
        }
        let t = self.thresholds;
        if items <= t.window_10m_max_items && bytes <= t.window_10m_max_bytes {
            return Ok((Vec::new(), ops.to_vec()));
        }
        // The folders and every item going into them: approving this set covers exactly these
        // items, so a file added later changes the set and asks again (#252).
        let folder_paths: Vec<String> = merges.iter().map(|(_, _, p)| p.clone()).collect();
        let manifest = SafetyHoldManifest {
            file_ids: merges
                .iter()
                .map(|(_, id, _)| id.clone())
                .chain(item_paths.iter().map(|p| format!("item:{p}")))
                .collect(),
            sample_paths: folder_paths.iter().cloned().chain(item_paths).collect(),
        };
        let dir = "upload_merge_guard";
        if let Some(approved_id) = find_approved_manifest(db, account_id, dir, &manifest)? {
            approved_uploads.push(ApprovedUploads {
                hold_id: approved_id,
                merge_paths: Some(
                    ops.iter()
                        .filter(|op| in_merge(op))
                        .filter_map(|op| match op {
                            PlannedOp::UploadNew { rel_path, .. }
                            | PlannedOp::CreateRemoteDir { rel_path, .. }
                            | PlannedOp::MergeIntoExcluded { rel_path, .. } => {
                                Some(rel_path.segments().to_vec())
                            }
                            _ => None,
                        })
                        .collect(),
                ),
            });
            return Ok((Vec::new(), ops.to_vec()));
        }
        if find_manifest_with_status(db, account_id, dir, &manifest, "restored")?.is_some() {
            // The user chose "Keep Paused" for exactly these folders: stay paused quietly (#125).
            return Ok(ops.iter().cloned().partition(|op| in_merge(op)));
        }
        let folders = folder_paths[..folder_paths.len().min(SAMPLE_PATHS)].join(", ");
        let mut reason = format!(
            "uploading {items} item(s) ({bytes} B) into excluded Drive folder(s): {folders}"
        );
        let mut reason_message = LocalizedMessage::new(SAFETY_REASON_UPLOAD_EXCLUDED_MERGE)
            .with_arg("items", items)
            .with_arg("bytes", bytes)
            .with_arg("folders", &folders)
            .with_arg("folder_count", merges.len());
        if same_name > 0 {
            reason.push_str(&format!(
                "; {same_name} file(s) share a name with a file already there (both would be kept)"
            ));
            reason_message = reason_message.with_arg("same_name", same_name);
        }
        let hold_id = create_or_reuse_hold(
            db,
            account_id,
            dir,
            &reason,
            &reason_message,
            items,
            bytes,
            &manifest,
            now,
        )?;
        *first_hold_id = Some(hold_id);
        *first_hold_reason = Some(reason);
        Ok(ops.iter().cloned().partition(|op| in_merge(op)))
    }

    fn evaluate_direction(
        &self,
        db: &StateDb,
        account_id: &AccountId,
        now: Timestamp,
        preconditions: SafetyPreconditions,
        direction: DeleteDirection,
        batch: &[PlannedOp],
    ) -> Result<DirectionOutcome, DbError> {
        let (batch_items, batch_bytes, top_level_disappeared, stub_deletions, manifest) =
            summarize_delete_ops(batch);
        let dir = direction.as_str();

        // 1. Preconditions: if anything is uncertain, pause deletes (never delete on uncertainty).
        if !preconditions.all_satisfied() {
            let reason = format!(
                "preconditions not met (root_verified={}, scan_complete={}, account_matches={}, rebuild={})",
                preconditions.root_verified,
                preconditions.scan_complete,
                preconditions.account_matches,
                preconditions.rebuild_in_progress
            );
            let reason_message = LocalizedMessage::new(SAFETY_REASON_PRECONDITIONS_NOT_MET)
                .with_arg("root_verified", preconditions.root_verified)
                .with_arg("scan_complete", preconditions.scan_complete)
                .with_arg("account_matches", preconditions.account_matches)
                .with_arg("rebuild", preconditions.rebuild_in_progress);
            let hold_id = create_or_reuse_hold(
                db,
                account_id,
                dir,
                &reason,
                &reason_message,
                batch_items,
                batch_bytes,
                &manifest,
                now,
            )?;
            return Ok(DirectionOutcome::Held { hold_id, reason });
        }

        // 2. Check if the user explicitly approved THIS EXACT manifest already.
        if let Some(approved_id) = find_approved_manifest(db, account_id, dir, &manifest)? {
            return Ok(DirectionOutcome::Allowed(AllowedDeletes {
                direction,
                approved_hold: Some(approved_id),
                items: batch_items,
                bytes: batch_bytes,
            }));
        }

        // 3. Evaluate thresholds against rolling 10-minute and 24-hour persisted ledgers.
        let total_synced = db.count_synced_items(account_id)?.max(batch_items);
        let (items_10m, bytes_10m) =
            db.sum_delete_ledger(account_id, dir, now - SignedDuration::from_mins(10))?;
        let (items_24h, _) =
            db.sum_delete_ledger(account_id, dir, now - SignedDuration::from_hours(24))?;

        let proj_10m_items = items_10m + batch_items;
        let proj_10m_bytes = bytes_10m + batch_bytes;
        let proj_24h_items = items_24h + batch_items;

        let t = self.thresholds;
        let mut tripped_reason: Option<(String, LocalizedMessage)> = None;

        if t.pause_on_top_level_folder && top_level_disappeared {
            let revoked = revoked_shared_drive_roots(batch);
            tripped_reason = Some(if revoked.is_empty() {
                (
                    "a top-level folder disappeared".into(),
                    LocalizedMessage::new(SAFETY_REASON_TOP_LEVEL_FOLDER),
                )
            } else {
                // Not a deletion: Drive no longer lists the drive for this account (#197).
                let drives = revoked.join(", ");
                (
                    format!(
                        "this account lost access to Shared Drive {drives}; its {batch_items} local item(s) wait for your choice"
                    ),
                    LocalizedMessage::new(SAFETY_REASON_SHARED_DRIVE_ACCESS_LOST)
                        .with_arg("drives", drives)
                        .with_arg("items", batch_items),
                )
            });
        } else if direction == DeleteDirection::LocalToRemote && stub_deletions > 0 {
            tripped_reason = Some((
                format!(
                    "deleting {stub_deletions} Google Workspace stub(s) requires confirmation (the stub is tiny, the cloud document is not)"
                ),
                LocalizedMessage::new(SAFETY_REASON_WORKSPACE_STUBS)
                    .with_arg("count", stub_deletions),
            ));
        } else if proj_10m_items > t.window_10m_max_items {
            tripped_reason = Some((
                format!(
                    "10-minute delete count ({proj_10m_items}) exceeds limit ({})",
                    t.window_10m_max_items
                ),
                LocalizedMessage::new(SAFETY_REASON_10M_COUNT)
                    .with_arg("count", proj_10m_items)
                    .with_arg("limit", t.window_10m_max_items),
            ));
        } else if proj_10m_bytes > t.window_10m_max_bytes {
            tripped_reason = Some((
                format!(
                    "10-minute delete volume ({proj_10m_bytes} B) exceeds limit ({} B)",
                    t.window_10m_max_bytes
                ),
                LocalizedMessage::new(SAFETY_REASON_10M_BYTES)
                    .with_arg("bytes", proj_10m_bytes)
                    .with_arg("limit_bytes", t.window_10m_max_bytes),
            ));
        } else if proj_10m_items >= t.window_10m_min_percent_items
            && total_synced > 0
            && proj_10m_items.saturating_mul(100)
                > total_synced.saturating_mul(t.window_10m_max_percent)
        {
            tripped_reason = Some((
                format!(
                    "10-minute delete ratio ({proj_10m_items}/{total_synced}) exceeds {}%",
                    t.window_10m_max_percent
                ),
                LocalizedMessage::new(SAFETY_REASON_10M_RATIO)
                    .with_arg("count", proj_10m_items)
                    .with_arg("total", total_synced)
                    .with_arg("percent", t.window_10m_max_percent),
            ));
        } else if proj_24h_items > t.window_24h_max_items {
            tripped_reason = Some((
                format!(
                    "24-hour delete count ({proj_24h_items}) exceeds limit ({})",
                    t.window_24h_max_items
                ),
                LocalizedMessage::new(SAFETY_REASON_24H_COUNT)
                    .with_arg("count", proj_24h_items)
                    .with_arg("limit", t.window_24h_max_items),
            ));
        } else if proj_24h_items >= t.window_10m_min_percent_items
            && total_synced > 0
            && proj_24h_items.saturating_mul(100)
                > total_synced.saturating_mul(t.window_24h_max_percent)
        {
            tripped_reason = Some((
                format!(
                    "24-hour delete ratio ({proj_24h_items}/{total_synced}) exceeds {}%",
                    t.window_24h_max_percent
                ),
                LocalizedMessage::new(SAFETY_REASON_24H_RATIO)
                    .with_arg("count", proj_24h_items)
                    .with_arg("total", total_synced)
                    .with_arg("percent", t.window_24h_max_percent),
            ));
        }

        if let Some((reason, reason_message)) = tripped_reason {
            let hold_id = create_or_reuse_hold(
                db,
                account_id,
                dir,
                &reason,
                &reason_message,
                batch_items,
                batch_bytes,
                &manifest,
                now,
            )?;
            return Ok(DirectionOutcome::Held { hold_id, reason });
        }

        // Within thresholds: allow; the ledger entry is written when the deletes run.
        Ok(DirectionOutcome::Allowed(AllowedDeletes {
            direction,
            approved_hold: None,
            items: batch_items,
            bytes: batch_bytes,
        }))
    }

    /// Approves a specific pending safety hold so its exact manifest executes on the next sync.
    pub fn approve_hold(
        db: &StateDb,
        account_id: &AccountId,
        hold_id: i64,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let hold = db
            .get_safety_hold(hold_id)?
            .ok_or_else(|| DbError::InvalidData(format!("safety hold #{hold_id} not found")))?;
        if &hold.account_id != account_id {
            return Err(DbError::InvalidData(
                "safety hold belongs to another account".into(),
            ));
        }
        // An upload guard kept paused can still be allowed later; nothing else asks again (#125).
        let kept_paused_upload = hold.status == "restored" && hold.direction.starts_with("upload_");
        if hold.status != "pending" && !kept_paused_upload {
            return Err(DbError::InvalidData(format!(
                "safety hold #{hold_id} is not pending (status={})",
                hold.status
            )));
        }
        db.update_safety_hold_status(hold_id, "approved")?;
        db.append_audit_log(
            account_id,
            now,
            "safety_hold_approved",
            None,
            None,
            &format!(
                "hold_id={hold_id}, items={}, bytes={}",
                hold.item_count, hold.total_bytes
            ),
        )?;
        let detail_message = LocalizedMessage::new(JOURNAL_SAFETY_HOLD_APPROVED)
            .with_arg("id", hold_id)
            .with_arg("count", hold.item_count);
        db.record_activity_localized(
            account_id,
            now,
            "safety_hold_approved",
            None,
            None,
            Some(hold.total_bytes),
            "approved",
            Some(&format!("hold #{hold_id} ({} items)", hold.item_count)),
            Some(&detail_message),
        )?;
        Ok(())
    }

    /// Dismisses a pending safety hold in favor of keeping the items (#125):
    /// - delete holds, either direction: stop tracking the items, so the deletion is never
    ///   planned again. A file deleted locally downloads again; a file deleted on Drive stays
    ///   on this Mac (and is uploaded again in Write Mode).
    /// - upload holds ("Keep Paused"): that exact set of files stays paused without a new hold.
    pub fn restore_hold(
        db: &StateDb,
        account_id: &AccountId,
        hold_id: i64,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let hold = db
            .get_safety_hold(hold_id)?
            .ok_or_else(|| DbError::InvalidData(format!("safety hold #{hold_id} not found")))?;
        if &hold.account_id != account_id {
            return Err(DbError::InvalidData(
                "safety hold belongs to another account".into(),
            ));
        }
        if hold.status != "pending" {
            return Err(DbError::InvalidData(format!(
                "safety hold #{hold_id} is {}, not pending",
                hold.status
            )));
        }
        db.update_safety_hold_status(hold_id, "restored")?;
        let is_delete_hold = hold.direction == DeleteDirection::LocalToRemote.as_str()
            || hold.direction == DeleteDirection::RemoteToLocal.as_str();
        if is_delete_hold
            && let Ok(manifest) = serde_json::from_str::<SafetyHoldManifest>(&hold.manifest_json)
        {
            for fid in manifest.file_ids {
                let _ = db.delete_synced_node(account_id, &FileId(fid));
            }
        }
        db.append_audit_log(
            account_id,
            now,
            "safety_hold_restored",
            None,
            None,
            &format!("hold_id={hold_id}, items={}", hold.item_count),
        )?;
        let detail_message =
            LocalizedMessage::new(JOURNAL_SAFETY_HOLD_RESTORED).with_arg("id", hold_id);
        db.record_activity_localized(
            account_id,
            now,
            "safety_hold_restored",
            None,
            None,
            None,
            "restored",
            Some(&format!("hold #{hold_id} rejected; files kept")),
            Some(&detail_message),
        )?;
        Ok(())
    }

    /// Mints a [`PurgePermit`] ONLY for a selective-sync folder uncheck that has already
    /// committed its `Exclude` rule in SQLite and verified zero dirty descendants.
    /// `root_folder_id` resolves the root-files row, which inherits from the root (#123).
    pub(crate) fn mint_for_verified_uncheck(
        db: &StateDb,
        account_id: &AccountId,
        folder_id: &FileId,
        root_folder_id: Option<&FileId>,
        all_descendants_verified_clean: bool,
    ) -> Result<Option<PurgePermit>, DbError> {
        if !all_descendants_verified_clean {
            return Ok(None);
        }
        let rules = db.list_selection_rules(account_id)?;
        let effective = if folder_id.0 == crate::selective::ROOT_FILES_RULE_ID
            && let Some(root) = root_folder_id
        {
            Some(crate::selective::root_file_mode(&rules, root))
        } else if let Some(explicit) = rules.get(folder_id).copied() {
            Some(explicit)
        } else {
            // Walk up `remote_node.parent_id` to resolve an inherited Exclude rule
            // (e.g., when a child's explicit Include rule was cleared to Inherit under an excluded parent).
            // One indexed parent lookup per level instead of loading every Drive item (#197).
            let mut cur = db.get_remote_parent_id(account_id, folder_id)?.flatten();
            let mut depth = 0usize;
            let mut found = None;
            while let Some(pid) = cur {
                depth += 1;
                if depth > 128 {
                    break;
                }
                if let Some(mode) = rules.get(&pid).copied() {
                    found = Some(mode);
                    break;
                }
                cur = db.get_remote_parent_id(account_id, &pid)?.flatten();
            }
            found
        };
        if effective != Some(crate::db::SelectionMode::Exclude) {
            return Ok(None);
        }
        Ok(Some(PurgePermit::mint()))
    }

    /// Mints a [`PurgePermit`] ONLY for a 30-day holding-area item whose retention period
    /// has expired AND while the profile is NOT paused and has NO pending safety holds.
    pub(crate) fn mint_for_expired_holding(
        db: &StateDb,
        account_id: &AccountId,
        item: &HeldItemRow,
        paused: bool,
        now: Timestamp,
    ) -> Result<Option<PurgePermit>, DbError> {
        if paused || db.has_pending_safety_holds(account_id)? {
            return Ok(None);
        }
        if item.expires_at > now {
            return Ok(None);
        }
        Ok(Some(PurgePermit::mint()))
    }

    /// Mints a [`PurgePermit`] ONLY for an explicit user-confirmed deletion of a specific
    /// item currently stored in the 30-day holding area.
    pub(crate) fn mint_for_user_holding_delete(
        db: &StateDb,
        account_id: &AccountId,
        held_id: i64,
    ) -> Result<Option<PurgePermit>, DbError> {
        let Some(row) = db.get_held_item(held_id)? else {
            return Ok(None);
        };
        if &row.account_id != account_id {
            return Ok(None);
        }
        Ok(Some(PurgePermit::mint()))
    }
}

enum DirectionOutcome {
    Allowed(AllowedDeletes),
    Held { hold_id: i64, reason: String },
}

/// Synced files whose local copy is gone, by `(parent, lowercased name)` and by stem.
#[derive(Default)]
struct VanishedNames {
    names: HashSet<(FileId, String)>,
    stems: HashSet<(FileId, String)>,
}

impl VanishedNames {
    fn replaced_by(&self, parent: &FileId, new_name: &str) -> bool {
        let lower = new_name.to_lowercase();
        if self.names.contains(&(parent.clone(), lower.clone())) {
            return false; // the same name back: a re-save, not a renamed copy
        }
        let Some((stem, ext)) = lower.rsplit_once('.') else {
            return false;
        };
        if stem.is_empty() || ext.is_empty() || ext.len() > 16 {
            return false;
        }
        let key = (parent.clone(), stem.to_string());
        self.names.contains(&key) || self.stems.contains(&key)
    }
}

fn vanished_synced_names(db: &StateDb, account_id: &AccountId) -> Result<VanishedNames, DbError> {
    // Only a recorded disappearance counts: a missing row says nothing.
    let gone: HashSet<_> = db
        .list_local_nodes(account_id)?
        .into_iter()
        .filter(|l| l.disappeared_at.is_some())
        .map(|l| l.local_file_id)
        .collect();
    let mut out = VanishedNames::default();
    for s in db.list_synced_nodes(account_id)? {
        if !gone.contains(&s.local_file_id) {
            continue;
        }
        let (Some(parent), name) = (s.agreed_parent_file_id, s.agreed_drive_name.to_lowercase())
        else {
            continue;
        };
        if let Some((stem, _)) = name.rsplit_once('.').filter(|(st, _)| !st.is_empty()) {
            out.stems.insert((parent.clone(), stem.to_string()));
        }
        out.names.insert((parent, name));
    }
    Ok(out)
}

/// Whether the start of a file looks encrypted: near-random bytes with no known file signature.
/// Compressed formats (zip-based documents, images, video, archives) are random-looking too, but
/// they start with a signature; files under 1 KiB are never judged (#187).
pub fn looks_scrambled(head: &[u8]) -> bool {
    const SIGNATURES: &[&[u8]] = &[
        b"%PDF",
        b"\x89PNG",
        b"\xFF\xD8\xFF",
        b"GIF8",
        b"PK\x03\x04",
        b"PK\x05\x06",
        b"\x1F\x8B",
        b"BZh",
        b"7z\xBC\xAF",
        b"Rar!",
        b"\xFD7zXZ",
        b"\x28\xB5\x2F\xFD",
        b"RIFF",
        b"OggS",
        b"ID3",
        b"fLaC",
        b"SQLite format 3",
        b"bplist",
        b"%!PS",
        b"{\\rtf",
        b"8BPS",
        b"II*\0",
        b"MM\0*",
        b"wOFF",
        b"wOF2",
        b"\xCF\xFA\xED\xFE",
        b"\xCA\xFE\xBA\xBE",
        b"\x1A\x45\xDF\xA3",
        b"\xD0\xCF\x11\xE0",
        b"BM",
        b"\0\0\x01\0",
    ];
    if head.len() < 1024
        || SIGNATURES.iter().any(|sig| head.starts_with(sig))
        || head.get(4..8) == Some(b"ftyp")
    {
        return false;
    }
    let mut counts = [0u32; 256];
    for &b in head {
        counts[b as usize] += 1;
    }
    let n = head.len() as f64;
    let entropy: f64 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum();
    entropy > 7.5
}

pub(crate) fn file_extension_changed(old_name: &str, new_name: &str) -> bool {
    let ext = |s: &str| {
        s.rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .filter(|e| !e.is_empty() && e.len() <= 16)
    };
    let old_ext = ext(old_name);
    let new_ext = ext(new_name);
    new_ext.is_some() && old_ext != new_ext
}

/// Top-level folders held because the account lost access to their Shared Drive.
fn revoked_shared_drive_roots(batch: &[PlannedOp]) -> Vec<String> {
    batch
        .iter()
        .filter_map(|op| match op {
            PlannedOp::HoldLocal {
                rel_path,
                is_dir: true,
                reason,
                ..
            } if reason == "shared_access_revoked" && rel_path.segments().len() == 1 => {
                Some(format!("'{rel_path}'"))
            }
            _ => None,
        })
        .collect()
}

fn summarize_delete_ops(ops: &[PlannedOp]) -> (u64, u64, bool, u64, SafetyHoldManifest) {
    let mut ids = BTreeSet::new();
    let mut sample_paths = Vec::new();
    let mut total_bytes = 0u64;
    let mut top_level_folder = false;
    let mut stub_deletions = 0u64;

    for op in ops {
        match op {
            PlannedOp::HoldLocal {
                file_id,
                rel_path,
                size,
                is_dir,
                ..
            } => {
                ids.insert(file_id.0.clone());
                total_bytes = total_bytes.saturating_add(*size);
                sample_paths.push(rel_path.to_string());
                if *is_dir && rel_path.segments().len() == 1 {
                    top_level_folder = true;
                }
            }
            PlannedOp::TrashRemote {
                file_id,
                rel_path,
                size,
                is_dir,
                is_stub,
            } => {
                ids.insert(file_id.0.clone());
                total_bytes = total_bytes.saturating_add(*size);
                sample_paths.push(rel_path.to_string());
                if *is_dir && rel_path.segments().len() == 1 {
                    top_level_folder = true;
                }
                if *is_stub {
                    stub_deletions += 1;
                }
            }
            _ => {}
        }
    }

    let manifest = SafetyHoldManifest {
        file_ids: ids.into_iter().collect(),
        sample_paths,
    };
    (
        ops.len() as u64,
        total_bytes,
        top_level_folder,
        stub_deletions,
        manifest,
    )
}

fn journal_safety_hold_message(id: i64, reason_message: &LocalizedMessage) -> LocalizedMessage {
    let mut msg = LocalizedMessage::new(JOURNAL_SAFETY_HOLD)
        .with_arg("id", id)
        .with_arg("reason_code", &reason_message.code);
    for (k, v) in &reason_message.args {
        msg.args.insert(k.clone(), v.clone());
    }
    msg
}

#[allow(clippy::too_many_arguments)]
fn create_or_reuse_hold(
    db: &StateDb,
    account_id: &AccountId,
    direction: &str,
    reason: &str,
    reason_message: &LocalizedMessage,
    item_count: u64,
    total_bytes: u64,
    manifest: &SafetyHoldManifest,
    now: Timestamp,
) -> Result<i64, DbError> {
    let manifest_json =
        serde_json::to_string(manifest).map_err(|e| DbError::InvalidData(e.to_string()))?;

    // A pending hold that shares any item with this batch is the same review: keep its id and
    // make it show the current batch, so later cycles never stack a second hold on it (#55).
    let batch_ids: BTreeSet<&str> = manifest.file_ids.iter().map(String::as_str).collect();
    let mut kept: Option<i64> = None;
    for existing in db.list_safety_holds(account_id, Some("pending"))? {
        if existing.direction != direction {
            continue;
        }
        if existing.manifest_json == manifest_json && kept.is_none() {
            kept = Some(existing.id);
            continue;
        }
        let overlaps = serde_json::from_str::<SafetyHoldManifest>(&existing.manifest_json)
            .map(|m| m.file_ids.iter().any(|f| batch_ids.contains(f.as_str())))
            .unwrap_or(false);
        if !overlaps {
            continue;
        }
        if kept.is_none() {
            db.update_safety_hold_contents_localized(
                existing.id,
                reason,
                item_count,
                total_bytes,
                &manifest_json,
                Some(reason_message),
            )?;
            db.append_audit_log(
                account_id,
                now,
                "safety_hold_updated",
                None,
                None,
                &format!(
                    "hold_id={}, direction={direction}, items={} -> {item_count}",
                    existing.id, existing.item_count
                ),
            )?;
            kept = Some(existing.id);
        } else {
            db.update_safety_hold_status(existing.id, "superseded")?;
            db.append_audit_log(
                account_id,
                now,
                "safety_hold_superseded",
                None,
                None,
                &format!("hold_id={}, by={}", existing.id, kept.unwrap_or_default()),
            )?;
        }
    }
    if let Some(id) = kept {
        return Ok(id);
    }

    let id = db.insert_safety_hold_localized(
        account_id,
        direction,
        reason,
        item_count,
        total_bytes,
        &manifest_json,
        now,
        Some(reason_message),
    )?;
    db.append_audit_log(
        account_id,
        now,
        "safety_hold_triggered",
        None,
        None,
        &format!("hold_id={id}, direction={direction}, items={item_count}, reason={reason}"),
    )?;
    let detail_message = journal_safety_hold_message(id, reason_message);
    db.record_activity_localized(
        account_id,
        now,
        "safety_hold",
        None,
        None,
        Some(total_bytes),
        "paused_for_review",
        Some(&format!("hold #{id}: {reason}")),
        Some(&detail_message),
    )?;
    Ok(id)
}

fn find_approved_manifest(
    db: &StateDb,
    account_id: &AccountId,
    direction: &str,
    manifest: &SafetyHoldManifest,
) -> Result<Option<i64>, DbError> {
    find_manifest_with_status(db, account_id, direction, manifest, "approved")
}

/// Finds a hold of `direction` and `status` whose items are exactly `manifest`'s.
fn find_manifest_with_status(
    db: &StateDb,
    account_id: &AccountId,
    direction: &str,
    manifest: &SafetyHoldManifest,
    status: &str,
) -> Result<Option<i64>, DbError> {
    let expected_ids: BTreeSet<&str> = manifest.file_ids.iter().map(String::as_str).collect();
    for hold in db.list_safety_holds(account_id, Some(status))? {
        if hold.direction != direction {
            continue;
        }
        if let Ok(stored) = serde_json::from_str::<SafetyHoldManifest>(&hold.manifest_json) {
            let stored_ids: BTreeSet<&str> = stored.file_ids.iter().map(String::as_str).collect();
            if stored_ids == expected_ids {
                return Ok(Some(hold.id));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileId, RelPath};

    // ---- #228: rolling windows, approval scope, expiry permit, extension check -------------

    fn ready() -> SafetyPreconditions {
        SafetyPreconditions {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        }
    }

    /// `n` nested local deletes (never a top-level folder) of `size` bytes each.
    fn deletes(n: usize, size: u64) -> Vec<PlannedOp> {
        (0..n)
            .map(|i| PlannedOp::HoldLocal {
                file_id: FileId(format!("del-{i}")),
                rel_path: RelPath::new(vec!["Work".into(), format!("f{i}.txt")]),
                size,
                is_dir: false,
                reason: "remote_deleted_or_excluded".into(),
            })
            .collect()
    }

    fn add_synced(db: &StateDb, acct: &AccountId, n: usize) {
        for i in 0..n {
            db.upsert_synced_node(&crate::db::SyncedNodeRow {
                account_id: acct.clone(),
                file_id: FileId(format!("s{i}")),
                local_file_id: crate::types::LocalFileId(vec![i as u8, (i >> 8) as u8]),
                agreed_parent_file_id: Some(FileId("root".into())),
                agreed_drive_name: format!("s{i}"),
                agreed_local_name: format!("s{i}"),
                name_key: format!("s{i}"),
                is_stub: false,
                was_disambiguated: false,
                content_sha256: None,
                content_md5: None,
                revision_id: None,
                size: 1,
                mtime_nanos: 0,
            })
            .unwrap();
        }
    }

    fn small_limits() -> SafetyThresholds {
        SafetyThresholds {
            window_10m_max_items: 5,
            window_10m_max_bytes: 1000,
            window_10m_max_percent: 30,
            window_10m_min_percent_items: 3,
            window_24h_max_items: 8,
            window_24h_max_percent: 100,
            pause_on_top_level_folder: true,
            ransomware_ext_change_burst: 20,
        }
    }

    /// Earlier deletes `(minutes ago, items, bytes)`, `synced` synced items, then a batch:
    /// the hold reason, or `None` when the batch is allowed.
    fn verdict(
        limits: SafetyThresholds,
        synced: usize,
        earlier: &[(i64, u64, u64)],
        batch: &[PlannedOp],
    ) -> Option<String> {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();
        add_synced(&db, &acct, synced);
        for &(ago, items, bytes) in earlier {
            db.record_delete_ledger(
                &acct,
                "remote_to_local",
                now - SignedDuration::from_mins(ago),
                items,
                bytes,
            )
            .unwrap();
        }
        SafetyGate::new(limits)
            .evaluate_plan(&db, &acct, now, ready(), batch)
            .unwrap()
            .hold_reason
    }

    /// Deletes spread over earlier cycles count toward the 10-minute item limit; a batch that
    /// reaches it exactly passes and one more is held. Older deletes don't count.
    #[test]
    fn ten_minute_item_window_adds_up_earlier_cycles() {
        let lim = small_limits;
        assert_eq!(verdict(lim(), 100, &[(5, 3, 0)], &deletes(2, 1)), None);
        let r = verdict(lim(), 100, &[(5, 3, 0)], &deletes(3, 1)).unwrap();
        assert!(r.starts_with("10-minute delete count (6)"), "{r}");
        assert_eq!(
            verdict(lim(), 100, &[(11, 3, 0)], &deletes(3, 1)),
            None,
            "deletes older than 10 minutes don't count"
        );
    }

    #[test]
    fn ten_minute_byte_window_adds_up_earlier_cycles() {
        let lim = small_limits;
        assert_eq!(verdict(lim(), 100, &[(5, 1, 900)], &deletes(1, 100)), None);
        let r = verdict(lim(), 100, &[(5, 1, 900)], &deletes(1, 101)).unwrap();
        assert!(r.starts_with("10-minute delete volume (1001 B)"), "{r}");
    }

    /// The share of synced items deleted in 10 minutes: at most 30% passes, more is held, and
    /// below the 3-item floor the share isn't checked.
    #[test]
    fn ten_minute_ratio_window() {
        let lim = small_limits;
        assert_eq!(
            verdict(lim(), 10, &[(5, 1, 0)], &deletes(2, 1)),
            None,
            "3/10 = 30%"
        );
        let r = verdict(lim(), 10, &[(5, 1, 0)], &deletes(3, 1)).unwrap();
        assert!(r.starts_with("10-minute delete ratio (4/10)"), "{r}");
        assert_eq!(
            verdict(lim(), 3, &[], &deletes(2, 1)),
            None,
            "2 items: under the floor"
        );
        let r = verdict(lim(), 3, &[], &deletes(3, 1)).unwrap();
        assert!(r.starts_with("10-minute delete ratio (3/3)"), "{r}");
    }

    /// Deletes earlier in the day, outside the 10-minute window, count toward the 24-hour
    /// limit; ones older than a day don't.
    #[test]
    fn day_item_window_adds_up_earlier_cycles() {
        let lim = small_limits;
        assert_eq!(verdict(lim(), 100, &[(120, 6, 0)], &deletes(2, 1)), None);
        let r = verdict(lim(), 100, &[(120, 6, 0)], &deletes(3, 1)).unwrap();
        assert!(r.starts_with("24-hour delete count (9)"), "{r}");
        assert_eq!(
            verdict(lim(), 100, &[(25 * 60, 6, 0)], &deletes(3, 1)),
            None,
            "deletes older than a day don't count"
        );
    }

    #[test]
    fn day_ratio_window() {
        let lim = || SafetyThresholds {
            window_24h_max_items: 1000,
            window_24h_max_percent: 50,
            ..small_limits()
        };
        assert_eq!(
            verdict(lim(), 20, &[(120, 8, 0)], &deletes(2, 1)),
            None,
            "10/20 = 50%"
        );
        let r = verdict(lim(), 20, &[(120, 8, 0)], &deletes(3, 1)).unwrap();
        assert!(r.starts_with("24-hour delete ratio (11/20)"), "{r}");
        assert_eq!(
            verdict(lim(), 2, &[], &deletes(2, 1)),
            None,
            "2 items: under the floor"
        );
    }

    /// An approved ransomware-guard hold covers every upload or remote rename; an approved
    /// merge-guard hold only uploads and folder creations under its merged folders.
    #[test]
    fn approved_uploads_cover_only_their_scope() {
        use crate::types::LocalFileId;
        let p = |segs: &[&str]| RelPath::new(segs.iter().map(|s| s.to_string()).collect());
        let upload_new = |path: &[&str]| PlannedOp::UploadNew {
            rel_path: p(path),
            local_file_id: LocalFileId(vec![1]),
            parent_file_id: None,
            parent_rel_path: p(&path[..path.len() - 1]),
            drive_name: path[path.len() - 1].into(),
            local_name: path[path.len() - 1].into(),
            name_key: path[path.len() - 1].into(),
            size: 1,
            is_dir: false,
        };
        let create_dir = |path: &[&str]| PlannedOp::CreateRemoteDir {
            rel_path: p(path),
            local_file_id: LocalFileId(vec![2]),
            parent_file_id: None,
            parent_rel_path: p(&path[..path.len() - 1]),
            drive_name: path[path.len() - 1].into(),
            local_name: path[path.len() - 1].into(),
            name_key: path[path.len() - 1].into(),
        };
        let merge = |path: &[&str]| PlannedOp::MergeIntoExcluded {
            rel_path: p(path),
            folder_id: FileId("x".into()),
            same_name_files: 0,
        };
        let upload_update = PlannedOp::UploadUpdate {
            file_id: FileId("u".into()),
            parent_file_id: None,
            rel_path: p(&["Merged", "a.txt"]),
            local_file_id: LocalFileId(vec![3]),
            drive_name: "a.txt".into(),
            local_name: "a.txt".into(),
            name_key: "a.txt".into(),
            was_disambiguated: false,
            base_revision_id: None,
            size: 1,
        };
        let download = deletes(1, 1).pop().unwrap();

        let ransomware = ApprovedUploads {
            hold_id: 1,
            merge_paths: None,
        };
        assert!(ransomware.covers(&upload_new(&["a.txt"])));
        assert!(ransomware.covers(&upload_update));
        assert!(!ransomware.covers(&create_dir(&["New"])));
        assert!(
            !ransomware.covers(&download),
            "a local delete is not an upload"
        );

        let merged = ApprovedUploads {
            hold_id: 2,
            merge_paths: Some(
                [
                    vec!["Merged".to_string()],
                    vec!["Merged".into(), "a.txt".into()],
                    vec!["Merged".into(), "Sub".into()],
                ]
                .into_iter()
                .collect(),
            ),
        };
        assert!(merged.covers(&upload_new(&["Merged", "a.txt"])));
        assert!(merged.covers(&create_dir(&["Merged", "Sub"])));
        assert!(merged.covers(&merge(&["Merged"])));
        assert!(
            !merged.covers(&upload_new(&["Merged", "later.txt"])),
            "a file added after the approval is not covered"
        );
        assert!(!merged.covers(&upload_new(&["Elsewhere", "a.txt"])));
        assert!(!merged.covers(&create_dir(&["Elsewhere"])));
        assert!(
            !merged.covers(&upload_update),
            "an update is not part of a merge"
        );
    }

    /// The gate's own expiry permit refuses while paused, while a hold waits, and before the
    /// item expires, whatever its caller already filtered.
    #[test]
    fn expiry_permit_checks_for_itself() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();
        let item = |expires_at| crate::db::HeldItemRow {
            id: 1,
            account_id: acct.clone(),
            file_id: None,
            original_rel_path: RelPath::new(vec!["a.txt".into()]),
            held_path: "h".into(),
            reason: "r".into(),
            reason_message: None,
            size_bytes: 1,
            held_at: now - SignedDuration::from_hours(31 * 24),
            expires_at,
            content_stamp: None,
        };
        let mint = |it: &crate::db::HeldItemRow, paused| {
            SafetyGate::mint_for_expired_holding(&db, &acct, it, paused, now)
                .unwrap()
                .is_some()
        };
        assert!(mint(&item(now), false), "expires now");
        assert!(mint(&item(now - SignedDuration::from_hours(24)), false));
        assert!(
            !mint(&item(now + SignedDuration::from_secs(1)), false),
            "not yet expired"
        );
        assert!(
            !mint(&item(now - SignedDuration::from_hours(24)), true),
            "paused"
        );
        create_or_reuse_hold(
            &db,
            &acct,
            "remote_to_local",
            "test",
            &LocalizedMessage::new(SAFETY_REASON_TOP_LEVEL_FOLDER),
            1,
            1,
            &summarize_delete_ops(&deletes(1, 1)).4,
            now,
        )
        .unwrap();
        assert!(
            !mint(&item(now - SignedDuration::from_hours(24)), false),
            "a hold waits"
        );
    }

    #[test]
    fn extension_change_means_a_new_extension() {
        assert!(file_extension_changed("report.docx", "report.docx.locked"));
        assert!(file_extension_changed("notes", "notes.enc"));
        assert!(
            !file_extension_changed("report.docx", "Report v2.docx"),
            "same extension"
        );
        assert!(
            !file_extension_changed("report.docx", "report.DOCX"),
            "case only"
        );
        assert!(
            !file_extension_changed("report.docx", "report"),
            "extension removed"
        );
        assert!(
            !file_extension_changed("report.docx", "report."),
            "empty extension"
        );
        assert!(
            !file_extension_changed("report.docx", "report.abcdefghijklmnopq"),
            "over 16 characters is not an extension"
        );
    }

    /// #123: the root-files row with no rule of its own inherits the root's Exclude.
    #[test]
    fn root_files_permit_follows_an_excluded_root() {
        use crate::db::SelectionMode;
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let root = FileId("root".into());
        let root_files = crate::selective::root_files_rule_id();
        let mint = |db: &StateDb| {
            SafetyGate::mint_for_verified_uncheck(db, &acct, &root_files, Some(&root), true)
                .unwrap()
                .is_some()
        };
        assert!(!mint(&db), "nothing excluded yet");
        db.set_selection_rule(&acct, &root, SelectionMode::Exclude, None)
            .unwrap();
        assert!(mint(&db), "inherits the root's Exclude");
        db.set_selection_rule(&acct, &root_files, SelectionMode::Include, None)
            .unwrap();
        assert!(!mint(&db), "its own Include wins");
    }

    /// #197: losing access to a Shared Drive is explained as that, not as a deleted folder.
    #[test]
    fn revoked_shared_drive_hold_says_so() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let pre = SafetyPreconditions {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        };
        let hold = |id: &str, path: Vec<&str>, is_dir: bool, reason: &str| PlannedOp::HoldLocal {
            file_id: FileId(id.into()),
            rel_path: RelPath::new(path.into_iter().map(String::from).collect()),
            size: 1,
            is_dir,
            reason: reason.into(),
        };
        let revoked = vec![
            hold("sd", vec!["Team"], true, "shared_access_revoked"),
            hold("f", vec!["Team", "a.txt"], false, "shared_access_revoked"),
        ];
        let gate = SafetyGate::default();
        let d = gate
            .evaluate_plan(&db, &acct, Timestamp::now(), pre, &revoked)
            .unwrap();
        let reason = d.hold_reason.unwrap();
        assert!(
            reason.contains("lost access to Shared Drive 'Team'"),
            "{reason}"
        );

        let deleted = vec![hold("w", vec!["Work"], true, "remote_deleted_or_excluded")];
        let d = gate
            .evaluate_plan(&db, &acct, Timestamp::now(), pre, &deleted)
            .unwrap();
        assert_eq!(
            d.hold_reason.as_deref(),
            Some("a top-level folder disappeared")
        );
    }

    /// #196: a hold keeps every path, so the app's Review Full List can show all of them.
    #[test]
    fn a_hold_keeps_every_path() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let pre = SafetyPreconditions {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        };
        let mut ops = vec![PlannedOp::HoldLocal {
            file_id: FileId("dir".into()),
            rel_path: RelPath::new(vec!["Work".into()]),
            size: 0,
            is_dir: true,
            reason: "remote_deleted_or_excluded".into(),
        }];
        ops.extend((0..24).map(|i| PlannedOp::HoldLocal {
            file_id: FileId(format!("f-{i}")),
            rel_path: RelPath::new(vec!["Work".into(), format!("f{i}.txt")]),
            size: 10,
            is_dir: false,
            reason: "remote_deleted_or_excluded".into(),
        }));
        let id = SafetyGate::default()
            .evaluate_plan(&db, &acct, Timestamp::now(), pre, &ops)
            .unwrap()
            .hold_id
            .expect("a top-level folder delete is held");
        let hold = db.get_safety_hold(id).unwrap().unwrap();
        let m: SafetyHoldManifest = serde_json::from_str(&hold.manifest_json).unwrap();
        assert_eq!(m.sample_paths.len(), 25);
        assert!(m.sample_paths.contains(&"Work/f23.txt".to_string()));
    }

    #[test]
    fn growing_batch_reuses_the_pending_hold() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::now();
        let pre = SafetyPreconditions {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        };
        let gate = SafetyGate::default();
        let op = |id: &str, name: &str, is_dir: bool| PlannedOp::HoldLocal {
            file_id: FileId(id.into()),
            rel_path: RelPath::new(vec![name.into()]),
            size: 10,
            is_dir,
            reason: "remote_deleted_or_excluded".into(),
        };
        let first = vec![op("dir-1", "Work", true), op("f-1", "a.txt", false)];
        let h1 = gate
            .evaluate_plan(&db, &acct, now, pre, &first)
            .unwrap()
            .hold_id
            .unwrap();

        // A later cycle sees the same deletions plus one more: same hold, now showing all three.
        let mut grown = first.clone();
        grown.push(op("dir-2", "dev", true));
        let h2 = gate
            .evaluate_plan(&db, &acct, now, pre, &grown)
            .unwrap()
            .hold_id
            .unwrap();
        assert_eq!(h1, h2);
        let pending = db.list_safety_holds(&acct, Some("pending")).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].item_count, 3);

        // Holds already duplicated by older builds collapse into one.
        let dup = db
            .insert_safety_hold(
                &acct,
                "remote_to_local",
                "old",
                2,
                20,
                &pending[0].manifest_json,
                now,
            )
            .unwrap();
        let h3 = gate
            .evaluate_plan(&db, &acct, now, pre, &grown)
            .unwrap()
            .hold_id
            .unwrap();
        assert_eq!(h3, dup);
        assert_eq!(
            db.list_safety_holds(&acct, Some("pending")).unwrap().len(),
            1
        );
        assert_eq!(
            db.get_safety_hold(h1).unwrap().unwrap().status,
            "superseded"
        );

        // Unrelated deletions still get their own hold.
        let other = vec![op("dir-9", "Other", true)];
        let h4 = gate
            .evaluate_plan(&db, &acct, now, pre, &other)
            .unwrap()
            .hold_id
            .unwrap();
        assert_ne!(h4, h3);
    }

    #[test]
    fn purge_permit_can_be_minted_internally() {
        let _permit = PurgePermit::mint();
    }

    #[test]
    fn top_level_folder_hold_uses_is_dir_not_zero_size() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::now();
        let pre = SafetyPreconditions {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        };
        let gate = SafetyGate::default();

        // 1. Real macOS APFS top-level folder has st_size >= 64 (never 0) -> MUST trigger hold!
        let apfs_top_folder = vec![PlannedOp::HoldLocal {
            file_id: FileId("dir-1".into()),
            rel_path: RelPath::new(vec!["Work".into()]),
            size: 64,
            is_dir: true,
            reason: "remote_deleted_or_excluded".into(),
        }];
        let dec_folder = gate
            .evaluate_plan(&db, &acct, now, pre, &apfs_top_folder)
            .unwrap();
        assert!(
            dec_folder.hold_id.is_some(),
            "APFS top-level folder (size=64, is_dir=true) must trigger Safety Gate hold"
        );
        assert_eq!(dec_folder.held_delete_ops.len(), 1);
        assert!(dec_folder.allowed_ops.is_empty());

        // 2. Empty 0-byte file at sync root (is_dir=false) -> must NOT falsely trip top-level folder hold!
        let db2 = StateDb::open_in_memory().unwrap();
        let empty_root_file = vec![PlannedOp::HoldLocal {
            file_id: FileId("file-empty".into()),
            rel_path: RelPath::new(vec!["empty.txt".into()]),
            size: 0,
            is_dir: false,
            reason: "remote_deleted_or_excluded".into(),
        }];
        let dec_file = gate
            .evaluate_plan(&db2, &acct, now, pre, &empty_root_file)
            .unwrap();
        assert!(
            dec_file.hold_id.is_none(),
            "0-byte root file (is_dir=false) must not falsely trigger top-level folder hold"
        );
        assert_eq!(dec_file.allowed_ops.len(), 1);
    }

    // ---- #236: merges, the disabled burst check, kept-paused holds, inherited rules -------

    fn rel(segs: &[&str]) -> RelPath {
        RelPath::new(segs.iter().map(|s| s.to_string()).collect())
    }

    fn upload(path: &[&str], size: u64) -> PlannedOp {
        PlannedOp::UploadNew {
            rel_path: rel(path),
            local_file_id: crate::types::LocalFileId(path.join("/").into_bytes()),
            parent_file_id: Some(FileId("parent".into())),
            parent_rel_path: rel(&path[..path.len() - 1]),
            drive_name: path[path.len() - 1].into(),
            local_name: path[path.len() - 1].into(),
            name_key: path[path.len() - 1].to_lowercase(),
            size,
            is_dir: false,
        }
    }

    fn mkdir(path: &[&str]) -> PlannedOp {
        PlannedOp::CreateRemoteDir {
            rel_path: rel(path),
            local_file_id: crate::types::LocalFileId(path.join("/").into_bytes()),
            parent_file_id: Some(FileId("parent".into())),
            parent_rel_path: rel(&path[..path.len() - 1]),
            drive_name: path[path.len() - 1].into(),
            local_name: path[path.len() - 1].into(),
            name_key: path[path.len() - 1].to_lowercase(),
        }
    }

    fn merge(same_name_files: u64) -> PlannedOp {
        PlannedOp::MergeIntoExcluded {
            rel_path: rel(&["Archive"]),
            folder_id: FileId("archive".into()),
            same_name_files,
        }
    }

    fn evaluate(limits: SafetyThresholds, ops: &[PlannedOp]) -> GateDecision {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();
        SafetyGate::new(limits)
            .evaluate_plan(&db, &acct, now, ready(), ops)
            .unwrap()
    }

    /// A merge into an excluded folder counts its uploads and its new folders against the
    /// 10-minute item limit (5 here); the hold names same-name files only when there are some.
    #[test]
    fn merge_counts_uploads_and_folders() {
        let mut five = vec![merge(0)];
        five.extend((0..3).map(|i| upload(&["Archive", &format!("f{i}")], 1)));
        five.extend((0..2).map(|i| mkdir(&["Archive", &format!("d{i}")])));
        assert_eq!(evaluate(small_limits(), &five).hold_reason, None);

        let mut six = five.clone();
        six.push(mkdir(&["Archive", "d2"]));
        let reason = evaluate(small_limits(), &six).hold_reason.unwrap();
        assert!(reason.contains("6 item(s)"), "{reason}");
        assert!(!reason.contains("share a name"), "{reason}");

        let big = [
            merge(0),
            upload(&["Archive", "a"], 600),
            upload(&["Archive", "b"], 600),
        ];
        let reason = evaluate(small_limits(), &big).hold_reason.unwrap();
        assert!(reason.contains("(1200 B)"), "bytes count too: {reason}");

        let mut uploads = vec![merge(2)];
        uploads.extend((0..6).map(|i| upload(&["Archive", &format!("f{i}")], 1)));
        let reason = evaluate(small_limits(), &uploads).hold_reason.unwrap();
        assert!(reason.contains("2 file(s) share a name"), "{reason}");
    }

    /// #252: items under a folder the user already keeps inside the merged folder are not part
    /// of the merge, so they neither count toward the guard nor go in its manifest.
    #[test]
    fn merge_ignores_items_under_a_kept_child() {
        let under_kept = |path: &[&str], parent: Option<&str>| {
            let mut op = upload(path, 1);
            if let PlannedOp::UploadNew {
                parent_file_id,
                parent_rel_path,
                ..
            } = &mut op
            {
                *parent_file_id = parent.map(|p| FileId(p.into()));
                *parent_rel_path = rel(&["Archive", "Kept"]);
            }
            op
        };
        let mut ops = vec![merge(0)];
        ops.extend((0..5).map(|i| upload(&["Archive", &format!("f{i}")], 1)));
        // Ten more under `Archive/Kept` (a kept folder), one of them in a new subfolder.
        ops.extend(
            (0..9).map(|i| under_kept(&["Archive", "Kept", &format!("k{i}")], Some("kept"))),
        );
        ops.push(under_kept(&["Archive", "Kept", "New", "deep"], None));
        let decision = evaluate(small_limits(), &ops);
        assert_eq!(
            decision.hold_reason, None,
            "only 5 items belong to the merge"
        );
        ops.push(upload(&["Archive", "f5"], 1));
        let reason = evaluate(small_limits(), &ops).hold_reason.unwrap();
        assert!(reason.contains("6 item(s)"), "{reason}");
    }

    /// #252: an approved merge covers exactly the items it listed. A file added afterwards
    /// changes the set, so the guard asks again and nothing uploads meanwhile.
    #[test]
    fn approved_merge_does_not_cover_a_later_file() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();
        let gate = SafetyGate::new(small_limits());
        let mut ops = vec![merge(0)];
        ops.extend((0..6).map(|i| upload(&["Archive", &format!("f{i}")], 1)));

        let held = gate.evaluate_plan(&db, &acct, now, ready(), &ops).unwrap();
        let hold_id = held.hold_id.unwrap();
        SafetyGate::approve_hold(&db, &acct, hold_id, now).unwrap();
        let approved = gate.evaluate_plan(&db, &acct, now, ready(), &ops).unwrap();
        assert_eq!(approved.hold_reason, None);
        assert_eq!(approved.allowed_ops.len(), ops.len());
        assert_eq!(approved.approved_uploads.len(), 1);
        assert!(
            ops.iter().all(|op| approved.approved_uploads[0].covers(op)),
            "the approval covers every item it listed"
        );

        ops.push(upload(&["Archive", "later"], 1));
        let again = gate.evaluate_plan(&db, &acct, now, ready(), &ops).unwrap();
        assert!(again.hold_reason.is_some(), "the new file asks again");
        assert!(
            again
                .allowed_ops
                .iter()
                .all(|op| !matches!(op, PlannedOp::UploadNew { .. })),
            "nothing uploads before the new approval"
        );
        assert_eq!(
            db.list_safety_holds(&acct, Some("pending")).unwrap().len(),
            1
        );
    }

    /// A burst limit of 0 turns the ransomware check off, whatever is renamed.
    #[test]
    fn ext_change_burst_of_zero_is_off() {
        let rename = PlannedOp::MoveOrRenameRemote {
            file_id: FileId("f1".into()),
            rel_path: rel(&["a.docx.locked"]),
            local_file_id: crate::types::LocalFileId(vec![1]),
            old_parent_file_id: None,
            new_parent_file_id: None,
            new_parent_rel_path: RelPath::root(),
            old_drive_name: "a.docx".into(),
            new_drive_name: "a.docx.locked".into(),
            new_local_name: "a.docx.locked".into(),
            name_key: "a.docx.locked".into(),
            is_stub: false,
            is_case_only: false,
        };
        let off = SafetyThresholds {
            ransomware_ext_change_burst: 0,
            ..small_limits()
        };
        assert_eq!(
            evaluate(off, std::slice::from_ref(&rename)).hold_reason,
            None
        );
        let one = SafetyThresholds {
            ransomware_ext_change_burst: 1,
            ..small_limits()
        };
        let mut orphan = upload(&["New", "n.txt"], 1);
        if let PlannedOp::UploadNew { parent_file_id, .. } = &mut orphan {
            *parent_file_id = None; // its folder isn't on Drive yet
        }
        let decision = evaluate(one, &[rename, upload(&["new.txt"], 1), orphan]);
        assert!(decision.hold_reason.is_some());
        assert!(
            decision.allowed_ops.is_empty(),
            "new uploads wait with the renames: {:?}",
            decision.allowed_ops
        );
    }

    /// Only a kept-paused upload hold can be allowed later; a kept-paused delete hold can't.
    #[test]
    fn kept_paused_delete_hold_cannot_be_approved() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();
        let manifest = SafetyHoldManifest {
            file_ids: vec!["a".into()],
            sample_paths: vec!["a".into()],
        };
        for (dir, approvable) in [("remote_to_local", false), ("upload_merge_guard", true)] {
            let id = create_or_reuse_hold(
                &db,
                &acct,
                dir,
                "r",
                &LocalizedMessage::new(SAFETY_REASON_TOP_LEVEL_FOLDER),
                1,
                1,
                &manifest,
                now,
            )
            .unwrap();
            db.update_safety_hold_status(id, "restored").unwrap();
            assert_eq!(
                SafetyGate::approve_hold(&db, &acct, id, now).is_ok(),
                approvable,
                "{dir}"
            );
        }
    }

    /// An Exclude inherited through parent folders is found up to 128 levels up, not beyond.
    #[test]
    fn inherited_exclude_is_found_up_to_128_levels_up() {
        use crate::db::SelectionMode;
        let permit = |levels: usize| {
            let db = StateDb::open_in_memory().unwrap();
            let acct = AccountId("acct-1".into());
            for i in 1..=levels {
                let item = crate::types::RemoteItem {
                    id: FileId(format!("d{i}")),
                    parent_id: Some(FileId(format!("d{}", i - 1))),
                    name: format!("d{i}"),
                    mime_type: crate::stubs::FOLDER_MIME_TYPE.into(),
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
                };
                db.upsert_remote_node(&acct, &crate::types::FeedId::MyDrive, &item, None)
                    .unwrap();
            }
            db.set_selection_rule(&acct, &FileId("d0".into()), SelectionMode::Exclude, None)
                .unwrap();
            SafetyGate::mint_for_verified_uncheck(
                &db,
                &acct,
                &FileId(format!("d{levels}")),
                None,
                true,
            )
            .unwrap()
            .is_some()
        };
        assert!(permit(1));
        assert!(permit(128), "d0 is 128 levels above d128");
        assert!(!permit(129), "too deep: treated as not excluded");
    }

    /// A new file named after a vanished one with an extension added or swapped is a renamed
    /// copy; the same name back, an empty stem or extension, or a 17-character one is not.
    #[test]
    fn vanished_name_replacement_rules() {
        let p = FileId("p".into());
        let mut v = VanishedNames::default();
        v.names.insert((p.clone(), "report.docx".into()));
        v.stems.insert((p.clone(), "report".into()));
        assert!(!v.replaced_by(&p, "Report.docx"), "the same name back");
        assert!(v.replaced_by(&p, "report.docx.locked"), "extension added");
        assert!(v.replaced_by(&p, "report.enc"), "extension swapped");
        assert!(!v.replaced_by(&p, ".enc"), "empty stem");
        assert!(!v.replaced_by(&p, "report."), "empty extension");
        assert!(
            v.replaced_by(&p, "report.abcdefghijklmnop"),
            "16 characters"
        );
        assert!(
            !v.replaced_by(&p, "report.abcdefghijklmnopq"),
            "17 characters"
        );
        assert!(
            !v.replaced_by(&FileId("q".into()), "report.enc"),
            "other folder"
        );
    }

    /// Random bytes look scrambled from 1024 bytes on; known file signatures never do.
    #[test]
    fn scrambled_head_needs_1024_random_bytes() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let random: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect();
        assert!(looks_scrambled(&random));
        assert!(looks_scrambled(&random[..1024]));
        assert!(!looks_scrambled(&random[..1023]));
        let mut pdf = random.clone();
        pdf[..4].copy_from_slice(b"%PDF");
        assert!(!looks_scrambled(&pdf));
        assert!(!looks_scrambled(&[b'a'; 4096]));
    }

    // ---- #364: localized hold reasons and Journal details ----------------------------------

    fn assert_hold_and_journal(
        db: &StateDb,
        acct: &AccountId,
        hold_id: i64,
        expected_reason: &str,
        expected_msg: &LocalizedMessage,
    ) {
        let hold = db.get_safety_hold(hold_id).unwrap().unwrap();
        assert_eq!(hold.reason, expected_reason);
        assert_eq!(hold.reason_message.as_ref(), Some(expected_msg));

        let entries = db
            .query_activity(acct, None, Some("safety_hold"), None, 50)
            .unwrap();
        let entry = entries
            .iter()
            .find(|e| {
                e.detail_message
                    .as_ref()
                    .and_then(|m| m.args.get("id"))
                    .map(String::as_str)
                    == Some(&hold_id.to_string())
            })
            .expect("safety_hold activity entry for hold");
        assert_eq!(
            entry.detail.as_deref(),
            Some(format!("hold #{hold_id}: {expected_reason}").as_str())
        );
        let expected_journal = journal_safety_hold_message(hold_id, expected_msg);
        assert_eq!(entry.detail_message.as_ref(), Some(&expected_journal));
    }

    #[test]
    fn all_eleven_hold_reasons_emit_expected_localized_messages() {
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();

        // 1. Ransomware burst
        {
            let db = StateDb::open_in_memory().unwrap();
            let rename = PlannedOp::MoveOrRenameRemote {
                file_id: FileId("f1".into()),
                rel_path: rel(&["a.docx.locked"]),
                local_file_id: crate::types::LocalFileId(vec![1]),
                old_parent_file_id: None,
                new_parent_file_id: None,
                new_parent_rel_path: RelPath::root(),
                old_drive_name: "a.docx".into(),
                new_drive_name: "a.docx.locked".into(),
                new_local_name: "a.docx.locked".into(),
                name_key: "a.docx.locked".into(),
                is_stub: false,
                is_case_only: false,
            };
            let limits = SafetyThresholds {
                ransomware_ext_change_burst: 1,
                ..small_limits()
            };
            let d = SafetyGate::new(limits)
                .evaluate_plan(&db, &acct, now, ready(), &[rename])
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_RANSOMWARE_BURST).with_arg("count", 1);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 2a. Upload into excluded Drive folder (1 folder, no same_name)
        {
            let db = StateDb::open_in_memory().unwrap();
            let mut ops = vec![merge(0)];
            ops.extend((0..6).map(|i| upload(&["Archive", &format!("f{i}")], 10)));
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &ops)
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_UPLOAD_EXCLUDED_MERGE)
                .with_arg("items", 6)
                .with_arg("bytes", 60)
                .with_arg("folders", "Archive")
                .with_arg("folder_count", 1);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 2b. Upload into excluded Drive folders (> SAMPLE_PATHS folders, with same_name > 0)
        {
            let db = StateDb::open_in_memory().unwrap();
            let mut ops = Vec::new();
            for i in 0..=SAMPLE_PATHS {
                let folder = format!("Ex{i:02}");
                ops.push(PlannedOp::MergeIntoExcluded {
                    rel_path: rel(&[&folder]),
                    folder_id: FileId(format!("ex-{i}")),
                    same_name_files: if i == 0 { 2 } else { 0 },
                });
                ops.push(upload(&[&folder, "f.txt"], 50));
            }
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &ops)
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let expected_folders = (0..SAMPLE_PATHS)
                .map(|i| format!("Ex{i:02}"))
                .collect::<Vec<_>>()
                .join(", ");
            let msg = LocalizedMessage::new(SAFETY_REASON_UPLOAD_EXCLUDED_MERGE)
                .with_arg("items", SAMPLE_PATHS + 1)
                .with_arg("bytes", (SAMPLE_PATHS + 1) * 50)
                .with_arg("folders", &expected_folders)
                .with_arg("folder_count", SAMPLE_PATHS + 1)
                .with_arg("same_name", 2);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 3. Preconditions not met
        {
            let db = StateDb::open_in_memory().unwrap();
            let bad = SafetyPreconditions {
                root_verified: false,
                scan_complete: true,
                account_matches: false,
                rebuild_in_progress: true,
            };
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, bad, &deletes(1, 1))
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_PRECONDITIONS_NOT_MET)
                .with_arg("root_verified", false)
                .with_arg("scan_complete", true)
                .with_arg("account_matches", false)
                .with_arg("rebuild", true);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 4. Top-level folder disappeared
        {
            let db = StateDb::open_in_memory().unwrap();
            let ops = vec![PlannedOp::HoldLocal {
                file_id: FileId("top".into()),
                rel_path: rel(&["Work"]),
                size: 0,
                is_dir: true,
                reason: "remote_deleted_or_excluded".into(),
            }];
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &ops)
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_TOP_LEVEL_FOLDER);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 5. Lost access to Shared Drive
        {
            let db = StateDb::open_in_memory().unwrap();
            let ops = vec![
                PlannedOp::HoldLocal {
                    file_id: FileId("sd".into()),
                    rel_path: rel(&["Team"]),
                    size: 0,
                    is_dir: true,
                    reason: "shared_access_revoked".into(),
                },
                PlannedOp::HoldLocal {
                    file_id: FileId("sd-f".into()),
                    rel_path: rel(&["Team", "a.txt"]),
                    size: 10,
                    is_dir: false,
                    reason: "shared_access_revoked".into(),
                },
            ];
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &ops)
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_SHARED_DRIVE_ACCESS_LOST)
                .with_arg("drives", "'Team'")
                .with_arg("items", 2);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 6. Google Workspace stubs deleted
        {
            let db = StateDb::open_in_memory().unwrap();
            let ops = vec![
                PlannedOp::TrashRemote {
                    file_id: FileId("st-1".into()),
                    rel_path: rel(&["Notes.gdoc"]),
                    size: 120,
                    is_dir: false,
                    is_stub: true,
                },
                PlannedOp::TrashRemote {
                    file_id: FileId("st-2".into()),
                    rel_path: rel(&["Sheet.gsheet"]),
                    size: 120,
                    is_dir: false,
                    is_stub: true,
                },
            ];
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &ops)
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_WORKSPACE_STUBS).with_arg("count", 2);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 7. 10-minute count limit
        {
            let db = StateDb::open_in_memory().unwrap();
            add_synced(&db, &acct, 100);
            db.record_delete_ledger(
                &acct,
                "remote_to_local",
                now - SignedDuration::from_mins(5),
                3,
                0,
            )
            .unwrap();
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &deletes(3, 1))
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_10M_COUNT)
                .with_arg("count", 6)
                .with_arg("limit", 5);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 8. 10-minute volume limit
        {
            let db = StateDb::open_in_memory().unwrap();
            add_synced(&db, &acct, 100);
            db.record_delete_ledger(
                &acct,
                "remote_to_local",
                now - SignedDuration::from_mins(5),
                1,
                900,
            )
            .unwrap();
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &deletes(1, 101))
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_10M_BYTES)
                .with_arg("bytes", 1001)
                .with_arg("limit_bytes", 1000);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 9. 10-minute ratio limit
        {
            let db = StateDb::open_in_memory().unwrap();
            add_synced(&db, &acct, 10);
            db.record_delete_ledger(
                &acct,
                "remote_to_local",
                now - SignedDuration::from_mins(5),
                1,
                0,
            )
            .unwrap();
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &deletes(3, 1))
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_10M_RATIO)
                .with_arg("count", 4)
                .with_arg("total", 10)
                .with_arg("percent", 30);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 10. 24-hour count limit
        {
            let db = StateDb::open_in_memory().unwrap();
            add_synced(&db, &acct, 100);
            db.record_delete_ledger(
                &acct,
                "remote_to_local",
                now - SignedDuration::from_mins(120),
                6,
                0,
            )
            .unwrap();
            let d = SafetyGate::new(small_limits())
                .evaluate_plan(&db, &acct, now, ready(), &deletes(3, 1))
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_24H_COUNT)
                .with_arg("count", 9)
                .with_arg("limit", 8);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }

        // 11. 24-hour ratio limit
        {
            let db = StateDb::open_in_memory().unwrap();
            add_synced(&db, &acct, 20);
            db.record_delete_ledger(
                &acct,
                "remote_to_local",
                now - SignedDuration::from_mins(120),
                8,
                0,
            )
            .unwrap();
            let limits = SafetyThresholds {
                window_24h_max_items: 1000,
                window_24h_max_percent: 50,
                ..small_limits()
            };
            let d = SafetyGate::new(limits)
                .evaluate_plan(&db, &acct, now, ready(), &deletes(3, 1))
                .unwrap();
            let id = d.hold_id.unwrap();
            let reason = d.hold_reason.unwrap();
            let msg = LocalizedMessage::new(SAFETY_REASON_24H_RATIO)
                .with_arg("count", 11)
                .with_arg("total", 20)
                .with_arg("percent", 50);
            assert_hold_and_journal(&db, &acct, id, &reason, &msg);
        }
    }

    #[test]
    fn approve_restore_and_reuse_emit_expected_localized_messages() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-1".into());
        let now = Timestamp::from_second(1_796_400_000).unwrap();
        add_synced(&db, &acct, 100);

        // Trigger a 10m count hold first.
        let gate = SafetyGate::new(small_limits());
        let first = deletes(6, 10);
        let d1 = gate
            .evaluate_plan(&db, &acct, now, ready(), &first)
            .unwrap();
        let hold_id = d1.hold_id.unwrap();
        assert_eq!(
            db.get_safety_hold(hold_id).unwrap().unwrap().reason_message,
            Some(
                LocalizedMessage::new(SAFETY_REASON_10M_COUNT)
                    .with_arg("count", 6)
                    .with_arg("limit", 5)
            )
        );

        // Reuse the pending hold with an overlapping batch that triggers a different reason.
        let mut grown = first;
        grown.push(PlannedOp::HoldLocal {
            file_id: FileId("top-dir".into()),
            rel_path: rel(&["Work"]),
            size: 0,
            is_dir: true,
            reason: "remote_deleted_or_excluded".into(),
        });
        let d2 = gate
            .evaluate_plan(&db, &acct, now, ready(), &grown)
            .unwrap();
        assert_eq!(d2.hold_id, Some(hold_id));
        let reused = db.get_safety_hold(hold_id).unwrap().unwrap();
        assert_eq!(reused.reason, "a top-level folder disappeared");
        assert_eq!(
            reused.reason_message,
            Some(LocalizedMessage::new(SAFETY_REASON_TOP_LEVEL_FOLDER))
        );

        // Approve emits localized Journal entry.
        SafetyGate::approve_hold(&db, &acct, hold_id, now).unwrap();
        let approved = db
            .query_activity(&acct, None, Some("safety_hold_approved"), None, 10)
            .unwrap();
        assert_eq!(approved.len(), 1);
        assert_eq!(
            approved[0].detail.as_deref(),
            Some(format!("hold #{hold_id} (7 items)").as_str())
        );
        assert_eq!(
            approved[0].detail_message,
            Some(
                LocalizedMessage::new(JOURNAL_SAFETY_HOLD_APPROVED)
                    .with_arg("id", hold_id)
                    .with_arg("count", 7)
            )
        );

        // Restore a second hold emits localized Journal entry.
        let d3 = gate
            .evaluate_plan(&db, &acct, now, ready(), &deletes(6, 10))
            .unwrap();
        let hold2 = d3.hold_id.unwrap();
        assert_ne!(hold2, hold_id);
        SafetyGate::restore_hold(&db, &acct, hold2, now).unwrap();
        let restored = db
            .query_activity(&acct, None, Some("safety_hold_restored"), None, 10)
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(
            restored[0].detail.as_deref(),
            Some(format!("hold #{hold2} rejected; files kept").as_str())
        );
        assert_eq!(
            restored[0].detail_message,
            Some(LocalizedMessage::new(JOURNAL_SAFETY_HOLD_RESTORED).with_arg("id", hold2))
        );
    }
}
