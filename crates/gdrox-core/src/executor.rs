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

//! Journaled sync executor (Phase 1: read-only Drive -> local mirroring), crash recovery,
//! pause/resume control, and live queue telemetry.
//!
//! Zero direct OS calls: all disk writes go through [`LocalFs`] and all Drive calls go
//! through [`RemoteProvider`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration as StdDuration, Instant};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::{
    AdoptionBatchItem, CreatedDirBatchItem, DbError, DownloadCommitBatchItem, HeldItemRow,
    OpJournalRow, SelectionMode, StateDb, SyncedNodeRow,
};
use crate::naming::name_key;
use crate::planner::{PlanContext, PlannedOp, SyncPlan, numbered_conflicted_copy_path};
use crate::profile::ProfileSyncMode;
use crate::safety::{DeleteDirection, SafetyGate, SafetyPreconditions};
use crate::stubs::StubPayload;
use crate::traits::{
    FsError, Host, LocalFs, RemoteError, RemoteProvider, SessionJournal, parent_dir_item,
};
use crate::types::{
    AccountId, ActiveWorkerInfo, Depth, DurableItem, EntryKind, FeedId, FileId, Fingerprint,
    LocalFileId, LocalizedMessage, MetadataChange, OpId, ProfileId, QueueSnapshot, RelPath,
    RemoteItem, Replaced, RevisionId, Staged, UploadRequest, UploadSession, UploadTarget,
    WorkerDirection,
};

pub const HOLDING_RETENTION_DAYS: i64 = 30;
pub const DEFAULT_CONCURRENT_DOWNLOADS: usize = 8;
pub const DEFAULT_CONCURRENT_UPLOADS: usize = 6;

// Journal detail codes (#365). Each `record_activity_localized` call in this file writes the
// English `detail` (what the CLI and `latest_activity_for_file` return) and one of these codes,
// which the macOS app renders in the active language. Names, paths and raw error text travel as
// message args and are never translated. Keep `EXECUTOR_PERSISTED_MESSAGE_CODES`, the
// `gdrox-ipc` registry and the Swift renderer in step (a parity test checks all three).

/// A fixed English journal sentence and the code that stands for it.
#[derive(Clone, Copy)]
pub(crate) struct FixedDetail {
    pub code: &'static str,
    pub text: &'static str,
}

impl FixedDetail {
    pub(crate) fn message(self) -> LocalizedMessage {
        LocalizedMessage::new(self.code)
    }
}

pub const JOURNAL_RENAMED_LOCAL: &str = "journal_renamed_local";
pub const JOURNAL_RENAMED_REMOTE: &str = "journal_renamed_remote";
pub const JOURNAL_HOLD_LOCAL: &str = "journal_hold_local";
pub const JOURNAL_SELECTIVE_MERGE: &str = "journal_selective_merge";
pub const JOURNAL_REPLACE_PARTIAL: &str = "journal_replace_partial";
pub const JOURNAL_DOWNLOAD_RECOVERY_FAILED: &str = "journal_download_recovery_failed";
pub const JOURNAL_INDEX_REBUILT: &str = "journal_index_rebuilt";
pub const JOURNAL_SHARED_DRIVE_ACCESS_REVOKED: &str = "journal_shared_drive_access_revoked";

macro_rules! fixed_details {
    ($($name:ident = $code:literal, $text:literal;)+) => {
        $(const $name: FixedDetail = FixedDetail { code: $code, text: $text };)+
        /// Codes of the fixed sentences, for the registry and the parity test.
        const FIXED_DETAIL_CODES: &[&str] = &[$($code),+];
    };
}

fixed_details! {
    JD_RESTORE_READ_ONLY = "journal_restore_read_only",
        "deleted on this Mac and downloaded again: Read Only mode never changes Google Drive. \
         Enable Write Mode to move deletions to Drive Trash.";
    JD_RESTORE_NOT_TRASHABLE = "journal_restore_not_trashable",
        "deleted on this Mac and downloaded again: Gdrox can't move it to Drive Trash \
         (not yours to trash, or edited on Drive).";
    JD_CONFLICT_EDIT_EDIT_LOCAL_PRESERVED = "journal_conflict_edit_edit_local_preserved",
        "both local and remote edited; local preserved as conflicted copy";
    JD_CONFLICT_EDIT_VS_DELETE_LOCAL_KEPT = "journal_conflict_edit_vs_delete_local_kept",
        "local edit preserved after remote delete";
    JD_SKIP_SYMLINK = "journal_skip_symlink", "symlinks are never followed";
    JD_SKIP_DETACHED_COLLISION = "journal_skip_detached_collision",
        "left unsynced because a detached Google Drive folder has this name; \
         rename the local folder or re-include the Drive folder to sync";
    JD_DETACH_MOVED_ITEM = "journal_detach_moved_item",
        "stopped syncing item moved into detached folder; Drive copy kept";
    JD_NAME_HELD = "journal_name_held", "another synced item still holds this name";
    JD_TRASH_DENIED = "journal_trash_denied",
        "not owner / lacks canTrash permission; file will be restored locally";
    JD_TRASH_ABORTED_REMOTE_EDITED = "journal_trash_aborted_remote_edited",
        "remote file was edited before trash; edit wins and will be re-downloaded";
    JD_TRASH_FOLDER_KEPT_UNCONFIRMED = "journal_trash_folder_kept_unconfirmed",
        "kept Drive folder: could not confirm its current contents on Drive";
    JD_TRASH_FOLDER_KEPT_CHILDREN = "journal_trash_folder_kept_children",
        "kept Drive folder because non-trashed remote children remain";
    JD_TRASHED_TO_DRIVE = "journal_trashed_to_drive", "moved to Google Drive Trash";
    JD_PACKAGE_NOTE = "journal_package_note",
        "synced macOS package as folder; Google Drive does not preserve all macOS package metadata";
    JD_STUB_DUPLICATE_LOCAL = "journal_stub_duplicate_local",
        "local copy of a Google Workspace stub was left local and not uploaded as JSON; duplicate it in Drive instead";
    JD_CONFLICT_UPLOAD_REMOTE_DELETED = "journal_conflict_upload_remote_deleted",
        "remote file deleted during upload; local edit preserved as new file";
    JD_CONFLICT_REMOTE_CHANGED_BEFORE_UPLOAD = "journal_conflict_remote_changed_before_upload",
        "remote changed before upload; local edit saved as conflicted copy";
    JD_CONFLICT_REVISION_RACE = "journal_conflict_revision_race",
        "concurrent remote revision landed during upload; downloaded as conflicted copy";
    JD_EDIT_BEAT_DELETE = "journal_edit_beat_delete",
        "deleted on this Mac but edited on Drive: the edit was kept";
    JD_UPLOAD_NEW_RECOVERED = "journal_upload_new_recovered",
        "verified idempotent upload after lost reply";
    JD_UPLOAD_NEW_RESUMED = "journal_upload_new_resumed",
        "resumed upload from persisted session URI";
    JD_UPLOAD_UPDATE_RESUMED = "journal_upload_update_resumed",
        "resumed upload update from persisted session URI";
    JD_DOWNLOAD_RECOVERY_MISMATCH = "journal_download_recovery_mismatch",
        "file changed after the interrupted download; not recorded as the Drive version";
    JD_SWAP_RACE = "journal_conflict_swap_race", "app saved during download swap";
    JD_SWAP_INTERRUPTED = "journal_conflict_swap_interrupted",
        "old version preserved after an interrupted download swap";
    JD_SWAP_RECOVERED = "journal_conflict_swap_recovered",
        "local edit preserved during swapped recovery";
    JD_STAGING_RECOVERY_SWAP = "journal_conflict_staging_recovery_swap",
        "local edit preserved during staging recovery swap";
    JD_VERIFIED_RECOVERY_SWAP = "journal_conflict_verified_recovery_swap",
        "local edit preserved during verified recovery swap";
}

/// Every persisted message code written by `executor.rs` (#365).
pub fn executor_persisted_message_codes() -> Vec<&'static str> {
    let mut codes = vec![
        JOURNAL_RENAMED_LOCAL,
        JOURNAL_RENAMED_REMOTE,
        JOURNAL_HOLD_LOCAL,
        JOURNAL_SELECTIVE_MERGE,
        JOURNAL_REPLACE_PARTIAL,
        JOURNAL_DOWNLOAD_RECOVERY_FAILED,
        JOURNAL_INDEX_REBUILT,
        JOURNAL_SHARED_DRIVE_ACCESS_REVOKED,
    ];
    codes.extend_from_slice(FIXED_DETAIL_CODES);
    codes
}

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("writes are disabled in sync mode {0:?}")]
    WritesBlocked(ProfileSyncMode),
    #[error("checksum mismatch for {file_id:?}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file_id: FileId,
        expected: String,
        actual: String,
    },
    #[error("simulated crash injected at {0:?}")]
    InjectedCrash(CrashPoint),
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("filesystem error: {0}")]
    Fs(#[from] FsError),
    #[error("remote error: {0}")]
    Remote(#[from] RemoteError),
}

/// Deterministic crash-injection points between journal state transitions (used by `gdrox-sim`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    AfterJournalPlanned,
    AfterDownloadStaged,
    AfterVerifiedDurable,
    AfterSwapBeforeDbCommit,
    /// Crash right after reserving a Drive `FileId` in the journal, before sending the upload.
    AfterReserveIdBeforeUpload,
    /// Crash right after Drive accepted an upload/create, before committing the reply to SQLite.
    AfterUploadReplyLost,
    /// Crash right after moving a local item to Holding, before recording it (#188).
    AfterHoldBeforeDbCommit,
    /// Crash right after Drive accepted a move or rename, before recording it (#503).
    AfterRemoteMoveBeforeDbCommit,
}

/// Echo suppressor for agent-initiated local writes and Drive uploads.
///
/// Matches exact `(rel_path, local_file_id, size, mtime_nanos)` for local FSEvents and
/// `(file_id, revision_id)` for Drive change events. Any mismatch (such as a subsequent user
/// save to the same path) is processed normally.
#[derive(Debug, Default)]
pub struct EchoTracker {
    local_writes: Mutex<HashMap<String, Fingerprint>>,
    remote_uploads: Mutex<HashSet<(String, String)>>,
}

impl EchoTracker {
    pub fn record_local_write(&self, rel_path: &RelPath, fp: &Fingerprint) {
        if let Ok(mut g) = self.local_writes.lock() {
            g.insert(rel_path.to_string(), fp.clone());
        }
    }

    pub fn consume_local_echo(&self, rel_path: &RelPath, observed: &Fingerprint) -> bool {
        let Ok(mut g) = self.local_writes.lock() else {
            return false;
        };
        let key = rel_path.to_string();
        if g.get(&key).is_some_and(|expected| expected == observed) {
            g.remove(&key);
            true
        } else {
            false
        }
    }

    pub fn record_remote_upload(&self, file_id: &FileId, rev: &RevisionId) {
        if let Ok(mut g) = self.remote_uploads.lock() {
            g.insert((file_id.0.clone(), rev.0.clone()));
        }
    }

    pub fn consume_remote_echo(&self, file_id: &FileId, rev: &RevisionId) -> bool {
        let Ok(mut g) = self.remote_uploads.lock() else {
            return false;
        };
        g.remove(&(file_id.0.clone(), rev.0.clone()))
    }
}

/// Persists resumable upload session URIs in `op_journal.upload_session_uri` (#82). Keychain items
/// re-prompted after every rebuild of a build without a Team ID; the profile directory is `0700`
/// and a session URI only lets its holder finish that one upload, for about a week.
struct DbSessionJournal<'a> {
    db: &'a StateDb,
    journal_row: Mutex<OpJournalRow>,
}

impl<'a> DbSessionJournal<'a> {
    fn new(db: &'a StateDb, journal_row: OpJournalRow) -> Self {
        Self {
            db,
            journal_row: Mutex::new(journal_row),
        }
    }
}

impl SessionJournal for DbSessionJournal<'_> {
    fn save_session(&self, session: &UploadSession) -> Result<(), RemoteError> {
        if let Ok(mut row) = self.journal_row.lock() {
            row.upload_session_uri = Some(session.session_uri.clone());
            self.db
                .insert_journal_op(&row)
                .map_err(|e| RemoteError::Transport(format!("updating upload journal: {e}")))?;
        }
        Ok(())
    }
}

/// Deletes every legacy `upload_session_op_*` keychain item: session URIs now live in the state
/// DB (#82). Only names are listed, so the OS shows no access prompt.
pub fn remove_keychain_upload_sessions(
    host: &dyn Host,
    profile_id: &ProfileId,
) -> Result<usize, ExecError> {
    let keys = host
        .list_secret_keys(profile_id)
        .map_err(|e| RemoteError::Transport(format!("listing secrets: {e}")))?;
    let mut removed = 0;
    for key in keys {
        if key.starts_with(LEGACY_SESSION_KEY_PREFIX) {
            host.delete_secret(profile_id, &key)
                .map_err(|e| RemoteError::Transport(format!("deleting secret: {e}")))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Journal rows written before #82 hold a keychain key name, not a URI: never resume from those.
const LEGACY_SESSION_KEY_PREFIX: &str = "upload_session_op_";

fn resumable_session_uri(row: &OpJournalRow) -> Option<String> {
    row.upload_session_uri
        .clone()
        .filter(|u| !u.starts_with(LEGACY_SESSION_KEY_PREFIX))
}

/// Optional execution hooks for real runtime preconditions, echo suppression, secret-backed
/// resumable upload session persistence, bounded concurrent transfers, time-sliced refresh
/// yielding, and deterministic crash injection.
pub struct ExecOptions<'a> {
    pub crash_at: Option<CrashPoint>,
    pub preconditions: SafetyPreconditions,
    pub echo: Option<&'a EchoTracker>,
    pub host: Option<(&'a dyn Host, &'a ProfileId)>,
    /// Maximum number of concurrent file downloads (clamped to 1 when `crash_at.is_some()`).
    pub max_concurrent_downloads: usize,
    /// Maximum number of concurrent file uploads (clamped to 1 when `crash_at.is_some()`).
    pub max_concurrent_uploads: usize,
    /// Optional wall-clock slice budget: once exceeded after at least one completed op, the
    /// executor yields cleanly with `ExecutionSummary::yielded_for_refresh = true` so the caller
    /// can refresh local/remote changes before resuming remaining ops.
    pub yield_after: Option<StdDuration>,
    /// Optional external dirty signal (e.g. FSEvents watcher): when set to `true` after at least
    /// one op completes, the executor yields cleanly at the next worker boundary to re-scan.
    pub yield_signal: Option<&'a AtomicBool>,
}

impl Default for ExecOptions<'_> {
    fn default() -> Self {
        Self {
            crash_at: None,
            preconditions: SafetyPreconditions::default(),
            echo: None,
            host: None,
            max_concurrent_downloads: DEFAULT_CONCURRENT_DOWNLOADS,
            max_concurrent_uploads: DEFAULT_CONCURRENT_UPLOADS,
            yield_after: None,
            yield_signal: None,
        }
    }
}

/// Live per-folder pending sync counts and currently-active folder ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderPendingSnapshot {
    /// Remaining pending operations directly attributed to each Drive folder ID (not yet rolled up).
    pub pending_by_folder: HashMap<FileId, u64>,
    /// Drive folder ID currently experiencing an in-flight sync operation, if any.
    pub active_folder_id: Option<FileId>,
}

/// Shared runtime controller for instant pause/resume, shutdown, interactive preemption,
/// and live queue introspection.
#[derive(Debug, Default)]
pub struct SyncController {
    paused: AtomicBool,
    shutdown: AtomicBool,
    preempt_count: AtomicUsize,
    queue: Mutex<QueueSnapshot>,
    pending_folders: Mutex<FolderPendingSnapshot>,
    active_folders: Mutex<HashMap<FileId, usize>>,
    // shortcut: in-memory, so each symlink is journaled again once per agent start; persist if that's too noisy.
    reported_symlinks: Mutex<HashSet<RelPath>>,
    reported_detached_collisions: Mutex<HashSet<RelPath>>,
}

impl SyncController {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        if let Ok(mut q) = self.queue.lock() {
            q.paused = true;
        }
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
        if let Ok(mut q) = self.queue.lock() {
            q.paused = false;
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// True the first time a skipped symlink is seen, so it's reported once instead of every cycle.
    fn first_symlink_report(&self, path: &RelPath) -> bool {
        self.reported_symlinks
            .lock()
            .map(|mut set| set.insert(path.clone()))
            .unwrap_or(true)
    }

    /// True the first time a local folder colliding with a detached Drive folder is seen (#221).
    fn first_detached_collision_report(&self, path: &RelPath) -> bool {
        self.reported_detached_collisions
            .lock()
            .map(|mut set| set.insert(path.clone()))
            .unwrap_or(true)
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn begin_preempt(&self) {
        self.preempt_count.fetch_add(1, Ordering::SeqCst);
    }

    pub fn end_preempt(&self) {
        self.preempt_count.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn is_preempted(&self) -> bool {
        self.preempt_count.load(Ordering::SeqCst) > 0
    }

    /// True whenever the active sync loop should yield or stop immediately (paused, shutting down,
    /// or preempted by an interactive user command).
    pub fn should_stop(&self) -> bool {
        self.is_paused() || self.is_shutting_down() || self.is_preempted()
    }

    pub fn snapshot(&self) -> QueueSnapshot {
        let mut snap = self.queue.lock().map(|g| g.clone()).unwrap_or_default();
        snap.paused = self.is_paused();
        if snap.max_download_workers == 0 {
            snap.max_download_workers = DEFAULT_CONCURRENT_DOWNLOADS;
        }
        if snap.max_upload_workers == 0 {
            snap.max_upload_workers = DEFAULT_CONCURRENT_UPLOADS;
        }
        snap
    }

    fn set_snapshot(&self, mut snap: QueueSnapshot) {
        snap.paused = self.is_paused();
        if let Ok(mut g) = self.queue.lock() {
            *g = snap;
        }
    }

    pub fn pending_folders_snapshot(&self) -> FolderPendingSnapshot {
        self.pending_folders
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set_pending_folders(
        &self,
        pending_by_folder: HashMap<FileId, u64>,
        active_folder_id: Option<FileId>,
    ) {
        if let Ok(mut g) = self.pending_folders.lock() {
            g.pending_by_folder = pending_by_folder;
            g.active_folder_id = active_folder_id;
        }
    }

    pub fn set_active_folder(&self, active_folder_id: Option<FileId>) {
        if let Ok(mut g) = self.pending_folders.lock() {
            g.active_folder_id = active_folder_id;
        }
    }

    pub fn decrement_pending_folder(&self, folder_id: Option<&FileId>) {
        if let Ok(mut g) = self.pending_folders.lock() {
            if let Some(fid) = folder_id
                && let Some(count) = g.pending_by_folder.get_mut(fid)
            {
                if *count <= 1 {
                    g.pending_by_folder.remove(fid);
                } else {
                    *count -= 1;
                }
            }
            g.active_folder_id = None;
        }
    }

    pub fn begin_folder_op(&self, folder_id: Option<&FileId>) {
        let Some(fid) = folder_id else { return };
        if let Ok(mut active) = self.active_folders.lock() {
            *active.entry(fid.clone()).or_insert(0) += 1;
        }
        if let Ok(mut g) = self.pending_folders.lock() {
            g.active_folder_id = Some(fid.clone());
        }
    }

    pub fn finish_folder_op(&self, folder_id: Option<&FileId>, decrement_pending: bool) {
        let next_active = if let Ok(mut active) = self.active_folders.lock() {
            if let Some(fid) = folder_id
                && let Some(cnt) = active.get_mut(fid)
            {
                if *cnt <= 1 {
                    active.remove(fid);
                } else {
                    *cnt -= 1;
                }
            }
            active.keys().next().cloned()
        } else {
            None
        };
        if let Ok(mut g) = self.pending_folders.lock() {
            if decrement_pending
                && let Some(fid) = folder_id
                && let Some(count) = g.pending_by_folder.get_mut(fid)
            {
                if *count <= 1 {
                    g.pending_by_folder.remove(fid);
                } else {
                    *count -= 1;
                }
            }
            g.active_folder_id = next_active;
        }
    }

    pub fn clear_pending_folders(&self) {
        if let Ok(mut active) = self.active_folders.lock() {
            active.clear();
        }
        if let Ok(mut g) = self.pending_folders.lock() {
            g.pending_by_folder.clear();
            g.active_folder_id = None;
        }
    }
}

struct ActiveFolderResetGuard<'a>(&'a SyncController);
impl Drop for ActiveFolderResetGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.active_folders.lock() {
            active.clear();
        }
        if let Ok(mut q) = self.0.queue.lock() {
            q.active_transfers = 0;
            q.active_workers.clear();
        }
        self.0.set_active_folder(None);
    }
}

/// Ensures every serial operation in `execute_plan_with_options` decrements its folder's
/// pending counter on normal completion OR early `continue` (deferred/skipped ops), while
/// staying disarmed if aborted by `Interrupted` or a fatal error.
struct PendingFolderDecrementGuard<'a> {
    controller: &'a SyncController,
    folder_id: Option<&'a FileId>,
    armed: bool,
}

impl<'a> PendingFolderDecrementGuard<'a> {
    fn new(controller: &'a SyncController, folder_id: Option<&'a FileId>) -> Self {
        Self {
            controller,
            folder_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingFolderDecrementGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.controller.decrement_pending_folder(self.folder_id);
        }
    }
}

/// Computes direct pending operation counts per Drive folder ID (plus the resolved folder ID
/// for each operation in `ops` in order).
pub fn compute_pending_by_folder(
    ops: &[PlannedOp],
    remote_nodes: &[crate::types::RemoteItem],
    synced_nodes: &[SyncedNodeRow],
    root_folder_id: &FileId,
) -> (HashMap<FileId, u64>, Vec<Option<FileId>>) {
    let mut remote_parent: HashMap<FileId, FileId> = HashMap::with_capacity(remote_nodes.len());
    let mut remote_is_dir: HashMap<FileId, bool> = HashMap::with_capacity(remote_nodes.len());
    for r in remote_nodes {
        remote_is_dir.insert(r.id.clone(), crate::stubs::is_drive_folder(&r.mime_type));
        if let Some(p) = &r.parent_id {
            remote_parent.insert(r.id.clone(), p.clone());
        }
    }

    let synced_by_id: HashMap<&FileId, &SyncedNodeRow> =
        synced_nodes.iter().map(|s| (&s.file_id, s)).collect();
    let mut synced_parent: HashMap<FileId, FileId> = HashMap::with_capacity(synced_nodes.len());
    let mut synced_path_to_id: HashMap<RelPath, FileId> =
        HashMap::with_capacity(synced_nodes.len());
    for s in synced_nodes {
        if let Some(p) = &s.agreed_parent_file_id {
            synced_parent.insert(s.file_id.clone(), p.clone());
        }
        // Build relative path up to root_folder_id.
        let mut segments = Vec::new();
        let mut cur = s;
        let mut guard = 0usize;
        let mut reached_root = false;
        while guard < 128 {
            guard += 1;
            segments.push(cur.agreed_local_name.clone());
            match cur.agreed_parent_file_id.as_ref() {
                Some(pid) if pid == root_folder_id => {
                    reached_root = true;
                    break;
                }
                Some(pid) => match synced_by_id.get(pid) {
                    Some(parent_row) => cur = parent_row,
                    None => break,
                },
                None => break,
            }
        }
        if reached_root {
            segments.reverse();
            synced_path_to_id.insert(RelPath::new(segments), s.file_id.clone());
        }
    }

    let resolve_ancestor = |path: &RelPath| -> Option<FileId> {
        let segs = path.segments();
        for len in (1..=segs.len()).rev() {
            let candidate = RelPath::new(segs[..len].to_vec());
            if let Some(fid) = synced_path_to_id.get(&candidate) {
                return Some(fid.clone());
            }
        }
        None
    };

    let mut counts: HashMap<FileId, u64> = HashMap::new();
    let mut per_op: Vec<Option<FileId>> = Vec::with_capacity(ops.len());
    for op in ops {
        let folder_id = match op {
            PlannedOp::AdoptDir { file_id, .. } | PlannedOp::CreateLocalDir { file_id, .. } => {
                Some(file_id.clone())
            }
            PlannedOp::AdoptFile { parent_file_id, .. }
            | PlannedOp::WriteLocalStub { parent_file_id, .. }
            | PlannedOp::DownloadNew { parent_file_id, .. }
            | PlannedOp::DownloadReplace { parent_file_id, .. }
            | PlannedOp::ResolveInitialConflict { parent_file_id, .. }
            | PlannedOp::RenameLocal { parent_file_id, .. }
            | PlannedOp::UploadUpdate { parent_file_id, .. }
            | PlannedOp::ResolveEditConflict { parent_file_id, .. } => parent_file_id.clone(),
            PlannedOp::CreateRemoteDir {
                parent_file_id,
                parent_rel_path,
                ..
            }
            | PlannedOp::UploadNew {
                parent_file_id,
                parent_rel_path,
                ..
            }
            | PlannedOp::ResolveEditVsDelete {
                parent_file_id,
                parent_rel_path,
                ..
            } => parent_file_id
                .clone()
                .or_else(|| resolve_ancestor(parent_rel_path)),
            PlannedOp::MoveOrRenameRemote {
                new_parent_file_id,
                old_parent_file_id,
                new_parent_rel_path,
                ..
            } => new_parent_file_id
                .clone()
                .or_else(|| old_parent_file_id.clone())
                .or_else(|| resolve_ancestor(new_parent_rel_path)),
            PlannedOp::HoldLocal {
                file_id, rel_path, ..
            } => {
                if remote_is_dir.get(file_id).copied().unwrap_or(false) {
                    Some(file_id.clone())
                } else {
                    remote_parent
                        .get(file_id)
                        .or_else(|| synced_parent.get(file_id))
                        .cloned()
                        .or_else(|| resolve_ancestor(rel_path))
                }
            }
            PlannedOp::TrashRemote {
                file_id,
                rel_path,
                is_dir,
                ..
            } => {
                if *is_dir {
                    Some(file_id.clone())
                } else {
                    remote_parent
                        .get(file_id)
                        .or_else(|| synced_parent.get(file_id))
                        .cloned()
                        .or_else(|| resolve_ancestor(rel_path))
                }
            }
            PlannedOp::EnsureDetachedBridge { .. }
            | PlannedOp::SkipSymlink { .. }
            | PlannedOp::SkipDetachedCollision { .. }
            | PlannedOp::DetachSyncedItem { .. }
            | PlannedOp::PruneOrphanSynced { .. } => None,
            PlannedOp::MergeIntoExcluded { folder_id, .. } => Some(folder_id.clone()),
        };
        if let Some(fid) = &folder_id {
            *counts.entry(fid.clone()).or_insert(0) += 1;
        }
        per_op.push(folder_id);
    }
    (counts, per_op)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadPreconditions {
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
    is_replace: bool,
    displaced_path: Option<PathBuf>,
    /// Drive's side of a conflict whose local side was set aside: never a restore (#173).
    #[serde(default)]
    conflict_side: bool,
    /// The installed file as `create` or `replace` returned it, journaled with the `swapped`
    /// state, so launch recovery can find the file again after a rename or edit (#503).
    #[serde(default)]
    installed: Option<Fingerprint>,
}

/// A local move or rename being sent to Drive: recovery records it if Drive shows it (#503).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MoveRemotePreconditions {
    file_id: FileId,
    new_parent_file_id: FileId,
    new_drive_name: String,
    new_local_name: String,
    name_key: String,
}

/// A hold to Holding in progress: recovery records it if the item got there (#188).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HoldLocalPreconditions {
    rel_path: RelPath,
    size: u64,
    reason: String,
    held_at: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CreateDirPreconditions {
    reserved_file_id: FileId,
    parent_file_id: FileId,
    rel_path: RelPath,
    local_file_id: LocalFileId,
    drive_name: String,
    local_name: String,
    name_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrashRemotePreconditions {
    file_id: FileId,
    rel_path: RelPath,
    size: u64,
    is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UploadNewPreconditions {
    reserved_file_id: FileId,
    parent_file_id: FileId,
    rel_path: RelPath,
    local_file_id: LocalFileId,
    drive_name: String,
    local_name: String,
    name_key: String,
    snapshot_size: u64,
    snapshot_mtime_nanos: i128,
    snapshot_sha256: String,
    snapshot_md5: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UploadUpdatePreconditions {
    file_id: FileId,
    parent_file_id: Option<FileId>,
    rel_path: RelPath,
    local_file_id: LocalFileId,
    drive_name: String,
    local_name: String,
    name_key: String,
    was_disambiguated: bool,
    base_revision_id: Option<RevisionId>,
    snapshot_size: u64,
    snapshot_mtime_nanos: i128,
    snapshot_sha256: String,
    snapshot_md5: String,
}

#[derive(Debug, Clone, Default)]
pub struct ExecutionSummary {
    pub completed_ops: u64,
    pub deferred_ops: u64,
    pub conflicts_recorded: u64,
    pub safety_hold_id: Option<i64>,
    pub safety_held_deletes: u64,
    pub stopped_because_paused: bool,
    /// `true` when execution yielded cleanly at a slice/dirty boundary with remaining ops still
    /// pending, signaling the caller to refresh local & remote state and resume immediately.
    pub yielded_for_refresh: bool,
}

/// Executes a planned set of operations against `LocalFs` and `RemoteProvider`,
/// routing every operation through the unbypassable [`SafetyGate`] before touching disk.
#[allow(clippy::too_many_arguments)]
pub async fn execute_plan<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    plan: &SyncPlan,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    controller: &SyncController,
    crash_at: Option<CrashPoint>,
) -> Result<ExecutionSummary, ExecError> {
    let opts = ExecOptions {
        crash_at,
        ..ExecOptions::default()
    };
    execute_plan_with_options(ctx, account_id, plan, db, fs, remote, controller, &opts).await
}

/// Executes a planned set of operations with explicit [`ExecOptions`] (real [`SafetyPreconditions`],
/// [`EchoTracker`], secret-backed resumable upload sessions, and optional crash injection).
#[allow(clippy::too_many_arguments)]
pub async fn execute_plan_with_options<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    plan: &SyncPlan,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    controller: &SyncController,
    opts: &ExecOptions<'_>,
) -> Result<ExecutionSummary, ExecError> {
    let crash_at = opts.crash_at;
    if matches!(
        ctx.sync_mode,
        ProfileSyncMode::Unconfigured | ProfileSyncMode::DryRunPendingReview
    ) {
        return Err(ExecError::WritesBlocked(ctx.sync_mode));
    }

    // Unbypassable safety gate: evaluates all destructive ops against preconditions & thresholds.
    // Non-destructive ops proceed normally even if deletes are paused awaiting user approval.
    let gate = SafetyGate {
        scrambled_rewrites: scrambled_rewrites(fs, &plan.ops),
        ..SafetyGate::default()
    };
    let decision = gate.evaluate_plan(db, account_id, ctx.now, opts.preconditions, &plan.ops)?;
    let mut uncommitted_deletes = decision.allowed_deletes.clone();
    let mut uncommitted_uploads = decision.approved_uploads.clone();
    // A plan carrying an approved upload guard runs without slice yields, as approved deletes
    // do: stopping midway would use up the approval and hold the rest again (#175).
    let unyielding;
    let opts = if uncommitted_uploads.is_empty() {
        opts
    } else {
        unyielding = ExecOptions {
            yield_after: None,
            yield_signal: None,
            ..*opts
        };
        &unyielding
    };

    let dl_workers = if crash_at.is_some() {
        1
    } else {
        opts.max_concurrent_downloads.max(1)
    };
    let ul_workers = if crash_at.is_some() {
        1
    } else {
        opts.max_concurrent_uploads.max(1)
    };

    let mut queue = plan.queue_preview.clone();
    queue.max_download_workers = dl_workers;
    queue.max_upload_workers = ul_workers;
    queue.active_workers.clear();
    controller.set_snapshot(queue.clone());

    let remote_nodes_for_pending = db.list_remote_nodes(account_id).unwrap_or_default();
    let synced_nodes_for_pending = db.list_synced_nodes(account_id).unwrap_or_default();
    let (mut pending_by_folder, allowed_op_folders) = compute_pending_by_folder(
        &decision.allowed_ops,
        &remote_nodes_for_pending,
        &synced_nodes_for_pending,
        &ctx.root_folder_id,
    );
    let (held_by_folder, _) = compute_pending_by_folder(
        &decision.held_delete_ops,
        &remote_nodes_for_pending,
        &synced_nodes_for_pending,
        &ctx.root_folder_id,
    );
    for (fid, count) in held_by_folder {
        *pending_by_folder.entry(fid).or_insert(0) += count;
    }
    controller.set_pending_folders(pending_by_folder, None);
    let _active_folder_guard = ActiveFolderResetGuard(controller);

    let mut summary = ExecutionSummary {
        safety_hold_id: decision.hold_id,
        safety_held_deletes: decision.held_delete_ops.len() as u64,
        ..ExecutionSummary::default()
    };
    let mut created_dirs_by_path: HashMap<RelPath, FileId> = HashMap::new();
    let packages = Mutex::new(PackageTracker::new(&decision.allowed_ops));
    let slice_started = Instant::now();
    let should_yield_slice = |completed: u64| -> bool {
        if completed == 0 {
            return false;
        }
        if opts.yield_signal.is_some_and(|s| s.load(Ordering::SeqCst)) {
            return true;
        }
        opts.yield_after
            .is_some_and(|limit| slice_started.elapsed() >= limit)
    };

    const ADOPT_BATCH_LIMIT: usize = 2_000;
    const DIR_CREATE_BATCH_LIMIT: usize = 64;
    let mut pending_adoptions: Vec<AdoptionBatchItem> = Vec::new();
    let mut pending_adoption_folders: Vec<Option<FileId>> = Vec::new();
    let mut pending_dir_creates: Vec<CreatedDirBatchItem> = Vec::new();
    let mut pending_dir_create_folders: Vec<Option<FileId>> = Vec::new();
    let mut pending_downloads: Vec<PendingDownload> = Vec::new();
    let mut pending_dl_ids: HashSet<FileId> = HashSet::new();
    let mut pending_dl_paths: HashSet<RelPath> = HashSet::new();
    // Downloads into a name another synced item still holds (#299): retried at the end.
    let mut held_downloads: Vec<PendingDownload> = Vec::new();
    let mut pending_uploads: Vec<PendingUpload> = Vec::new();
    let mut pending_ul_ids: HashSet<FileId> = HashSet::new();
    let mut pending_ul_paths: HashSet<RelPath> = HashSet::new();

    // Adoptions whose name a later op of the plan still has to free (#296): retried at the end.
    let held_adoptions: Mutex<Vec<(AdoptionBatchItem, Option<FileId>)>> = Mutex::default();
    let flush_adoptions = |pending: &mut Vec<AdoptionBatchItem>,
                           folders: &mut Vec<Option<FileId>>,
                           summary: &mut ExecutionSummary|
     -> Result<(), ExecError> {
        if pending.is_empty() {
            return Ok(());
        }
        let (committed, held) = db.commit_adoptions_batch(account_id, ctx.now, pending)?;
        summary.completed_ops += committed as u64;
        for (idx, (item, fid)) in pending.drain(..).zip(folders.drain(..)).enumerate() {
            if held.contains(&idx) {
                held_adoptions.lock().unwrap().push((item, fid));
            } else {
                controller.decrement_pending_folder(fid.as_ref());
            }
        }
        Ok(())
    };

    let flush_dir_creates = |pending: &mut Vec<CreatedDirBatchItem>,
                             folders: &mut Vec<Option<FileId>>,
                             queue: &mut QueueSnapshot,
                             summary: &mut ExecutionSummary|
     -> Result<(), ExecError> {
        if pending.is_empty() {
            return Ok(());
        }
        let mut parents: Vec<RelPath> = pending
            .iter()
            .map(|item| item.rel_path.parent().unwrap_or_else(RelPath::root))
            .collect();
        parents.sort_by(|a, b| {
            a.segments()
                .len()
                .cmp(&b.segments().len())
                .then_with(|| a.cmp(b))
        });
        parents.dedup();
        let durable: Vec<DurableItem> = parents.into_iter().map(DurableItem::Dir).collect();
        fs.make_durable(&durable)?;
        db.commit_created_dirs_batch(account_id, ctx.now, pending)?;
        let count = pending.len() as u64;
        queue.queued_downloads = queue.queued_downloads.saturating_sub(count);
        controller.set_snapshot(queue.clone());
        summary.completed_ops += count;
        pending.clear();
        for fid in folders.drain(..) {
            controller.decrement_pending_folder(fid.as_ref());
        }
        Ok(())
    };

    macro_rules! flush_downloads {
        () => {
            if !pending_downloads.is_empty() {
                pending_dl_ids.clear();
                pending_dl_paths.clear();
                match flush_downloads_concurrent(
                    &mut pending_downloads,
                    dl_workers,
                    slice_started,
                    &packages,
                    ctx,
                    account_id,
                    db,
                    fs,
                    remote,
                    controller,
                    opts,
                    &mut queue,
                    &mut summary,
                )
                .await?
                {
                    BatchControl::Continue => {}
                    BatchControl::StopPaused | BatchControl::YieldRefresh => return Ok(summary),
                }
            }
        };
    }

    macro_rules! flush_uploads {
        () => {
            if !pending_uploads.is_empty() {
                pending_ul_ids.clear();
                pending_ul_paths.clear();
                match flush_uploads_concurrent(
                    &mut pending_uploads,
                    ul_workers,
                    slice_started,
                    &packages,
                    ctx,
                    account_id,
                    db,
                    fs,
                    remote,
                    controller,
                    opts,
                    &mut queue,
                    &mut summary,
                )
                .await?
                {
                    BatchControl::Continue => {}
                    BatchControl::StopPaused | BatchControl::YieldRefresh => return Ok(summary),
                }
            }
        };
    }

    // Folders whose create was deferred this run; everything planned inside them waits too, or
    // it would land in whatever still occupies the folder's path (#244).
    let mut deferred_dirs: HashSet<FileId> = HashSet::new();
    for (op, op_folder_id) in decision.allowed_ops.iter().zip(allowed_op_folders.iter()) {
        // Whether a package was mid-way before this op; this op may itself open one.
        let package_open = {
            let mut t = packages.lock().unwrap_or_else(|e| e.into_inner());
            let open = t.is_open();
            t.reach(op);
            open
        };
        // An approved upload guard counts from the first op it covers (#175). Outside Read &
        // Write those ops are deferred, not run, so the approval waits.
        while ctx.sync_mode == ProfileSyncMode::ReadWrite
            && let Some(i) = uncommitted_uploads.iter().position(|a| a.covers(op))
        {
            uncommitted_uploads.swap_remove(i).commit(db)?;
        }
        let (parent, own_dir) = match op {
            PlannedOp::EnsureDetachedBridge {
                file_id,
                parent_file_id,
                ..
            }
            | PlannedOp::CreateLocalDir {
                file_id,
                parent_file_id,
                ..
            }
            | PlannedOp::RenameLocal {
                file_id,
                parent_file_id,
                ..
            } => (parent_file_id.as_ref(), Some(file_id)),
            PlannedOp::DownloadNew { parent_file_id, .. }
            | PlannedOp::DownloadReplace { parent_file_id, .. }
            | PlannedOp::WriteLocalStub { parent_file_id, .. }
            | PlannedOp::ResolveInitialConflict { parent_file_id, .. }
            | PlannedOp::ResolveEditConflict { parent_file_id, .. }
            | PlannedOp::UploadNew { parent_file_id, .. }
            | PlannedOp::UploadUpdate { parent_file_id, .. }
            | PlannedOp::CreateRemoteDir { parent_file_id, .. } => (parent_file_id.as_ref(), None),
            _ => (None, None),
        };
        if parent.is_some_and(|p| deferred_dirs.contains(p)) {
            deferred_dirs.extend(own_dir.cloned());
            summary.deferred_ops += 1;
            continue;
        }
        // Collect consecutive AdoptDir/AdoptFile, DownloadNew/DownloadReplace, and
        // UploadNew/UploadUpdate runs so each kind executes with its optimal batching/concurrency.
        match op {
            PlannedOp::AdoptDir {
                file_id,
                parent_file_id,
                local_file_id,
                rel_path,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
            } => {
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_downloads!();
                flush_uploads!();
                if controller.should_stop() {
                    flush_adoptions(
                        &mut pending_adoptions,
                        &mut pending_adoption_folders,
                        &mut summary,
                    )?;
                    summary.stopped_because_paused = true;
                    queue.active_transfers = 0;
                    controller.set_snapshot(queue);
                    return Ok(summary);
                }
                pending_adoptions.push(AdoptionBatchItem {
                    synced: SyncedNodeRow {
                        account_id: account_id.clone(),
                        file_id: file_id.clone(),
                        local_file_id: local_file_id.clone(),
                        agreed_parent_file_id: parent_file_id.clone(),
                        agreed_drive_name: drive_name.clone(),
                        agreed_local_name: local_name.clone(),
                        name_key: name_key.clone(),
                        is_stub: false,
                        was_disambiguated: *was_disambiguated,
                        content_sha256: None,
                        content_md5: None,
                        revision_id: None,
                        size: 0,
                        mtime_nanos: 0,
                    },
                    action: "adopt_dir",
                    rel_path: rel_path.clone(),
                    bytes: None,
                });
                pending_adoption_folders.push(op_folder_id.clone());
                if pending_adoptions.len() >= ADOPT_BATCH_LIMIT {
                    flush_adoptions(
                        &mut pending_adoptions,
                        &mut pending_adoption_folders,
                        &mut summary,
                    )?;
                }
                continue;
            }
            PlannedOp::AdoptFile {
                file_id,
                parent_file_id,
                local_file_id,
                rel_path,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
                sha256,
                md5,
                revision_id,
                size,
                mtime_nanos,
            } => {
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_downloads!();
                flush_uploads!();
                if controller.should_stop() {
                    flush_adoptions(
                        &mut pending_adoptions,
                        &mut pending_adoption_folders,
                        &mut summary,
                    )?;
                    summary.stopped_because_paused = true;
                    queue.active_transfers = 0;
                    controller.set_snapshot(queue);
                    return Ok(summary);
                }
                pending_adoptions.push(AdoptionBatchItem {
                    synced: SyncedNodeRow {
                        account_id: account_id.clone(),
                        file_id: file_id.clone(),
                        local_file_id: local_file_id.clone(),
                        agreed_parent_file_id: parent_file_id.clone(),
                        agreed_drive_name: drive_name.clone(),
                        agreed_local_name: local_name.clone(),
                        name_key: name_key.clone(),
                        is_stub: false,
                        was_disambiguated: *was_disambiguated,
                        content_sha256: sha256.clone(),
                        content_md5: md5.clone(),
                        revision_id: revision_id.clone(),
                        size: *size,
                        mtime_nanos: *mtime_nanos,
                    },
                    action: "adopt_file",
                    rel_path: rel_path.clone(),
                    bytes: Some(*size),
                });
                pending_adoption_folders.push(op_folder_id.clone());
                if pending_adoptions.len() >= ADOPT_BATCH_LIMIT {
                    flush_adoptions(
                        &mut pending_adoptions,
                        &mut pending_adoption_folders,
                        &mut summary,
                    )?;
                }
                continue;
            }
            PlannedOp::CreateLocalDir {
                file_id,
                parent_file_id,
                rel_path,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
                conflicted_copy_path,
            } => {
                flush_adoptions(
                    &mut pending_adoptions,
                    &mut pending_adoption_folders,
                    &mut summary,
                )?;
                flush_downloads!();
                flush_uploads!();
                if controller.should_stop() {
                    flush_dir_creates(
                        &mut pending_dir_creates,
                        &mut pending_dir_create_folders,
                        &mut queue,
                        &mut summary,
                    )?;
                    summary.stopped_because_paused = true;
                    queue.active_transfers = 0;
                    queue.active_workers.clear();
                    controller.set_snapshot(queue);
                    return Ok(summary);
                }
                if !package_open
                    && should_yield_slice(summary.completed_ops + pending_dir_creates.len() as u64)
                {
                    flush_dir_creates(
                        &mut pending_dir_creates,
                        &mut pending_dir_create_folders,
                        &mut queue,
                        &mut summary,
                    )?;
                    summary.yielded_for_refresh = true;
                    queue.active_transfers = 0;
                    queue.active_workers.clear();
                    controller.set_snapshot(queue);
                    return Ok(summary);
                }
                controller.set_active_folder(op_folder_id.clone());
                if conflicted_copy_path.is_some() {
                    flush_dir_creates(
                        &mut pending_dir_creates,
                        &mut pending_dir_create_folders,
                        &mut queue,
                        &mut summary,
                    )?;
                    move_aside_for_new_remote(
                        ctx,
                        account_id,
                        file_id,
                        rel_path,
                        true,
                        db,
                        fs,
                        &mut summary,
                    )?;
                }
                match fs.create_dir(rel_path) {
                    Ok(installed) => {
                        if let Some(echo) = opts.echo {
                            echo.record_local_write(rel_path, &installed.fingerprint);
                        }
                        pending_dir_creates.push(CreatedDirBatchItem {
                            synced: SyncedNodeRow {
                                account_id: account_id.clone(),
                                file_id: file_id.clone(),
                                local_file_id: installed.fingerprint.local_file_id,
                                agreed_parent_file_id: parent_file_id.clone(),
                                agreed_drive_name: drive_name.clone(),
                                agreed_local_name: local_name.clone(),
                                name_key: name_key.clone(),
                                is_stub: false,
                                was_disambiguated: *was_disambiguated,
                                content_sha256: None,
                                content_md5: None,
                                revision_id: None,
                                size: 0,
                                mtime_nanos: installed.fingerprint.mtime_nanos,
                            },
                            rel_path: rel_path.clone(),
                        });
                        pending_dir_create_folders.push(op_folder_id.clone());
                        if pending_dir_creates.len() >= DIR_CREATE_BATCH_LIMIT {
                            flush_dir_creates(
                                &mut pending_dir_creates,
                                &mut pending_dir_create_folders,
                                &mut queue,
                                &mut summary,
                            )?;
                        }
                    }
                    Err(FsError::AlreadyExists) => {
                        flush_dir_creates(
                            &mut pending_dir_creates,
                            &mut pending_dir_create_folders,
                            &mut queue,
                            &mut summary,
                        )?;
                        let existing = fs.stat(rel_path)?.ok_or(FsError::NotFound)?;
                        // A file that appeared after the scan is never taken for the folder; the
                        // next plan moves it to a conflicted copy (#151).
                        if !matches!(existing.kind, EntryKind::Directory | EntryKind::Package) {
                            deferred_dirs.insert(file_id.clone());
                            summary.deferred_ops += 1;
                            controller.decrement_pending_folder(op_folder_id.as_ref());
                            continue;
                        }
                        // A folder another synced item still owns is not ours: Drive renamed it
                        // and reused its name. Its rename, later in this plan, frees the path (#244).
                        if db
                            .get_synced_node_by_local_id(
                                account_id,
                                &existing.fingerprint.local_file_id,
                            )?
                            .is_some_and(|s| &s.file_id != file_id)
                        {
                            deferred_dirs.insert(file_id.clone());
                            summary.deferred_ops += 1;
                            controller.decrement_pending_folder(op_folder_id.as_ref());
                            continue;
                        }
                        if let Some(echo) = opts.echo {
                            echo.record_local_write(rel_path, &existing.fingerprint);
                        }
                        db.upsert_synced_node(&SyncedNodeRow {
                            account_id: account_id.clone(),
                            file_id: file_id.clone(),
                            local_file_id: existing.fingerprint.local_file_id,
                            agreed_parent_file_id: parent_file_id.clone(),
                            agreed_drive_name: drive_name.clone(),
                            agreed_local_name: local_name.clone(),
                            name_key: name_key.clone(),
                            is_stub: false,
                            was_disambiguated: *was_disambiguated,
                            content_sha256: None,
                            content_md5: None,
                            revision_id: None,
                            size: 0,
                            mtime_nanos: existing.fingerprint.mtime_nanos,
                        })?;
                        db.record_activity(
                            account_id,
                            ctx.now,
                            "create_dir",
                            Some(file_id),
                            Some(rel_path),
                            None,
                            "ok",
                            None,
                        )?;
                        queue.queued_downloads = queue.queued_downloads.saturating_sub(1);
                        controller.set_snapshot(queue.clone());
                        summary.completed_ops += 1;
                        controller.decrement_pending_folder(op_folder_id.as_ref());
                    }
                    Err(e) => {
                        let _ = flush_dir_creates(
                            &mut pending_dir_creates,
                            &mut pending_dir_create_folders,
                            &mut queue,
                            &mut summary,
                        );
                        return Err(e.into());
                    }
                }
                continue;
            }
            PlannedOp::DownloadNew {
                file_id,
                parent_file_id,
                rel_path,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
                revision_id,
                expected_sha256,
                expected_md5,
                size,
                modified_time,
            } => {
                flush_adoptions(
                    &mut pending_adoptions,
                    &mut pending_adoption_folders,
                    &mut summary,
                )?;
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_uploads!();
                let pd = PendingDownload {
                    pre: DownloadPreconditions {
                        file_id: file_id.clone(),
                        parent_file_id: parent_file_id.clone(),
                        rel_path: rel_path.clone(),
                        drive_name: drive_name.clone(),
                        local_name: local_name.clone(),
                        name_key: name_key.clone(),
                        was_disambiguated: *was_disambiguated,
                        revision_id: revision_id.clone(),
                        expected_sha256: expected_sha256.clone(),
                        expected_md5: expected_md5.clone(),
                        base_sha256: None,
                        base_md5: None,
                        size: *size,
                        modified_time: *modified_time,
                        is_replace: false,
                        displaced_path: None,
                        conflict_side: false,
                        installed: None,
                    },
                    folder_id: op_folder_id.clone(),
                };
                if name_held_by_other(db, account_id, file_id, parent_file_id.as_ref(), name_key)? {
                    held_downloads.push(pd);
                    continue;
                }
                if pending_dl_ids.contains(file_id) || pending_dl_paths.contains(rel_path) {
                    flush_downloads!();
                }
                pending_dl_ids.insert(file_id.clone());
                pending_dl_paths.insert(rel_path.clone());
                packages
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .queue(rel_path, 1);
                pending_downloads.push(pd);
                continue;
            }
            PlannedOp::DownloadReplace {
                file_id,
                parent_file_id,
                rel_path,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
                revision_id,
                expected_sha256,
                expected_md5,
                base_sha256,
                base_md5,
                size,
                modified_time,
            } => {
                flush_adoptions(
                    &mut pending_adoptions,
                    &mut pending_adoption_folders,
                    &mut summary,
                )?;
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_uploads!();
                let pd = PendingDownload {
                    pre: DownloadPreconditions {
                        file_id: file_id.clone(),
                        parent_file_id: parent_file_id.clone(),
                        rel_path: rel_path.clone(),
                        drive_name: drive_name.clone(),
                        local_name: local_name.clone(),
                        name_key: name_key.clone(),
                        was_disambiguated: *was_disambiguated,
                        revision_id: revision_id.clone(),
                        expected_sha256: expected_sha256.clone(),
                        expected_md5: expected_md5.clone(),
                        base_sha256: base_sha256.clone(),
                        base_md5: base_md5.clone(),
                        size: *size,
                        modified_time: *modified_time,
                        is_replace: true,
                        displaced_path: None,
                        conflict_side: false,
                        installed: None,
                    },
                    folder_id: op_folder_id.clone(),
                };
                if name_held_by_other(db, account_id, file_id, parent_file_id.as_ref(), name_key)? {
                    held_downloads.push(pd);
                    continue;
                }
                if pending_dl_ids.contains(file_id) || pending_dl_paths.contains(rel_path) {
                    flush_downloads!();
                }
                pending_dl_ids.insert(file_id.clone());
                pending_dl_paths.insert(rel_path.clone());
                packages
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .queue(rel_path, 1);
                pending_downloads.push(pd);
                continue;
            }
            PlannedOp::UploadNew {
                rel_path,
                local_file_id: _,
                parent_file_id,
                parent_rel_path,
                drive_name,
                local_name,
                name_key: nk,
                size,
                is_dir: _,
            } => {
                flush_adoptions(
                    &mut pending_adoptions,
                    &mut pending_adoption_folders,
                    &mut summary,
                )?;
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_downloads!();
                if ctx.sync_mode != ProfileSyncMode::ReadWrite {
                    summary.deferred_ops += 1;
                    controller.decrement_pending_folder(op_folder_id.as_ref());
                    continue;
                }
                let Some(parent_id) = resolve_parent_id(
                    parent_file_id.as_ref(),
                    parent_rel_path,
                    &created_dirs_by_path,
                    &ctx.root_folder_id,
                ) else {
                    summary.deferred_ops += 1;
                    controller.decrement_pending_folder(op_folder_id.as_ref());
                    continue;
                };
                if pending_ul_paths.contains(rel_path) {
                    flush_uploads!();
                }
                pending_ul_paths.insert(rel_path.clone());
                packages
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .queue(rel_path, 1);
                pending_uploads.push(PendingUpload::New {
                    parent_id,
                    rel_path: rel_path.clone(),
                    drive_name: drive_name.clone(),
                    local_name: local_name.clone(),
                    name_key: nk.clone(),
                    size: *size,
                    folder_id: op_folder_id.clone(),
                });
                continue;
            }
            PlannedOp::UploadUpdate {
                file_id,
                parent_file_id,
                rel_path,
                local_file_id: _,
                drive_name,
                local_name,
                name_key: nk,
                was_disambiguated,
                base_revision_id,
                size,
            } => {
                flush_adoptions(
                    &mut pending_adoptions,
                    &mut pending_adoption_folders,
                    &mut summary,
                )?;
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_downloads!();
                if ctx.sync_mode != ProfileSyncMode::ReadWrite {
                    summary.deferred_ops += 1;
                    controller.decrement_pending_folder(op_folder_id.as_ref());
                    continue;
                }
                if pending_ul_paths.contains(rel_path) || pending_ul_ids.contains(file_id) {
                    flush_uploads!();
                }
                pending_ul_ids.insert(file_id.clone());
                pending_ul_paths.insert(rel_path.clone());
                packages
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .queue(rel_path, 1);
                pending_uploads.push(PendingUpload::Update {
                    file_id: file_id.clone(),
                    parent_file_id: parent_file_id.clone(),
                    rel_path: rel_path.clone(),
                    drive_name: drive_name.clone(),
                    local_name: local_name.clone(),
                    name_key: nk.clone(),
                    was_disambiguated: *was_disambiguated,
                    base_revision_id: base_revision_id.clone(),
                    size: *size,
                    folder_id: op_folder_id.clone(),
                });
                continue;
            }
            // Skipping a symlink/detached collision or marking a merge touches nothing, so none split transfer batches.
            PlannedOp::SkipSymlink { .. }
            | PlannedOp::SkipDetachedCollision { .. }
            | PlannedOp::MergeIntoExcluded { .. } => {}
            _ => {
                flush_adoptions(
                    &mut pending_adoptions,
                    &mut pending_adoption_folders,
                    &mut summary,
                )?;
                flush_dir_creates(
                    &mut pending_dir_creates,
                    &mut pending_dir_create_folders,
                    &mut queue,
                    &mut summary,
                )?;
                flush_downloads!();
                flush_uploads!();
            }
        }

        if controller.should_stop() {
            flush_adoptions(
                &mut pending_adoptions,
                &mut pending_adoption_folders,
                &mut summary,
            )?;
            flush_dir_creates(
                &mut pending_dir_creates,
                &mut pending_dir_create_folders,
                &mut queue,
                &mut summary,
            )?;
            summary.stopped_because_paused = true;
            queue.active_transfers = 0;
            queue.active_workers.clear();
            controller.set_snapshot(queue);
            return Ok(summary);
        }
        // Deletions that passed the Safety Gate run to the end: yielding midway would use up the
        // user's approval and re-open a hold for the rest of the batch on the next plan.
        let is_delete = matches!(
            op,
            PlannedOp::HoldLocal { .. } | PlannedOp::TrashRemote { .. }
        );
        if !is_delete
            && !package_open
            && should_yield_slice(summary.completed_ops + pending_dir_creates.len() as u64)
        {
            flush_adoptions(
                &mut pending_adoptions,
                &mut pending_adoption_folders,
                &mut summary,
            )?;
            flush_dir_creates(
                &mut pending_dir_creates,
                &mut pending_dir_create_folders,
                &mut queue,
                &mut summary,
            )?;
            summary.yielded_for_refresh = true;
            queue.active_transfers = 0;
            queue.active_workers.clear();
            controller.set_snapshot(queue);
            return Ok(summary);
        }
        if is_delete {
            // The batch's approval and ledger entry count from its first delete (#160).
            let direction = if matches!(op, PlannedOp::HoldLocal { .. }) {
                DeleteDirection::RemoteToLocal
            } else {
                DeleteDirection::LocalToRemote
            };
            if let Some(i) = uncommitted_deletes
                .iter()
                .position(|d| d.direction == direction)
            {
                uncommitted_deletes
                    .swap_remove(i)
                    .commit(db, account_id, ctx.now)?;
            }
        }
        controller.set_active_folder(op_folder_id.clone());
        let mut pending_guard = PendingFolderDecrementGuard::new(controller, op_folder_id.as_ref());

        macro_rules! stop_paused {
            () => {{
                pending_guard.disarm();
                queue.active_transfers = 0;
                queue.active_workers.clear();
                controller.set_snapshot(queue);
                summary.stopped_because_paused = true;
                return Ok(summary);
            }};
        }
        macro_rules! fail_op {
            ($err:expr) => {{
                pending_guard.disarm();
                queue.active_transfers = 0;
                queue.active_workers.clear();
                controller.set_snapshot(queue);
                return Err($err);
            }};
        }

        match op {
            PlannedOp::AdoptDir { .. }
            | PlannedOp::AdoptFile { .. }
            | PlannedOp::CreateLocalDir { .. }
            | PlannedOp::DownloadNew { .. }
            | PlannedOp::DownloadReplace { .. }
            | PlannedOp::UploadNew { .. }
            | PlannedOp::UploadUpdate { .. } => unreachable!(),
            PlannedOp::EnsureDetachedBridge {
                file_id,
                parent_file_id: _,
                rel_path,
                bind_detached_rule,
            } => {
                let fp = match fs.create_dir(rel_path) {
                    Ok(i) => {
                        if let Some(echo) = opts.echo {
                            echo.record_local_write(rel_path, &i.fingerprint);
                        }
                        fs.make_durable(&[parent_dir_item(rel_path)])?;
                        i.fingerprint
                    }
                    Err(FsError::AlreadyExists) => {
                        let existing = fs.stat(rel_path)?.ok_or(FsError::NotFound)?;
                        if !matches!(existing.kind, EntryKind::Directory | EntryKind::Package)
                            || db
                                .get_synced_node_by_local_id(
                                    account_id,
                                    &existing.fingerprint.local_file_id,
                                )?
                                .is_some()
                        {
                            deferred_dirs.insert(file_id.clone());
                            summary.deferred_ops += 1;
                            continue;
                        }
                        existing.fingerprint
                    }
                    Err(e) => return Err(e.into()),
                };
                if *bind_detached_rule {
                    db.set_selection_rule(
                        account_id,
                        file_id,
                        SelectionMode::Detached,
                        Some(&fp.local_file_id),
                    )?;
                    let tag = format!("bridge:{}:0", file_id.0);
                    let _ = fs.set_tag(
                        rel_path,
                        &crate::types::ItemTag {
                            key: "detached".into(),
                            value: tag.into_bytes(),
                        },
                    );
                }
                summary.completed_ops += 1;
            }
            PlannedOp::WriteLocalStub {
                file_id,
                parent_file_id,
                rel_path,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
                stub_kind,
                resource_key,
                shortcut_target_id,
                replacing_existing,
                conflicted_copy_path,
            } => {
                let payload = StubPayload::build(
                    *stub_kind,
                    file_id,
                    resource_key.as_deref(),
                    &ctx.account_email,
                    shortcut_target_id.as_ref(),
                );
                let bytes = payload.to_json_bytes();
                // The file in the way is exactly this shortcut: our own write, left unrecorded
                // by a crash. Rewrite it in place instead of keeping it as a conflicted copy (#188).
                let own_leftover = conflicted_copy_path.is_some()
                    && fs
                        .read_head(rel_path, bytes.len() + 1)
                        .is_ok_and(|head| head == bytes);
                let replacing_existing = *replacing_existing || own_leftover;
                move_aside_for_new_remote(
                    ctx,
                    account_id,
                    file_id,
                    rel_path,
                    conflicted_copy_path.is_some() && !own_leftover,
                    db,
                    fs,
                    &mut summary,
                )?;
                let op_id = OpId(db.next_op_id()? as u64);
                let staged = fs.open_staging(op_id)?;
                fs.write_staged(&staged, 0, &bytes)?;
                fs.make_durable(&[DurableItem::Staged(staged.path.clone())])?;
                let mut stub_durable = vec![parent_dir_item(rel_path), DurableItem::StagingDir];
                let mut displaced_stub = None;
                let fp = if replacing_existing {
                    let cur = fs.stat(rel_path)?.ok_or(FsError::NotFound)?;
                    // Replace only this item's own shortcut: the file it owns, or an unowned one
                    // (rewritten by an editor, or our crash leftover) at its agreed place. When
                    // Drive renamed it and the local rename waits, another file holds the new
                    // name: wait for the rename instead of overwriting that file (#273).
                    let not_ours = match db
                        .get_synced_node_by_local_id(account_id, &cur.fingerprint.local_file_id)?
                    {
                        Some(owner) => &owner.file_id != file_id,
                        None => {
                            !own_leftover
                                && !db.get_synced_node(account_id, file_id)?.is_some_and(|s| {
                                    &s.agreed_parent_file_id == parent_file_id
                                        && &s.agreed_local_name == local_name
                                })
                        }
                    };
                    if not_ours {
                        let _ = fs.discard_staged(&staged);
                        summary.deferred_ops += 1;
                        continue;
                    }
                    match fs.replace(&staged, rel_path, &cur.fingerprint)? {
                        Replaced::Done { new, displaced } => {
                            if displaced.path != staged.path {
                                stub_durable.push(DurableItem::HoldingDir);
                            }
                            displaced_stub = Some((displaced, cur.fingerprint.size));
                            new
                        }
                        Replaced::Stale | Replaced::Busy | Replaced::Partial { .. } => {
                            // The shortcut is rewritten on the next cycle: don't leave the
                            // staged copy behind (#188).
                            let _ = fs.discard_staged(&staged);
                            summary.deferred_ops += 1;
                            continue;
                        }
                    }
                } else {
                    match fs.create(&staged, rel_path) {
                        Ok(i) => i.fingerprint,
                        // Still occupied, e.g. by an item renamed on Drive whose own rename
                        // waits: try again next cycle instead of failing every cycle (#244).
                        Err(FsError::AlreadyExists) => {
                            let _ = fs.discard_staged(&staged);
                            summary.deferred_ops += 1;
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                // Tag the stub with its canonical Drive file ID (xattr on macOS) so identity
                // comes from DB + item tag, never solely from user-editable JSON.
                let _ = fs.set_tag(
                    rel_path,
                    &crate::types::ItemTag {
                        key: "file_id".into(),
                        value: file_id.0.as_bytes().to_vec(),
                    },
                );
                fs.make_durable(&stub_durable)?;
                if let Some((displaced, old_size)) = displaced_stub {
                    db.record_held_item(&HeldItemRow {
                        id: 0,
                        account_id: account_id.clone(),
                        file_id: Some(file_id.clone()),
                        original_rel_path: rel_path.clone(),
                        held_path: displaced.path.display().to_string(),
                        reason: "replaced_version".into(),
                        reason_message: None,
                        size_bytes: old_size,
                        held_at: ctx.now,
                        expires_at: ctx.now
                            + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                        content_stamp: None,
                    })?;
                }
                if let Some(echo) = opts.echo {
                    echo.record_local_write(rel_path, &fp);
                }
                let restored = if replacing_existing {
                    None
                } else {
                    restore_note(ctx, account_id, file_id, db)?
                };
                db.upsert_synced_node(&SyncedNodeRow {
                    account_id: account_id.clone(),
                    file_id: file_id.clone(),
                    local_file_id: fp.local_file_id,
                    agreed_parent_file_id: parent_file_id.clone(),
                    agreed_drive_name: drive_name.clone(),
                    agreed_local_name: local_name.clone(),
                    name_key: name_key.clone(),
                    is_stub: true,
                    was_disambiguated: *was_disambiguated,
                    content_sha256: None,
                    content_md5: None,
                    revision_id: None,
                    size: fp.size,
                    mtime_nanos: fp.mtime_nanos,
                })?;
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    if restored.is_some() {
                        "restore_deleted"
                    } else {
                        "write_stub"
                    },
                    Some(file_id),
                    Some(rel_path),
                    Some(fp.size),
                    "ok",
                    restored.map(|d| d.text),
                    restored.map(FixedDetail::message).as_ref(),
                )?;
                queue.queued_downloads = queue.queued_downloads.saturating_sub(1);
                controller.set_snapshot(queue.clone());
                summary.completed_ops += 1;
            }
            PlannedOp::ResolveInitialConflict {
                file_id,
                parent_file_id,
                rel_path,
                conflicted_copy_path: _,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
                revision_id,
                expected_sha256,
                expected_md5,
                size,
                modified_time,
            } => {
                // Move existing local file to its conflicted-copy name first so zero local bytes are lost.
                if let Some(existing) = fs.stat(rel_path)? {
                    let copy = free_conflicted_copy_path(
                        fs,
                        rel_path,
                        &ctx.device_name,
                        ctx.now,
                        ctx.volume_rules.max_name_bytes,
                    )?;
                    fs.rename(rel_path, &copy, &existing.fingerprint)?;
                    fs.make_durable(&[parent_dir_item(rel_path)])?;
                    db.record_conflict(
                        account_id,
                        file_id,
                        Some(&existing.fingerprint.local_file_id),
                        "initial_merge_conflict",
                        None,
                        Some(revision_id),
                        ctx.now,
                    )?;
                    summary.conflicts_recorded += 1;
                }
                let pre = DownloadPreconditions {
                    file_id: file_id.clone(),
                    parent_file_id: parent_file_id.clone(),
                    rel_path: rel_path.clone(),
                    drive_name: drive_name.clone(),
                    local_name: local_name.clone(),
                    name_key: name_key.clone(),
                    was_disambiguated: *was_disambiguated,
                    revision_id: revision_id.clone(),
                    expected_sha256: expected_sha256.clone(),
                    expected_md5: expected_md5.clone(),
                    base_sha256: None,
                    base_md5: None,
                    size: *size,
                    modified_time: *modified_time,
                    is_replace: false,
                    displaced_path: None,
                    conflict_side: true,
                    installed: None,
                };
                queue.active_transfers = 1;
                set_active_worker(
                    &mut queue.active_workers,
                    ActiveWorkerInfo {
                        worker_id: 1,
                        direction: WorkerDirection::Download,
                        rel_path: rel_path.to_string(),
                        size_bytes: *size,
                    },
                );
                controller.set_snapshot(queue.clone());
                let completed = match run_journaled_download(
                    ctx, account_id, pre, db, fs, remote, opts,
                )
                .await
                {
                    Ok(c) => c,
                    Err(ExecError::Remote(RemoteError::Interrupted)) => stop_paused!(),
                    Err(e) => fail_op!(e),
                };
                queue.active_transfers = 0;
                clear_active_worker(&mut queue.active_workers, WorkerDirection::Download, 1);
                queue.queued_downloads = queue.queued_downloads.saturating_sub(1);
                queue.queued_download_bytes = queue.queued_download_bytes.saturating_sub(*size);
                controller.set_snapshot(queue.clone());
                summary.completed_ops += completed;
            }
            PlannedOp::RenameLocal {
                file_id,
                parent_file_id,
                from,
                to,
                drive_name,
                local_name,
                name_key,
                was_disambiguated,
            } => {
                if let Some(entry) = fs.stat(from)? {
                    match fs.rename(from, to, &entry.fingerprint) {
                        Ok(()) => {}
                        // Still occupied (its hold is waiting in the Safety Gate, or a new local
                        // item took the name): try again next cycle, don't abort this one (#151).
                        Err(FsError::AlreadyExists) => {
                            summary.deferred_ops += 1;
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    }
                    if let Some(echo) = opts.echo {
                        echo.record_local_write(to, &entry.fingerprint);
                    }
                    let from_parent = parent_dir_item(from);
                    let to_parent = parent_dir_item(to);
                    if from_parent == to_parent {
                        fs.make_durable(&[from_parent])?;
                    } else {
                        fs.make_durable(&[from_parent, to_parent])?;
                    }
                    let prev = db.get_synced_node(account_id, file_id)?;
                    let row = SyncedNodeRow {
                        account_id: account_id.clone(),
                        file_id: file_id.clone(),
                        local_file_id: entry.fingerprint.local_file_id,
                        agreed_parent_file_id: parent_file_id.clone(),
                        agreed_drive_name: drive_name.clone(),
                        agreed_local_name: local_name.clone(),
                        name_key: name_key.clone(),
                        is_stub: prev.as_ref().map(|p| p.is_stub).unwrap_or(false),
                        was_disambiguated: *was_disambiguated,
                        content_sha256: prev.as_ref().and_then(|p| p.content_sha256.clone()),
                        content_md5: prev.as_ref().and_then(|p| p.content_md5.clone()),
                        revision_id: prev.as_ref().and_then(|p| p.revision_id.clone()),
                        size: entry.fingerprint.size,
                        mtime_nanos: entry.fingerprint.mtime_nanos,
                    };
                    // The file has moved; only its record waits for a later op to free the name
                    // (#299). Retried, then deferred, with the held adoptions.
                    if name_held_by_other(
                        db,
                        account_id,
                        file_id,
                        parent_file_id.as_ref(),
                        name_key,
                    )? {
                        pending_guard.disarm();
                        held_adoptions.lock().unwrap().push((
                            AdoptionBatchItem {
                                synced: row,
                                action: "rename_local",
                                rel_path: to.clone(),
                                bytes: None,
                            },
                            op_folder_id.clone(),
                        ));
                        continue;
                    }
                    db.upsert_synced_node(&row)?;
                    db.record_activity_localized(
                        account_id,
                        ctx.now,
                        "rename_local",
                        Some(file_id),
                        Some(to),
                        None,
                        "ok",
                        Some(&format!("from {}", from)),
                        Some(&LocalizedMessage::new(JOURNAL_RENAMED_LOCAL).with_arg("from", from)),
                    )?;
                    summary.completed_ops += 1;
                }
            }
            PlannedOp::HoldLocal {
                file_id,
                rel_path,
                size,
                is_dir,
                reason,
            } => {
                if fs.stat(rel_path)?.is_some() {
                    // A folder's own entry size (~224 B) says nothing about its contents (#53).
                    let size = &if *is_dir {
                        local_tree_size(fs, rel_path)?
                    } else {
                        *size
                    };
                    let op_id_num = db.next_op_id()?;
                    let op_id = OpId(op_id_num as u64);
                    db.insert_journal_op(&OpJournalRow {
                        op_id: op_id_num,
                        account_id: account_id.clone(),
                        op_type: "hold_local".into(),
                        file_id: Some(file_id.clone()),
                        state: "executing".into(),
                        preconditions_json: serde_json::to_string(&HoldLocalPreconditions {
                            rel_path: rel_path.clone(),
                            size: *size,
                            reason: reason.clone(),
                            held_at: ctx.now,
                        })
                        .unwrap_or_default(),
                        reserved_file_id: None,
                        upload_session_uri: None,
                        staging_path: None,
                        updated_at: ctx.now,
                    })?;
                    let held = fs.hold(rel_path, op_id)?;
                    if crash_at == Some(CrashPoint::AfterHoldBeforeDbCommit) {
                        return Err(ExecError::InjectedCrash(
                            CrashPoint::AfterHoldBeforeDbCommit,
                        ));
                    }
                    fs.make_durable(&[parent_dir_item(rel_path), DurableItem::HoldingDir])?;
                    db.record_held_item(&HeldItemRow {
                        id: 0,
                        account_id: account_id.clone(),
                        file_id: Some(file_id.clone()),
                        original_rel_path: rel_path.clone(),
                        held_path: held.path.display().to_string(),
                        reason: reason.clone(),
                        reason_message: None,
                        size_bytes: *size,
                        held_at: ctx.now,
                        expires_at: ctx.now
                            + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                        // An app with the document open follows it into Holding (#276). If
                        // it can't be read now, the item is held but not watched for edits.
                        content_stamp: crate::holding::held_stamp(fs, &held).ok().flatten(),
                    })?;
                    db.delete_synced_node(account_id, file_id)?;
                    db.remove_journal_op(op_id_num)?;
                    db.append_audit_log(
                        account_id,
                        ctx.now,
                        "hold_local",
                        Some(file_id),
                        Some(rel_path),
                        reason,
                    )?;
                    db.record_activity_localized(
                        account_id,
                        ctx.now,
                        "hold_local",
                        Some(file_id),
                        Some(rel_path),
                        Some(*size),
                        "ok",
                        Some(reason),
                        Some(&LocalizedMessage::new(JOURNAL_HOLD_LOCAL).with_arg("reason", reason)),
                    )?;
                    summary.completed_ops += 1;
                } else {
                    db.delete_synced_node(account_id, file_id)?;
                }
            }
            PlannedOp::TrashRemote {
                file_id,
                rel_path,
                size,
                is_dir,
                is_stub,
            } => {
                if ctx.sync_mode != ProfileSyncMode::ReadWrite {
                    summary.deferred_ops += 1;
                    continue;
                }
                queue.active_transfers = 1;
                controller.set_snapshot(queue.clone());
                match run_journaled_trash_remote(
                    ctx, account_id, file_id, rel_path, *size, *is_dir, *is_stub, db, remote,
                )
                .await
                {
                    Ok(true) => {
                        queue.active_transfers = 0;
                        controller.set_snapshot(queue.clone());
                        summary.completed_ops += 1;
                    }
                    Ok(false) => {
                        queue.active_transfers = 0;
                        controller.set_snapshot(queue.clone());
                        summary.deferred_ops += 1;
                    }
                    Err(ExecError::Remote(RemoteError::Interrupted)) => stop_paused!(),
                    Err(e) => fail_op!(e),
                }
            }
            PlannedOp::CreateRemoteDir {
                rel_path,
                local_file_id,
                parent_file_id,
                parent_rel_path,
                drive_name,
                local_name,
                name_key: nk,
            } => {
                if ctx.sync_mode != ProfileSyncMode::ReadWrite {
                    summary.deferred_ops += 1;
                    continue;
                }
                let Some(parent_id) = resolve_parent_id(
                    parent_file_id.as_ref(),
                    parent_rel_path,
                    &created_dirs_by_path,
                    &ctx.root_folder_id,
                ) else {
                    summary.deferred_ops += 1;
                    continue;
                };
                queue.active_transfers = 1;
                controller.set_snapshot(queue.clone());
                let created = match run_journaled_create_dir(
                    ctx,
                    account_id,
                    parent_id,
                    rel_path,
                    local_file_id,
                    drive_name,
                    local_name,
                    nk,
                    db,
                    remote,
                    crash_at,
                )
                .await
                {
                    Ok(item) => item,
                    Err(ExecError::Remote(RemoteError::Interrupted)) => stop_paused!(),
                    Err(e) => fail_op!(e),
                };
                created_dirs_by_path.insert(rel_path.clone(), created.id);
                queue.active_transfers = 0;
                queue.queued_uploads = queue.queued_uploads.saturating_sub(1);
                controller.set_snapshot(queue.clone());
                summary.completed_ops += 1;
            }
            PlannedOp::MoveOrRenameRemote {
                file_id,
                rel_path,
                local_file_id,
                old_parent_file_id,
                new_parent_file_id,
                new_parent_rel_path,
                old_drive_name,
                new_drive_name,
                new_local_name,
                name_key: nk,
                is_stub,
                is_case_only: _,
            } => {
                if ctx.sync_mode != ProfileSyncMode::ReadWrite {
                    summary.deferred_ops += 1;
                    continue;
                }
                let Some(resolved_new_parent) = resolve_parent_id(
                    new_parent_file_id.as_ref(),
                    new_parent_rel_path,
                    &created_dirs_by_path,
                    &ctx.root_folder_id,
                ) else {
                    summary.deferred_ops += 1;
                    continue;
                };
                let remote_meta = match remote.metadata(file_id).await {
                    Ok(m) => m,
                    Err(RemoteError::Interrupted) => stop_paused!(),
                    Err(RemoteError::NotFound(_)) => {
                        summary.deferred_ops += 1;
                        continue;
                    }
                    Err(e) => fail_op!(e.into()),
                };
                if remote_meta.trashed {
                    summary.deferred_ops += 1;
                    continue;
                }
                // Moved or renamed on Drive since the plan was made: Drive wins move-vs-move, so
                // don't overwrite it. The next pull sees both moves and the local item follows
                // (#172). A missing parent on either side (e.g. the root's alias) isn't compared.
                let drive_parent_moved = matches!(
                    (&remote_meta.parent_id, old_parent_file_id),
                    (Some(now_parent), Some(agreed)) if now_parent != agreed
                );
                if remote_meta.name != *old_drive_name || drive_parent_moved {
                    summary.deferred_ops += 1;
                    continue;
                }
                let parent_changed = old_parent_file_id.as_ref() != Some(&resolved_new_parent);
                let name_changed = new_drive_name != old_drive_name;
                if !parent_changed && !name_changed {
                    continue;
                }
                let change = MetadataChange {
                    name: if name_changed {
                        Some(new_drive_name.clone())
                    } else {
                        None
                    },
                    add_parent: if parent_changed {
                        Some(resolved_new_parent.clone())
                    } else {
                        None
                    },
                    remove_parent: if parent_changed {
                        old_parent_file_id.clone()
                    } else {
                        None
                    },
                };
                // Journal the move first: a crash after Drive applied it but before the record
                // below would otherwise read as a rename on both sides, and Drive's name would
                // undo a later local rename (#503).
                let move_op_id = db.next_op_id()?;
                db.insert_journal_op(&OpJournalRow {
                    op_id: move_op_id,
                    account_id: account_id.clone(),
                    op_type: "move_remote".into(),
                    file_id: Some(file_id.clone()),
                    state: "planned".into(),
                    preconditions_json: serde_json::to_string(&MoveRemotePreconditions {
                        file_id: file_id.clone(),
                        new_parent_file_id: resolved_new_parent.clone(),
                        new_drive_name: new_drive_name.clone(),
                        new_local_name: new_local_name.clone(),
                        name_key: nk.clone(),
                    })
                    .unwrap_or_default(),
                    reserved_file_id: None,
                    upload_session_uri: None,
                    staging_path: None,
                    updated_at: ctx.now,
                })?;
                let updated = match remote.update_metadata(file_id, &change).await {
                    Ok(u) => u,
                    // Maybe applied: recovery checks Drive at the next launch.
                    Err(RemoteError::Interrupted) => stop_paused!(),
                    Err(e) => {
                        db.remove_journal_op(move_op_id)?;
                        fail_op!(e.into())
                    }
                };
                if opts.crash_at == Some(CrashPoint::AfterRemoteMoveBeforeDbCommit) {
                    return Err(ExecError::InjectedCrash(
                        CrashPoint::AfterRemoteMoveBeforeDbCommit,
                    ));
                }
                let target_feed = db.resolve_remote_feed_id(
                    account_id,
                    Some(&resolved_new_parent),
                    Some(file_id),
                )?;
                db.upsert_remote_node(account_id, &target_feed, &updated, None)?;
                let existing_synced = db.get_synced_node(account_id, file_id)?;
                let local_fp = fs.stat(rel_path)?.map(|e| e.fingerprint);
                db.upsert_synced_node(&SyncedNodeRow {
                    account_id: account_id.clone(),
                    file_id: file_id.clone(),
                    local_file_id: local_fp
                        .as_ref()
                        .map(|f| f.local_file_id.clone())
                        .unwrap_or_else(|| local_file_id.clone()),
                    agreed_parent_file_id: Some(resolved_new_parent),
                    agreed_drive_name: updated.name.clone(),
                    agreed_local_name: new_local_name.clone(),
                    name_key: nk.clone(),
                    is_stub: *is_stub,
                    was_disambiguated: false,
                    content_sha256: existing_synced
                        .as_ref()
                        .and_then(|s| s.content_sha256.clone())
                        .or(updated.sha256),
                    content_md5: existing_synced
                        .as_ref()
                        .and_then(|s| s.content_md5.clone())
                        .or(updated.md5),
                    revision_id: updated
                        .head_revision_id
                        .or_else(|| existing_synced.as_ref().and_then(|s| s.revision_id.clone())),
                    size: local_fp
                        .as_ref()
                        .map(|f| f.size)
                        .unwrap_or_else(|| existing_synced.as_ref().map(|s| s.size).unwrap_or(0)),
                    mtime_nanos: local_fp.as_ref().map(|f| f.mtime_nanos).unwrap_or_else(|| {
                        existing_synced.as_ref().map(|s| s.mtime_nanos).unwrap_or(0)
                    }),
                })?;
                db.remove_journal_op(move_op_id)?;
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "rename_remote",
                    Some(file_id),
                    Some(rel_path),
                    None,
                    "ok",
                    Some(&format!("{old_drive_name} -> {new_drive_name}")),
                    Some(
                        &LocalizedMessage::new(JOURNAL_RENAMED_REMOTE)
                            .with_arg("old", old_drive_name)
                            .with_arg("new", new_drive_name),
                    ),
                )?;
                queue.queued_metadata_ops = queue.queued_metadata_ops.saturating_sub(1);
                controller.set_snapshot(queue.clone());
                summary.completed_ops += 1;
            }
            PlannedOp::ResolveEditConflict {
                file_id,
                parent_file_id,
                rel_path,
                conflicted_copy_path: _,
                drive_name,
                local_name,
                name_key: nk,
                was_disambiguated,
                remote_revision_id,
                expected_sha256,
                expected_md5,
                remote_size,
                remote_modified_time,
                local_file_id: _,
                local_size,
            } => {
                // 1. Preserve edited local file under its conflicted-copy name.
                let conflict_path = &free_conflicted_copy_path(
                    fs,
                    rel_path,
                    &ctx.device_name,
                    ctx.now,
                    ctx.volume_rules.max_name_bytes,
                )?;
                let mut conflicted_local_id = None;
                // The moved file is no longer `file_id`'s: drop its row first, so a download
                // that fails below never leaves the row on the copy, which the next plan would
                // read as a rename of the Drive file to the conflicted-copy name (#245).
                db.delete_synced_node(account_id, file_id)?;
                if let Some(existing) = fs.stat(rel_path)? {
                    fs.rename(rel_path, conflict_path, &existing.fingerprint)?;
                    fs.make_durable(&[parent_dir_item(rel_path)])?;
                    conflicted_local_id = Some(existing.fingerprint.local_file_id);
                }

                // 2. Download remote version to original path (remote keeps original name).
                queue.active_transfers = 1;
                set_active_worker(
                    &mut queue.active_workers,
                    ActiveWorkerInfo {
                        worker_id: 1,
                        direction: WorkerDirection::Download,
                        rel_path: rel_path.to_string(),
                        size_bytes: *remote_size,
                    },
                );
                controller.set_snapshot(queue.clone());
                let pre = DownloadPreconditions {
                    file_id: file_id.clone(),
                    parent_file_id: parent_file_id.clone(),
                    rel_path: rel_path.clone(),
                    drive_name: drive_name.clone(),
                    local_name: local_name.clone(),
                    name_key: nk.clone(),
                    was_disambiguated: *was_disambiguated,
                    revision_id: remote_revision_id.clone(),
                    expected_sha256: expected_sha256.clone(),
                    expected_md5: expected_md5.clone(),
                    base_sha256: None,
                    base_md5: None,
                    size: *remote_size,
                    modified_time: *remote_modified_time,
                    is_replace: false,
                    displaced_path: None,
                    conflict_side: true,
                    installed: None,
                };
                // `Some(None)`: paused; `Some(Some(e))`: fail the cycle with `e`.
                let mut stop_after_record: Option<Option<ExecError>> = None;
                // A failed download still records the conflict below: the edit is already
                // moved aside, and the next cycle finishes the work as an ordinary download and
                // upload with nothing linking the copy to `file_id` (#278).
                let completed = match run_journaled_download(
                    ctx, account_id, pre, db, fs, remote, opts,
                )
                .await
                {
                    Ok(c) => {
                        queue.active_transfers = 0;
                        clear_active_worker(
                            &mut queue.active_workers,
                            WorkerDirection::Download,
                            1,
                        );
                        queue.queued_downloads = queue.queued_downloads.saturating_sub(1);
                        queue.queued_download_bytes =
                            queue.queued_download_bytes.saturating_sub(*remote_size);
                        c
                    }
                    Err(ExecError::Remote(RemoteError::Interrupted)) => {
                        stop_after_record = Some(None);
                        0
                    }
                    Err(e) => {
                        stop_after_record = Some(Some(e));
                        0
                    }
                };

                // 3. In ReadWrite mode, upload the local conflicted copy as a new Drive file.
                let mut conflict_remote_id = None;
                if stop_after_record.is_none()
                    && ctx.sync_mode == ProfileSyncMode::ReadWrite
                    && let Some(conflict_name) = conflict_path.segments().last().cloned()
                {
                    let parent_id = parent_file_id
                        .clone()
                        .unwrap_or_else(|| ctx.root_folder_id.clone());
                    let conflict_nk = name_key(&conflict_name, &ctx.volume_rules);
                    queue.active_transfers = 1;
                    set_active_worker(
                        &mut queue.active_workers,
                        ActiveWorkerInfo {
                            worker_id: 1,
                            direction: WorkerDirection::Upload,
                            rel_path: conflict_path.to_string(),
                            size_bytes: *local_size,
                        },
                    );
                    controller.set_snapshot(queue.clone());
                    match run_journaled_upload_new(
                        ctx,
                        account_id,
                        parent_id,
                        conflict_path,
                        &conflict_name,
                        &conflict_name,
                        &conflict_nk,
                        db,
                        fs,
                        remote,
                        opts,
                    )
                    .await
                    {
                        Ok(uploaded) => conflict_remote_id = uploaded.map(|u| u.id),
                        // A pause, a revoked sign-in or a full disk must reach the agent
                        // (#258). The conflict is still recorded below, so the user sees it;
                        // the copy stays on disk and a later cycle uploads it.
                        Err(ExecError::Remote(RemoteError::Interrupted)) => {
                            stop_after_record = Some(None);
                        }
                        Err(
                            e @ (ExecError::Remote(
                                RemoteError::AuthRevoked | RemoteError::DiskFull,
                            )
                            | ExecError::Fs(FsError::DiskFull)),
                        ) => stop_after_record = Some(Some(e)),
                        // Any other failure: a later cycle uploads the copy.
                        Err(_) => {}
                    }
                    queue.active_transfers = 0;
                    clear_active_worker(&mut queue.active_workers, WorkerDirection::Upload, 1);
                    queue.queued_uploads = queue.queued_uploads.saturating_sub(1);
                    queue.queued_upload_bytes =
                        queue.queued_upload_bytes.saturating_sub(*local_size);
                }

                db.record_conflict_full(
                    account_id,
                    file_id,
                    conflict_remote_id.as_ref(),
                    conflicted_local_id.as_ref(),
                    "edit_edit_conflict",
                    None,
                    None,
                    Some(remote_revision_id),
                    ctx.now,
                )?;
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "conflict_edit_edit",
                    Some(file_id),
                    Some(conflict_path),
                    Some(*local_size),
                    "conflict",
                    Some("both local and remote edited; local preserved as conflicted copy"),
                    Some(&JD_CONFLICT_EDIT_EDIT_LOCAL_PRESERVED.message()),
                )?;
                summary.completed_ops += completed;
                summary.conflicts_recorded += 1;
                match stop_after_record {
                    Some(None) => stop_paused!(),
                    Some(Some(e)) => fail_op!(e),
                    None => controller.set_snapshot(queue.clone()),
                }
            }
            PlannedOp::ResolveEditVsDelete {
                original_file_id,
                parent_file_id,
                parent_rel_path,
                rel_path,
                local_file_id,
                drive_name,
                local_name,
                name_key: nk,
                local_size,
            } => {
                // Edit vs Delete: edit wins! Never delete local copy.
                let mut uploaded_new_id = None;
                let mut already_open = false;
                if ctx.sync_mode == ProfileSyncMode::ReadWrite {
                    let parent_id = resolve_parent_id(
                        parent_file_id.as_ref(),
                        parent_rel_path,
                        &created_dirs_by_path,
                        &ctx.root_folder_id,
                    )
                    .unwrap_or_else(|| ctx.root_folder_id.clone());
                    // Release the old trashed file's `(parent, name_key)` slot before committing the replacement.
                    db.delete_synced_node(account_id, original_file_id)?;
                    queue.active_transfers = 1;
                    set_active_worker(
                        &mut queue.active_workers,
                        ActiveWorkerInfo {
                            worker_id: 1,
                            direction: WorkerDirection::Upload,
                            rel_path: rel_path.to_string(),
                            size_bytes: *local_size,
                        },
                    );
                    controller.set_snapshot(queue.clone());
                    let uploaded = match run_journaled_upload_new(
                        ctx, account_id, parent_id, rel_path, drive_name, local_name, nk, db, fs,
                        remote, opts,
                    )
                    .await
                    {
                        Ok(u) => u,
                        Err(ExecError::Remote(RemoteError::Interrupted)) => stop_paused!(),
                        Err(e) => fail_op!(e),
                    };
                    queue.active_transfers = 0;
                    clear_active_worker(&mut queue.active_workers, WorkerDirection::Upload, 1);
                    uploaded_new_id = uploaded.map(|u| u.id);
                    queue.queued_uploads = queue.queued_uploads.saturating_sub(1);
                    queue.queued_upload_bytes =
                        queue.queued_upload_bytes.saturating_sub(*local_size);
                    summary.completed_ops += 1;
                } else {
                    summary.deferred_ops += 1;
                    // Nothing was uploaded, so the next cycle plans this again: record it once.
                    already_open =
                        db.has_open_conflict(account_id, original_file_id, "edit_vs_delete")?;
                }
                if !already_open {
                    db.record_conflict_full(
                        account_id,
                        original_file_id,
                        uploaded_new_id.as_ref(),
                        Some(local_file_id),
                        "edit_vs_delete",
                        None,
                        None,
                        None,
                        ctx.now,
                    )?;
                    db.record_activity_localized(
                        account_id,
                        ctx.now,
                        "conflict_edit_vs_delete",
                        Some(original_file_id),
                        Some(rel_path),
                        Some(*local_size),
                        "conflict",
                        Some("local edit preserved after remote delete"),
                        Some(&JD_CONFLICT_EDIT_VS_DELETE_LOCAL_KEPT.message()),
                    )?;
                    summary.conflicts_recorded += 1;
                }
                controller.set_snapshot(queue.clone());
            }
            PlannedOp::SkipSymlink { rel_path } if controller.first_symlink_report(rel_path) => {
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "skip_symlink",
                    None,
                    Some(rel_path),
                    None,
                    "skipped",
                    Some("symlinks are never followed"),
                    Some(&JD_SKIP_SYMLINK.message()),
                )?;
            }
            PlannedOp::SkipSymlink { .. } => {}
            PlannedOp::SkipDetachedCollision {
                rel_path,
                folder_id,
            } if controller.first_detached_collision_report(rel_path) => {
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "skip_detached_collision",
                    Some(folder_id),
                    Some(rel_path),
                    None,
                    "skipped",
                    Some(JD_SKIP_DETACHED_COLLISION.text),
                    Some(&JD_SKIP_DETACHED_COLLISION.message()),
                )?;
            }
            PlannedOp::SkipDetachedCollision { .. } => {}
            PlannedOp::MergeIntoExcluded {
                rel_path,
                folder_id,
                same_name_files,
            } => {
                let mut detail =
                    "uploading into the excluded Drive folder; its other contents stay in the cloud"
                        .to_string();
                if *same_name_files > 0 {
                    detail.push_str(&format!(
                        "; {same_name_files} file(s) share a name with a file already there (both kept)"
                    ));
                }
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "selective_merge",
                    Some(folder_id),
                    Some(rel_path),
                    None,
                    "ok",
                    Some(&detail),
                    Some(
                        &LocalizedMessage::new(JOURNAL_SELECTIVE_MERGE)
                            .with_arg("same_name", same_name_files),
                    ),
                )?;
            }
            PlannedOp::DetachSyncedItem {
                file_id,
                rel_path,
                set_detached_rule,
            } => {
                // Commit the Detached rule before deleting `synced_node` so a crash in between
                // never lets the next cycle re-download the moved item at its old path (#221).
                if *set_detached_rule {
                    db.set_selection_rule(account_id, file_id, SelectionMode::Detached, None)?;
                }
                db.delete_synced_node(account_id, file_id)?;
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "detach_moved_item",
                    Some(file_id),
                    Some(rel_path),
                    None,
                    "ok",
                    Some("stopped syncing item moved into detached folder; Drive copy kept"),
                    Some(&JD_DETACH_MOVED_ITEM.message()),
                )?;
                summary.completed_ops += 1;
            }
            PlannedOp::PruneOrphanSynced { file_id } => {
                db.delete_synced_node(account_id, file_id)?;
                summary.completed_ops += 1;
            }
        }
        let _ = &mut pending_guard;
    }

    flush_adoptions(
        &mut pending_adoptions,
        &mut pending_adoption_folders,
        &mut summary,
    )?;
    flush_dir_creates(
        &mut pending_dir_creates,
        &mut pending_dir_create_folders,
        &mut queue,
        &mut summary,
    )?;
    // Every op that could free a held adoption's name has run: try those once more (#296). A
    // later op that already recorded the item at that place (a download) wrote newer content, so
    // the adoption is done and must not write the older agreed content over it. One still held
    // is deferred, with an activity record; the next cycle replans it.
    let mut retry = Vec::new();
    let mut retry_folders = Vec::new();
    for (item, fid) in std::mem::take(&mut *held_adoptions.lock().unwrap()) {
        let row = db.get_synced_node(account_id, &item.synced.file_id)?;
        if row.is_some_and(|r| {
            r.agreed_parent_file_id == item.synced.agreed_parent_file_id
                && r.name_key == item.synced.name_key
        }) {
            summary.completed_ops += 1;
            controller.decrement_pending_folder(fid.as_ref());
        } else {
            retry.push(item);
            retry_folders.push(fid);
        }
    }
    flush_adoptions(&mut retry, &mut retry_folders, &mut summary)?;
    for (item, fid) in std::mem::take(&mut *held_adoptions.lock().unwrap()) {
        log_name_deferral(
            ctx,
            account_id,
            db,
            item.action,
            &item.synced.file_id,
            &item.rel_path,
        )?;
        summary.deferred_ops += 1;
        controller.decrement_pending_folder(fid.as_ref());
    }
    // Downloads held for a taken name run now if every op before freed it (#299); the others wait
    // for the next cycle without writing a file the database can't record.
    for pd in std::mem::take(&mut held_downloads) {
        let pre = &pd.pre;
        if name_held_by_other(
            db,
            account_id,
            &pre.file_id,
            pre.parent_file_id.as_ref(),
            &pre.name_key,
        )? {
            let action = if pre.is_replace {
                "download_replace"
            } else {
                "download_new"
            };
            log_name_deferral(ctx, account_id, db, action, &pre.file_id, &pre.rel_path)?;
            summary.deferred_ops += 1;
            controller.decrement_pending_folder(pd.folder_id.as_ref());
        } else {
            packages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .queue(&pre.rel_path, 1);
            pending_downloads.push(pd);
        }
    }
    if !pending_downloads.is_empty() {
        let _ = flush_downloads_concurrent(
            &mut pending_downloads,
            dl_workers,
            slice_started,
            &packages,
            ctx,
            account_id,
            db,
            fs,
            remote,
            controller,
            opts,
            &mut queue,
            &mut summary,
        )
        .await?;
    }
    if !pending_uploads.is_empty()
        && !summary.stopped_because_paused
        && !summary.yielded_for_refresh
    {
        let _ = flush_uploads_concurrent(
            &mut pending_uploads,
            ul_workers,
            slice_started,
            &packages,
            ctx,
            account_id,
            db,
            fs,
            remote,
            controller,
            opts,
            &mut queue,
            &mut summary,
        )
        .await?;
    }
    Ok(summary)
}

/// Whether a synced item other than `file_id` holds `name_key` in `parent`, so recording
/// `file_id` there now would clash (#296, #299).
fn name_held_by_other(
    db: &StateDb,
    account_id: &AccountId,
    file_id: &FileId,
    parent: Option<&FileId>,
    name_key: &str,
) -> Result<bool, ExecError> {
    let Some(parent) = parent else {
        return Ok(false);
    };
    Ok(db
        .synced_name_holder(account_id, parent, name_key)?
        .is_some_and(|holder| holder != *file_id))
}

/// Logs that an op waits for a name another synced item holds. Logged once per file: a deferral
/// that repeats every cycle (Read Only never pushes the rename that frees the name) must not
/// flood the log, even when two ops of the same file (its move and its download) wait.
fn log_name_deferral(
    ctx: &PlanContext,
    account_id: &AccountId,
    db: &StateDb,
    action: &str,
    file_id: &FileId,
    rel_path: &RelPath,
) -> Result<(), ExecError> {
    const DETAIL: &str = JD_NAME_HELD.text;
    let latest = db.latest_activity_for_file(account_id, file_id)?;
    if latest.is_none_or(|(_, outcome, detail)| {
        outcome != "deferred" || detail.as_deref() != Some(DETAIL)
    }) {
        db.record_activity_localized(
            account_id,
            ctx.now,
            action,
            Some(file_id),
            Some(rel_path),
            None,
            "deferred",
            Some(DETAIL),
            Some(&JD_NAME_HELD.message()),
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchControl {
    Continue,
    StopPaused,
    YieldRefresh,
}

/// Keeps a slice from ending inside a macOS package (#193): once one of a package's ops has
/// started, no yield until every op of that package has been reached and every one queued for a
/// transfer batch has been dispatched.
/// shortcut: other ops planned between a package's phases (say, downloads between its trash and
/// its upload) run in the same slice too; pause and UI preemption still stop at once. Group a
/// package's ops in the planner if long unyielding slices show up.
#[derive(Default)]
struct PackageTracker {
    /// Package root -> (ops not yet reached, ops queued but not dispatched, started).
    packages: HashMap<String, (usize, usize, bool)>,
}

impl PackageTracker {
    fn new(ops: &[PlannedOp]) -> Self {
        let mut packages: HashMap<String, (usize, usize, bool)> = HashMap::new();
        for root in ops.iter().filter_map(crate::planner::op_package_root) {
            packages.entry(root).or_default().0 += 1;
        }
        Self { packages }
    }
    fn reach(&mut self, op: &PlannedOp) {
        if let Some(e) = crate::planner::op_package_root(op).and_then(|r| self.packages.get_mut(&r))
        {
            e.0 = e.0.saturating_sub(1);
            e.2 = true;
        }
    }
    fn queue(&mut self, rel: &RelPath, delta: isize) {
        if let Some(e) = crate::planner::package_root(rel).and_then(|r| self.packages.get_mut(&r)) {
            e.1 = e.1.saturating_add_signed(delta);
        }
    }
    fn is_open(&self) -> bool {
        self.packages
            .values()
            .any(|&(unreached, queued, started)| started && (unreached > 0 || queued > 0))
    }
}

struct PendingDownload {
    pre: DownloadPreconditions,
    folder_id: Option<FileId>,
}

enum PendingUpload {
    New {
        parent_id: FileId,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        size: u64,
        folder_id: Option<FileId>,
    },
    Update {
        file_id: FileId,
        parent_file_id: Option<FileId>,
        rel_path: RelPath,
        drive_name: String,
        local_name: String,
        name_key: String,
        was_disambiguated: bool,
        base_revision_id: Option<RevisionId>,
        size: u64,
        folder_id: Option<FileId>,
    },
}

impl PendingUpload {
    fn parent_key(&self) -> Option<FileId> {
        match self {
            Self::New { parent_id, .. } => Some(parent_id.clone()),
            Self::Update { parent_file_id, .. } => parent_file_id.clone(),
        }
    }

    fn folder_id(&self) -> Option<&FileId> {
        match self {
            Self::New { folder_id, .. } | Self::Update { folder_id, .. } => folder_id.as_ref(),
        }
    }

    fn rel_path(&self) -> &RelPath {
        match self {
            Self::New { rel_path, .. } | Self::Update { rel_path, .. } => rel_path,
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::New { size, .. } | Self::Update { size, .. } => *size,
        }
    }
}

fn worker_direction_rank(dir: WorkerDirection) -> u8 {
    match dir {
        WorkerDirection::Download => 0,
        WorkerDirection::Upload => 1,
    }
}

fn set_active_worker(workers: &mut Vec<ActiveWorkerInfo>, info: ActiveWorkerInfo) {
    workers.retain(|w| !(w.direction == info.direction && w.worker_id == info.worker_id));
    workers.push(info);
    workers.sort_by_key(|w| (worker_direction_rank(w.direction), w.worker_id));
}

fn clear_active_worker(
    workers: &mut Vec<ActiveWorkerInfo>,
    dir: WorkerDirection,
    worker_id: usize,
) {
    workers.retain(|w| !(w.direction == dir && w.worker_id == worker_id));
}

/// Round-robins upload tasks across distinct parent folders (while preserving exact per-folder
/// order) so concurrent upload workers avoid contending on Drive's per-folder write lock.
fn interleave_uploads_by_parent(tasks: Vec<PendingUpload>) -> Vec<PendingUpload> {
    if tasks.len() <= 1 {
        return tasks;
    }
    let mut bucket_idx: HashMap<Option<FileId>, usize> = HashMap::new();
    let mut buckets: Vec<VecDeque<PendingUpload>> = Vec::new();
    for task in tasks {
        let key = task.parent_key();
        let idx = *bucket_idx.entry(key).or_insert_with(|| {
            let i = buckets.len();
            buckets.push(VecDeque::new());
            i
        });
        buckets[idx].push_back(task);
    }
    let total: usize = buckets.iter().map(VecDeque::len).sum();
    let mut out = Vec::with_capacity(total);
    loop {
        let mut pushed = false;
        for q in &mut buckets {
            if let Some(t) = q.pop_front() {
                out.push(t);
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
    }
    out
}

/// Drives `items` concurrently with at most `max_concurrency` futures in flight at once using
/// only `std::future::poll_fn` (zero runtime dependency). Assigns stable 1-based worker slot IDs
/// (`1..=limit`) to each active task, stops launching new items as soon as
/// `should_stop_launching()` returns `true`, drains all in-flight futures cleanly, and returns
/// the number of unlaunched items remaining.
async fn run_bounded_concurrent<T, Fut, Make, Done>(
    items: Vec<T>,
    max_concurrency: usize,
    mut should_stop_launching: impl FnMut() -> bool,
    mut make_fut: Make,
    mut on_done: Done,
) -> usize
where
    Make: FnMut(usize, T) -> Fut,
    Fut: Future,
    Done: FnMut(usize, Fut::Output),
{
    let limit = max_concurrency.max(1);
    let mut iter = items.into_iter();
    let mut free_slots: VecDeque<usize> = (1..=limit).collect();
    let mut in_flight: Vec<(usize, Pin<Box<Fut>>)> = Vec::with_capacity(limit);

    std::future::poll_fn(|cx| {
        loop {
            while in_flight.len() < limit && !should_stop_launching() {
                let Some(item) = iter.next() else {
                    break;
                };
                let slot_id = free_slots.pop_front().unwrap_or(in_flight.len() + 1);
                in_flight.push((slot_id, Box::pin(make_fut(slot_id, item))));
            }

            if in_flight.is_empty() {
                return Poll::Ready(());
            }

            let mut any_ready = false;
            let mut idx = 0;
            while idx < in_flight.len() {
                match in_flight[idx].1.as_mut().poll(cx) {
                    Poll::Ready(out) => {
                        let (slot_id, _) = in_flight.swap_remove(idx);
                        free_slots.push_back(slot_id);
                        on_done(slot_id, out);
                        any_ready = true;
                    }
                    Poll::Pending => {
                        idx += 1;
                    }
                }
            }

            if !any_ready {
                return Poll::Pending;
            }
        }
    })
    .await;

    iter.len()
}

const DOWNLOAD_COMMIT_BATCH_LIMIT: usize = 64;

#[allow(clippy::too_many_arguments)]
async fn flush_downloads_concurrent<R: RemoteProvider>(
    pending: &mut Vec<PendingDownload>,
    max_concurrency: usize,
    slice_started: Instant,
    packages: &Mutex<PackageTracker>,
    ctx: &PlanContext,
    account_id: &AccountId,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    controller: &SyncController,
    opts: &ExecOptions<'_>,
    queue: &mut QueueSnapshot,
    summary: &mut ExecutionSummary,
) -> Result<BatchControl, ExecError> {
    if pending.is_empty() {
        return Ok(BatchControl::Continue);
    }
    let items = std::mem::take(pending);
    let state = Mutex::new((
        queue,
        summary,
        false,
        false,
        None::<ExecError>,
        Vec::<InstalledDownload>::new(),
    ));

    let remaining = run_bounded_concurrent(
        items,
        max_concurrency,
        || {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.4.is_some() || st.2 {
                return true;
            }
            if controller.should_stop() {
                st.2 = true;
                return true;
            }
            let completed = st.1.completed_ops + st.5.len() as u64;
            if completed > 0
                && !packages.lock().unwrap_or_else(|e| e.into_inner()).is_open()
                && (opts.yield_signal.is_some_and(|s| s.load(Ordering::SeqCst))
                    || opts
                        .yield_after
                        .is_some_and(|limit| slice_started.elapsed() >= limit))
            {
                st.3 = true;
                return true;
            }
            false
        },
        |slot_id, task| {
            packages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .queue(&task.pre.rel_path, -1);
            {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.0.active_transfers += 1;
                set_active_worker(
                    &mut st.0.active_workers,
                    ActiveWorkerInfo {
                        worker_id: slot_id,
                        direction: WorkerDirection::Download,
                        rel_path: task.pre.rel_path.to_string(),
                        size_bytes: task.pre.size,
                    },
                );
                controller.set_snapshot(st.0.clone());
            }
            controller.begin_folder_op(task.folder_id.as_ref());
            let size = task.pre.size;
            let folder_id = task.folder_id;
            async move {
                let res =
                    stage_and_install_download(ctx, account_id, task.pre, db, fs, remote, opts)
                        .await;
                (res, size, folder_id)
            }
        },
        |slot_id, (res, size, folder_id)| {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.0.active_transfers = st.0.active_transfers.saturating_sub(1);
            clear_active_worker(&mut st.0.active_workers, WorkerDirection::Download, slot_id);
            match res {
                Ok(DownloadStageOutcome::Installed(installed)) => {
                    st.0.queued_downloads = st.0.queued_downloads.saturating_sub(1);
                    st.0.queued_download_bytes = st.0.queued_download_bytes.saturating_sub(size);
                    st.5.push(*installed);
                    controller.finish_folder_op(folder_id.as_ref(), true);
                    if st.5.len() >= DOWNLOAD_COMMIT_BATCH_LIMIT {
                        let batch = std::mem::take(&mut st.5);
                        if let Err(e) =
                            commit_installed_downloads(ctx, account_id, db, fs, batch, st.1)
                            && st.4.is_none()
                        {
                            st.4 = Some(e);
                        }
                    }
                }
                Ok(DownloadStageOutcome::Deferred) => {
                    st.0.queued_downloads = st.0.queued_downloads.saturating_sub(1);
                    st.0.queued_download_bytes = st.0.queued_download_bytes.saturating_sub(size);
                    st.1.deferred_ops += 1;
                    controller.finish_folder_op(folder_id.as_ref(), true);
                }
                Err(ExecError::Remote(RemoteError::Interrupted)) => {
                    st.2 = true;
                    controller.finish_folder_op(folder_id.as_ref(), false);
                }
                Err(e) => {
                    if st.4.is_none() {
                        st.4 = Some(e);
                    }
                    controller.finish_folder_op(folder_id.as_ref(), false);
                }
            }
            controller.set_snapshot(st.0.clone());
        },
    )
    .await;

    let (queue, summary, paused, yielded, mut fatal_err, pending_commits) =
        state.into_inner().unwrap_or_else(|e| e.into_inner());
    queue.active_transfers = 0;
    queue.active_workers.clear();
    controller.set_snapshot(queue.clone());

    // Flush already-installed downloads together so each affected folder is synced once per batch
    // before SQLite records the commits. Skip on an injected crash to model abrupt process death.
    if !pending_commits.is_empty()
        && !matches!(fatal_err, Some(ExecError::InjectedCrash(_)))
        && let Err(e) =
            commit_installed_downloads(ctx, account_id, db, fs, pending_commits, summary)
        && fatal_err.is_none()
    {
        fatal_err = Some(e);
    }

    if let Some(err) = fatal_err {
        return Err(err);
    }
    if paused {
        summary.stopped_because_paused = true;
        return Ok(BatchControl::StopPaused);
    }
    if yielded && remaining > 0 {
        summary.yielded_for_refresh = true;
        return Ok(BatchControl::YieldRefresh);
    }
    Ok(BatchControl::Continue)
}

#[allow(clippy::too_many_arguments)]
async fn flush_uploads_concurrent<R: RemoteProvider>(
    pending: &mut Vec<PendingUpload>,
    max_concurrency: usize,
    slice_started: Instant,
    packages: &Mutex<PackageTracker>,
    ctx: &PlanContext,
    account_id: &AccountId,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    controller: &SyncController,
    opts: &ExecOptions<'_>,
    queue: &mut QueueSnapshot,
    summary: &mut ExecutionSummary,
) -> Result<BatchControl, ExecError> {
    if pending.is_empty() {
        return Ok(BatchControl::Continue);
    }
    let items = interleave_uploads_by_parent(std::mem::take(pending));
    let state = Mutex::new((queue, summary, false, false, None::<ExecError>));

    enum UploadResult {
        New(Result<Option<(FileId, Option<RevisionId>)>, ExecError>),
        Update(Result<ExecutionSummary, ExecError>),
    }

    let remaining = run_bounded_concurrent(
        items,
        max_concurrency,
        || {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.4.is_some() || st.2 {
                return true;
            }
            if controller.should_stop() {
                st.2 = true;
                return true;
            }
            let completed = st.1.completed_ops;
            if completed > 0
                && !packages.lock().unwrap_or_else(|e| e.into_inner()).is_open()
                && (opts.yield_signal.is_some_and(|s| s.load(Ordering::SeqCst))
                    || opts
                        .yield_after
                        .is_some_and(|limit| slice_started.elapsed() >= limit))
            {
                st.3 = true;
                return true;
            }
            false
        },
        |slot_id, task| {
            packages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .queue(task.rel_path(), -1);
            {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.0.active_transfers += 1;
                set_active_worker(
                    &mut st.0.active_workers,
                    ActiveWorkerInfo {
                        worker_id: slot_id,
                        direction: WorkerDirection::Upload,
                        rel_path: task.rel_path().to_string(),
                        size_bytes: task.size(),
                    },
                );
                controller.set_snapshot(st.0.clone());
            }
            controller.begin_folder_op(task.folder_id());
            async move {
                match task {
                    PendingUpload::New {
                        parent_id,
                        rel_path,
                        drive_name,
                        local_name,
                        name_key: nk,
                        size,
                        folder_id,
                    } => {
                        let res = run_journaled_upload_new(
                            ctx,
                            account_id,
                            parent_id,
                            &rel_path,
                            &drive_name,
                            &local_name,
                            &nk,
                            db,
                            fs,
                            remote,
                            opts,
                        )
                        .await
                        .map(|opt| opt.map(|u| (u.id, u.head_revision_id)));
                        (UploadResult::New(res), size, folder_id)
                    }
                    PendingUpload::Update {
                        file_id,
                        parent_file_id,
                        rel_path,
                        drive_name,
                        local_name,
                        name_key: nk,
                        was_disambiguated,
                        base_revision_id,
                        size,
                        folder_id,
                    } => {
                        let res = run_journaled_upload_update(
                            ctx,
                            account_id,
                            &file_id,
                            parent_file_id.as_ref(),
                            &rel_path,
                            &drive_name,
                            &local_name,
                            &nk,
                            was_disambiguated,
                            base_revision_id.as_ref(),
                            db,
                            fs,
                            remote,
                            opts,
                        )
                        .await;
                        (UploadResult::Update(res), size, folder_id)
                    }
                }
            }
        },
        |slot_id, (res, size, folder_id)| {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.0.active_transfers = st.0.active_transfers.saturating_sub(1);
            clear_active_worker(&mut st.0.active_workers, WorkerDirection::Upload, slot_id);
            match res {
                UploadResult::New(Ok(Some((file_id, head_rev)))) => {
                    if let (Some(echo), Some(rev)) = (opts.echo, &head_rev) {
                        echo.record_remote_upload(&file_id, rev);
                    }
                    st.0.queued_uploads = st.0.queued_uploads.saturating_sub(1);
                    st.0.queued_upload_bytes = st.0.queued_upload_bytes.saturating_sub(size);
                    st.1.completed_ops += 1;
                    controller.finish_folder_op(folder_id.as_ref(), true);
                }
                UploadResult::New(Ok(None)) => {
                    // Local duplicate of a Google Workspace stub JSON: left local and flagged.
                    st.0.queued_uploads = st.0.queued_uploads.saturating_sub(1);
                    st.0.queued_upload_bytes = st.0.queued_upload_bytes.saturating_sub(size);
                    st.1.deferred_ops += 1;
                    controller.finish_folder_op(folder_id.as_ref(), true);
                }
                UploadResult::Update(Ok(outcome)) => {
                    st.0.queued_uploads = st.0.queued_uploads.saturating_sub(1);
                    st.0.queued_upload_bytes = st.0.queued_upload_bytes.saturating_sub(size);
                    st.1.completed_ops += outcome.completed_ops;
                    st.1.deferred_ops += outcome.deferred_ops;
                    st.1.conflicts_recorded += outcome.conflicts_recorded;
                    controller.finish_folder_op(folder_id.as_ref(), true);
                }
                UploadResult::New(Err(ExecError::Remote(RemoteError::Interrupted)))
                | UploadResult::Update(Err(ExecError::Remote(RemoteError::Interrupted))) => {
                    st.2 = true;
                    controller.finish_folder_op(folder_id.as_ref(), false);
                }
                UploadResult::New(Err(ExecError::Fs(FsError::NotFound)))
                | UploadResult::Update(Err(ExecError::Fs(FsError::NotFound))) => {
                    st.1.deferred_ops += 1;
                    controller.finish_folder_op(folder_id.as_ref(), true);
                }
                UploadResult::New(Err(e)) | UploadResult::Update(Err(e)) => {
                    if st.4.is_none() {
                        st.4 = Some(e);
                    }
                    controller.finish_folder_op(folder_id.as_ref(), false);
                }
            }
            controller.set_snapshot(st.0.clone());
        },
    )
    .await;

    let (queue, summary, paused, yielded, fatal_err) =
        state.into_inner().unwrap_or_else(|e| e.into_inner());
    queue.active_transfers = 0;
    queue.active_workers.clear();
    controller.set_snapshot(queue.clone());

    if let Some(err) = fatal_err {
        return Err(err);
    }
    if paused {
        summary.stopped_because_paused = true;
        return Ok(BatchControl::StopPaused);
    }
    if yielded && remaining > 0 {
        summary.yielded_for_refresh = true;
        return Ok(BatchControl::YieldRefresh);
    }
    Ok(BatchControl::Continue)
}

/// Moves an unsynced local item out of the way of a new Drive folder or Google file of the same
/// name, as `ResolveInitialConflict` does for two files: nothing local is lost, Drive keeps the
/// name, and the moved copy uploads as a new item next cycle (#151).
#[allow(clippy::too_many_arguments)]
fn move_aside_for_new_remote(
    ctx: &PlanContext,
    account_id: &AccountId,
    file_id: &FileId,
    rel_path: &RelPath,
    planned: bool,
    db: &StateDb,
    fs: &dyn LocalFs,
    summary: &mut ExecutionSummary,
) -> Result<(), ExecError> {
    if !planned {
        return Ok(());
    }
    if let Some(existing) = fs.stat(rel_path)? {
        let copy = free_conflicted_copy_path(
            fs,
            rel_path,
            &ctx.device_name,
            ctx.now,
            ctx.volume_rules.max_name_bytes,
        )?;
        fs.rename(rel_path, &copy, &existing.fingerprint)?;
        fs.make_durable(&[parent_dir_item(rel_path)])?;
        db.record_conflict(
            account_id,
            file_id,
            Some(&existing.fingerprint.local_file_id),
            "initial_merge_conflict",
            None,
            None,
            ctx.now,
        )?;
        summary.conflicts_recorded += 1;
    }
    Ok(())
}

/// The first conflicted-copy name for `original` that is free on disk right now. Checked here,
/// not in the planner, so copies made earlier the same day (or earlier in this cycle) and files
/// that appeared after the scan never make the rename fail (#168).
fn free_conflicted_copy_path(
    fs: &dyn LocalFs,
    original: &RelPath,
    device_name: &str,
    now: Timestamp,
    max_name_bytes: usize,
) -> Result<RelPath, ExecError> {
    // shortcut: gives up after 999 copies of one file in one day, which no real use reaches.
    for n in 1..1000 {
        let candidate =
            numbered_conflicted_copy_path(original, device_name, now, max_name_bytes, n);
        if fs.stat(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    Err(FsError::AlreadyExists.into())
}

fn resolve_parent_id(
    explicit: Option<&FileId>,
    parent_rel_path: &RelPath,
    created_dirs_by_path: &HashMap<RelPath, FileId>,
    root_folder_id: &FileId,
) -> Option<FileId> {
    if let Some(id) = explicit {
        return Some(id.clone());
    }
    if parent_rel_path.is_root() {
        return Some(root_folder_id.clone());
    }
    created_dirs_by_path.get(parent_rel_path).cloned()
}

/// Ensures a newly created Drive folder or file uploaded under an excluded parent
/// (such as an `Exclude`d My Drive root or bridge folder) receives an explicit
/// `SelectionMode::Include` rule so subsequent sync cycles keep it synced rather than
/// moving it into the 30-day holding area.
fn ensure_included_if_parent_excluded(
    db: &StateDb,
    account_id: &AccountId,
    root_folder_id: &FileId,
    parent_id: &FileId,
    new_item_id: &FileId,
) -> Result<(), DbError> {
    let rules = db.list_selection_rules(account_id)?;
    if rules.is_empty() || rules.contains_key(new_item_id) {
        return Ok(());
    }
    // A file uploaded to the top of the sync folder follows the root-files rule, not the root's.
    if parent_id == root_folder_id
        && db
            .get_remote_node(account_id, new_item_id)?
            .is_some_and(|r| !crate::stubs::is_drive_folder(&r.mime_type))
    {
        if crate::selective::root_file_mode(&rules, root_folder_id) == SelectionMode::Exclude {
            db.set_selection_rule(account_id, new_item_id, SelectionMode::Include, None)?;
        }
        return Ok(());
    }

    let mut cur = parent_id.clone();
    let mut effective_parent_mode: Option<SelectionMode> = None;
    let mut visited: HashSet<FileId> = HashSet::new();
    for _ in 0..=256 {
        if let Some(&mode) = rules.get(&cur) {
            effective_parent_mode = Some(mode);
            break;
        }
        if cur == *root_folder_id || !visited.insert(cur.clone()) {
            break;
        }
        match db.get_remote_parent_id(account_id, &cur)? {
            Some(Some(next_parent)) => cur = next_parent,
            _ => break,
        }
    }
    let mode = effective_parent_mode.unwrap_or_else(|| {
        rules
            .get(root_folder_id)
            .copied()
            .unwrap_or(SelectionMode::Include)
    });
    if mode == SelectionMode::Exclude {
        db.set_selection_rule(account_id, new_item_id, SelectionMode::Include, None)?;
    }
    Ok(())
}

fn meta_matches_hashes(item: &RemoteItem, expected_sha256: &str, expected_md5: &str) -> bool {
    if let Some(ref s) = item.sha256 {
        return s.eq_ignore_ascii_case(expected_sha256);
    }
    if let Some(ref m) = item.md5 {
        return m.eq_ignore_ascii_case(expected_md5);
    }
    // If provider omits both checksums (rare), accept if non-trashed.
    true
}

/// Moves a locally deleted item to Google Drive Trash (`trashed=true`, never permanent delete).
///
/// Safety guarantees:
/// - Re-reads live Drive metadata before trashing.
/// - Refuses to trash non-owned / non-trashable items (returns `Ok(false)` so next cycle restores locally).
/// - For files, aborts if remote content/revision changed since `synced_node` (Edit wins over Delete).
/// - For folders, pulls fresh Drive changes first and refuses to trash if ANY non-trashed remote child
///   remains (preventing newly added remote files or excluded/detached children from being swept up).
#[allow(clippy::too_many_arguments)]
async fn run_journaled_trash_remote<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    file_id: &FileId,
    rel_path: &RelPath,
    size: u64,
    is_dir: bool,
    is_stub: bool,
    db: &StateDb,
    remote: &R,
) -> Result<bool, ExecError> {
    let mut meta = match remote.metadata(file_id).await {
        Ok(m) => m,
        Err(RemoteError::NotFound(_)) => {
            db.delete_synced_node(account_id, file_id)?;
            let _ = db.delete_selection_rule(account_id, file_id);
            return Ok(true);
        }
        Err(e) => return Err(e.into()),
    };

    let item_feed =
        db.resolve_remote_feed_id(account_id, Some(file_id), meta.parent_id.as_ref())?;

    if meta.trashed {
        db.upsert_remote_node(account_id, &item_feed, &meta, None)?;
        db.delete_synced_node(account_id, file_id)?;
        let _ = db.delete_selection_rule(account_id, file_id);
        return Ok(true);
    }

    // Only an owner can trash a My Drive item; in a Shared Drive, nobody owns it and Drive's
    // canTrash decides (#197).
    let may_trash = match &item_feed {
        FeedId::MyDrive => meta.owned_by_me,
        FeedId::SharedDrive(_) => meta.can_trash,
    };
    if !may_trash {
        db.upsert_remote_node(account_id, &item_feed, &meta, None)?;
        db.record_activity_localized(
            account_id,
            ctx.now,
            "trash_remote_denied",
            Some(file_id),
            Some(rel_path),
            Some(size),
            "skipped",
            Some("not owner / lacks canTrash permission; file will be restored locally"),
            Some(&JD_TRASH_DENIED.message()),
        )?;
        return Ok(false);
    }

    if !is_dir
        && !is_stub
        && let Some(synced) = db.get_synced_node(account_id, file_id)?
    {
        let rev_changed = meta.head_revision_id.is_some()
            && synced.revision_id.is_some()
            && meta.head_revision_id != synced.revision_id;
        let hash_changed = match (&meta.sha256, &synced.content_sha256) {
            (Some(r), Some(s)) => !r.eq_ignore_ascii_case(s),
            _ => match (&meta.md5, &synced.content_md5) {
                (Some(r), Some(s)) => !r.eq_ignore_ascii_case(s),
                _ => false,
            },
        };
        if rev_changed || hash_changed {
            db.upsert_remote_node(account_id, &item_feed, &meta, None)?;
            db.record_activity_localized(
                account_id,
                ctx.now,
                "trash_remote_aborted",
                Some(file_id),
                Some(rel_path),
                Some(size),
                "skipped",
                Some("remote file was edited before trash; edit wins and will be re-downloaded"),
                Some(&JD_TRASH_ABORTED_REMOTE_EDITED.message()),
            )?;
            return Ok(false);
        }
    }

    if is_dir {
        // Pull latest Drive changes immediately before trashing a folder so newly added remote
        // files inside it are never swept up. Fail closed: trash only on a current index (#119).
        let watcher_tok = db.load_cursor(account_id, &item_feed)?.and_then(|(_, w)| w);
        let (_, end) = pull_feed_changes(
            account_id,
            &item_feed,
            watcher_tok.as_deref(),
            None,
            ctx.now,
            db,
            remote,
        )
        .await?;
        match end {
            PullEnd::Current => {}
            PullEnd::Interrupted => return Err(ExecError::Remote(RemoteError::Interrupted)),
            PullEnd::Incomplete => {
                db.record_activity_localized(
                    account_id,
                    ctx.now,
                    "trash_remote_folder_kept",
                    Some(file_id),
                    Some(rel_path),
                    None,
                    "skipped",
                    Some("kept Drive folder: could not confirm its current contents on Drive"),
                    Some(&JD_TRASH_FOLDER_KEPT_UNCONFIRMED.message()),
                )?;
                return Ok(false);
            }
        }

        // Verify no non-trashed children remain under this folder on Drive.
        if db.has_live_remote_child(account_id, file_id)? {
            db.record_activity_localized(
                account_id,
                ctx.now,
                "trash_remote_folder_kept",
                Some(file_id),
                Some(rel_path),
                None,
                "skipped",
                Some("kept Drive folder because non-trashed remote children remain"),
                Some(&JD_TRASH_FOLDER_KEPT_CHILDREN.message()),
            )?;
            return Ok(false);
        }
    }

    let op_id_num = db.next_op_id()?;
    let pre = TrashRemotePreconditions {
        file_id: file_id.clone(),
        rel_path: rel_path.clone(),
        size,
        is_dir,
    };
    db.insert_journal_op(&OpJournalRow {
        op_id: op_id_num,
        account_id: account_id.clone(),
        op_type: "trash_remote".into(),
        file_id: Some(file_id.clone()),
        state: "sending".into(),
        preconditions_json: serde_json::to_string(&pre).unwrap_or_default(),
        reserved_file_id: None,
        upload_session_uri: None,
        staging_path: None,
        updated_at: ctx.now,
    })?;

    remote.set_trashed(file_id, true).await?;

    meta.trashed = true;
    db.upsert_remote_node(account_id, &item_feed, &meta, None)?;
    db.delete_synced_node(account_id, file_id)?;
    let _ = db.delete_selection_rule(account_id, file_id);
    db.append_audit_log(
        account_id,
        ctx.now,
        "trash_remote",
        Some(file_id),
        Some(rel_path),
        "local deletion propagated to Google Drive Trash (trashed=true)",
    )?;
    db.record_activity_localized(
        account_id,
        ctx.now,
        "trash_remote",
        Some(file_id),
        Some(rel_path),
        Some(size),
        "ok",
        Some("moved to Google Drive Trash"),
        Some(&JD_TRASHED_TO_DRIVE.message()),
    )?;
    db.remove_journal_op(op_id_num)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn run_journaled_create_dir<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    parent_id: FileId,
    rel_path: &RelPath,
    local_file_id: &LocalFileId,
    drive_name: &str,
    local_name: &str,
    nk: &str,
    db: &StateDb,
    remote: &R,
    crash_at: Option<CrashPoint>,
) -> Result<RemoteItem, ExecError> {
    let ids = remote.reserve_ids(1).await?;
    let reserved_id = ids.into_iter().next().ok_or_else(|| {
        ExecError::Remote(RemoteError::Transport("generateIds returned empty".into()))
    })?;

    let op_id_num = db.next_op_id()?;
    let pre = CreateDirPreconditions {
        reserved_file_id: reserved_id.clone(),
        parent_file_id: parent_id.clone(),
        rel_path: rel_path.clone(),
        local_file_id: local_file_id.clone(),
        drive_name: drive_name.to_string(),
        local_name: local_name.to_string(),
        name_key: nk.to_string(),
    };
    let journal_row = OpJournalRow {
        op_id: op_id_num,
        account_id: account_id.clone(),
        op_type: "create_remote_dir".into(),
        file_id: Some(reserved_id.clone()),
        state: "sending".into(),
        preconditions_json: serde_json::to_string(&pre).unwrap_or_default(),
        reserved_file_id: Some(reserved_id.clone()),
        upload_session_uri: None,
        staging_path: None,
        updated_at: ctx.now,
    };
    db.insert_journal_op(&journal_row)?;
    if crash_at == Some(CrashPoint::AfterReserveIdBeforeUpload) {
        return Err(ExecError::InjectedCrash(
            CrashPoint::AfterReserveIdBeforeUpload,
        ));
    }

    let created = match remote
        .create_folder(&reserved_id, &parent_id, drive_name)
        .await
    {
        Ok(item) => item,
        Err(RemoteError::Conflict(_)) => remote.metadata(&reserved_id).await?,
        Err(e) => return Err(e.into()),
    };

    if crash_at == Some(CrashPoint::AfterUploadReplyLost) {
        return Err(ExecError::InjectedCrash(CrashPoint::AfterUploadReplyLost));
    }

    let feed_id = db.resolve_remote_feed_id(account_id, Some(&created.id), Some(&parent_id))?;
    db.upsert_remote_node(account_id, &feed_id, &created, None)?;
    db.upsert_synced_node(&SyncedNodeRow {
        account_id: account_id.clone(),
        file_id: created.id.clone(),
        local_file_id: local_file_id.clone(),
        agreed_parent_file_id: Some(parent_id.clone()),
        agreed_drive_name: created.name.clone(),
        agreed_local_name: local_name.to_string(),
        name_key: nk.to_string(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: None,
        content_md5: None,
        revision_id: None,
        size: 0,
        mtime_nanos: 0,
    })?;
    ensure_included_if_parent_excluded(
        db,
        account_id,
        &ctx.root_folder_id,
        &parent_id,
        &created.id,
    )?;
    let pkg_note = if crate::planner::is_macos_package_name(local_name) {
        Some(JD_PACKAGE_NOTE)
    } else {
        None
    };
    db.record_activity_localized(
        account_id,
        ctx.now,
        "create_remote_dir",
        Some(&created.id),
        Some(rel_path),
        None,
        "ok",
        pkg_note.map(|d| d.text),
        pkg_note.map(FixedDetail::message).as_ref(),
    )?;
    db.remove_journal_op(op_id_num)?;
    Ok(created)
}

#[allow(clippy::too_many_arguments)]
async fn run_journaled_upload_new<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    parent_id: FileId,
    rel_path: &RelPath,
    drive_name: &str,
    local_name: &str,
    nk: &str,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    opts: &ExecOptions<'_>,
) -> Result<Option<RemoteItem>, ExecError> {
    let crash_at = opts.crash_at;
    let op_id_num = db.next_op_id()?;
    let op_id = OpId(op_id_num as u64);

    // 1. Take APFS COW snapshot so mid-upload edits never corrupt this upload.
    let snapshot = fs.snapshot(rel_path, op_id)?;
    let (snap_size, snap_sha256, snap_md5) = match fs.hash_snapshot(&snapshot) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs.discard_snapshot(&snapshot);
            return Err(e.into());
        }
    };

    // Guard against uploading a locally duplicated Google Workspace stub JSON file as raw text.
    // A real binary file that merely ends in `.gdoc` (not a valid StubPayload pointing to a known
    // Drive document) uploads normally as a real file.
    if crate::stubs::StubKind::from_filename(local_name).is_some()
        && snap_size <= 8192
        && let Ok(bytes) = fs.read_snapshot_range(&snapshot, 0, 8192)
        && let Ok(stub_payload) = serde_json::from_slice::<StubPayload>(&bytes)
        && !stub_payload.doc_id.is_empty()
        && db
            .get_remote_node(account_id, &FileId(stub_payload.doc_id.clone()))?
            .is_some()
    {
        let _ = fs.discard_snapshot(&snapshot);
        db.record_activity_localized(
            account_id,
            ctx.now,
            "stub_duplicate_local",
            Some(&FileId(stub_payload.doc_id)),
            Some(rel_path),
            Some(snap_size),
            "skipped",
            Some("local copy of a Google Workspace stub was left local and not uploaded as JSON; duplicate it in Drive instead"),
            Some(&JD_STUB_DUPLICATE_LOCAL.message()),
        )?;
        return Ok(None);
    }

    // 2. Reserve Drive fileId and journal BEFORE uploading (idempotent create).
    let ids = match remote.reserve_ids(1).await {
        Ok(v) => v,
        Err(e) => {
            let _ = fs.discard_snapshot(&snapshot);
            return Err(e.into());
        }
    };
    let reserved_id = ids.into_iter().next().ok_or_else(|| {
        ExecError::Remote(RemoteError::Transport("generateIds returned empty".into()))
    })?;

    let pre = UploadNewPreconditions {
        reserved_file_id: reserved_id.clone(),
        parent_file_id: parent_id.clone(),
        rel_path: rel_path.clone(),
        local_file_id: snapshot.fingerprint.local_file_id.clone(),
        drive_name: drive_name.to_string(),
        local_name: local_name.to_string(),
        name_key: nk.to_string(),
        snapshot_size: snap_size,
        snapshot_mtime_nanos: snapshot.fingerprint.mtime_nanos,
        snapshot_sha256: snap_sha256.clone(),
        snapshot_md5: snap_md5.clone(),
    };
    let journal_row = OpJournalRow {
        op_id: op_id_num,
        account_id: account_id.clone(),
        op_type: "upload_new".into(),
        file_id: Some(reserved_id.clone()),
        state: "sending".into(),
        preconditions_json: serde_json::to_string(&pre).unwrap_or_default(),
        reserved_file_id: Some(reserved_id.clone()),
        upload_session_uri: None,
        staging_path: Some(snapshot.path.display().to_string()),
        updated_at: ctx.now,
    };
    db.insert_journal_op(&journal_row)?;
    if crash_at == Some(CrashPoint::AfterReserveIdBeforeUpload) {
        return Err(ExecError::InjectedCrash(
            CrashPoint::AfterReserveIdBeforeUpload,
        ));
    }

    let req = UploadRequest {
        target: UploadTarget::Create {
            reserved_id: reserved_id.clone(),
            parent_id: parent_id.clone(),
            name: drive_name.to_string(),
            mime_type: None,
        },
        snapshot: snapshot.clone(),
        size: snap_size,
    };
    // The session URI is kept in the journal row, so a crash or drop can resume it (#126).
    let session_journal = DbSessionJournal::new(db, journal_row.clone());
    let uploaded = match remote.upload(&req, fs, None, &session_journal).await {
        Ok(item) => item,
        Err(RemoteError::Conflict(_)) => {
            // Idempotent retry: Drive returned 409 because reserved_id was already created!
            let existing = remote.metadata(&reserved_id).await?;
            if !meta_matches_hashes(&existing, &snap_sha256, &snap_md5) {
                let _ = fs.discard_snapshot(&snapshot);
                db.remove_journal_op(op_id_num)?;
                return Err(ExecError::ChecksumMismatch {
                    file_id: reserved_id,
                    expected: snap_sha256,
                    actual: existing.sha256.or(existing.md5).unwrap_or_default(),
                });
            }
            existing
        }
        Err(e) => {
            if is_retryable_remote_err(&e) {
                // Keep snapshot + journaled resumable upload session URI + journal row for clean resume!
                return Err(e.into());
            }
            let _ = fs.discard_snapshot(&snapshot);
            if matches!(e, RemoteError::Interrupted) {
                db.remove_journal_op(op_id_num)?;
            }
            return Err(e.into());
        }
    };

    if crash_at == Some(CrashPoint::AfterUploadReplyLost) {
        // Simulate network/process drop right after Drive committed the upload!
        // Journal row remains in `"sending"` so `recover_on_launch` verifies by `reserved_file_id`.
        return Err(ExecError::InjectedCrash(CrashPoint::AfterUploadReplyLost));
    }

    // 3. Commit synced_node using the SNAPSHOT's fingerprint & hash so if the local file
    //    was edited mid-upload, the next sync pass automatically detects and uploads v2!
    let feed_id = db.resolve_remote_feed_id(account_id, Some(&uploaded.id), Some(&parent_id))?;
    db.upsert_remote_node(account_id, &feed_id, &uploaded, None)?;
    db.upsert_synced_node(&SyncedNodeRow {
        account_id: account_id.clone(),
        file_id: uploaded.id.clone(),
        local_file_id: snapshot.fingerprint.local_file_id.clone(),
        agreed_parent_file_id: Some(parent_id.clone()),
        agreed_drive_name: uploaded.name.clone(),
        agreed_local_name: local_name.to_string(),
        name_key: nk.to_string(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: Some(snap_sha256),
        content_md5: Some(snap_md5),
        revision_id: uploaded.head_revision_id.clone(),
        size: snap_size,
        mtime_nanos: snapshot.fingerprint.mtime_nanos,
    })?;
    ensure_included_if_parent_excluded(
        db,
        account_id,
        &ctx.root_folder_id,
        &parent_id,
        &uploaded.id,
    )?;
    db.record_activity(
        account_id,
        ctx.now,
        "upload_new",
        Some(&uploaded.id),
        Some(rel_path),
        Some(snap_size),
        "ok",
        None,
    )?;
    let _ = fs.discard_snapshot(&snapshot);
    db.remove_journal_op(op_id_num)?;
    Ok(Some(uploaded))
}

#[allow(clippy::too_many_arguments)]
async fn run_journaled_upload_update<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    file_id: &FileId,
    parent_file_id: Option<&FileId>,
    rel_path: &RelPath,
    drive_name: &str,
    local_name: &str,
    nk: &str,
    was_disambiguated: bool,
    base_revision_id: Option<&RevisionId>,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    opts: &ExecOptions<'_>,
) -> Result<ExecutionSummary, ExecError> {
    let crash_at = opts.crash_at;
    let op_id_num = db.next_op_id()?;
    let op_id = OpId(op_id_num as u64);

    // 1. Take APFS COW snapshot so mid-upload edits stay consistent.
    let snapshot = fs.snapshot(rel_path, op_id)?;
    let (snap_size, snap_sha256, snap_md5) = match fs.hash_snapshot(&snapshot) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs.discard_snapshot(&snapshot);
            return Err(e.into());
        }
    };

    // 2. Pre-upload metadata re-read (Drive v3 has no ETag conditional overwrite).
    let remote_meta = match remote.metadata(file_id).await {
        Ok(meta) if !meta.trashed => Some(meta),
        Ok(_) | Err(RemoteError::NotFound(_)) => None,
        Err(e) => {
            let _ = fs.discard_snapshot(&snapshot);
            return Err(e.into());
        }
    };

    // 2a. Remote file deleted/trashed during upload -> preserve local edit as new file + conflict!
    let Some(remote_meta) = remote_meta else {
        let _ = fs.discard_snapshot(&snapshot);
        let parent_id = parent_file_id
            .cloned()
            .unwrap_or_else(|| ctx.root_folder_id.clone());
        // Release the old trashed file's `(parent, name_key)` slot before committing the replacement.
        db.delete_synced_node(account_id, file_id)?;
        let uploaded = run_journaled_upload_new(
            ctx, account_id, parent_id, rel_path, drive_name, local_name, nk, db, fs, remote, opts,
        )
        .await?;
        let uploaded_id = uploaded.as_ref().map(|u| &u.id);
        db.record_conflict_full(
            account_id,
            file_id,
            uploaded_id,
            Some(&snapshot.fingerprint.local_file_id),
            "edit_vs_delete",
            base_revision_id,
            None,
            None,
            ctx.now,
        )?;
        db.record_activity_localized(
            account_id,
            ctx.now,
            "conflict_edit_vs_delete",
            Some(file_id),
            Some(rel_path),
            Some(snap_size),
            "conflict",
            Some("remote file deleted during upload; local edit preserved as new file"),
            Some(&JD_CONFLICT_UPLOAD_REMOTE_DELETED.message()),
        )?;
        return Ok(ExecutionSummary {
            completed_ops: 1,
            conflicts_recorded: 1,
            ..ExecutionSummary::default()
        });
    };

    // 2b. Remote file updated concurrently before upload -> preserve local edit as conflicted copy!
    if let (Some(base_rev), Some(head_rev)) = (base_revision_id, &remote_meta.head_revision_id)
        && head_rev != base_rev
    {
        let _ = fs.discard_snapshot(&snapshot);
        let conflict_path = free_conflicted_copy_path(
            fs,
            rel_path,
            &ctx.device_name,
            ctx.now,
            ctx.volume_rules.max_name_bytes,
        )?;
        let conflict_name = conflict_path
            .segments()
            .last()
            .cloned()
            .unwrap_or_else(|| local_name.to_string());
        // The moved file is no longer `file_id`'s: drop its row first, or the next plan reads
        // the move as a rename and gives the Drive file the conflicted-copy name (#245).
        // Without a row, Drive's version downloads to `rel_path` next cycle.
        db.delete_synced_node(account_id, file_id)?;
        if let Some(cur) = fs.stat(rel_path)? {
            fs.rename(rel_path, &conflict_path, &cur.fingerprint)?;
            fs.make_durable(&[parent_dir_item(rel_path)])?;
        }
        let parent_id = parent_file_id
            .cloned()
            .unwrap_or_else(|| ctx.root_folder_id.clone());
        let conflict_nk = name_key(&conflict_name, &ctx.volume_rules);
        let upload = run_journaled_upload_new(
            ctx,
            account_id,
            parent_id,
            &conflict_path,
            &conflict_name,
            &conflict_name,
            &conflict_nk,
            db,
            fs,
            remote,
            opts,
        )
        .await;
        // A failed upload still records the conflict, then returns its error: the edit is
        // already moved aside, and the next cycle uploads the copy as an ordinary new file
        // with nothing linking it to `file_id` (#278).
        let uploaded_id = match &upload {
            Ok(uploaded) => {
                let feed_id = db.resolve_remote_feed_id(
                    account_id,
                    Some(&remote_meta.id),
                    remote_meta.parent_id.as_ref().or(parent_file_id),
                )?;
                db.upsert_remote_node(account_id, &feed_id, &remote_meta, None)?;
                uploaded.as_ref().map(|u| &u.id)
            }
            Err(_) => None,
        };
        db.record_conflict_full(
            account_id,
            file_id,
            uploaded_id,
            Some(&snapshot.fingerprint.local_file_id),
            "pre_upload_edit_conflict",
            Some(base_rev),
            None,
            Some(head_rev),
            ctx.now,
        )?;
        db.record_activity_localized(
            account_id,
            ctx.now,
            "conflict_edit_edit",
            Some(file_id),
            Some(&conflict_path),
            Some(snap_size),
            "conflict",
            Some("remote changed before upload; local edit saved as conflicted copy"),
            Some(&JD_CONFLICT_REMOTE_CHANGED_BEFORE_UPLOAD.message()),
        )?;
        upload?;
        return Ok(ExecutionSummary {
            completed_ops: 1,
            conflicts_recorded: 1,
            ..ExecutionSummary::default()
        });
    }

    // 3. Journal and upload snapshot as new revision of existing `file_id`.
    let pre = UploadUpdatePreconditions {
        file_id: file_id.clone(),
        parent_file_id: parent_file_id.cloned(),
        rel_path: rel_path.clone(),
        local_file_id: snapshot.fingerprint.local_file_id.clone(),
        drive_name: drive_name.to_string(),
        local_name: local_name.to_string(),
        name_key: nk.to_string(),
        was_disambiguated,
        base_revision_id: base_revision_id.cloned(),
        snapshot_size: snap_size,
        snapshot_mtime_nanos: snapshot.fingerprint.mtime_nanos,
        snapshot_sha256: snap_sha256.clone(),
        snapshot_md5: snap_md5.clone(),
    };
    let journal_row = OpJournalRow {
        op_id: op_id_num,
        account_id: account_id.clone(),
        op_type: "upload_update".into(),
        file_id: Some(file_id.clone()),
        state: "sending".into(),
        preconditions_json: serde_json::to_string(&pre).unwrap_or_default(),
        reserved_file_id: None,
        upload_session_uri: None,
        staging_path: Some(snapshot.path.display().to_string()),
        updated_at: ctx.now,
    };
    db.insert_journal_op(&journal_row)?;

    let req = UploadRequest {
        target: UploadTarget::Update {
            file_id: file_id.clone(),
            expected_head_rev: base_revision_id.cloned(),
            mime_type: db
                .get_remote_node(account_id, file_id)?
                .map(|r| r.mime_type),
        },
        snapshot: snapshot.clone(),
        size: snap_size,
    };
    // The session URI is kept in the journal row, so a crash or drop can resume it (#126).
    let session_journal = DbSessionJournal::new(db, journal_row.clone());
    let uploaded = match remote.upload(&req, fs, None, &session_journal).await {
        Ok(item) => item,
        Err(e) => {
            if is_retryable_remote_err(&e) {
                // Keep snapshot + journaled resumable upload session URI + journal row for clean resume!
                return Err(e.into());
            }
            let _ = fs.discard_snapshot(&snapshot);
            if matches!(e, RemoteError::Interrupted) {
                db.remove_journal_op(op_id_num)?;
            }
            return Err(e.into());
        }
    };
    if let (Some(echo), Some(rev)) = (opts.echo, &uploaded.head_revision_id) {
        echo.record_remote_upload(&uploaded.id, rev);
    }

    if crash_at == Some(CrashPoint::AfterUploadReplyLost) {
        return Err(ExecError::InjectedCrash(CrashPoint::AfterUploadReplyLost));
    }

    // 4. Post-upload revision predecessor check.
    let conflicts_recorded = recover_missed_revisions(
        ctx.now,
        ctx.volume_rules.max_name_bytes,
        account_id,
        file_id,
        rel_path,
        base_revision_id,
        uploaded.head_revision_id.as_ref(),
        db,
        fs,
        remote,
    )
    .await?;

    // 5. Commit synced_node with SNAPSHOT fingerprint/hash so mid-upload local edits queue v2 next!
    let feed_id = db.resolve_remote_feed_id(
        account_id,
        Some(&uploaded.id),
        parent_file_id.or(uploaded.parent_id.as_ref()),
    )?;
    db.upsert_remote_node(account_id, &feed_id, &uploaded, None)?;
    db.upsert_synced_node(&SyncedNodeRow {
        account_id: account_id.clone(),
        file_id: uploaded.id.clone(),
        local_file_id: snapshot.fingerprint.local_file_id.clone(),
        agreed_parent_file_id: parent_file_id.cloned().or(uploaded.parent_id.clone()),
        agreed_drive_name: uploaded.name.clone(),
        agreed_local_name: local_name.to_string(),
        name_key: nk.to_string(),
        is_stub: false,
        was_disambiguated,
        content_sha256: Some(snap_sha256),
        content_md5: Some(snap_md5),
        revision_id: uploaded.head_revision_id.clone(),
        size: snap_size,
        mtime_nanos: snapshot.fingerprint.mtime_nanos,
    })?;
    db.record_activity(
        account_id,
        ctx.now,
        "upload_update",
        Some(&uploaded.id),
        Some(rel_path),
        Some(snap_size),
        "ok",
        None,
    )?;
    let _ = fs.discard_snapshot(&snapshot);
    db.remove_journal_op(op_id_num)?;

    Ok(ExecutionSummary {
        completed_ops: 1,
        conflicts_recorded,
        ..ExecutionSummary::default()
    })
}

enum DisplacedCommit {
    None,
    Held {
        held_path: PathBuf,
        size: u64,
        reason: &'static str,
        in_staging: bool,
    },
    Conflict {
        conflict_path: RelPath,
        conflict_local_id: Option<LocalFileId>,
        size: u64,
        conflict_kind: &'static str,
        activity_detail: FixedDetail,
        from_staging: bool,
    },
}

impl DisplacedCommit {
    fn needs_holding_dir(&self) -> bool {
        matches!(
            self,
            Self::Held {
                in_staging: false,
                ..
            } | Self::Conflict {
                from_staging: false,
                ..
            }
        )
    }
}

struct InstalledDownload {
    pre: DownloadPreconditions,
    installed_fp: Fingerprint,
    size: u64,
    sha256: String,
    md5: String,
    op_id_num: i64,
    displaced: DisplacedCommit,
}

enum DownloadStageOutcome {
    Installed(Box<InstalledDownload>),
    Deferred,
}

async fn run_journaled_download<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    pre: DownloadPreconditions,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    opts: &ExecOptions<'_>,
) -> Result<u64, ExecError> {
    let mut summary = ExecutionSummary::default();
    if let DownloadStageOutcome::Installed(installed) =
        stage_and_install_download(ctx, account_id, pre, db, fs, remote, opts).await?
    {
        commit_installed_downloads(ctx, account_id, db, fs, vec![*installed], &mut summary)?;
    }
    Ok(summary.completed_ops)
}

async fn stage_and_install_download<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    mut pre: DownloadPreconditions,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
    opts: &ExecOptions<'_>,
) -> Result<DownloadStageOutcome, ExecError> {
    // A new file's path still occupied (e.g. by an item whose rename or hold waits): wait without
    // transferring, so a blocked download isn't fetched again every cycle (#274). The install
    // step below still defers if something takes the path during the transfer.
    if !pre.is_replace && fs.stat(&pre.rel_path)?.is_some() {
        return Ok(DownloadStageOutcome::Deferred);
    }
    let crash_at = opts.crash_at;
    let op_id_num = db.next_op_id()?;
    let op_id = OpId(op_id_num as u64);
    let mut journal_row = OpJournalRow {
        op_id: op_id_num,
        account_id: account_id.clone(),
        op_type: if pre.is_replace {
            "download_replace".into()
        } else {
            "download_new".into()
        },
        file_id: Some(pre.file_id.clone()),
        state: "planned".into(),
        preconditions_json: serde_json::to_string(&pre).unwrap_or_default(),
        reserved_file_id: None,
        upload_session_uri: None,
        staging_path: None,
        updated_at: ctx.now,
    };

    // 1. Journal intent
    db.insert_journal_op(&journal_row)?;
    if crash_at == Some(CrashPoint::AfterJournalPlanned) {
        return Err(ExecError::InjectedCrash(CrashPoint::AfterJournalPlanned));
    }

    // 2. Open same-volume staging and stream download (supports HTTP Range resume)
    let staged = fs.open_staging(op_id)?;
    let mut offset = fs.staged_len(&staged)?;
    if offset > pre.size {
        fs.discard_staged(&staged)?;
        let _ = fs.open_staging(op_id)?;
        offset = 0;
    }
    journal_row.state = "staging".into();
    journal_row.staging_path = Some(staged.path.display().to_string());
    db.insert_journal_op(&journal_row)?;

    if offset < pre.size || (pre.size == 0 && offset == 0) {
        remote
            .download(&pre.file_id, &pre.revision_id, offset, fs, &staged)
            .await?;
    }
    if crash_at == Some(CrashPoint::AfterDownloadStaged) {
        return Err(ExecError::InjectedCrash(CrashPoint::AfterDownloadStaged));
    }

    // 3. Verify size + SHA-256 (or MD5) and make durable
    let (actual_size, actual_sha256, actual_md5) = verify_staged(&pre, fs, &staged)?;
    let mtime_nanos = pre.modified_time.map(|t| t.as_nanosecond());
    fs.prepare_staged_metadata(
        &staged,
        if pre.is_replace {
            Some(&pre.rel_path)
        } else {
            None
        },
        mtime_nanos,
    )?;
    fs.make_durable(&[DurableItem::Staged(staged.path.clone())])?;

    journal_row.state = "verified".into();
    db.insert_journal_op(&journal_row)?;
    if crash_at == Some(CrashPoint::AfterVerifiedDurable) {
        return Err(ExecError::InjectedCrash(CrashPoint::AfterVerifiedDurable));
    }

    // 4. Install atomically (create without clobber OR swap keeping displaced version)
    let mut displaced_commit = DisplacedCommit::None;
    let installed_fp = if pre.is_replace {
        if let Some(current) = fs.stat(&pre.rel_path)? {
            match fs.replace(&staged, &pre.rel_path, &current.fingerprint)? {
                Replaced::Done { new, displaced } => {
                    pre.displaced_path = Some(displaced.path.clone());
                    pre.installed = Some(new.clone());
                    journal_row.state = "swapped".into();
                    journal_row.preconditions_json =
                        serde_json::to_string(&pre).unwrap_or_default();
                    db.insert_journal_op(&journal_row)?;

                    if crash_at == Some(CrashPoint::AfterSwapBeforeDbCommit) {
                        return Err(ExecError::InjectedCrash(
                            CrashPoint::AfterSwapBeforeDbCommit,
                        ));
                    }

                    // 5. Inspect displaced version for concurrent-app-save race!
                    displaced_commit = prepare_displaced_after_swap(
                        ctx,
                        &pre,
                        &displaced,
                        displaced.path == staged.path,
                        "swap_race_conflict",
                        "replaced_version",
                        JD_SWAP_RACE,
                        fs,
                    )?;
                    new
                }
                Replaced::Stale | Replaced::Busy => {
                    fs.discard_staged(&staged)?;
                    db.remove_journal_op(op_id_num)?;
                    return Ok(DownloadStageOutcome::Deferred);
                }
                Replaced::Partial { leftovers } => {
                    record_partial_replace(
                        ctx,
                        account_id,
                        &pre,
                        &leftovers,
                        &mut journal_row,
                        db,
                    )?;
                    return Ok(DownloadStageOutcome::Deferred);
                }
            }
        } else {
            let installed = fs.create(&staged, &pre.rel_path)?;
            pre.installed = Some(installed.fingerprint.clone());
            journal_row.state = "swapped".into();
            journal_row.preconditions_json = serde_json::to_string(&pre).unwrap_or_default();
            db.insert_journal_op(&journal_row)?;
            installed.fingerprint
        }
    } else {
        let installed = match fs.create(&staged, &pre.rel_path) {
            Ok(i) => i,
            // Still occupied, e.g. by an item renamed on Drive whose own rename waits: try again
            // next cycle instead of failing every cycle (#244).
            Err(FsError::AlreadyExists) => {
                fs.discard_staged(&staged)?;
                db.remove_journal_op(op_id_num)?;
                return Ok(DownloadStageOutcome::Deferred);
            }
            Err(e) => return Err(e.into()),
        };
        pre.installed = Some(installed.fingerprint.clone());
        journal_row.state = "swapped".into();
        journal_row.preconditions_json = serde_json::to_string(&pre).unwrap_or_default();
        db.insert_journal_op(&journal_row)?;
        if crash_at == Some(CrashPoint::AfterSwapBeforeDbCommit) {
            return Err(ExecError::InjectedCrash(
                CrashPoint::AfterSwapBeforeDbCommit,
            ));
        }
        installed.fingerprint
    };

    if let Some(echo) = opts.echo {
        echo.record_local_write(&pre.rel_path, &installed_fp);
    }

    Ok(DownloadStageOutcome::Installed(Box::new(
        InstalledDownload {
            pre,
            installed_fp,
            size: actual_size,
            sha256: actual_sha256,
            md5: actual_md5,
            op_id_num,
            displaced: displaced_commit,
        },
    )))
}

/// Makes every folder changed by a batch of installed downloads durable in one call, then commits
/// their displaced items, `synced_node` rows, `op_journal` removals, and activity records.
fn commit_installed_downloads(
    ctx: &PlanContext,
    account_id: &AccountId,
    db: &StateDb,
    fs: &dyn LocalFs,
    items: Vec<InstalledDownload>,
    summary: &mut ExecutionSummary,
) -> Result<(), ExecError> {
    if items.is_empty() {
        return Ok(());
    }
    let mut parent_dirs: Vec<RelPath> = items
        .iter()
        .map(|item| item.pre.rel_path.parent().unwrap_or_else(RelPath::root))
        .collect();
    parent_dirs.sort_by(|a, b| {
        a.segments()
            .len()
            .cmp(&b.segments().len())
            .then_with(|| a.cmp(b))
    });
    parent_dirs.dedup();

    let needs_holding = items.iter().any(|item| item.displaced.needs_holding_dir());
    let mut durable: Vec<DurableItem> = Vec::with_capacity(parent_dirs.len() + 2);
    durable.extend(parent_dirs.into_iter().map(DurableItem::Dir));
    durable.push(DurableItem::StagingDir);
    if needs_holding {
        durable.push(DurableItem::HoldingDir);
    }
    fs.make_durable(&durable)?;

    let mut batch_rows = Vec::with_capacity(items.len());
    let mut edit_beat_delete_conflicts = Vec::new();
    for item in items {
        if commit_displaced_after_swap(ctx, account_id, &item.pre, &item.displaced, db)? {
            summary.conflicts_recorded += 1;
        }
        let (row, conflict) = prepare_download_commit_row(
            ctx,
            account_id,
            &item.pre,
            item.installed_fp,
            item.size,
            item.sha256,
            item.md5,
            item.op_id_num,
            db,
        )?;
        batch_rows.push(row);
        if let Some(c) = conflict {
            edit_beat_delete_conflicts.push(c);
        }
    }
    let count = batch_rows.len() as u64;
    db.commit_downloads_batch(account_id, ctx.now, &batch_rows)?;
    for c in edit_beat_delete_conflicts {
        record_edit_beat_delete_conflict(ctx, account_id, &c, db)?;
    }
    summary.completed_ops += count;
    Ok(())
}

/// After an update upload: if an unknown revision landed between `base_revision_id` and the
/// uploaded revision, download it as a conflicted copy. Used by the normal path and by crash
/// recovery (#138). Returns the number of conflicts recorded.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn recover_missed_revisions<R: RemoteProvider>(
    now: Timestamp,
    max_name_bytes: usize,
    account_id: &AccountId,
    file_id: &FileId,
    rel_path: &RelPath,
    base_revision_id: Option<&RevisionId>,
    new_revision_id: Option<&RevisionId>,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
) -> Result<u64, ExecError> {
    let mut conflicts_recorded = 0u64;
    let revs = match (base_revision_id, new_revision_id) {
        (Some(_), Some(_)) => match remote.revisions(file_id).await {
            Ok(revs) => revs,
            // A pause or a revoked sign-in must reach the caller: carrying on would record the
            // update as synced and lose the chance to save the missed revision (#472).
            Err(e) if recovery_must_stop(&e) => return Err(e.into()),
            // Any other failure keeps the old best-effort behavior (Drive history keeps it).
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    };
    if let (Some(base_rev), Some(new_rev)) = (base_revision_id, new_revision_id)
        && let Some(base_idx) = revs.iter().position(|r| &r.id == base_rev)
        && let Some(new_idx) = revs.iter().position(|r| &r.id == new_rev)
        && new_idx > base_idx + 1
    {
        for missed in &revs[base_idx + 1..new_idx] {
            // Each missed revision gets its own name; they all share one day (#168).
            let race_path = free_conflicted_copy_path(fs, rel_path, "remote", now, max_name_bytes)?;
            let race_op = OpId(db.next_op_id()? as u64);
            if let Ok(staged) = fs.open_staging(race_op) {
                let downloaded = remote.download(file_id, &missed.id, 0, fs, &staged).await;
                let downloaded = match downloaded {
                    Err(e) if recovery_must_stop(&e) => {
                        let _ = fs.discard_staged(&staged);
                        return Err(e.into());
                    }
                    other => other,
                };
                if downloaded.is_ok() {
                    let _ = fs.make_durable(&[DurableItem::Staged(staged.path.clone())]);
                    if let Ok(inst) = fs.create(&staged, &race_path)
                        && fs
                            .make_durable(&[parent_dir_item(&race_path), DurableItem::StagingDir])
                            .is_ok()
                    {
                        let _ = db.record_conflict_full(
                            account_id,
                            file_id,
                            None,
                            Some(&inst.fingerprint.local_file_id),
                            "revision_race_conflict",
                            Some(base_rev),
                            Some(new_rev),
                            Some(&missed.id),
                            now,
                        );
                        let _ = db.record_activity_localized(
                            account_id,
                            now,
                            "conflict_revision_race",
                            Some(file_id),
                            Some(&race_path),
                            missed.size,
                            "conflict",
                            Some("concurrent remote revision landed during upload; downloaded as conflicted copy"),
                            Some(&JD_CONFLICT_REVISION_RACE.message()),
                        );
                        conflicts_recorded += 1;
                    }
                } else {
                    let _ = fs.discard_staged(&staged);
                }
            }
        }
    }
    Ok(conflicts_recorded)
}

/// A replacement stopped midway: keep the journal row in `"partial"` for recovery to inspect, never
/// delete leftovers, and tell the user.
fn record_partial_replace(
    ctx: &PlanContext,
    account_id: &AccountId,
    pre: &DownloadPreconditions,
    leftovers: &[RelPath],
    row: &mut crate::db::OpJournalRow,
    db: &StateDb,
) -> Result<(), ExecError> {
    row.state = "partial".into();
    row.preconditions_json = serde_json::to_string(pre).unwrap_or_default();
    db.insert_journal_op(row)?;
    let list = leftovers
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let _ = db.append_audit_log(
        account_id,
        ctx.now,
        "replace_partial",
        Some(&pre.file_id),
        Some(&pre.rel_path),
        &format!("partial replacement stopped midway; leftovers=[{list}]"),
    );
    let _ = db.record_activity_localized(
        account_id,
        ctx.now,
        "replace_partial",
        Some(&pre.file_id),
        Some(&pre.rel_path),
        None,
        "deferred",
        Some(&format!("partial replacement; leftovers preserved: {list}")),
        Some(&LocalizedMessage::new(JOURNAL_REPLACE_PARTIAL).with_arg("leftovers", &list)),
    );
    Ok(())
}

/// Installs a staged download during crash recovery the way the normal path does (#138): file
/// metadata first, then create or swap; a stale or busy destination drops the row so the planner
/// retries, and a partial replace is kept for inspection. A filesystem error affects only this
/// row, so one bad row can't block recovery of the others.
#[allow(clippy::too_many_arguments)]
fn recover_install(
    ctx: &PlanContext,
    account_id: &AccountId,
    mut pre: DownloadPreconditions,
    staged: &Staged,
    row: &crate::db::OpJournalRow,
    verified: (u64, String, String),
    detail: FixedDetail,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<(), ExecError> {
    let mtime_nanos = pre.modified_time.map(|t| t.as_nanosecond());
    // Only work up to and including the swap is caught below: once swapped, the staging path
    // holds the displaced old version, so an error must keep the row ("swapped") for next launch.
    let attempt = (|| -> Result<Option<(crate::types::Fingerprint, Option<crate::types::Held>)>, ExecError> {
        fs.prepare_staged_metadata(staged, pre.is_replace.then_some(&pre.rel_path), mtime_nanos)?;
        fs.make_durable(&[DurableItem::Staged(staged.path.clone())])?;
        let Some(cur) = fs.stat(&pre.rel_path)? else {
            return Ok(Some((fs.create(staged, &pre.rel_path)?.fingerprint, None)));
        };
        match fs.replace(staged, &pre.rel_path, &cur.fingerprint)? {
            Replaced::Done { new, displaced } => {
                pre.displaced_path = Some(displaced.path.clone());
                pre.installed = Some(new.clone());
                let mut swapped_row = row.clone();
                swapped_row.state = "swapped".into();
                swapped_row.preconditions_json = serde_json::to_string(&pre).unwrap_or_default();
                db.insert_journal_op(&swapped_row)?;
                Ok(Some((new, Some(displaced))))
            }
            Replaced::Stale | Replaced::Busy => {
                let _ = fs.discard_staged(staged);
                db.remove_journal_op(row.op_id)?;
                Ok(None)
            }
            Replaced::Partial { leftovers } => {
                record_partial_replace(ctx, account_id, &pre, &leftovers, &mut row.clone(), db)?;
                Ok(None)
            }
        }
    })();
    let (installed, displaced_commit) = match attempt {
        Ok(Some((fp, displaced))) => {
            let dc = if let Some(displaced) = displaced {
                prepare_displaced_after_swap(
                    ctx,
                    &pre,
                    &displaced,
                    displaced.path == staged.path,
                    "swap_race_conflict_recovered",
                    "replaced_version_recovered",
                    detail,
                    fs,
                )?
            } else {
                DisplacedCommit::None
            };
            (fp, dc)
        }
        Ok(None) => return Ok(()),
        Err(ExecError::Fs(e)) => {
            let _ = fs.discard_staged(staged);
            db.remove_journal_op(row.op_id)?;
            db.record_activity_localized(
                account_id,
                ctx.now,
                "download_recovery_failed",
                Some(&pre.file_id),
                Some(&pre.rel_path),
                None,
                "error",
                Some(&format!("could not install the recovered download: {e}")),
                Some(
                    &LocalizedMessage::new(JOURNAL_DOWNLOAD_RECOVERY_FAILED).with_arg("error", &e),
                ),
            )?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let mut durable = vec![parent_dir_item(&pre.rel_path), DurableItem::StagingDir];
    if displaced_commit.needs_holding_dir() {
        durable.push(DurableItem::HoldingDir);
    }
    fs.make_durable(&durable)?;
    commit_displaced_after_swap(ctx, account_id, &pre, &displaced_commit, db)?;
    let (size, sha256, md5) = verified;
    commit_download_synced(
        ctx, account_id, &pre, installed, size, sha256, md5, row.op_id, db,
    )
}

/// Files about to be re-uploaded whose content looks encrypted, for the ransomware guard (#187).
/// Rewrites, extension renames and renamed copies count toward the same burst, so the heads are
/// read whenever all three together could reach it (#362), not only when rewrites alone do.
fn scrambled_rewrites(fs: &dyn LocalFs, ops: &[PlannedOp]) -> HashSet<FileId> {
    let burst = SafetyGate::default().thresholds.ransomware_ext_change_burst;
    let mut others = 0u64;
    let mut updates: Vec<(&FileId, &RelPath)> = Vec::new();
    for op in ops {
        match op {
            PlannedOp::UploadUpdate {
                file_id, rel_path, ..
            } => updates.push((file_id, rel_path)),
            PlannedOp::MoveOrRenameRemote {
                old_drive_name,
                new_drive_name,
                ..
            } if crate::safety::file_extension_changed(old_drive_name, new_drive_name) => {
                others += 1
            }
            PlannedOp::UploadNew { .. } => others += 1,
            _ => {}
        }
    }
    if burst == 0 || updates.len() as u64 + others < burst {
        return HashSet::new();
    }
    updates
        .into_iter()
        .filter(|(_, path)| {
            fs.read_head(path, 4096)
                .is_ok_and(|head| crate::safety::looks_scrambled(&head))
        })
        .map(|(id, _)| id.clone())
        .collect()
}

fn is_retryable_remote_err(err: &RemoteError) -> bool {
    matches!(
        err,
        RemoteError::Interrupted
            | RemoteError::Transport(_)
            | RemoteError::Transient { .. }
            | RemoteError::RateLimited { .. }
    )
}

/// Inspects a displaced file after an atomic swap without touching SQLite: if its hash differs
/// from `pre.base_sha256` / `pre.base_md5` (an app saved locally during the swap), restores it as
/// a conflicted copy and returns [`DisplacedCommit::Conflict`]; otherwise returns
/// [`DisplacedCommit::Held`]. Call [`commit_displaced_after_swap`] after making affected folders
/// durable.
#[allow(clippy::too_many_arguments)]
fn prepare_displaced_after_swap(
    ctx: &PlanContext,
    pre: &DownloadPreconditions,
    displaced: &crate::types::Held,
    in_staging: bool,
    conflict_kind: &'static str,
    held_reason: &'static str,
    activity_detail: FixedDetail,
    fs: &dyn LocalFs,
) -> Result<DisplacedCommit, ExecError> {
    let (disp_size, disp_sha256, disp_md5) = fs.hash_held(displaced)?;
    let expected_matches = matches_expected_base(
        &disp_sha256,
        &disp_md5,
        pre.base_sha256.as_deref(),
        pre.base_md5.as_deref(),
    );
    if !expected_matches {
        let conflict_path = free_conflicted_copy_path(
            fs,
            &pre.rel_path,
            &ctx.device_name,
            ctx.now,
            ctx.volume_rules.max_name_bytes,
        )?;
        fs.restore(displaced, &conflict_path)?;
        let conflict_entry = fs.stat(&conflict_path)?;
        Ok(DisplacedCommit::Conflict {
            conflict_path,
            conflict_local_id: conflict_entry.map(|e| e.fingerprint.local_file_id),
            size: disp_size,
            conflict_kind,
            activity_detail,
            from_staging: in_staging,
        })
    } else {
        Ok(DisplacedCommit::Held {
            held_path: displaced.path.clone(),
            size: disp_size,
            reason: held_reason,
            in_staging,
        })
    }
}

/// Records the outcome of [`prepare_displaced_after_swap`] in SQLite after the affected folders
/// have been made durable. Returns `Ok(true)` if a conflict was recorded.
fn commit_displaced_after_swap(
    ctx: &PlanContext,
    account_id: &AccountId,
    pre: &DownloadPreconditions,
    displaced: &DisplacedCommit,
    db: &StateDb,
) -> Result<bool, ExecError> {
    match displaced {
        DisplacedCommit::None => Ok(false),
        DisplacedCommit::Conflict {
            conflict_path,
            conflict_local_id,
            size,
            conflict_kind,
            activity_detail,
            ..
        } => {
            db.record_conflict(
                account_id,
                &pre.file_id,
                conflict_local_id.as_ref(),
                conflict_kind,
                None,
                Some(&pre.revision_id),
                ctx.now,
            )?;
            db.record_activity_localized(
                account_id,
                ctx.now,
                "conflict_preserved",
                Some(&pre.file_id),
                Some(conflict_path),
                Some(*size),
                "conflict",
                Some(activity_detail.text),
                Some(&activity_detail.message()),
            )?;
            Ok(true)
        }
        DisplacedCommit::Held {
            held_path,
            size,
            reason,
            ..
        } => {
            db.record_held_item(&HeldItemRow {
                id: 0,
                account_id: account_id.clone(),
                file_id: Some(pre.file_id.clone()),
                original_rel_path: pre.rel_path.clone(),
                held_path: held_path.display().to_string(),
                reason: (*reason).into(),
                reason_message: None,
                size_bytes: *size,
                held_at: ctx.now,
                expires_at: ctx.now + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                content_stamp: None,
            })?;
            Ok(false)
        }
    }
}

/// Finishes a download whose atomic swap ran but whose displaced old file never reached the
/// holding area (crash or error between the two renames in `LocalFs::replace`). The destination
/// then already holds the new content and the staged path holds the old version, which must be
/// kept, not discarded as a failed download. Returns `Ok(true)` when it found and finished one.
#[allow(clippy::too_many_arguments)]
fn recover_interrupted_swap(
    ctx: &PlanContext,
    account_id: &AccountId,
    pre: &DownloadPreconditions,
    staged: &Staged,
    op_id_num: i64,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<bool, ExecError> {
    if !pre.is_replace || fs.staged_len(staged).is_err() {
        return Ok(false);
    }
    // Cheap size check first, so a resumable partial download never pays for a full hash.
    let Some(dest) = fs.stat(&pre.rel_path)? else {
        return Ok(false);
    };
    if dest.fingerprint.size != pre.size {
        return Ok(false);
    }
    let Ok(snap) = fs.snapshot(&pre.rel_path, OpId(op_id_num as u64)) else {
        return Ok(false);
    };
    let hashed = fs.hash_snapshot(&snap);
    let _ = fs.discard_snapshot(&snap);
    let (size, sha256, md5) = hashed?;
    let dest_is_new = match (&pre.expected_sha256, &pre.expected_md5) {
        (Some(expected), _) => expected.eq_ignore_ascii_case(&sha256),
        (None, Some(expected)) => expected.eq_ignore_ascii_case(&md5),
        (None, None) => false,
    };
    // A staged file that is itself the verified download was never swapped: normal recovery.
    if !dest_is_new || verify_staged(pre, fs, staged).is_ok() {
        return Ok(false);
    }
    // The old version stays where the swap left it (op ids are never reused, and nothing sweeps
    // the staging folder): it is recorded as held, or restored as a conflicted copy.
    let displaced = crate::types::Held {
        op: staged.op,
        path: staged.path.clone(),
        original_path: pre.rel_path.clone(),
    };
    let displaced_commit = prepare_displaced_after_swap(
        ctx,
        pre,
        &displaced,
        true,
        "swap_race_conflict_recovered",
        "replaced_version_recovered",
        JD_SWAP_INTERRUPTED,
        fs,
    )?;
    fs.make_durable(&[parent_dir_item(&pre.rel_path), DurableItem::StagingDir])?;
    commit_displaced_after_swap(ctx, account_id, pre, &displaced_commit, db)?;
    commit_download_synced(
        ctx,
        account_id,
        pre,
        dest.fingerprint,
        size,
        sha256,
        md5,
        op_id_num,
        db,
    )?;
    Ok(true)
}

/// When a download or stub write puts back a synced file that was deleted on this Mac, the
/// activity entry says why, so a file that "came back" explains itself.
fn restore_note(
    ctx: &PlanContext,
    account_id: &AccountId,
    file_id: &FileId,
    db: &StateDb,
) -> Result<Option<FixedDetail>, ExecError> {
    if db.get_synced_node(account_id, file_id)?.is_none() {
        return Ok(None);
    }
    Ok(Some(if ctx.sync_mode == ProfileSyncMode::ReadOnly {
        JD_RESTORE_READ_ONLY
    } else {
        JD_RESTORE_NOT_TRASHABLE
    }))
}

struct EditBeatDeleteConflict {
    file_id: FileId,
    restored_local_id: LocalFileId,
    revision_id: RevisionId,
    rel_path: RelPath,
    size: u64,
}

#[allow(clippy::too_many_arguments)]
fn prepare_download_commit_row(
    ctx: &PlanContext,
    account_id: &AccountId,
    pre: &DownloadPreconditions,
    fp: crate::types::Fingerprint,
    size: u64,
    sha256: String,
    md5: String,
    op_id_num: i64,
    db: &StateDb,
) -> Result<(DownloadCommitBatchItem, Option<EditBeatDeleteConflict>), ExecError> {
    let restored = if pre.is_replace || pre.conflict_side {
        None
    } else {
        restore_note(ctx, account_id, &pre.file_id, db)?
    };
    // Deleted here while edited on Drive: the edit won, so tell the user and offer
    // "Delete again" (#173). Read Only and not-yours restores have no choice to offer.
    let edit_beat_delete = restored.is_some()
        && ctx.sync_mode == ProfileSyncMode::ReadWrite
        && db
            .get_synced_node(account_id, &pre.file_id)?
            .is_some_and(|base| {
                let differs = |new: &str, old: &Option<String>| {
                    !new.is_empty() && old.as_ref().is_some_and(|o| !o.eq_ignore_ascii_case(new))
                };
                base.revision_id
                    .as_ref()
                    .is_some_and(|r| *r != pre.revision_id)
                    || differs(&sha256, &base.content_sha256)
                    || differs(&md5, &base.content_md5)
            });
    let restored_local_id = fp.local_file_id.clone();
    let item = DownloadCommitBatchItem {
        synced: SyncedNodeRow {
            account_id: account_id.clone(),
            file_id: pre.file_id.clone(),
            local_file_id: fp.local_file_id,
            agreed_parent_file_id: pre.parent_file_id.clone(),
            agreed_drive_name: pre.drive_name.clone(),
            agreed_local_name: pre.local_name.clone(),
            name_key: pre.name_key.clone(),
            is_stub: false,
            was_disambiguated: pre.was_disambiguated,
            content_sha256: (!sha256.is_empty()).then_some(sha256),
            content_md5: (!md5.is_empty()).then_some(md5),
            revision_id: Some(pre.revision_id.clone()),
            size,
            mtime_nanos: fp.mtime_nanos,
        },
        op_id: op_id_num,
        action: match (pre.is_replace, restored) {
            (true, _) => "download_replace",
            (false, Some(_)) => "restore_deleted",
            (false, None) => "download_new",
        },
        rel_path: pre.rel_path.clone(),
        size,
        detail: restored.map(|d| d.text),
        detail_message: restored.map(FixedDetail::message),
    };
    let conflict = edit_beat_delete.then(|| EditBeatDeleteConflict {
        file_id: pre.file_id.clone(),
        restored_local_id,
        revision_id: pre.revision_id.clone(),
        rel_path: pre.rel_path.clone(),
        size,
    });
    Ok((item, conflict))
}

fn record_edit_beat_delete_conflict(
    ctx: &PlanContext,
    account_id: &AccountId,
    conflict: &EditBeatDeleteConflict,
    db: &StateDb,
) -> Result<(), ExecError> {
    // The restored file is the "copy": Delete again holds it and trashes it on Drive.
    db.record_conflict_full(
        account_id,
        &conflict.file_id,
        Some(&conflict.file_id),
        Some(&conflict.restored_local_id),
        "edit_vs_delete",
        None,
        None,
        Some(&conflict.revision_id),
        ctx.now,
    )?;
    db.record_activity_localized(
        account_id,
        ctx.now,
        "conflict_edit_vs_delete",
        Some(&conflict.file_id),
        Some(&conflict.rel_path),
        Some(conflict.size),
        "conflict",
        Some("deleted on this Mac but edited on Drive: the edit was kept"),
        Some(&JD_EDIT_BEAT_DELETE.message()),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn commit_download_synced(
    ctx: &PlanContext,
    account_id: &AccountId,
    pre: &DownloadPreconditions,
    fp: crate::types::Fingerprint,
    size: u64,
    sha256: String,
    md5: String,
    op_id_num: i64,
    db: &StateDb,
) -> Result<(), ExecError> {
    let (item, conflict) =
        prepare_download_commit_row(ctx, account_id, pre, fp, size, sha256, md5, op_id_num, db)?;
    db.commit_downloads_batch(account_id, ctx.now, &[item])?;
    if let Some(c) = conflict {
        record_edit_beat_delete_conflict(ctx, account_id, &c, db)?;
    }
    Ok(())
}

/// Finds the file a `swapped` download installed (#503). With its journaled local ID: where that
/// ID is now (still at its path, or renamed or moved since), else whatever is at the path, which an
/// app that saves by replacing the file gave a new ID. Without one (an older row): the path.
fn locate_installed(
    pre: &DownloadPreconditions,
    fs: &dyn LocalFs,
) -> Result<Option<crate::types::Entry>, ExecError> {
    let at_path = fs.stat(&pre.rel_path)?;
    let Some(inst) = &pre.installed else {
        return Ok(at_path);
    };
    if at_path
        .as_ref()
        .is_some_and(|e| e.fingerprint.local_file_id == inst.local_file_id)
    {
        return Ok(at_path);
    }
    // shortcut: a full scan, but only after a kill between an install and its record.
    let moved = fs
        .scan(&RelPath::root(), Depth::Infinite)
        .ok()
        .and_then(|scan| {
            scan.entries.into_iter().find(|e| {
                e.kind == EntryKind::File && e.fingerprint.local_file_id == inst.local_file_id
            })
        });
    Ok(moved.or(at_path))
}

/// Errors that end launch recovery and leave every remaining journal row, resumable session,
/// snapshot and staged file for the next launch: a pause or preemption (`Interrupted`), and a
/// revoked sign-in (`AuthRevoked`), which the agent turns into `auth_revoked_paused` (#250).
fn recovery_must_stop(err: &RemoteError) -> bool {
    matches!(err, RemoteError::Interrupted | RemoteError::AuthRevoked)
}

/// Crash-recovery routine run on agent launch before planning any new work.
///
/// Inspects every unfinished `op_journal` row against real filesystem state:
/// - `planned` -> drop row so planner re-evaluates fresh preconditions.
/// - `staging` -> if remote revision still matches, keep staging for resume; else discard staging.
/// - `verified` -> verify staged file hash and install if destination precondition still holds.
/// - `swapped` -> verify destination on disk matches expected hash and finish DB commit (and inspect
///   any displaced held file so a swap-race edit is never lost even across a crash!).
pub async fn recover_on_launch<R: RemoteProvider>(
    ctx: &PlanContext,
    account_id: &AccountId,
    db: &StateDb,
    fs: &dyn LocalFs,
    remote: &R,
) -> Result<u64, ExecError> {
    let pending = db.list_pending_journal_ops(account_id)?;
    let mut recovered = 0u64;

    for row in pending {
        if row.op_type == "resolve_conflict" {
            // Unfinished conflict resolution: drop stale journal row so the conflict stays open
            // for safe re-evaluation with fresh preconditions.
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        if row.op_type == "hold_local" {
            // Moved to Holding but maybe not recorded: record it, so it is listed, restorable
            // and expires like any held item (#188).
            if let (Ok(pre), Some(path)) = (
                serde_json::from_str::<HoldLocalPreconditions>(&row.preconditions_json),
                fs.held_at(OpId(row.op_id as u64)),
            ) {
                fs.make_durable(&[parent_dir_item(&pre.rel_path), DurableItem::HoldingDir])?;
                let held_path = path.display().to_string();
                let recorded = db
                    .list_held_items(account_id)?
                    .iter()
                    .any(|h| h.held_path == held_path);
                if !recorded {
                    // shortcut: an edit saved into Holding before this recovery counts as what
                    // was held; only later edits are noticed (#276).
                    let content_stamp = crate::holding::held_stamp(
                        fs,
                        &crate::types::Held {
                            op: OpId(row.op_id as u64),
                            path: path.clone(),
                            original_path: pre.rel_path.clone(),
                        },
                    )
                    .ok()
                    .flatten();
                    db.record_held_item(&HeldItemRow {
                        id: 0,
                        account_id: account_id.clone(),
                        file_id: row.file_id.clone(),
                        original_rel_path: pre.rel_path,
                        held_path,
                        reason: pre.reason,
                        reason_message: None,
                        size_bytes: pre.size,
                        held_at: pre.held_at,
                        expires_at: pre.held_at
                            + SignedDuration::from_hours(HOLDING_RETENTION_DAYS * 24),
                        content_stamp,
                    })?;
                }
                if let Some(fid) = &row.file_id {
                    db.delete_synced_node(account_id, fid)?;
                }
            }
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        if row.op_type == "trash_remote" {
            if let Ok(pre) =
                serde_json::from_str::<TrashRemotePreconditions>(&row.preconditions_json)
            {
                match remote.metadata(&pre.file_id).await {
                    Ok(item) if item.trashed => {
                        let feed = db.resolve_remote_feed_id(
                            account_id,
                            Some(&item.id),
                            item.parent_id.as_ref(),
                        )?;
                        db.upsert_remote_node(account_id, &feed, &item, None)?;
                        db.delete_synced_node(account_id, &pre.file_id)?;
                        let _ = db.delete_selection_rule(account_id, &pre.file_id);
                    }
                    Err(RemoteError::NotFound(_)) => {
                        db.delete_synced_node(account_id, &pre.file_id)?;
                        let _ = db.delete_selection_rule(account_id, &pre.file_id);
                    }
                    Err(e) if recovery_must_stop(&e) => {
                        return Err(ExecError::Remote(e));
                    }
                    _ => {}
                }
            }
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        if row.op_type == "create_remote_dir" {
            if let Ok(pre) = serde_json::from_str::<CreateDirPreconditions>(&row.preconditions_json)
            {
                match remote.metadata(&pre.reserved_file_id).await {
                    Ok(item) if !item.trashed => {
                        let feed = db.resolve_remote_feed_id(
                            account_id,
                            Some(&item.id),
                            Some(&pre.parent_file_id),
                        )?;
                        db.upsert_remote_node(account_id, &feed, &item, None)?;
                        let slot_occupied = db
                            .synced_slot_holder(account_id, &pre.parent_file_id, &pre.name_key)?
                            .is_some_and(|holder| holder != item.id);
                        if !slot_occupied {
                            db.upsert_synced_node(&SyncedNodeRow {
                                account_id: account_id.clone(),
                                file_id: item.id.clone(),
                                local_file_id: pre.local_file_id,
                                agreed_parent_file_id: Some(pre.parent_file_id.clone()),
                                agreed_drive_name: item.name,
                                agreed_local_name: pre.local_name,
                                name_key: pre.name_key,
                                is_stub: false,
                                was_disambiguated: false,
                                content_sha256: None,
                                content_md5: None,
                                revision_id: None,
                                size: 0,
                                mtime_nanos: 0,
                            })?;
                            ensure_included_if_parent_excluded(
                                db,
                                account_id,
                                &ctx.root_folder_id,
                                &pre.parent_file_id,
                                &item.id,
                            )?;
                        }
                    }
                    Err(e) if recovery_must_stop(&e) => {
                        return Err(ExecError::Remote(e));
                    }
                    _ => {}
                }
            }
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        if row.op_type == "move_remote" {
            // A move or rename sent to Drive but maybe not recorded: if Drive shows it, record it,
            // so a later local rename is an ordinary rename and not a rename on both sides (#503).
            if let Ok(pre) =
                serde_json::from_str::<MoveRemotePreconditions>(&row.preconditions_json)
            {
                match remote.metadata(&pre.file_id).await {
                    Ok(item)
                        if !item.trashed
                            && item.name == pre.new_drive_name
                            && item
                                .parent_id
                                .as_ref()
                                .is_none_or(|p| *p == pre.new_parent_file_id) =>
                    {
                        if let Some(mut synced) = db.get_synced_node(account_id, &pre.file_id)? {
                            let feed = db.resolve_remote_feed_id(
                                account_id,
                                Some(&pre.new_parent_file_id),
                                Some(&item.id),
                            )?;
                            db.upsert_remote_node(account_id, &feed, &item, None)?;
                            synced.agreed_parent_file_id = Some(pre.new_parent_file_id);
                            synced.agreed_drive_name = item.name;
                            synced.agreed_local_name = pre.new_local_name;
                            synced.name_key = pre.name_key;
                            synced.was_disambiguated = false;
                            db.upsert_synced_node(&synced)?;
                        }
                    }
                    Err(e) if recovery_must_stop(&e) => {
                        return Err(ExecError::Remote(e));
                    }
                    Err(e) if is_retryable_remote_err(&e) => continue,
                    _ => {}
                }
            }
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        if row.op_type == "upload_new" {
            if let Ok(pre) = serde_json::from_str::<UploadNewPreconditions>(&row.preconditions_json)
            {
                match remote.metadata(&pre.reserved_file_id).await {
                    Ok(item)
                        if !item.trashed
                            && meta_matches_hashes(
                                &item,
                                &pre.snapshot_sha256,
                                &pre.snapshot_md5,
                            ) =>
                    {
                        // Upload succeeded remotely before reply was lost -> commit with ZERO duplicate!
                        let feed = db.resolve_remote_feed_id(
                            account_id,
                            Some(&item.id),
                            Some(&pre.parent_file_id),
                        )?;
                        db.upsert_remote_node(account_id, &feed, &item, None)?;
                        ensure_included_if_parent_excluded(
                            db,
                            account_id,
                            &ctx.root_folder_id,
                            &pre.parent_file_id,
                            &item.id,
                        )?;
                        db.upsert_synced_node(&SyncedNodeRow {
                            account_id: account_id.clone(),
                            file_id: item.id.clone(),
                            local_file_id: pre.local_file_id,
                            agreed_parent_file_id: Some(pre.parent_file_id),
                            agreed_drive_name: item.name,
                            agreed_local_name: pre.local_name,
                            name_key: pre.name_key,
                            is_stub: false,
                            was_disambiguated: false,
                            content_sha256: Some(pre.snapshot_sha256),
                            content_md5: Some(pre.snapshot_md5),
                            revision_id: item.head_revision_id,
                            size: pre.snapshot_size,
                            mtime_nanos: pre.snapshot_mtime_nanos,
                        })?;
                        db.record_activity_localized(
                            account_id,
                            ctx.now,
                            "upload_new_recovered",
                            Some(&item.id),
                            Some(&pre.rel_path),
                            Some(pre.snapshot_size),
                            "ok",
                            Some("verified idempotent upload after lost reply"),
                            Some(&JD_UPLOAD_NEW_RECOVERED.message()),
                        )?;
                    }
                    Err(e) if recovery_must_stop(&e) => {
                        return Err(ExecError::Remote(e));
                    }
                    Err(e) if is_retryable_remote_err(&e) => {
                        // Offline or transient blip on launch: keep session URI, snapshot, and journal row!
                        continue;
                    }
                    _ => {
                        // Not yet committed on Drive: if we have a persisted resumable session URI
                        // in the journal and the snapshot is still present, resume it!
                        if let (Some(uri), Some(sp)) =
                            (resumable_session_uri(&row), row.staging_path.as_deref())
                        {
                            let snap = crate::types::Snapshot {
                                op: OpId(row.op_id as u64),
                                path: PathBuf::from(sp),
                                fingerprint: Fingerprint {
                                    local_file_id: pre.local_file_id.clone(),
                                    size: pre.snapshot_size,
                                    mtime_nanos: pre.snapshot_mtime_nanos,
                                },
                            };
                            let req = UploadRequest {
                                target: UploadTarget::Create {
                                    reserved_id: pre.reserved_file_id.clone(),
                                    parent_id: pre.parent_file_id.clone(),
                                    name: pre.drive_name.clone(),
                                    mime_type: None,
                                },
                                snapshot: snap,
                                size: pre.snapshot_size,
                            };
                            let resume = UploadSession {
                                session_uri: uri,
                                uploaded_bytes: 0,
                            };
                            // Keep the resumed session in the journal, so another crash resumes it.
                            let journal = DbSessionJournal::new(db, row.clone());
                            let uploaded =
                                match remote.upload(&req, fs, Some(&resume), &journal).await {
                                    // 409: the reserved ID already exists, so the upload landed
                                    // before the crash. Commit it if it is our content (#126).
                                    Err(RemoteError::Conflict(_)) => {
                                        match remote.metadata(&pre.reserved_file_id).await {
                                            Ok(item)
                                                if meta_matches_hashes(
                                                    &item,
                                                    &pre.snapshot_sha256,
                                                    &pre.snapshot_md5,
                                                ) =>
                                            {
                                                Ok(item)
                                            }
                                            Ok(_) => Err(RemoteError::Conflict(
                                                "reserved ID holds other content".into(),
                                            )),
                                            Err(e) => Err(e),
                                        }
                                    }
                                    other => other,
                                };
                            match uploaded {
                                Ok(item) => {
                                    let feed = db.resolve_remote_feed_id(
                                        account_id,
                                        Some(&item.id),
                                        Some(&pre.parent_file_id),
                                    )?;
                                    db.upsert_remote_node(account_id, &feed, &item, None)?;
                                    db.upsert_synced_node(&SyncedNodeRow {
                                        account_id: account_id.clone(),
                                        file_id: item.id.clone(),
                                        local_file_id: pre.local_file_id,
                                        agreed_parent_file_id: Some(pre.parent_file_id.clone()),
                                        agreed_drive_name: item.name,
                                        agreed_local_name: pre.local_name,
                                        name_key: pre.name_key,
                                        is_stub: false,
                                        was_disambiguated: false,
                                        content_sha256: Some(pre.snapshot_sha256),
                                        content_md5: Some(pre.snapshot_md5),
                                        revision_id: item.head_revision_id,
                                        size: pre.snapshot_size,
                                        mtime_nanos: pre.snapshot_mtime_nanos,
                                    })?;
                                    ensure_included_if_parent_excluded(
                                        db,
                                        account_id,
                                        &ctx.root_folder_id,
                                        &pre.parent_file_id,
                                        &item.id,
                                    )?;
                                    db.record_activity_localized(
                                        account_id,
                                        ctx.now,
                                        "upload_new_resumed",
                                        Some(&item.id),
                                        Some(&pre.rel_path),
                                        Some(pre.snapshot_size),
                                        "ok",
                                        Some("resumed upload from persisted session URI"),
                                        Some(&JD_UPLOAD_NEW_RESUMED.message()),
                                    )?;
                                }
                                Err(e) if recovery_must_stop(&e) => {
                                    return Err(ExecError::Remote(e));
                                }
                                Err(e) if is_retryable_remote_err(&e) => {
                                    // Still offline / transient error: preserve session URI, snapshot, and journal row!
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
            }
            if let Some(sp) = row.staging_path {
                let _ = fs.discard_snapshot(&crate::types::Snapshot {
                    op: OpId(row.op_id as u64),
                    path: PathBuf::from(sp),
                    fingerprint: Fingerprint {
                        local_file_id: LocalFileId(Vec::new()),
                        size: 0,
                        mtime_nanos: 0,
                    },
                });
            }
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        if row.op_type == "upload_update" {
            if let Ok(pre) =
                serde_json::from_str::<UploadUpdatePreconditions>(&row.preconditions_json)
            {
                match remote.metadata(&pre.file_id).await {
                    Ok(item)
                        if !item.trashed
                            && meta_matches_hashes(
                                &item,
                                &pre.snapshot_sha256,
                                &pre.snapshot_md5,
                            ) =>
                    {
                        recover_missed_revisions(
                            ctx.now,
                            ctx.volume_rules.max_name_bytes,
                            account_id,
                            &pre.file_id,
                            &pre.rel_path,
                            pre.base_revision_id.as_ref(),
                            item.head_revision_id.as_ref(),
                            db,
                            fs,
                            remote,
                        )
                        .await?;
                        let feed = db.resolve_remote_feed_id(
                            account_id,
                            Some(&item.id),
                            pre.parent_file_id.as_ref().or(item.parent_id.as_ref()),
                        )?;
                        db.upsert_remote_node(account_id, &feed, &item, None)?;
                        db.upsert_synced_node(&SyncedNodeRow {
                            account_id: account_id.clone(),
                            file_id: item.id.clone(),
                            local_file_id: pre.local_file_id,
                            agreed_parent_file_id: pre.parent_file_id,
                            agreed_drive_name: item.name,
                            agreed_local_name: pre.local_name,
                            name_key: pre.name_key,
                            is_stub: false,
                            was_disambiguated: pre.was_disambiguated,
                            content_sha256: Some(pre.snapshot_sha256),
                            content_md5: Some(pre.snapshot_md5),
                            revision_id: item.head_revision_id,
                            size: pre.snapshot_size,
                            mtime_nanos: pre.snapshot_mtime_nanos,
                        })?;
                    }
                    Ok(item) if item.trashed => {
                        // Trashed on Drive since the drop: never write into it. Record the trash and
                        // leave the synced row, so the planner raises edit-vs-delete (#251). The
                        // snapshot and journal row go below.
                        let feed = db.resolve_remote_feed_id(
                            account_id,
                            Some(&item.id),
                            pre.parent_file_id.as_ref().or(item.parent_id.as_ref()),
                        )?;
                        db.upsert_remote_node(account_id, &feed, &item, None)?;
                    }
                    Err(RemoteError::NotFound(_)) => {
                        // Gone from Drive: nothing to resume into. The synced row stays for the planner.
                    }
                    Err(e) if recovery_must_stop(&e) => {
                        return Err(ExecError::Remote(e));
                    }
                    Err(e) if is_retryable_remote_err(&e) => {
                        // Offline or transient blip on launch: keep session URI, snapshot, and journal row!
                        continue;
                    }
                    _ => {
                        // Not yet committed on Drive: if we have a persisted resumable session URI
                        // in the journal and the snapshot is still present, resume it!
                        if let (Some(uri), Some(sp)) =
                            (resumable_session_uri(&row), row.staging_path.as_deref())
                        {
                            let snap = crate::types::Snapshot {
                                op: OpId(row.op_id as u64),
                                path: PathBuf::from(sp),
                                fingerprint: Fingerprint {
                                    local_file_id: pre.local_file_id.clone(),
                                    size: pre.snapshot_size,
                                    mtime_nanos: pre.snapshot_mtime_nanos,
                                },
                            };
                            let req = UploadRequest {
                                target: UploadTarget::Update {
                                    file_id: pre.file_id.clone(),
                                    expected_head_rev: pre.base_revision_id.clone(),
                                    mime_type: db
                                        .get_remote_node(account_id, &pre.file_id)?
                                        .map(|r| r.mime_type),
                                },
                                snapshot: snap,
                                size: pre.snapshot_size,
                            };
                            let resume = UploadSession {
                                session_uri: uri,
                                uploaded_bytes: 0,
                            };
                            let journal = DbSessionJournal::new(db, row.clone());
                            match remote.upload(&req, fs, Some(&resume), &journal).await {
                                Ok(item) => {
                                    recover_missed_revisions(
                                        ctx.now,
                                        ctx.volume_rules.max_name_bytes,
                                        account_id,
                                        &pre.file_id,
                                        &pre.rel_path,
                                        pre.base_revision_id.as_ref(),
                                        item.head_revision_id.as_ref(),
                                        db,
                                        fs,
                                        remote,
                                    )
                                    .await?;
                                    let feed = db.resolve_remote_feed_id(
                                        account_id,
                                        Some(&item.id),
                                        pre.parent_file_id.as_ref().or(item.parent_id.as_ref()),
                                    )?;
                                    db.upsert_remote_node(account_id, &feed, &item, None)?;
                                    db.upsert_synced_node(&SyncedNodeRow {
                                        account_id: account_id.clone(),
                                        file_id: item.id.clone(),
                                        local_file_id: pre.local_file_id,
                                        agreed_parent_file_id: pre.parent_file_id,
                                        agreed_drive_name: item.name,
                                        agreed_local_name: pre.local_name,
                                        name_key: pre.name_key,
                                        is_stub: false,
                                        was_disambiguated: pre.was_disambiguated,
                                        content_sha256: Some(pre.snapshot_sha256),
                                        content_md5: Some(pre.snapshot_md5),
                                        revision_id: item.head_revision_id,
                                        size: pre.snapshot_size,
                                        mtime_nanos: pre.snapshot_mtime_nanos,
                                    })?;
                                    db.record_activity_localized(
                                        account_id,
                                        ctx.now,
                                        "upload_update_resumed",
                                        Some(&item.id),
                                        Some(&pre.rel_path),
                                        Some(pre.snapshot_size),
                                        "ok",
                                        Some("resumed upload update from persisted session URI"),
                                        Some(&JD_UPLOAD_UPDATE_RESUMED.message()),
                                    )?;
                                }
                                Err(e) if recovery_must_stop(&e) => {
                                    return Err(ExecError::Remote(e));
                                }
                                Err(e) if is_retryable_remote_err(&e) => {
                                    // Still offline / transient error: preserve session URI, snapshot, and journal row!
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
            }
            if let Some(sp) = row.staging_path {
                let _ = fs.discard_snapshot(&crate::types::Snapshot {
                    op: OpId(row.op_id as u64),
                    path: PathBuf::from(sp),
                    fingerprint: Fingerprint {
                        local_file_id: LocalFileId(Vec::new()),
                        size: 0,
                        mtime_nanos: 0,
                    },
                });
            }
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        }

        let Ok(pre) = serde_json::from_str::<DownloadPreconditions>(&row.preconditions_json) else {
            db.remove_journal_op(row.op_id)?;
            recovered += 1;
            continue;
        };

        match row.state.as_str() {
            "planned" => {
                db.remove_journal_op(row.op_id)?;
                recovered += 1;
            }
            "staging" => {
                let staged = Staged {
                    op: OpId(row.op_id as u64),
                    path: PathBuf::from(row.staging_path.clone().unwrap_or_default()),
                };
                if recover_interrupted_swap(ctx, account_id, &pre, &staged, row.op_id, db, fs)? {
                    recovered += 1;
                    continue;
                }
                // Check if remote revision still matches; keep partial staging if offline/transient.
                let rev_still_matches = match remote.metadata(&pre.file_id).await {
                    Ok(meta) => meta.head_revision_id.as_ref() == Some(&pre.revision_id),
                    Err(e) if recovery_must_stop(&e) => {
                        return Err(ExecError::Remote(e));
                    }
                    Err(e) if is_retryable_remote_err(&e) => continue,
                    Err(_) => false,
                };
                if !rev_still_matches {
                    let _ = fs.discard_staged(&staged);
                    db.remove_journal_op(row.op_id)?;
                } else {
                    // Resume download from existing staged offset (avoid HTTP 416 if already complete).
                    // A staging file that is gone (cleaned up, never flushed) restarts at 0 (#138).
                    let (staged, mut offset) = match fs.staged_len(&staged) {
                        Ok(len) => (staged, len),
                        Err(FsError::NotFound) => (fs.open_staging(OpId(row.op_id as u64))?, 0),
                        Err(e) => return Err(e.into()),
                    };
                    if offset > pre.size {
                        let _ = fs.discard_staged(&staged);
                        let _ = fs.open_staging(OpId(row.op_id as u64))?;
                        offset = 0;
                    }
                    if offset < pre.size || (pre.size == 0 && offset == 0) {
                        remote
                            .download(&pre.file_id, &pre.revision_id, offset, fs, &staged)
                            .await?;
                    }
                    let Ok((size, sha256, md5)) = verify_staged(&pre, fs, &staged) else {
                        // Corrupted staged bytes: discard staging & drop op so planner retries cleanly.
                        let _ = fs.discard_staged(&staged);
                        db.remove_journal_op(row.op_id)?;
                        recovered += 1;
                        continue;
                    };
                    let staged_row = OpJournalRow {
                        staging_path: Some(staged.path.display().to_string()),
                        ..row.clone()
                    };
                    recover_install(
                        ctx,
                        account_id,
                        pre,
                        &staged,
                        &staged_row,
                        (size, sha256, md5),
                        JD_STAGING_RECOVERY_SWAP,
                        db,
                        fs,
                    )?;
                }
                recovered += 1;
            }
            "verified" => {
                let staged = Staged {
                    op: OpId(row.op_id as u64),
                    path: PathBuf::from(row.staging_path.clone().unwrap_or_default()),
                };
                if recover_interrupted_swap(ctx, account_id, &pre, &staged, row.op_id, db, fs)? {
                    recovered += 1;
                    continue;
                }
                if let Ok(verified) = verify_staged(&pre, fs, &staged) {
                    recover_install(
                        ctx,
                        account_id,
                        pre,
                        &staged,
                        &row,
                        verified,
                        JD_VERIFIED_RECOVERY_SWAP,
                        db,
                        fs,
                    )?;
                } else {
                    let _ = fs.discard_staged(&staged);
                    db.remove_journal_op(row.op_id)?;
                }
                recovered += 1;
            }
            "swapped" => {
                // Destination already replaced on disk before crash; inspect destination + displaced file.
                if let Some(entry) = locate_installed(&pre, fs)? {
                    let mut dirs_synced = false;
                    if let Some(disp_path) = &pre.displaced_path {
                        let held = crate::types::Held {
                            op: OpId(row.op_id as u64),
                            path: disp_path.clone(),
                            original_path: pre.rel_path.clone(),
                        };
                        let in_staging = row
                            .staging_path
                            .as_deref()
                            .is_some_and(|sp| Path::new(sp) == disp_path);
                        if let Ok(displaced_commit) = prepare_displaced_after_swap(
                            ctx,
                            &pre,
                            &held,
                            in_staging,
                            "swap_race_conflict_recovered",
                            "replaced_version_recovered",
                            JD_SWAP_RECOVERED,
                            fs,
                        ) {
                            let mut durable =
                                vec![parent_dir_item(&pre.rel_path), DurableItem::StagingDir];
                            if displaced_commit.needs_holding_dir() {
                                durable.push(DurableItem::HoldingDir);
                            }
                            fs.make_durable(&durable)?;
                            dirs_synced = true;
                            let _ = commit_displaced_after_swap(
                                ctx,
                                account_id,
                                &pre,
                                &displaced_commit,
                                db,
                            );
                        }
                    }
                    // Hash the installed file on disk so MD5-only Drive files get their real SHA-256
                    // (never an empty string that causes endless re-sync loops), and commit it
                    // only if it is still the downloaded revision (#126). A file edited after the
                    // swap, or one that can't be read, is left for the planner, which sees a
                    // local edit against a Drive change and keeps both.
                    let hashed = fs
                        .snapshot(&entry.rel_path, OpId(row.op_id as u64))
                        .and_then(|snap| {
                            let hashed = fs.hash_snapshot(&snap);
                            let _ = fs.discard_snapshot(&snap);
                            hashed
                        });
                    let verified = hashed.ok().filter(|(sz, sha, md5)| {
                        let no_hash = pre.expected_sha256.is_none() && pre.expected_md5.is_none();
                        (pre.size == 0 || *sz == pre.size)
                            && (no_hash
                                || matches_expected_base(
                                    sha,
                                    md5,
                                    pre.expected_sha256.as_deref(),
                                    pre.expected_md5.as_deref(),
                                ))
                    });
                    // Changed since the install (#503): the journal proves this is the file the
                    // agent installed, so record the downloaded version as its base and let the
                    // planner upload the change; never with no proof (an older journal row).
                    let adopted = match (&pre.installed, verified) {
                        (_, Some(v)) => Some((entry.fingerprint.clone(), v)),
                        (Some(inst), None) if entry.kind == EntryKind::File => Some((
                            Fingerprint {
                                local_file_id: entry.fingerprint.local_file_id.clone(),
                                size: inst.size,
                                mtime_nanos: inst.mtime_nanos,
                            },
                            (
                                inst.size,
                                pre.expected_sha256.clone().unwrap_or_default(),
                                pre.expected_md5.clone().unwrap_or_default(),
                            ),
                        )),
                        (_, None) => None,
                    };
                    let Some((base_fp, (actual_size, sha, md5))) = adopted else {
                        db.remove_journal_op(row.op_id)?;
                        db.record_activity_localized(
                            account_id,
                            ctx.now,
                            "download_recovery_mismatch",
                            Some(&pre.file_id),
                            Some(&pre.rel_path),
                            None,
                            "skipped",
                            Some("file changed after the interrupted download; not recorded as the Drive version"),
                            Some(&JD_DOWNLOAD_RECOVERY_MISMATCH.message()),
                        )?;
                        recovered += 1;
                        continue;
                    };
                    if !dirs_synced {
                        fs.make_durable(&[
                            parent_dir_item(&pre.rel_path),
                            DurableItem::StagingDir,
                        ])?;
                    }
                    commit_download_synced(
                        ctx,
                        account_id,
                        &pre,
                        base_fp,
                        actual_size,
                        sha,
                        md5,
                        row.op_id,
                        db,
                    )?;
                } else {
                    db.remove_journal_op(row.op_id)?;
                }
                recovered += 1;
            }
            "partial" => {
                // Replacement stopped midway (e.g. Windows ReplaceFileW or interrupted swap):
                // inspect destination & staged file by hash without removing anything until verified.
                if let Some(entry) = fs.stat(&pre.rel_path)? {
                    if let Ok(snap) = fs.snapshot(&pre.rel_path, OpId(row.op_id as u64)) {
                        if let Ok((sz, sha, md5)) = fs.hash_snapshot(&snap) {
                            let matches_target = pre
                                .expected_sha256
                                .as_deref()
                                .map(|e| e.eq_ignore_ascii_case(&sha))
                                .or_else(|| {
                                    pre.expected_md5
                                        .as_deref()
                                        .map(|e| e.eq_ignore_ascii_case(&md5))
                                })
                                .unwrap_or(false);
                            if matches_target {
                                fs.make_durable(&[parent_dir_item(&pre.rel_path)])?;
                                commit_download_synced(
                                    ctx,
                                    account_id,
                                    &pre,
                                    entry.fingerprint,
                                    sz,
                                    sha,
                                    md5,
                                    row.op_id,
                                    db,
                                )?;
                            } else {
                                // Destination holds original/modified content; drop journal row so
                                // planner re-evaluates cleanly without deleting any leftover.
                                db.remove_journal_op(row.op_id)?;
                            }
                        } else {
                            db.remove_journal_op(row.op_id)?;
                        }
                        let _ = fs.discard_snapshot(&snap);
                    } else {
                        db.remove_journal_op(row.op_id)?;
                    }
                } else {
                    db.remove_journal_op(row.op_id)?;
                }
                recovered += 1;
            }
            _ => {
                db.remove_journal_op(row.op_id)?;
                recovered += 1;
            }
        }
    }

    Ok(recovered)
}

/// Rebuilds the cached remote index for `feed` after an expired/rejected change token
/// (`InvalidChangeToken`) or periodic reconciliation.
///
/// Invariant: acquires `start_token` **before** calling `list`, upserts every returned item,
/// and **never infers deletions** from the rebuild (and refuses to advance the cursor if
/// `incomplete_search` is true).
pub async fn rebuild_remote_index_no_deletes<R: RemoteProvider>(
    account_id: &AccountId,
    feed: &FeedId,
    watcher_token: Option<&str>,
    now: Timestamp,
    db: &StateDb,
    remote: &R,
) -> Result<u64, ExecError> {
    relist_feed(account_id, feed, watcher_token, now, db, remote)
        .await
        .map(|(total, _)| total)
}

/// [`rebuild_remote_index_no_deletes`], also returning whether the listing was complete.
async fn relist_feed<R: RemoteProvider>(
    account_id: &AccountId,
    feed: &FeedId,
    watcher_token: Option<&str>,
    now: Timestamp,
    db: &StateDb,
    remote: &R,
) -> Result<(u64, bool), ExecError> {
    let start_tok = remote.start_token(feed).await?;
    let mut page_tok = None;
    let mut total = 0u64;
    let mut incomplete = false;
    let listing_gen = now.as_second();

    loop {
        let page = remote.list(feed, page_tok.as_ref()).await?;
        if page.incomplete_search {
            incomplete = true;
        }
        total +=
            db.upsert_remote_nodes_batch(account_id, feed, &page.items, Some(listing_gen))? as u64;
        if let Some(next) = page.next_page_token {
            page_tok = Some(next);
        } else {
            break;
        }
    }

    if !incomplete {
        db.save_cursor(account_id, feed, &start_tok, watcher_token)?;
    }
    db.record_activity_localized(
        account_id,
        now,
        "index_rebuilt",
        None,
        None,
        None,
        if incomplete { "incomplete" } else { "ok" },
        Some(&format!(
            "rebuilt remote index ({total} items, zero inferred deletes)"
        )),
        Some(&LocalizedMessage::new(JOURNAL_INDEX_REBUILT).with_arg("total", total)),
    )?;
    Ok((total, !incomplete))
}

/// Pulls incremental Drive `changes.list` pages for `feed` from the saved cursor and applies
/// each page + cursor atomically via [`StateDb::apply_change_page_tx`]. If no cursor exists yet
/// or Drive rejects the saved cursor with [`RemoteError::InvalidChangeToken`], falls back to
/// [`rebuild_remote_index_no_deletes`] (zero inferred deletes). Returns the number of applied
/// change events (or rebuilt items on fallback).
pub async fn poll_feed_changes<R: RemoteProvider>(
    account_id: &AccountId,
    feed: &FeedId,
    watcher_token: Option<&str>,
    echo: Option<&EchoTracker>,
    now: Timestamp,
    db: &StateDb,
    remote: &R,
) -> Result<usize, ExecError> {
    pull_feed_changes(account_id, feed, watcher_token, echo, now, db, remote)
        .await
        .map(|(applied, _)| applied)
}

/// How far [`pull_feed_changes`] got.
#[derive(Debug, PartialEq, Eq)]
enum PullEnd {
    /// The local index matches Drive as of now.
    Current,
    /// Stopped early because the user paused or a transfer was preempted.
    Interrupted,
    /// A full re-listing came back incomplete, so no cursor was saved.
    Incomplete,
}

/// [`poll_feed_changes`], also reporting whether the local index is now current with Drive.
async fn pull_feed_changes<R: RemoteProvider>(
    account_id: &AccountId,
    feed: &FeedId,
    watcher_token: Option<&str>,
    echo: Option<&EchoTracker>,
    now: Timestamp,
    db: &StateDb,
    remote: &R,
) -> Result<(usize, PullEnd), ExecError> {
    let rebuild = async || -> Result<(usize, PullEnd), ExecError> {
        let (count, complete) =
            relist_feed(account_id, feed, watcher_token, now, db, remote).await?;
        let end = if complete {
            PullEnd::Current
        } else {
            PullEnd::Incomplete
        };
        Ok((count as usize, end))
    };
    let Some((mut token, _)) = db.load_cursor(account_id, feed)? else {
        return rebuild().await;
    };

    let mut applied = 0usize;
    loop {
        let page = match remote.changes(feed, &token).await {
            Ok(p) => p,
            Err(RemoteError::InvalidChangeToken) => return rebuild().await,
            Err(RemoteError::Interrupted) => return Ok((applied, PullEnd::Interrupted)),
            Err(e) => return Err(e.into()),
        };

        if let Some(echo) = echo {
            for ch in &page.changes {
                if let Some(ref item) = ch.item
                    && let Some(ref rev) = item.head_revision_id
                {
                    let _ = echo.consume_remote_echo(&item.id, rev);
                }
            }
        }

        let next_tok = page
            .next_page_token
            .as_ref()
            .or(page.new_start_page_token.as_ref());
        applied +=
            db.apply_change_page_tx(account_id, feed, &page.changes, next_tok, watcher_token)?;

        if let Some(next) = page.next_page_token {
            token = next;
        } else {
            break;
        }
    }
    Ok((applied, PullEnd::Current))
}

/// Adaptive polling cadence for Shared Drives:
/// - Active drives (changes observed within 10 min): poll every 30 s.
/// - Quiet drives (no changes for >10 min): poll every 300 s (5 min).
/// - Always polls immediately when `force == true` or never polled before.
pub fn should_poll_shared_drive(
    row: &crate::db::SharedDriveRow,
    now: Timestamp,
    force: bool,
) -> bool {
    if !row.enabled {
        return false;
    }
    if force {
        return true;
    }
    let Some(last_polled) = row.last_polled_at else {
        return true;
    };
    let elapsed_secs = now.duration_since(last_polled).as_secs();
    let is_active = row
        .last_activity_at
        .is_some_and(|act| now.duration_since(act).as_secs() < 600);
    let interval_secs = if is_active { 30 } else { 300 };
    elapsed_secs >= interval_secs
}

/// Discovers Google Shared Drives for `account_id`, registers newly found drives (excluded by
/// default so team drives never download unexpectedly), synthesizes their root folder entries
/// under `root_folder_id`, and marks previously synced drives whose access was revoked so the
/// planner quarantines local copies via `shared_access_revoked`.
pub async fn sync_shared_drives_discovery<R: RemoteProvider>(
    account_id: &AccountId,
    root_folder_id: &FileId,
    now: Timestamp,
    db: &StateDb,
    remote: &R,
) -> Result<Vec<crate::db::SharedDriveRow>, ExecError> {
    let live_drives = remote.list_shared_drives().await?;
    let existing_drives = db.list_shared_drives(account_id)?;
    let existing_rules = db.list_selection_rules(account_id)?;

    let live_ids: std::collections::HashSet<FileId> =
        live_drives.iter().map(|d| d.id.clone()).collect();

    for sd in &live_drives {
        if sd.hidden {
            continue;
        }
        db.upsert_shared_drive(account_id, &sd.id, &sd.name, false)?;
        let feed = FeedId::SharedDrive(sd.id.0.clone());
        let root_item = RemoteItem {
            id: sd.id.clone(),
            parent_id: Some(root_folder_id.clone()),
            name: sd.name.clone(),
            mime_type: crate::stubs::FOLDER_MIME_TYPE.to_string(),
            size: None,
            sha256: None,
            md5: None,
            head_revision_id: None,
            version: None,
            trashed: false,
            created_time: sd.created_time,
            modified_time: sd.created_time,
            can_trash: false,
            can_edit: true,
            owned_by_me: false,
            resource_key: None,
            shortcut_target_id: None,
        };
        db.upsert_remote_node(account_id, &feed, &root_item, None)?;

        // Default new Shared Drives to Exclude so discovering team drives never bulk-downloads.
        if !existing_rules.contains_key(&sd.id) {
            db.set_selection_rule(account_id, &sd.id, SelectionMode::Exclude, None)?;
        }
    }

    // Any previously known Shared Drive that disappeared from `drives.list` had access revoked:
    // mark its items trashed + owned_by_me=false so planner quarantines local copies cleanly.
    for old in &existing_drives {
        if !live_ids.contains(&old.drive_id) {
            let affected = db.mark_shared_drive_revoked(account_id, &old.drive_id)?;
            if affected > 0 {
                db.record_activity_localized(
                    account_id,
                    now,
                    "shared_drive_access_revoked",
                    Some(&old.drive_id),
                    None,
                    None,
                    "quarantined",
                    Some(&format!(
                        "account lost access to Shared Drive '{}' ({affected} item(s) marked for local quarantine)",
                        old.name
                    )),
                    Some(
                        &LocalizedMessage::new(JOURNAL_SHARED_DRIVE_ACCESS_REVOKED)
                            .with_arg("drive", &old.name)
                            .with_arg("items", affected),
                    ),
                )?;
            }
        }
    }

    Ok(db.list_shared_drives(account_id)?)
}

fn verify_staged(
    pre: &DownloadPreconditions,
    fs: &dyn LocalFs,
    staged: &Staged,
) -> Result<(u64, String, String), ExecError> {
    let (size, sha256, md5) = fs.hash_staged(staged)?;
    // 0 means Drive reported no size; the hash checks below still apply.
    if pre.size != 0 && size != pre.size {
        return Err(ExecError::ChecksumMismatch {
            file_id: pre.file_id.clone(),
            expected: format!("{} bytes", pre.size),
            actual: format!("{size} bytes"),
        });
    }
    if let Some(expected) = &pre.expected_sha256
        && !expected.eq_ignore_ascii_case(&sha256)
    {
        return Err(ExecError::ChecksumMismatch {
            file_id: pre.file_id.clone(),
            expected: expected.clone(),
            actual: sha256,
        });
    }
    if pre.expected_sha256.is_none()
        && let Some(expected) = &pre.expected_md5
        && !expected.eq_ignore_ascii_case(&md5)
    {
        return Err(ExecError::ChecksumMismatch {
            file_id: pre.file_id.clone(),
            expected: expected.clone(),
            actual: md5,
        });
    }
    Ok((size, sha256, md5))
}

fn matches_expected_base(
    actual_sha256: &str,
    actual_md5: &str,
    base_sha256: Option<&str>,
    base_md5: Option<&str>,
) -> bool {
    if let Some(expected) = base_sha256 {
        return expected.eq_ignore_ascii_case(actual_sha256);
    }
    if let Some(expected) = base_md5 {
        return expected.eq_ignore_ascii_case(actual_md5);
    }
    false
}

/// Total bytes of the non-folder entries under `path` (what holding a folder occupies).
fn local_tree_size(fs: &dyn LocalFs, path: &RelPath) -> Result<u64, FsError> {
    Ok(fs
        .scan(path, Depth::Infinite)?
        .entries
        .iter()
        .filter(|e| !matches!(e.kind, EntryKind::Directory))
        .map(|e| e.fingerprint.size)
        .sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executor_journal_codes_are_unique_and_complete() {
        let codes = executor_persisted_message_codes();
        let unique: HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len(), "duplicate journal code");
        assert_eq!(codes.len(), 8 + FIXED_DETAIL_CODES.len());
        assert!(codes.iter().all(|c| c.starts_with("journal_")));
        assert!(codes.contains(&JOURNAL_INDEX_REBUILT));
        assert!(codes.contains(&JD_TRASHED_TO_DRIVE.code));
        assert_eq!(JD_SKIP_SYMLINK.message().code, "journal_skip_symlink");
    }

    #[test]
    fn symlink_is_reported_once_per_controller() {
        let c = SyncController::new();
        let link = RelPath::new(vec!["node_modules".into(), ".bin".into(), "esparse".into()]);
        assert!(c.first_symlink_report(&link));
        assert!(!c.first_symlink_report(&link));
        assert!(c.first_symlink_report(&RelPath::new(vec!["other".into()])));
    }

    #[test]
    fn pending_folders_track_and_decrement_live_ops() {
        let root = FileId("root".into());
        let folder_a = FileId("folder-a".into());
        let folder_b = FileId("folder-b".into());
        let ops = vec![
            PlannedOp::DownloadNew {
                file_id: FileId("f1".into()),
                parent_file_id: Some(folder_a.clone()),
                rel_path: RelPath::new(vec!["A".into(), "one.txt".into()]),
                drive_name: "one.txt".into(),
                local_name: "one.txt".into(),
                name_key: "one.txt".into(),
                was_disambiguated: false,
                revision_id: RevisionId("r1".into()),
                expected_sha256: None,
                expected_md5: None,
                size: 10,
                modified_time: None,
            },
            PlannedOp::UploadNew {
                rel_path: RelPath::new(vec!["A".into(), "two.txt".into()]),
                local_file_id: LocalFileId(vec![1, 2]),
                parent_file_id: Some(folder_a.clone()),
                parent_rel_path: RelPath::new(vec!["A".into()]),
                drive_name: "two.txt".into(),
                local_name: "two.txt".into(),
                name_key: "two.txt".into(),
                size: 20,
                is_dir: false,
            },
            PlannedOp::CreateLocalDir {
                file_id: folder_b.clone(),
                parent_file_id: Some(root.clone()),
                rel_path: RelPath::new(vec!["B".into()]),
                drive_name: "B".into(),
                local_name: "B".into(),
                name_key: "b".into(),
                was_disambiguated: false,
                conflicted_copy_path: None,
            },
        ];

        let (counts, per_op) = compute_pending_by_folder(&ops, &[], &[], &root);
        assert_eq!(counts.get(&folder_a), Some(&2));
        assert_eq!(counts.get(&folder_b), Some(&1));
        assert_eq!(per_op.len(), 3);

        let controller = SyncController::new();
        controller.set_pending_folders(counts, Some(folder_a.clone()));
        assert_eq!(
            controller.pending_folders_snapshot().active_folder_id,
            Some(folder_a.clone())
        );

        controller.decrement_pending_folder(Some(&folder_a));
        let mid = controller.pending_folders_snapshot();
        assert_eq!(mid.pending_by_folder.get(&folder_a), Some(&1));
        assert_eq!(mid.active_folder_id, None);

        controller.decrement_pending_folder(Some(&folder_a));
        assert!(
            !controller
                .pending_folders_snapshot()
                .pending_by_folder
                .contains_key(&folder_a)
        );
    }

    #[test]
    fn default_worker_concurrency_is_8_downloads_and_6_uploads() {
        assert_eq!(DEFAULT_CONCURRENT_DOWNLOADS, 8);
        assert_eq!(DEFAULT_CONCURRENT_UPLOADS, 6);
        let opts = ExecOptions::default();
        assert_eq!(opts.max_concurrent_downloads, 8);
        assert_eq!(opts.max_concurrent_uploads, 6);
    }

    fn journal_row(uri: Option<&str>) -> OpJournalRow {
        OpJournalRow {
            op_id: 1,
            account_id: AccountId("a".into()),
            op_type: "upload_new".into(),
            file_id: None,
            state: "started".into(),
            preconditions_json: "{}".into(),
            reserved_file_id: None,
            upload_session_uri: uri.map(str::to_string),
            staging_path: None,
            updated_at: Timestamp::from_second(0).unwrap(),
        }
    }

    #[test]
    fn resumable_session_uri_keeps_real_uris_and_drops_legacy_keys() {
        let uri = "https://upload.example/session/abc";
        assert_eq!(
            resumable_session_uri(&journal_row(Some(uri))).as_deref(),
            Some(uri)
        );
        assert_eq!(resumable_session_uri(&journal_row(None)), None);
        assert_eq!(
            resumable_session_uri(&journal_row(Some("upload_session_op_7"))),
            None
        );
    }

    fn worker(dir: WorkerDirection, id: usize, path: &str) -> ActiveWorkerInfo {
        ActiveWorkerInfo {
            worker_id: id,
            direction: dir,
            rel_path: path.into(),
            size_bytes: 1,
        }
    }

    #[test]
    fn active_workers_are_replaced_per_slot_sorted_and_cleared_precisely() {
        use WorkerDirection::{Download, Upload};
        let mut w = Vec::new();
        set_active_worker(&mut w, worker(Upload, 1, "u1"));
        set_active_worker(&mut w, worker(Download, 2, "d2"));
        set_active_worker(&mut w, worker(Download, 1, "d1"));
        // Downloads sort before uploads, then by slot.
        let order: Vec<_> = w.iter().map(|x| x.rel_path.as_str()).collect();
        assert_eq!(order, ["d1", "d2", "u1"]);
        // Same direction+slot replaces; same slot in the other direction does not.
        set_active_worker(&mut w, worker(Download, 1, "d1b"));
        let order: Vec<_> = w.iter().map(|x| x.rel_path.as_str()).collect();
        assert_eq!(order, ["d1b", "d2", "u1"]);
        // Clearing removes only the exact (direction, slot).
        clear_active_worker(&mut w, Download, 1);
        let order: Vec<_> = w.iter().map(|x| x.rel_path.as_str()).collect();
        assert_eq!(order, ["d2", "u1"]);
        clear_active_worker(&mut w, Upload, 2);
        clear_active_worker(&mut w, Download, 3);
        assert_eq!(w.len(), 2);
        clear_active_worker(&mut w, Upload, 1);
        clear_active_worker(&mut w, Download, 2);
        assert!(w.is_empty());
    }

    fn package_op(path: &[&str]) -> PlannedOp {
        PlannedOp::DownloadNew {
            file_id: FileId("f".into()),
            parent_file_id: None,
            rel_path: RelPath::new(path.iter().map(|s| s.to_string()).collect()),
            drive_name: "x".into(),
            local_name: "x".into(),
            name_key: "x".into(),
            was_disambiguated: false,
            revision_id: RevisionId("r".into()),
            expected_sha256: None,
            expected_md5: None,
            size: 1,
            modified_time: None,
        }
    }

    #[test]
    fn package_tracker_is_open_only_while_started_with_work_left() {
        let a = package_op(&["Doc.pages", "one"]);
        let b = package_op(&["Doc.pages", "two"]);
        let mut t = PackageTracker::new(&[a.clone(), b.clone()]);
        // Nothing reached yet: not open.
        assert!(!t.is_open());
        // Started, one op unreached.
        t.reach(&a);
        assert!(t.is_open());
        // All reached, nothing queued: closed.
        t.reach(&b);
        assert!(!t.is_open());
        // Queued work re-opens it.
        t.queue(&RelPath::new(vec!["Doc.pages".into(), "one".into()]), 1);
        assert!(t.is_open());
        t.queue(&RelPath::new(vec!["Doc.pages".into(), "one".into()]), -1);
        assert!(!t.is_open());
    }

    fn pending_new(parent: &str, name: &str) -> PendingUpload {
        PendingUpload::New {
            parent_id: FileId(parent.into()),
            rel_path: RelPath::new(vec![name.into()]),
            drive_name: name.into(),
            local_name: name.into(),
            name_key: name.into(),
            size: 1,
            folder_id: Some(FileId(format!("folder-{parent}"))),
        }
    }

    fn pending_update(parent: Option<&str>, name: &str) -> PendingUpload {
        PendingUpload::Update {
            file_id: FileId(format!("id-{name}")),
            parent_file_id: parent.map(|p| FileId(p.into())),
            rel_path: RelPath::new(vec![name.into()]),
            drive_name: name.into(),
            local_name: name.into(),
            name_key: name.into(),
            was_disambiguated: false,
            base_revision_id: None,
            size: 1,
            folder_id: None,
        }
    }

    #[test]
    fn pending_upload_parent_key_and_folder_id() {
        let n = pending_new("p", "a");
        assert_eq!(n.parent_key(), Some(FileId("p".into())));
        assert_eq!(n.folder_id(), Some(&FileId("folder-p".into())));
        let u = pending_update(Some("q"), "b");
        assert_eq!(u.parent_key(), Some(FileId("q".into())));
        assert_eq!(u.folder_id(), None);
        assert_eq!(pending_update(None, "c").parent_key(), None);
    }

    #[test]
    fn uploads_interleave_across_parents_keeping_per_parent_order() {
        let tasks = vec![
            pending_new("p", "p1"),
            pending_new("p", "p2"),
            pending_new("q", "q1"),
            pending_new("q", "q2"),
            pending_new("r", "r1"),
        ];
        let out: Vec<_> = interleave_uploads_by_parent(tasks)
            .iter()
            .map(|t| t.rel_path().to_string())
            .collect();
        assert_eq!(out, ["p1", "q1", "r1", "p2", "q2"]);
        // A single task passes through untouched.
        let one = interleave_uploads_by_parent(vec![pending_new("p", "only")]);
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn shared_drive_polls_on_adaptive_cadence() {
        let t = |s| Timestamp::from_second(s).unwrap();
        let row = |enabled, polled, activity| crate::db::SharedDriveRow {
            account_id: AccountId("a".into()),
            drive_id: FileId("d".into()),
            name: "d".into(),
            enabled,
            last_polled_at: polled,
            last_activity_at: activity,
        };
        let now = t(10_000);
        assert!(!should_poll_shared_drive(
            &row(false, None, None),
            now,
            true
        ));
        assert!(should_poll_shared_drive(
            &row(true, Some(now), None),
            now,
            true
        ));
        assert!(should_poll_shared_drive(&row(true, None, None), now, false));
        // Active (activity 599 s ago): 30 s interval.
        let active = Some(t(10_000 - 599));
        assert!(!should_poll_shared_drive(
            &row(true, Some(t(10_000 - 29)), active),
            now,
            false
        ));
        assert!(should_poll_shared_drive(
            &row(true, Some(t(10_000 - 30)), active),
            now,
            false
        ));
        // Quiet (activity exactly 600 s ago): 300 s interval.
        let quiet = Some(t(10_000 - 600));
        assert!(!should_poll_shared_drive(
            &row(true, Some(t(10_000 - 299)), quiet),
            now,
            false
        ));
        assert!(should_poll_shared_drive(
            &row(true, Some(t(10_000 - 300)), quiet),
            now,
            false
        ));
    }
}
