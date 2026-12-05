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

use chrono::{DateTime, Duration, Utc};
use thiserror::Error;

use crate::db::{ConflictRow, DbError, HeldItemRow, OpJournalRow, StateDb, SyncedNodeRow};
use crate::executor::HOLDING_RETENTION_DAYS;
use crate::planner::PlannedOp;
use crate::profile::ProfileSyncMode;
use crate::safety::{SafetyGate, SafetyPreconditions};
use crate::traits::{FsError, LocalFs, RemoteError, RemoteProvider, SessionJournal};
use crate::types::{
    AccountId, DurableItem, FileId, OpId, RelPath, Replaced, UploadRequest, UploadSession,
    UploadTarget,
};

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

/// Resolves the current local relative paths for both sides of a conflict (used for
/// **Open both** and UI display).
pub fn resolve_conflict_paths(
    account_id: &AccountId,
    conflict: &ConflictRow,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<ConflictPaths, ConflictError> {
    let scan = fs.scan(&RelPath::root(), crate::types::Depth::Infinite)?;
    let synced = db.list_synced_nodes(account_id)?;

    let orig_local_id = synced
        .iter()
        .find(|s| s.file_id == conflict.file_id)
        .map(|s| &s.local_file_id);

    let original_path = orig_local_id.and_then(|lid| {
        scan.entries
            .iter()
            .find(|e| &e.fingerprint.local_file_id == lid)
            .map(|e| e.rel_path.clone())
    });

    let conflicted_copy_path = conflict.conflicted_copy_local_id.as_ref().and_then(|lid| {
        scan.entries
            .iter()
            .find(|e| &e.fingerprint.local_file_id == lid)
            .map(|e| e.rel_path.clone())
    });

    Ok(ConflictPaths {
        original_path,
        conflicted_copy_path,
    })
}

/// Resolves an open conflict using the user's chosen resolution.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_conflict<R: RemoteProvider>(
    account_id: &AccountId,
    conflict_id: i64,
    resolution: ConflictResolution,
    sync_mode: ProfileSyncMode,
    now: DateTime<Utc>,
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
        upload_session_key: None,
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
        now,
        db,
        fs,
        remote,
    )
    .await;
    let _ = db.remove_journal_op(journal_op_id);
    result
}

#[allow(clippy::too_many_arguments)]
async fn trash_discarded_remote_copy<R: RemoteProvider>(
    account_id: &AccountId,
    file_id: &FileId,
    rel_path: &RelPath,
    size: u64,
    sync_mode: ProfileSyncMode,
    now: DateTime<Utc>,
    db: &StateDb,
    remote: &R,
) -> Result<(), ConflictError> {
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
    let decision = SafetyGate::default().evaluate_plan(
        db,
        account_id,
        now,
        SafetyPreconditions::default(),
        &[op],
    )?;
    if !decision.allowed_ops.is_empty() {
        remote.set_trashed(file_id, true).await?;
        let _ = db.delete_synced_node(account_id, file_id);
        db.append_audit_log(
            account_id,
            now,
            "conflict_trash_remote_copy",
            Some(file_id),
            Some(rel_path),
            "trashed discarded conflict copy on Google Drive via SafetyGate",
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn resolve_conflict_inner<R: RemoteProvider>(
    account_id: &AccountId,
    conflict_id: i64,
    conflict: &ConflictRow,
    paths: &ConflictPaths,
    resolution: ConflictResolution,
    sync_mode: ProfileSyncMode,
    now: DateTime<Utc>,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
) -> Result<String, ConflictError> {
    match resolution {
        ConflictResolution::KeepBoth => {
            db.update_conflict_status(conflict_id, "resolved_keep_both")?;
            db.record_activity(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                paths.original_path.as_ref(),
                None,
                "ok",
                Some("resolved: keep_both"),
            )?;
            Ok(format!(
                "Resolved conflict #{conflict_id} (kept both versions)."
            ))
        }
        ConflictResolution::DeleteAgain => {
            let target_path = paths
                .conflicted_copy_path
                .as_ref()
                .or(paths.original_path.as_ref());
            if let Some(p) = target_path
                && let Some(entry) = fs.stat(p)?
            {
                let op_id = OpId(db.next_op_id()? as u64);
                let held = fs.hold(p, op_id)?;
                db.record_held_item(&HeldItemRow {
                    id: 0,
                    account_id: account_id.clone(),
                    file_id: conflict
                        .conflicted_copy_file_id
                        .clone()
                        .or_else(|| Some(conflict.file_id.clone())),
                    original_rel_path: p.clone(),
                    held_path: held.path.display().to_string(),
                    reason: "conflict_resolved_delete_again".into(),
                    size_bytes: entry.fingerprint.size,
                    held_at: now,
                    expires_at: now + Duration::days(HOLDING_RETENTION_DAYS),
                })?;
                if let Some(ref copy_fid) = conflict.conflicted_copy_file_id {
                    trash_discarded_remote_copy(
                        account_id,
                        copy_fid,
                        p,
                        entry.fingerprint.size,
                        sync_mode,
                        now,
                        db,
                        remote,
                    )
                    .await?;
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
            db.record_activity(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                target_path,
                None,
                "ok",
                Some("resolved: delete_again"),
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
                if let Some(ref copy_fid) = conflict.conflicted_copy_file_id
                    && let Some(synced_copy) = db
                        .list_synced_nodes(account_id)?
                        .into_iter()
                        .find(|s| s.file_id == *copy_fid)
                    && (synced_copy.size != entry.fingerprint.size
                        || synced_copy.mtime_nanos != entry.fingerprint.mtime_nanos)
                {
                    return Err(ConflictError::ModifiedSinceShown);
                }
                let op_id = OpId(db.next_op_id()? as u64);
                let held = fs.hold(copy_path, op_id)?;
                db.record_held_item(&HeldItemRow {
                    id: 0,
                    account_id: account_id.clone(),
                    file_id: conflict.conflicted_copy_file_id.clone(),
                    original_rel_path: copy_path.clone(),
                    held_path: held.path.display().to_string(),
                    reason: "conflict_resolved_keep_remote".into(),
                    size_bytes: entry.fingerprint.size,
                    held_at: now,
                    expires_at: now + Duration::days(HOLDING_RETENTION_DAYS),
                })?;
                if let Some(ref copy_fid) = conflict.conflicted_copy_file_id {
                    trash_discarded_remote_copy(
                        account_id,
                        copy_fid,
                        copy_path,
                        entry.fingerprint.size,
                        sync_mode,
                        now,
                        db,
                        remote,
                    )
                    .await?;
                    let _ = db.delete_synced_node(account_id, copy_fid);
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
            db.record_activity(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                paths.original_path.as_ref(),
                None,
                "ok",
                Some("resolved: keep_remote (conflicted copy moved to 30-day holding)"),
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
            let synced_rows = db.list_synced_nodes(account_id)?;
            if let Some(orig_synced) = synced_rows.iter().find(|s| s.file_id == conflict.file_id)
                && (orig_synced.size != orig_entry.fingerprint.size
                    || orig_synced.mtime_nanos != orig_entry.fingerprint.mtime_nanos)
            {
                return Err(ConflictError::ModifiedSinceShown);
            }
            if let Some(ref copy_fid) = conflict.conflicted_copy_file_id
                && let Some(copy_synced) = synced_rows.iter().find(|s| s.file_id == *copy_fid)
                && (copy_synced.size != copy_entry.fingerprint.size
                    || copy_synced.mtime_nanos != copy_entry.fingerprint.mtime_nanos)
            {
                return Err(ConflictError::ModifiedSinceShown);
            }

            // Stage a copy of the conflicted local file to swap cleanly onto the original path.
            let op_id = OpId(db.next_op_id()? as u64);
            let snap = fs.snapshot(copy_path, op_id)?;
            let (snap_size, snap_sha256, snap_md5) = fs.hash_snapshot(&snap)?;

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
                    db.record_held_item(&HeldItemRow {
                        id: 0,
                        account_id: account_id.clone(),
                        file_id: Some(conflict.file_id.clone()),
                        original_rel_path: orig_path.clone(),
                        held_path: displaced.path.display().to_string(),
                        reason: "conflict_resolved_keep_local_displaced".into(),
                        size_bytes: orig_entry.fingerprint.size,
                        held_at: now,
                        expires_at: now + Duration::days(HOLDING_RETENTION_DAYS),
                    })?;
                    new
                }
                _ => {
                    let _ = fs.discard_staged(&staged);
                    let _ = fs.discard_snapshot(&snap);
                    return Err(ConflictError::ModifiedSinceShown);
                }
            };

            // Move the now-duplicate conflicted copy file into the 30-day holding area.
            let hold_op = OpId(db.next_op_id()? as u64);
            let held_copy = fs.hold(copy_path, hold_op)?;
            db.record_held_item(&HeldItemRow {
                id: 0,
                account_id: account_id.clone(),
                file_id: conflict.conflicted_copy_file_id.clone(),
                original_rel_path: copy_path.clone(),
                held_path: held_copy.path.display().to_string(),
                reason: "conflict_resolved_keep_local_source".into(),
                size_bytes: copy_entry.fingerprint.size,
                held_at: now,
                expires_at: now + Duration::days(HOLDING_RETENTION_DAYS),
            })?;

            // In ReadWrite mode, upload local version immediately as a new revision of original fileId.
            if sync_mode == ProfileSyncMode::ReadWrite {
                let req = UploadRequest {
                    target: UploadTarget::Update {
                        file_id: conflict.file_id.clone(),
                        expected_head_rev: conflict.remote_revision.clone(),
                    },
                    snapshot: snap.clone(),
                    size: snap_size,
                };
                let uploaded = remote.upload(&req, fs, None, &NoopSessionJournal).await?;
                let feed = db.resolve_remote_feed_id(
                    account_id,
                    Some(&uploaded.id),
                    uploaded.parent_id.as_ref(),
                )?;
                db.upsert_remote_node(account_id, &feed, &uploaded, None)?;
                if let Some(mut synced) = db
                    .list_synced_nodes(account_id)?
                    .into_iter()
                    .find(|s| s.file_id == conflict.file_id)
                {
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
                        name_key: local_name.to_lowercase(),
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
            // Move any duplicate conflicted copy uploaded to Drive to Drive Trash via SafetyGate.
            if let Some(ref copy_fid) = conflict.conflicted_copy_file_id {
                trash_discarded_remote_copy(
                    account_id,
                    copy_fid,
                    copy_path,
                    copy_entry.fingerprint.size,
                    sync_mode,
                    now,
                    db,
                    remote,
                )
                .await?;
            }
            let _ = fs.discard_snapshot(&snap);

            db.update_conflict_status(conflict_id, "resolved_keep_local")?;
            db.record_activity(
                account_id,
                now,
                "conflict_resolved",
                Some(&conflict.file_id),
                Some(orig_path),
                Some(snap_size),
                "ok",
                Some("resolved: keep_local (promoted local version; previous versions held 30d)"),
            )?;
            Ok(format!(
                "Resolved conflict #{conflict_id} (promoted local version to {orig_path})."
            ))
        }
    }
}
