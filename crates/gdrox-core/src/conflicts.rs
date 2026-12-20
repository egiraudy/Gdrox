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

//! Journaled conflict review and resolution (**Open both**, **Keep both**, **Keep remote**,
//! **Keep local**).
//!
//! Every resolution checks preconditions before modifying disk or Drive and moves any
//! non-kept local version into the 30-day holding area (never unlinking directly).

use jiff::{SignedDuration, Timestamp};
use thiserror::Error;

use crate::db::{ConflictRow, DbError, HeldItemRow, OpJournalRow, StateDb, SyncedNodeRow};
use crate::executor::HOLDING_RETENTION_DAYS;
use crate::naming::name_key;
use crate::planner::PlannedOp;
use crate::profile::ProfileSyncMode;
use crate::safety::{SafetyGate, SafetyPreconditions};
use crate::traits::{
    FsError, LocalFs, RemoteError, RemoteProvider, SessionJournal, parent_dir_item,
};
use crate::types::{
    AccountId, DurableItem, Entry, FileId, LocalFileId, LocalizedMessage, OpId, RelPath, Replaced,
    UploadRequest, UploadSession, UploadTarget, VolumeRules,
};

// Journal detail codes for resolving a conflict (#366). Each `record_activity_localized` call
// below writes the English `detail` (what the CLI prints) and one of these codes, which the
// macOS app renders in the active language. Keep this list, the `gdrox-ipc` registry and the
// Swift renderer in step (a parity test checks all three).
pub const JOURNAL_CONFLICT_RESOLVED_KEEP_BOTH: &str = "journal_conflict_resolved_keep_both";
pub const JOURNAL_CONFLICT_RESOLVED_DELETE_AGAIN: &str = "journal_conflict_resolved_delete_again";
pub const JOURNAL_CONFLICT_RESOLVED_KEEP_REMOTE: &str = "journal_conflict_resolved_keep_remote";
pub const JOURNAL_CONFLICT_RESOLVED_KEEP_LOCAL: &str = "journal_conflict_resolved_keep_local";

/// Every persisted message code written by `conflicts.rs` (#366).
pub const CONFLICT_PERSISTED_MESSAGE_CODES: &[&str] = &[
    JOURNAL_CONFLICT_RESOLVED_KEEP_BOTH,
    JOURNAL_CONFLICT_RESOLVED_DELETE_AGAIN,
    JOURNAL_CONFLICT_RESOLVED_KEEP_REMOTE,
    JOURNAL_CONFLICT_RESOLVED_KEEP_LOCAL,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    /// Keep both files as independent synced items.
    KeepBoth,
    /// Keep the remote (original) version; move the local conflicted copy to the 30-day holding area
    /// (and move its Drive copy to Drive Trash via the Safety Gate in ReadWrite mode).
    KeepRemote,
    /// Promote the local conflicted copy onto the original path and upload it as a new revision
    /// of the original file (moving the displaced remote version to the 30-day holding area and
    /// trashing any duplicate Drive copy via the Safety Gate).
    KeepLocal,
    /// For `edit_vs_delete` conflicts where local edit won: accept deletion again by moving the
    /// local file to the 30-day holding area and trashing any re-uploaded Drive copy via the
    /// Safety Gate.
    DeleteAgain,
}

impl ConflictResolution {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "keep_both" | "keep-both" => Some(Self::KeepBoth),
            "keep_remote" | "keep-remote" => Some(Self::KeepRemote),
            "keep_local" | "keep-local" => Some(Self::KeepLocal),
            "delete_again" | "delete-again" => Some(Self::DeleteAgain),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::KeepBoth => "keep_both",
            Self::KeepRemote => "keep_remote",
            Self::KeepLocal => "keep_local",
            Self::DeleteAgain => "delete_again",
        }
    }
}

#[derive(Debug, Error)]
pub enum ConflictError {
    #[error("conflict #{0} not found")]
    NotFound(i64),
    #[error("conflict #{0} is already resolved ({1})")]
    AlreadyResolved(i64, String),
    #[error("conflict file changed on disk since it was shown; refresh and retry")]
    ModifiedSinceShown,
    #[error("conflicted local copy not found on disk")]
    CopyMissing,
    #[error("the file changed on Google Drive since the conflict was shown; refresh and retry")]
    RemoteChangedSinceShown,
    #[error(
        "the Safety Gate paused moving the Drive copy to Trash ({reason}); review the pause, then retry"
    )]
    HeldBySafetyGate {
        hold_id: Option<i64>,
        reason: String,
    },
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("filesystem error: {0}")]
    Fs(#[from] FsError),
    #[error("remote error: {0}")]
    Remote(#[from] RemoteError),
}

#[derive(Debug, Clone)]
pub struct ConflictPaths {
    pub original_path: Option<RelPath>,
    pub conflicted_copy_path: Option<RelPath>,
}

struct NoopSessionJournal;
impl SessionJournal for NoopSessionJournal {
    fn save_session(&self, _session: &UploadSession) -> Result<(), RemoteError> {
        Ok(())
    }
}

fn resolve_local_path_fast(
    account_id: &AccountId,
    local_id: &LocalFileId,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<Option<RelPath>, ConflictError> {
    let Some(row) = db.get_local_node_by_id(account_id, local_id)? else {
        return Ok(None);
    };
    if let Some(entry) = fs.stat(&row.rel_path)?
        && entry.fingerprint.local_file_id == *local_id
    {
        return Ok(Some(row.rel_path));
    }
    Ok(None)
}

/// Resolves the current local relative paths for both sides of a conflict (used for
/// **Open both** and UI display). Uses indexed DB point lookups + `fs.stat` first, falling
/// back to a single `fs.scan` only if a file moved since the last scan or wasn't indexed yet.
pub fn resolve_conflict_paths(
    account_id: &AccountId,
    conflict: &ConflictRow,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<ConflictPaths, ConflictError> {
    let orig_local_id = db
        .get_synced_node(account_id, &conflict.file_id)?
        .map(|s| s.local_file_id);

    let mut original_path = match orig_local_id.as_ref() {
        Some(lid) => resolve_local_path_fast(account_id, lid, db, fs)?,
        None => None,
    };
    let mut conflicted_copy_path = match conflict.conflicted_copy_local_id.as_ref() {
        Some(lid) => resolve_local_path_fast(account_id, lid, db, fs)?,
        None => None,
    };

    let needs_scan = (orig_local_id.is_some() && original_path.is_none())
        || (conflict.conflicted_copy_local_id.is_some() && conflicted_copy_path.is_none());

    if needs_scan {
        let scan = fs.scan(&RelPath::root(), crate::types::Depth::Infinite)?;
        if original_path.is_none()
            && let Some(ref lid) = orig_local_id
        {
            original_path = scan
                .entries
                .iter()
                .find(|e| &e.fingerprint.local_file_id == lid)
                .map(|e| e.rel_path.clone());
        }
        if conflicted_copy_path.is_none()
            && let Some(ref lid) = conflict.conflicted_copy_local_id
        {
            conflicted_copy_path = scan
                .entries
                .iter()
                .find(|e| &e.fingerprint.local_file_id == lid)
                .map(|e| e.rel_path.clone());
        }
    }

    Ok(ConflictPaths {
        original_path,
        conflicted_copy_path,
    })
}

/// Resolves an open conflict using the user's chosen resolution. `preconditions` are the caller's
/// Safety Gate checks (the agent passes the same ones as a sync cycle), applied before any Drive
/// copy is moved to Trash.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_conflict<R: RemoteProvider>(
    account_id: &AccountId,
    conflict_id: i64,
    resolution: ConflictResolution,
    sync_mode: ProfileSyncMode,
    preconditions: SafetyPreconditions,
    now: Timestamp,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
) -> Result<String, ConflictError> {
    let conflict = db
        .get_conflict(conflict_id)?
        .ok_or(ConflictError::NotFound(conflict_id))?;
    if conflict.account_id != *account_id {
        return Err(ConflictError::NotFound(conflict_id));
    }
    if conflict.status != "open" {
        return Err(ConflictError::AlreadyResolved(
            conflict_id,
            conflict.status.clone(),
        ));
    }

    let paths = resolve_conflict_paths(account_id, &conflict, db, fs)?;

    // Journal conflict resolution intent before touching disk or Drive.
    let journal_op_id = db.next_op_id()?;
    db.insert_journal_op(&OpJournalRow {
        op_id: journal_op_id,
        account_id: account_id.clone(),
        op_type: "resolve_conflict".into(),
        file_id: Some(conflict.file_id.clone()),
        state: "executing".into(),
        preconditions_json: format!(
            "{{\"conflict_id\":{conflict_id},\"resolution\":\"{}\"}}",
            resolution.as_str()
        ),
        reserved_file_id: None,
        upload_session_uri: None,
        staging_path: None,
        updated_at: now,
    })?;

    let result = resolve_conflict_inner(
        account_id,
        conflict_id,
        &conflict,
        &paths,
        resolution,
        sync_mode,
        preconditions,
        now,
        db,
        fs,
        remote,
    )
    .await;
    let _ = db.remove_journal_op(journal_op_id);
    result
}

/// Asks the Safety Gate, before anything changes, whether the discarded Drive copy may go to
/// Trash. A pause leaves the conflict open (#144).
fn gate_remote_trash(
    account_id: &AccountId,
    copy: Option<(&FileId, &RelPath, u64)>,
    sync_mode: ProfileSyncMode,
    preconditions: SafetyPreconditions,
    now: Timestamp,
    db: &StateDb,
) -> Result<(), ConflictError> {
    let Some((file_id, rel_path, size)) = copy else {
        return Ok(());
    };
    if sync_mode != ProfileSyncMode::ReadWrite {
        return Ok(());
    }
    let op = PlannedOp::TrashRemote {
        file_id: file_id.clone(),
        rel_path: rel_path.clone(),
        size,
        is_dir: false,
        is_stub: false,
    };
    let decision =
        SafetyGate::default().evaluate_plan(db, account_id, now, preconditions, &[op])?;
    if decision.held_delete_ops.is_empty() {
        // The trash follows within this resolution, so count it now.
        for allowed in &decision.allowed_deletes {
            allowed.commit(db, account_id, now)?;
        }
        Ok(())
    } else {
        Err(ConflictError::HeldBySafetyGate {
            hold_id: decision.hold_id,
            reason: decision.hold_reason.unwrap_or_default(),
        })
    }
}

/// Moves the discarded Drive copy to Trash; the Safety Gate already allowed it.
async fn trash_remote_copy<R: RemoteProvider>(
    account_id: &AccountId,
    file_id: &FileId,
    rel_path: &RelPath,
    sync_mode: ProfileSyncMode,
    now: Timestamp,
    db: &StateDb,
    remote: &R,
) -> Result<(), ConflictError> {
    if sync_mode != ProfileSyncMode::ReadWrite {
        return Ok(());
    }
    remote.set_trashed(file_id, true).await?;
    db.mark_remote_node_trashed(account_id, file_id)?;
    let _ = db.delete_synced_node(account_id, file_id);
    db.append_audit_log(
        account_id,
        now,
        "conflict_trash_remote_copy",
        Some(file_id),
        Some(rel_path),
        "trashed discarded conflict copy on Google Drive via SafetyGate",
    )?;
    Ok(())
}

/// Refuses if a file changed on disk since it was last synced or, for a copy that was never
/// synced, since it was last scanned (what the user was shown).
fn ensure_unchanged(
    account_id: &AccountId,
    synced_file_id: Option<&FileId>,
    local_id: Option<&LocalFileId>,
    entry: &Entry,
    db: &StateDb,
) -> Result<(), ConflictError> {
    let baseline = match synced_file_id.map(|f| db.get_synced_node(account_id, f)) {
        Some(Ok(Some(s))) => Some((s.size, s.mtime_nanos)),
        Some(Err(e)) => return Err(e.into()),
        _ => match local_id {
            Some(lid) => db
                .get_local_node_by_id(account_id, lid)?
                .map(|l| (l.size, l.mtime_nanos)),
            None => None,
        },
    };
    match baseline {
        Some((size, mtime))
            if size != entry.fingerprint.size || mtime != entry.fingerprint.mtime_nanos =>
        {
            Err(ConflictError::ModifiedSinceShown)
        }
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_conflict_inner<R: RemoteProvider>(
    account_id: &AccountId,
    conflict_id: i64,
    conflict: &ConflictRow,
    paths: &ConflictPaths,
    resolution: ConflictResolution,
    sync_mode: ProfileSyncMode,
    preconditions: SafetyPreconditions,
    now: Timestamp,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
) -> Result<String, ConflictError> {
    let copy_fid = conflict.conflicted_copy_file_id.as_ref();
    match resolution {
        ConflictResolution::KeepBoth => {
            db.update_conflict_status(conflict_id, "resolved_keep_both")?;
            db.record_activity_localized(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                paths.original_path.as_ref(),
                None,
                "ok",
                Some("resolved: keep_both"),
                Some(&LocalizedMessage::new(JOURNAL_CONFLICT_RESOLVED_KEEP_BOTH)),
            )?;
            Ok(format!(
                "Resolved conflict #{conflict_id} (kept both versions)."
            ))
        }
        ConflictResolution::DeleteAgain => {
            let (target_path, target_fid, target_lid) = match &paths.conflicted_copy_path {
                Some(p) => (
                    Some(p),
                    copy_fid,
                    conflict.conflicted_copy_local_id.as_ref(),
                ),
                None => (paths.original_path.as_ref(), Some(&conflict.file_id), None),
            };
            if let Some(p) = target_path
                && let Some(entry) = fs.stat(p)?
            {
                ensure_unchanged(account_id, target_fid, target_lid, &entry, db)?;
                gate_remote_trash(
                    account_id,
                    copy_fid.map(|f| (f, p, entry.fingerprint.size)),
                    sync_mode,
                    preconditions,
                    now,
                    db,
                )?;
                let op_id = OpId(db.next_op_id()? as u64);
                let held = fs.hold(p, op_id)?;
                fs.make_durable(&[parent_dir_item(p), DurableItem::HoldingDir])?;
                db.record_held_item(&HeldItemRow {
                    id: 0,
                    account_id: account_id.clone(),
                    file_id: copy_fid.cloned().or_else(|| Some(conflict.file_id.clone())),
                    original_rel_path: p.clone(),
                    held_path: held.path.display().to_string(),
                    reason: "conflict_resolved_delete_again".into(),
                    reason_message: None,
                    size_bytes: entry.fingerprint.size,
                    held_at: now,
                    expires_at: now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                    content_stamp: None,
                })?;
                if let Some(fid) = copy_fid {
                    trash_remote_copy(account_id, fid, p, sync_mode, now, db, remote).await?;
                }
                db.append_audit_log(
                    account_id,
                    now,
                    "conflict_delete_again",
                    Some(&conflict.file_id),
                    Some(p),
                    "accepted deletion for edit_vs_delete conflict (local held 30d; Drive trashed via gate)",
                )?;
            }
            db.update_conflict_status(conflict_id, "resolved_delete_again")?;
            db.record_activity_localized(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                target_path,
                None,
                "ok",
                Some("resolved: delete_again"),
                Some(&LocalizedMessage::new(
                    JOURNAL_CONFLICT_RESOLVED_DELETE_AGAIN,
                )),
            )?;
            Ok(format!(
                "Resolved conflict #{conflict_id} (deleted again; local copy held 30d)."
            ))
        }
        ConflictResolution::KeepRemote => {
            if let Some(copy_path) = &paths.conflicted_copy_path {
                let entry = fs
                    .stat(copy_path)?
                    .ok_or(ConflictError::ModifiedSinceShown)?;
                ensure_unchanged(
                    account_id,
                    copy_fid,
                    conflict.conflicted_copy_local_id.as_ref(),
                    &entry,
                    db,
                )?;
                gate_remote_trash(
                    account_id,
                    copy_fid.map(|f| (f, copy_path, entry.fingerprint.size)),
                    sync_mode,
                    preconditions,
                    now,
                    db,
                )?;
                let op_id = OpId(db.next_op_id()? as u64);
                let held = fs.hold(copy_path, op_id)?;
                fs.make_durable(&[parent_dir_item(copy_path), DurableItem::HoldingDir])?;
                db.record_held_item(&HeldItemRow {
                    id: 0,
                    account_id: account_id.clone(),
                    file_id: copy_fid.cloned(),
                    original_rel_path: copy_path.clone(),
                    held_path: held.path.display().to_string(),
                    reason: "conflict_resolved_keep_remote".into(),
                    reason_message: None,
                    size_bytes: entry.fingerprint.size,
                    held_at: now,
                    expires_at: now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                    content_stamp: None,
                })?;
                if let Some(fid) = copy_fid {
                    trash_remote_copy(account_id, fid, copy_path, sync_mode, now, db, remote)
                        .await?;
                    let _ = db.delete_synced_node(account_id, fid);
                }
                db.append_audit_log(
                    account_id,
                    now,
                    "conflict_keep_remote_hold",
                    Some(&conflict.file_id),
                    Some(copy_path),
                    "moved local conflicted copy to 30-day holding area",
                )?;
            }
            db.update_conflict_status(conflict_id, "resolved_keep_remote")?;
            db.record_activity_localized(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                paths.original_path.as_ref(),
                None,
                "ok",
                Some("resolved: keep_remote (conflicted copy moved to 30-day holding)"),
                Some(&LocalizedMessage::new(
                    JOURNAL_CONFLICT_RESOLVED_KEEP_REMOTE,
                )),
            )?;
            Ok(format!(
                "Resolved conflict #{conflict_id} (kept remote; local copy moved to 30-day holding)."
            ))
        }
        ConflictResolution::KeepLocal => {
            let copy_path = paths
                .conflicted_copy_path
                .as_ref()
                .ok_or(ConflictError::CopyMissing)?;
            let orig_path = paths
                .original_path
                .as_ref()
                .ok_or(ConflictError::ModifiedSinceShown)?;

            let copy_entry = fs
                .stat(copy_path)?
                .ok_or(ConflictError::ModifiedSinceShown)?;
            let orig_entry = fs
                .stat(orig_path)?
                .ok_or(ConflictError::ModifiedSinceShown)?;

            // Stop if either version changed on disk since it was last synced/shown.
            ensure_unchanged(account_id, Some(&conflict.file_id), None, &orig_entry, db)?;
            ensure_unchanged(
                account_id,
                copy_fid,
                conflict.conflicted_copy_local_id.as_ref(),
                &copy_entry,
                db,
            )?;
            let read_write = sync_mode == ProfileSyncMode::ReadWrite;
            // ... or if Drive moved on from the revision the original was last synced at (#144).
            // Not `conflict.remote_revision`: for a revision race that's the missed revision.
            let base_rev = db
                .get_synced_node(account_id, &conflict.file_id)?
                .and_then(|s| s.revision_id)
                .or_else(|| conflict.remote_revision.clone());
            if read_write && let Some(base) = &base_rev {
                let meta = remote.metadata(&conflict.file_id).await?;
                if meta.head_revision_id.as_ref() != Some(base) {
                    return Err(ConflictError::RemoteChangedSinceShown);
                }
            }
            gate_remote_trash(
                account_id,
                copy_fid.map(|f| (f, copy_path, copy_entry.fingerprint.size)),
                sync_mode,
                preconditions,
                now,
                db,
            )?;

            let op_id = OpId(db.next_op_id()? as u64);
            let snap = fs.snapshot(copy_path, op_id)?;
            let (snap_size, snap_sha256, snap_md5) = match fs.hash_snapshot(&snap) {
                Ok(h) => h,
                Err(e) => {
                    let _ = fs.discard_snapshot(&snap);
                    return Err(e.into());
                }
            };
            // shortcut: macOS name rules; take the profile's rules once another platform ships.
            let rules = VolumeRules::macos_apfs_default();

            // Upload BEFORE touching the disk: a crash or failure in between leaves Drive one
            // revision ahead with the local file unchanged, which the next sync downloads (#144).
            // The upload isn't resumable after a crash (launch recovery drops this op), so its
            // session isn't journaled.
            let uploaded = if read_write {
                let req = UploadRequest {
                    target: UploadTarget::Update {
                        file_id: conflict.file_id.clone(),
                        expected_head_rev: base_rev.clone(),
                        mime_type: db
                            .get_remote_node(account_id, &conflict.file_id)?
                            .map(|r| r.mime_type),
                    },
                    snapshot: snap.clone(),
                    size: snap_size,
                };
                let uploaded = match remote.upload(&req, fs, None, &NoopSessionJournal).await {
                    Ok(u) => u,
                    Err(e) => {
                        let _ = fs.discard_snapshot(&snap);
                        return Err(e.into());
                    }
                };
                // A Drive edit that landed between the check above and the upload is kept.
                crate::executor::recover_missed_revisions(
                    now,
                    rules.max_name_bytes,
                    account_id,
                    &conflict.file_id,
                    orig_path,
                    base_rev.as_ref(),
                    uploaded.head_revision_id.as_ref(),
                    db,
                    fs,
                    remote,
                )
                .await
                .map_err(|e| match e {
                    crate::executor::ExecError::Db(e) => ConflictError::Db(e),
                    crate::executor::ExecError::Fs(e) => ConflictError::Fs(e),
                    crate::executor::ExecError::Remote(e) => ConflictError::Remote(e),
                    other => ConflictError::Remote(RemoteError::Transport(other.to_string())),
                })?;
                let feed = db.resolve_remote_feed_id(
                    account_id,
                    Some(&uploaded.id),
                    uploaded.parent_id.as_ref(),
                )?;
                db.upsert_remote_node(account_id, &feed, &uploaded, None)?;
                Some(uploaded)
            } else {
                None
            };

            // Stage a copy of the conflicted local file to swap cleanly onto the original path.
            let staged = fs.open_staging(op_id)?;
            let mut offset = 0u64;
            while offset < snap_size {
                let chunk = fs.read_snapshot_range(&snap, offset, 262_144)?;
                if chunk.is_empty() {
                    break;
                }
                fs.write_staged(&staged, offset, &chunk)?;
                offset += chunk.len() as u64;
            }
            fs.make_durable(&[DurableItem::Staged(staged.path.clone())])?;

            // Atomically swap onto original path, keeping displaced remote copy in holding.
            let installed_fp = match fs.replace(&staged, orig_path, &orig_entry.fingerprint)? {
                Replaced::Done { new, displaced } => {
                    let mut dirs = vec![parent_dir_item(orig_path), DurableItem::StagingDir];
                    if displaced.path != staged.path {
                        dirs.push(DurableItem::HoldingDir);
                    }
                    fs.make_durable(&dirs)?;
                    db.record_held_item(&HeldItemRow {
                        id: 0,
                        account_id: account_id.clone(),
                        file_id: Some(conflict.file_id.clone()),
                        original_rel_path: orig_path.clone(),
                        held_path: displaced.path.display().to_string(),
                        reason: "conflict_resolved_keep_local_displaced".into(),
                        reason_message: None,
                        size_bytes: orig_entry.fingerprint.size,
                        held_at: now,
                        expires_at: now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                        content_stamp: None,
                    })?;
                    new
                }
                _ => {
                    // The original changed on disk just now. If the upload already happened, the
                    // next sync sees that edit against Drive and keeps both.
                    let _ = fs.discard_staged(&staged);
                    let _ = fs.discard_snapshot(&snap);
                    return Err(ConflictError::ModifiedSinceShown);
                }
            };

            // Move the now-duplicate conflicted copy file into the 30-day holding area.
            let hold_op = OpId(db.next_op_id()? as u64);
            let held_copy = fs.hold(copy_path, hold_op)?;
            fs.make_durable(&[parent_dir_item(copy_path), DurableItem::HoldingDir])?;
            db.record_held_item(&HeldItemRow {
                id: 0,
                account_id: account_id.clone(),
                file_id: copy_fid.cloned(),
                original_rel_path: copy_path.clone(),
                held_path: held_copy.path.display().to_string(),
                reason: "conflict_resolved_keep_local_source".into(),
                reason_message: None,
                size_bytes: copy_entry.fingerprint.size,
                held_at: now,
                expires_at: now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                content_stamp: None,
            })?;

            if let Some(uploaded) = uploaded {
                if let Some(mut synced) = db.get_synced_node(account_id, &conflict.file_id)? {
                    synced.local_file_id = installed_fp.local_file_id;
                    synced.content_sha256 = Some(snap_sha256);
                    synced.content_md5 = Some(snap_md5);
                    synced.revision_id = uploaded.head_revision_id;
                    synced.size = snap_size;
                    synced.mtime_nanos = installed_fp.mtime_nanos;
                    db.upsert_synced_node(&synced)?;
                } else {
                    let local_name = orig_path
                        .segments()
                        .last()
                        .cloned()
                        .unwrap_or_else(|| uploaded.name.clone());
                    db.upsert_synced_node(&SyncedNodeRow {
                        account_id: account_id.clone(),
                        file_id: conflict.file_id.clone(),
                        local_file_id: installed_fp.local_file_id,
                        agreed_parent_file_id: uploaded.parent_id,
                        agreed_drive_name: uploaded.name,
                        agreed_local_name: local_name.clone(),
                        name_key: name_key(&local_name, &rules),
                        is_stub: false,
                        was_disambiguated: false,
                        content_sha256: Some(snap_sha256),
                        content_md5: Some(snap_md5),
                        revision_id: uploaded.head_revision_id,
                        size: snap_size,
                        mtime_nanos: installed_fp.mtime_nanos,
                    })?;
                }
            }
            // Move any duplicate conflicted copy uploaded to Drive to Drive Trash (already allowed).
            if let Some(fid) = copy_fid {
                trash_remote_copy(account_id, fid, copy_path, sync_mode, now, db, remote).await?;
            }
            let _ = fs.discard_snapshot(&snap);

            db.update_conflict_status(conflict_id, "resolved_keep_local")?;
            db.record_activity_localized(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                Some(orig_path),
                Some(snap_size),
                "ok",
                Some("resolved: keep_local (promoted local version; previous versions held 30d)"),
                Some(&LocalizedMessage::new(JOURNAL_CONFLICT_RESOLVED_KEEP_LOCAL)),
            )?;
            Ok(format!(
                "Resolved conflict #{conflict_id} (promoted local version to {orig_path})."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{LocalNodeRow, SyncedNodeRow};
    use crate::safety::PurgePermit;
    use crate::traits::{FsError, LocalFs};
    use crate::types::{
        Depth, DurableItem, Entry, EntryKind, Fingerprint, Held, Installed, ItemTag, LocalFileId,
        OpId, Replaced, RevisionId, RootInfo, Scan, Snapshot, Staged, VolumeId,
    };
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SpyLocalFs {
        entries: HashMap<RelPath, Entry>,
        scan_calls: AtomicUsize,
        stat_calls: AtomicUsize,
    }

    impl SpyLocalFs {
        fn new(entries: Vec<Entry>) -> Self {
            let map = entries
                .into_iter()
                .map(|e| (e.rel_path.clone(), e))
                .collect();
            Self {
                entries: map,
                scan_calls: AtomicUsize::new(0),
                stat_calls: AtomicUsize::new(0),
            }
        }
    }

    impl LocalFs for SpyLocalFs {
        fn probe(&self, _root: &Path) -> Result<RootInfo, FsError> {
            unimplemented!()
        }
        fn scan(&self, _dir: &RelPath, _depth: Depth) -> Result<Scan, FsError> {
            self.scan_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Scan {
                entries: self.entries.values().cloned().collect(),
                complete: true,
            })
        }
        fn stat(&self, path: &RelPath) -> Result<Option<Entry>, FsError> {
            self.stat_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.entries.get(path).cloned())
        }
        fn open_staging(&self, _op: OpId) -> Result<Staged, FsError> {
            unimplemented!()
        }
        fn write_staged(
            &self,
            _staged: &Staged,
            _offset: u64,
            _data: &[u8],
        ) -> Result<(), FsError> {
            unimplemented!()
        }
        fn staged_len(&self, _staged: &Staged) -> Result<u64, FsError> {
            unimplemented!()
        }
        fn hash_staged(&self, _staged: &Staged) -> Result<(u64, String, String), FsError> {
            unimplemented!()
        }
        fn scan_held(&self, _held: &Held) -> Result<Scan, FsError> {
            unimplemented!()
        }
        fn hash_held(&self, _held: &Held) -> Result<(u64, String, String), FsError> {
            unimplemented!()
        }
        fn prepare_staged_metadata(
            &self,
            _staged: &Staged,
            _copy_from: Option<&RelPath>,
            _mtime_nanos: Option<i128>,
        ) -> Result<(), FsError> {
            unimplemented!()
        }
        fn discard_staged(&self, _staged: &Staged) -> Result<(), FsError> {
            unimplemented!()
        }
        fn snapshot(&self, _path: &RelPath, _op: OpId) -> Result<Snapshot, FsError> {
            unimplemented!()
        }
        fn hash_snapshot(&self, _snapshot: &Snapshot) -> Result<(u64, String, String), FsError> {
            unimplemented!()
        }
        fn read_snapshot_range(
            &self,
            _snapshot: &Snapshot,
            _offset: u64,
            _max_len: usize,
        ) -> Result<Vec<u8>, FsError> {
            unimplemented!()
        }
        fn discard_snapshot(&self, _snapshot: &Snapshot) -> Result<(), FsError> {
            unimplemented!()
        }
        fn create(&self, _staged: &Staged, _to: &RelPath) -> Result<Installed, FsError> {
            unimplemented!()
        }
        fn create_dir(&self, _path: &RelPath) -> Result<Installed, FsError> {
            unimplemented!()
        }
        fn remove_empty_dir(&self, _path: &RelPath) -> Result<(), FsError> {
            unimplemented!()
        }
        fn replace(
            &self,
            _staged: &Staged,
            _to: &RelPath,
            _expected: &Fingerprint,
        ) -> Result<Replaced, FsError> {
            unimplemented!()
        }
        fn rename(
            &self,
            _from: &RelPath,
            _to: &RelPath,
            _expected: &Fingerprint,
        ) -> Result<(), FsError> {
            unimplemented!()
        }
        fn hold(&self, _path: &RelPath, _op: OpId) -> Result<Held, FsError> {
            unimplemented!()
        }
        fn restore(&self, _held: &Held, _to: &RelPath) -> Result<(), FsError> {
            unimplemented!()
        }
        fn purge(&self, _held: &Held, _permit: PurgePermit) -> Result<(), FsError> {
            unimplemented!()
        }
        fn set_tag(&self, _path: &RelPath, _tag: &ItemTag) -> Result<(), FsError> {
            Ok(())
        }
        fn remove_tag(&self, _path: &RelPath, _key: &str) -> Result<(), FsError> {
            Ok(())
        }
        fn make_durable(&self, _items: &[DurableItem]) -> Result<(), FsError> {
            Ok(())
        }
    }

    /// #320: Keep Local calls `ensure_unchanged` with `local_id = None`, so a failed read of the
    /// synced row must be an error, not "no baseline, nothing changed".
    #[test]
    fn ensure_unchanged_refuses_when_synced_row_read_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = StateDb::open(&path).unwrap();
        let acct = AccountId("acct1".into());
        let entry = Entry {
            rel_path: RelPath::new(vec!["report.txt".into()]),
            kind: EntryKind::File,
            fingerprint: Fingerprint {
                local_file_id: LocalFileId(vec![10]),
                size: 12,
                mtime_nanos: 100,
            },
            item_tag: None,
        };
        let fid = FileId("f1".into());

        // With a readable (empty) table the same call has no baseline and passes.
        ensure_unchanged(&acct, Some(&fid), None, &entry, &db).unwrap();

        // Break the table from a second connection so the next read fails.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE synced_node")
            .unwrap();
        let err = ensure_unchanged(&acct, Some(&fid), None, &entry, &db).unwrap_err();
        assert!(matches!(err, ConflictError::Db(_)), "got {err:?}");
    }

    #[test]
    fn resolve_conflict_paths_uses_indexed_db_and_stat_without_full_scan() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct1".into());
        let vol = VolumeId(vec![1]);
        let orig_lid = LocalFileId(vec![10]);
        let copy_lid = LocalFileId(vec![20]);
        let orig_path = RelPath::new(vec!["docs".into(), "report.txt".into()]);
        let copy_path = RelPath::new(vec![
            "docs".into(),
            "report (conflicted copy 2026-01-01).txt".into(),
        ]);

        db.upsert_synced_node(&SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId("f1".into()),
            local_file_id: orig_lid.clone(),
            agreed_parent_file_id: Some(FileId("docs-id".into())),
            agreed_drive_name: "report.txt".into(),
            agreed_local_name: "report.txt".into(),
            name_key: "report.txt".into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: Some("aaa".into()),
            content_md5: None,
            revision_id: Some(RevisionId("r1".into())),
            size: 12,
            mtime_nanos: 100,
        })
        .unwrap();

        for (lid, rel, name) in [
            (&orig_lid, &orig_path, "report.txt"),
            (
                &copy_lid,
                &copy_path,
                "report (conflicted copy 2026-01-01).txt",
            ),
        ] {
            db.upsert_local_node(&LocalNodeRow {
                account_id: acct.clone(),
                local_file_id: lid.clone(),
                volume_id: vol.clone(),
                parent_local_id: None,
                rel_path: rel.clone(),
                disk_name: name.into(),
                name_key: name.to_lowercase(),
                kind: EntryKind::File,
                size: 12,
                mtime_nanos: 100,
                sha256: Some("aaa".into()),
                md5: None,
                item_tag: None,
                last_scan_gen: 1,
                disappeared_at: None,
            })
            .unwrap();
        }

        let conflict_id = db
            .record_conflict(
                &acct,
                &FileId("f1".into()),
                Some(&copy_lid),
                "edit_edit",
                None,
                None,
                Timestamp::now(),
            )
            .unwrap();
        let conflict = db.get_conflict(conflict_id).unwrap().unwrap();

        let spy = SpyLocalFs::new(vec![
            Entry {
                rel_path: orig_path.clone(),
                kind: EntryKind::File,
                fingerprint: Fingerprint {
                    local_file_id: orig_lid.clone(),
                    size: 12,
                    mtime_nanos: 100,
                },
                item_tag: None,
            },
            Entry {
                rel_path: copy_path.clone(),
                kind: EntryKind::File,
                fingerprint: Fingerprint {
                    local_file_id: copy_lid.clone(),
                    size: 12,
                    mtime_nanos: 100,
                },
                item_tag: None,
            },
        ]);

        let paths = resolve_conflict_paths(&acct, &conflict, &db, &spy).unwrap();
        assert_eq!(paths.original_path, Some(orig_path));
        assert_eq!(paths.conflicted_copy_path, Some(copy_path));
        assert_eq!(
            spy.scan_calls.load(Ordering::SeqCst),
            0,
            "resolve_conflict_paths must not perform a full tree scan when local_node + stat resolve both IDs"
        );
    }

    /// #236: every resolution parses from both spellings and back from its stored name.
    #[test]
    fn resolution_names_round_trip() {
        for r in [
            ConflictResolution::KeepBoth,
            ConflictResolution::KeepRemote,
            ConflictResolution::KeepLocal,
            ConflictResolution::DeleteAgain,
        ] {
            assert_eq!(ConflictResolution::parse(r.as_str()), Some(r));
            assert_eq!(
                ConflictResolution::parse(&r.as_str().replace('_', "-")),
                Some(r)
            );
        }
        assert_eq!(ConflictResolution::KeepBoth.as_str(), "keep_both");
        assert_eq!(ConflictResolution::parse("keep"), None);
    }
}
