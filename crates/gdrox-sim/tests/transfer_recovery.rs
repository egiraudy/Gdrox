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

//! #228: launch recovery of uploads, downloads, holds and conflict resolutions cut short by a
//! crash, for each state Drive and the disk can be in afterwards. Each test crashes a real
//! `execute_plan` at a `CrashPoint` (or drops its upload), then runs `recover_on_launch`.

use gdrox_core::db::OpJournalRow;
use gdrox_core::{
    AccountId, CrashPoint, ExecError, ExecOptions, FeedId, FileId, HeldItemRow, LocalFs, OpId,
    PlanContext, ProfileSyncMode, RelPath, RemoteError, RevisionId, Staged, StateDb,
    SyncController, TreeState, VolumeRules, execute_plan_with_options, plan, recover_on_launch,
};
use gdrox_sim::{RemoteErrorKind, SimFs, SimRemote, sha256_hex};
use jiff::{SignedDuration, Timestamp};

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn rel(name: &str) -> RelPath {
    RelPath::new(vec![name.into()])
}

struct World {
    acct: AccountId,
    ctx: PlanContext,
    db: StateDb,
    fs: SimFs,
    remote: SimRemote,
    ctrl: std::sync::Arc<SyncController>,
}

impl World {
    fn new() -> Self {
        Self {
            acct: AccountId("acct-1".into()),
            ctx: PlanContext {
                now: t0(),
                device_name: "MacBook".into(),
                account_email: "user@example.com".into(),
                volume_rules: VolumeRules::macos_apfs_default(),
                sync_mode: ProfileSyncMode::ReadWrite,
                root_folder_id: FileId("root".into()),
            },
            db: StateDb::open_in_memory().unwrap(),
            fs: SimFs::new(VolumeRules::macos_apfs_default()),
            remote: SimRemote::new(),
            ctrl: SyncController::new(),
        }
    }

    /// Plans from the current state and runs the plan, crashing at `crash_at`.
    async fn run(&self, crash_at: Option<CrashPoint>) -> Result<(), ExecError> {
        for item in self.remote.all_items() {
            self.db
                .upsert_remote_node(&self.acct, &FeedId::MyDrive, &item, None)
                .unwrap();
        }
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: self.db.list_remote_nodes(&self.acct).unwrap(),
            local: self.fs.snapshot_local_rows(&self.acct, 1),
            synced: self.db.list_synced_nodes(&self.acct).unwrap(),
            selection_rules: self.db.list_selection_rules(&self.acct).unwrap(),
        };
        let p = plan(&self.ctx, &state);
        let opts = ExecOptions {
            crash_at,
            ..Default::default()
        };
        execute_plan_with_options(
            &self.ctx,
            &self.acct,
            &p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            &opts,
        )
        .await
        .map(|_| ())
    }

    async fn crash(&self, at: CrashPoint) {
        assert!(
            self.run(Some(at)).await.is_err(),
            "expected a crash at {at:?}"
        );
    }

    async fn recover(&self) -> Result<u64, ExecError> {
        recover_on_launch(&self.ctx, &self.acct, &self.db, &self.fs, &self.remote).await
    }

    fn rows(&self) -> Vec<OpJournalRow> {
        self.db.list_pending_journal_ops(&self.acct).unwrap()
    }

    fn synced_rev(&self, id: &str) -> Option<RevisionId> {
        self.db
            .get_synced_node(&self.acct, &FileId(id.into()))
            .unwrap()
            .map(|s| s.revision_id.unwrap_or(RevisionId("none".into())))
    }

    fn synced_sha(&self, id: &FileId) -> Option<String> {
        self.db
            .get_synced_node(&self.acct, id)
            .unwrap()
            .and_then(|s| s.content_sha256)
    }

    fn logged(&self, action: &str) -> bool {
        !self
            .db
            .query_activity(&self.acct, None, Some(action), None, 10)
            .unwrap()
            .is_empty()
    }

    fn staged(&self) -> Staged {
        let row = self.rows().remove(0);
        Staged {
            op: OpId(row.op_id as u64),
            path: row.staging_path.unwrap().into(),
        }
    }

    fn insert_row(&self, op_type: &str, pre: &str) {
        self.db
            .insert_journal_op(&OpJournalRow {
                op_id: self.db.next_op_id().unwrap(),
                account_id: self.acct.clone(),
                op_type: op_type.into(),
                file_id: Some(FileId("f-a".into())),
                state: "planned".into(),
                preconditions_json: pre.into(),
                reserved_file_id: None,
                upload_session_uri: None,
                staging_path: None,
                updated_at: t0(),
            })
            .unwrap();
    }
}

// ---- rows recovery only drops ------------------------------------------------------------

#[tokio::test]
async fn unfinished_conflict_resolution_is_dropped() {
    let w = World::new();
    w.insert_row("resolve_conflict", "{}");
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
}

#[tokio::test]
async fn unreadable_download_row_is_dropped() {
    let w = World::new();
    w.insert_row("download_new", "{}");
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
}

#[tokio::test]
async fn planned_download_is_dropped() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"drive".to_vec(), t0());
    w.crash(CrashPoint::AfterJournalPlanned).await;
    assert_eq!(w.rows()[0].state, "planned");
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert!(w.fs.read_file(&rel("a.txt")).is_none(), "nothing installed");
}

// ---- hold_local --------------------------------------------------------------------------

#[tokio::test]
async fn hold_recovery_records_the_item_next_to_earlier_ones() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.run(None).await.unwrap();
    w.db.record_held_item(&HeldItemRow {
        id: 0,
        account_id: w.acct.clone(),
        file_id: None,
        original_rel_path: rel("earlier.txt"),
        held_path: "/held/earlier.txt".into(),
        reason: "drive_deleted".into(),
        reason_message: None,
        size_bytes: 1,
        held_at: t0(),
        expires_at: t0() + SignedDuration::from_hours(30 * 24),
        content_stamp: None,
    })
    .unwrap();
    w.remote.mark_trashed_remotely("f-a");
    w.crash(CrashPoint::AfterHoldBeforeDbCommit).await;

    assert_eq!(w.recover().await.unwrap(), 1);
    let held = w.db.list_held_items(&w.acct).unwrap();
    assert_eq!(held.len(), 2, "{held:#?}");
    let new = held
        .iter()
        .find(|h| h.original_rel_path == rel("a.txt"))
        .unwrap();
    assert_eq!(
        new.expires_at,
        new.held_at + SignedDuration::from_hours(30 * 24)
    );
}

// ---- upload_new --------------------------------------------------------------------------

const LOCAL: &[u8] = b"local bytes";

/// A new local file whose upload crashed before it was sent: the journal row holds the
/// reserved Drive ID but no upload session.
async fn unsent_upload() -> (World, FileId) {
    let w = World::new();
    w.fs.seed_file(rel("new.txt"), LOCAL.to_vec());
    w.crash(CrashPoint::AfterReserveIdBeforeUpload).await;
    let reserved = w.rows()[0].reserved_file_id.clone().unwrap();
    (w, reserved)
}

/// A new local file whose upload dropped midway: the row also holds a resumable session.
async fn dropped_upload() -> (World, FileId) {
    let w = World::new();
    w.fs.seed_file(rel("new.txt"), LOCAL.to_vec());
    w.remote
        .inject_next_upload_error(RemoteErrorKind::Transport("dropped".into()));
    assert!(w.run(None).await.is_err());
    let row = w.rows().remove(0);
    assert!(row.upload_session_uri.is_some());
    (w, row.reserved_file_id.unwrap())
}

#[tokio::test]
async fn upload_that_reached_drive_is_committed_without_resending() {
    let w = World::new();
    w.fs.seed_file(rel("new.txt"), LOCAL.to_vec());
    w.crash(CrashPoint::AfterUploadReplyLost).await;
    let reserved = w.rows()[0].reserved_file_id.clone().unwrap();
    let writes = w.remote.write_calls();

    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_sha(&reserved), Some(sha256_hex(LOCAL)));
    assert!(w.logged("upload_new_recovered"));
    assert_eq!(w.remote.write_calls(), writes);
    assert!(w.rows().is_empty());
}

#[tokio::test]
async fn unsent_upload_is_dropped() {
    let (w, reserved) = unsent_upload().await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.synced_sha(&reserved), None);
}

#[tokio::test]
async fn upload_trashed_on_drive_is_not_committed() {
    let (w, reserved) = unsent_upload().await;
    w.remote
        .put_file(&reserved.0, "root", "new.txt", "r1", LOCAL.to_vec(), t0());
    w.remote.mark_trashed_remotely(&reserved.0);
    w.recover().await.unwrap();
    assert_eq!(w.synced_sha(&reserved), None);
    assert!(w.rows().is_empty());
}

#[tokio::test]
async fn other_content_at_the_reserved_id_is_not_committed() {
    let (w, reserved) = unsent_upload().await;
    w.remote.put_file(
        &reserved.0,
        "root",
        "new.txt",
        "r1",
        b"other".to_vec(),
        t0(),
    );
    w.recover().await.unwrap();
    assert_eq!(w.synced_sha(&reserved), None);
}

#[tokio::test]
async fn upload_check_offline_keeps_the_row() {
    let (w, _) = unsent_upload().await;
    w.remote
        .inject_next_error(RemoteErrorKind::Transport("offline".into()));
    w.recover().await.unwrap();
    assert_eq!(w.rows().len(), 1);
}

#[tokio::test]
async fn upload_check_interrupted_stops_recovery() {
    let (w, _) = unsent_upload().await;
    w.remote.inject_next_error(RemoteErrorKind::Interrupted);
    assert!(w.recover().await.is_err());
    assert_eq!(w.rows().len(), 1);
}

#[tokio::test]
async fn resumed_upload_still_offline_keeps_the_row() {
    let (w, _) = dropped_upload().await;
    w.remote
        .inject_next_upload_error(RemoteErrorKind::Transport("offline".into()));
    w.recover().await.unwrap();
    assert_eq!(w.rows().len(), 1);
}

#[tokio::test]
async fn resumed_upload_refused_drops_the_row() {
    let (w, reserved) = dropped_upload().await;
    w.remote.inject_next_upload_error(RemoteErrorKind::NotFound);
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.synced_sha(&reserved), None);
}

/// #250: a revoked sign-in stops recovery (the agent then pauses the profile) and keeps the
/// row, its resumable session and its snapshot for the launch after the user signs in again.
fn assert_stopped_by_auth_revoked(result: Result<u64, ExecError>) {
    let err = result.unwrap_err();
    assert!(
        matches!(err, ExecError::Remote(RemoteError::AuthRevoked)),
        "{err:?}"
    );
}

#[tokio::test]
async fn upload_check_auth_revoked_stops_recovery_and_keeps_the_row() {
    let (w, _) = dropped_upload().await;
    let before = w.rows().remove(0);
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    let after = w.rows().remove(0);
    assert_eq!(after.upload_session_uri, before.upload_session_uri);
    assert_eq!(after.staging_path, before.staging_path);
    assert!(after.staging_path.is_some());
}

#[tokio::test]
async fn resumed_upload_auth_revoked_stops_recovery_and_keeps_the_row() {
    let (w, reserved) = dropped_upload().await;
    let before = w.rows().remove(0);
    w.remote
        .inject_next_upload_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    let after = w.rows().remove(0);
    assert_eq!(after.upload_session_uri, before.upload_session_uri);
    assert_eq!(after.staging_path, before.staging_path);
    assert_eq!(w.synced_sha(&reserved), None);
}

#[tokio::test]
async fn resumed_upload_meeting_other_content_is_not_committed() {
    let (w, reserved) = dropped_upload().await;
    w.remote.put_file(
        &reserved.0,
        "root",
        "new.txt",
        "r1",
        b"other".to_vec(),
        t0(),
    );
    w.recover().await.unwrap();
    assert_eq!(
        w.synced_sha(&reserved),
        None,
        "409 with someone else's bytes"
    );
    assert!(w.rows().is_empty());
}

// ---- upload_update -----------------------------------------------------------------------

const EDITED: &[u8] = b"edited locally";

/// A synced file edited locally whose update upload dropped midway.
async fn dropped_update() -> World {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"drive".to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.edit_file_in_place(&rel("a.txt"), EDITED.to_vec());
    w.remote
        .inject_next_upload_error(RemoteErrorKind::Transport("dropped".into()));
    assert!(w.run(None).await.is_err());
    let row = w.rows().remove(0);
    assert_eq!(row.op_type, "upload_update");
    w
}

fn f_a() -> FileId {
    FileId("f-a".into())
}

#[tokio::test]
async fn update_that_reached_drive_is_committed_without_resending() {
    let w = dropped_update().await;
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", EDITED.to_vec(), t0());
    let writes = w.remote.write_calls();
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(EDITED)));
    assert_eq!(w.remote.write_calls(), writes, "not sent again");
    assert!(!w.logged("upload_update_resumed"));
}

#[tokio::test]
async fn update_trashed_on_drive_becomes_an_edit_vs_delete_conflict() {
    let w = dropped_update().await;
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", EDITED.to_vec(), t0());
    w.remote.mark_trashed_remotely("f-a");
    let writes = w.remote.write_calls();
    w.recover().await.unwrap();
    assert!(
        !w.logged("upload_update_resumed"),
        "a trashed file is not written into"
    );
    assert_eq!(w.remote.write_calls(), writes, "nothing is sent");
    assert!(w.rows().is_empty());
    assert!(
        w.synced_sha(&f_a()).is_some(),
        "the synced row stays so the planner sees an edit against a delete"
    );
    w.run(None).await.unwrap();
    assert_eq!(w.db.list_conflicts(&w.acct, Some("open")).unwrap().len(), 1);
    assert!(w.db.list_held_items(&w.acct).unwrap().is_empty());
    assert!(w.fs.all_paths().contains(&rel("a.txt")), "local edit kept");
}

#[tokio::test]
async fn update_deleted_on_drive_drops_the_row_without_resending() {
    let w = dropped_update().await;
    w.remote.inject_next_error(RemoteErrorKind::NotFound);
    let writes = w.remote.write_calls();
    w.recover().await.unwrap();
    assert!(!w.logged("upload_update_resumed"));
    assert_eq!(w.remote.write_calls(), writes);
    assert!(w.rows().is_empty());
}

#[tokio::test]
async fn update_check_interrupted_stops_recovery() {
    let w = dropped_update().await;
    w.remote.inject_next_error(RemoteErrorKind::Interrupted);
    assert!(w.recover().await.is_err());
    assert_eq!(w.rows().len(), 1);
}

#[tokio::test]
async fn update_check_offline_keeps_the_row() {
    let w = dropped_update().await;
    w.remote
        .inject_next_error(RemoteErrorKind::Transport("offline".into()));
    w.recover().await.unwrap();
    assert_eq!(w.rows().len(), 1);
}

#[tokio::test]
async fn update_check_not_found_drops_the_row() {
    let w = dropped_update().await;
    w.remote.inject_next_error(RemoteErrorKind::NotFound);
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
}

#[tokio::test]
async fn resumed_update_still_offline_keeps_the_row() {
    let w = dropped_update().await;
    w.remote
        .inject_next_upload_error(RemoteErrorKind::Transport("offline".into()));
    w.recover().await.unwrap();
    assert_eq!(w.rows().len(), 1);
}

#[tokio::test]
async fn resumed_update_refused_drops_the_row() {
    let w = dropped_update().await;
    w.remote.inject_next_upload_error(RemoteErrorKind::NotFound);
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(b"drive")));
}

#[tokio::test]
async fn update_check_auth_revoked_stops_recovery_and_keeps_the_row() {
    let w = dropped_update().await;
    let before = w.rows().remove(0);
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    let after = w.rows().remove(0);
    assert_eq!(after.upload_session_uri, before.upload_session_uri);
    assert_eq!(after.staging_path, before.staging_path);
    assert!(after.staging_path.is_some());
}

#[tokio::test]
async fn resumed_update_auth_revoked_stops_recovery_and_keeps_the_row() {
    let w = dropped_update().await;
    let before = w.rows().remove(0);
    w.remote
        .inject_next_upload_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    let after = w.rows().remove(0);
    assert_eq!(after.upload_session_uri, before.upload_session_uri);
    assert_eq!(after.staging_path, before.staging_path);
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(b"drive")));
}

/// A dropped update whose upload did reach Drive, with another device's revision `r-missed`
/// landing between our base (`r1`) and our head (`r2`).
async fn dropped_update_with_missed_revision() -> World {
    let w = dropped_update().await;
    w.remote.put_file(
        "f-a",
        "root",
        "a.txt",
        "r-missed",
        b"other device".to_vec(),
        t0(),
    );
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", EDITED.to_vec(), t0());
    w
}

#[tokio::test]
async fn missed_revision_is_saved_as_a_conflicted_copy_on_recovery() {
    let w = dropped_update_with_missed_revision().await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.logged("conflict_revision_race"));
}

#[tokio::test]
async fn missed_revision_check_auth_revoked_stops_recovery_and_keeps_the_row() {
    let w = dropped_update_with_missed_revision().await;
    w.remote
        .inject_next_revisions_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    assert_eq!(w.rows().len(), 1, "row kept for the next launch");
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(b"drive")));
    assert!(!w.logged("conflict_revision_race"));
}

#[tokio::test]
async fn missed_revision_download_auth_revoked_stops_recovery_and_keeps_the_row() {
    let w = dropped_update_with_missed_revision().await;
    w.remote
        .inject_next_download_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    assert_eq!(w.rows().len(), 1, "row kept for the next launch");
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(b"drive")));
}

#[tokio::test]
async fn missed_revision_check_interrupted_stops_recovery_and_keeps_the_row() {
    let w = dropped_update_with_missed_revision().await;
    w.remote
        .inject_next_revisions_error(RemoteErrorKind::Interrupted);
    assert!(matches!(
        w.recover().await,
        Err(ExecError::Remote(RemoteError::Interrupted))
    ));
    assert_eq!(w.rows().len(), 1, "row kept for the next launch");
}

#[tokio::test]
async fn missed_revision_download_offline_still_commits_the_update() {
    let w = dropped_update_with_missed_revision().await;
    w.remote
        .inject_next_download_error(RemoteErrorKind::Transport("offline".into()));
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(EDITED)));
    assert!(!w.logged("conflict_revision_race"));
}

#[tokio::test]
async fn missed_revision_check_offline_still_commits_the_update() {
    let w = dropped_update_with_missed_revision().await;
    w.remote
        .inject_next_revisions_error(RemoteErrorKind::Transport("offline".into()));
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(EDITED)));
}

// ---- download: staging -------------------------------------------------------------------

const DRIVE: &[u8] = b"drive bytes";

async fn staged_download() -> World {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterDownloadStaged).await;
    assert_eq!(w.rows()[0].state, "staging");
    w
}

#[tokio::test]
async fn staging_check_offline_keeps_the_staged_bytes() {
    let w = staged_download().await;
    w.remote
        .inject_next_error(RemoteErrorKind::Transport("offline".into()));
    w.recover().await.unwrap();
    assert_eq!(w.rows().len(), 1);
    assert_eq!(w.fs.staged_count(), 1);
}

#[tokio::test]
async fn staging_check_auth_revoked_stops_recovery_and_keeps_the_staged_bytes() {
    let w = staged_download().await;
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    assert_stopped_by_auth_revoked(w.recover().await);
    assert_eq!(w.rows().len(), 1);
    assert_eq!(w.fs.staged_count(), 1);
}

#[tokio::test]
async fn staging_for_a_file_gone_from_drive_is_discarded() {
    let w = staged_download().await;
    w.remote.inject_next_error(RemoteErrorKind::NotFound);
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.fs.staged_count(), 0);
    assert!(w.fs.read_file(&rel("a.txt")).is_none());
}

#[tokio::test]
async fn staging_longer_than_the_file_starts_over() {
    let w = staged_download().await;
    let staged = w.staged();
    let len = w.fs.staged_len(&staged).unwrap();
    w.fs.write_staged(&staged, len, b"junk").unwrap();
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.fs.read_file(&rel("a.txt")).unwrap(), DRIVE);
}

#[tokio::test]
async fn corrupt_staging_is_discarded() {
    let w = staged_download().await;
    let staged = w.staged();
    assert_eq!(w.fs.staged_len(&staged).unwrap(), DRIVE.len() as u64);
    w.fs.write_staged(&staged, 0, b"XXXXXXXXXXX").unwrap();
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.fs.staged_count(), 0);
    assert!(w.fs.read_file(&rel("a.txt")).is_none());
}

// ---- download: verified, swapped, partial ------------------------------------------------

#[tokio::test]
async fn verified_download_is_installed() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterVerifiedDurable).await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.fs.read_file(&rel("a.txt")).unwrap(), DRIVE);
}

#[tokio::test]
async fn swapped_download_is_committed() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_rev("f-a"), Some(RevisionId("r1".into())));
}

/// Same length, other bytes: only the hash tells the edit apart. The journal shows the agent
/// installed this file, so the downloaded version becomes its base and the edit is uploaded next
/// (#503), instead of a conflicted copy.
#[tokio::test]
async fn file_edited_after_the_swap_keeps_the_drive_version_as_base() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.edit_file_in_place(&rel("a.txt"), b"DRIVE BYTES".to_vec());
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_rev("f-a"), Some(RevisionId("r1".into())));
    assert_eq!(w.synced_sha(&f_a()), Some(sha256_hex(DRIVE)));
    assert!(!w.logged("download_recovery_mismatch"));
}

#[tokio::test]
async fn md5_only_file_edited_after_the_swap_keeps_the_drive_version_as_base() {
    let w = World::new();
    w.remote
        .put_md5_only_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.edit_file_in_place(&rel("a.txt"), b"DRIVE BYTES".to_vec());
    w.recover().await.unwrap();
    let synced = w.db.get_synced_node(&w.acct, &f_a()).unwrap().unwrap();
    assert_eq!(synced.revision_id, Some(RevisionId("r1".into())));
    assert_eq!(synced.content_sha256, None);
    let drive_md5 = w.remote.all_items().remove(0).md5;
    assert!(drive_md5.is_some());
    assert_eq!(synced.content_md5, drive_md5);
}

/// With no checksum from Drive, the base is the installed size and modification time, so the
/// resized file reads as a local edit.
#[tokio::test]
async fn unhashed_file_resized_after_the_swap_keeps_the_installed_size_as_base() {
    let w = World::new();
    w.remote
        .put_unhashed_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.edit_file_in_place(&rel("a.txt"), b"longer local edit".to_vec());
    assert_eq!(w.recover().await.unwrap(), 1);
    let synced = w.db.get_synced_node(&w.acct, &f_a()).unwrap().unwrap();
    assert_eq!(synced.revision_id, Some(RevisionId("r1".into())));
    assert_eq!(synced.size, DRIVE.len() as u64);
    assert_eq!((synced.content_sha256, synced.content_md5), (None, None));
}

/// A row journaled before #503 has no installed ID, so nothing proves the changed file is the one
/// the agent installed: it is not recorded, and the next sync keeps both versions.
#[tokio::test]
async fn file_edited_after_a_swap_journaled_without_its_id_is_not_committed() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    let mut row = w.rows().remove(0);
    let mut pre: serde_json::Value = serde_json::from_str(&row.preconditions_json).unwrap();
    assert!(pre.as_object_mut().unwrap().remove("installed").is_some());
    row.preconditions_json = pre.to_string();
    w.db.insert_journal_op(&row).unwrap();
    w.fs.edit_file_in_place(&rel("a.txt"), b"DRIVE BYTES".to_vec());
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_rev("f-a"), None);
    assert!(w.logged("download_recovery_mismatch"));
}

/// A folder where the installed file was is never taken for it.
#[tokio::test]
async fn folder_at_the_path_after_the_swap_is_not_committed() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.user_delete(&rel("a.txt"));
    w.fs.seed_dir(rel("a.txt"));
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_rev("f-a"), None);
}

#[tokio::test]
async fn unhashed_swapped_download_is_committed() {
    let w = World::new();
    w.remote
        .put_unhashed_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.synced_rev("f-a"), Some(RevisionId("r1".into())));
}

/// A replacement of a synced file stopped midway, leaving a "partial" row.
async fn partial_replace() -> World {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"v1".to_vec(), t0());
    w.run(None).await.unwrap();
    w.remote.put_file(
        "f-a",
        "root",
        "a.txt",
        "r2",
        b"v2 from drive".to_vec(),
        t0(),
    );
    w.crash(CrashPoint::AfterVerifiedDurable).await;
    w.fs.inject_partial_on_next_replace();
    w.recover().await.unwrap();
    assert_eq!(w.rows()[0].state, "partial");
    w
}

#[tokio::test]
async fn partial_replace_that_kept_the_old_file_is_dropped() {
    let w = partial_replace().await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.fs.read_file(&rel("a.txt")).unwrap(), b"v1");
    assert_eq!(w.synced_rev("f-a"), Some(RevisionId("r1".into())));
}

#[tokio::test]
async fn partial_replace_that_installed_the_new_file_is_committed() {
    let w = partial_replace().await;
    w.fs.edit_file_in_place(&rel("a.txt"), b"v2 from drive".to_vec());
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.synced_rev("f-a"), Some(RevisionId("r2".into())));
}

/// The swap ran before the crash but the old file never left staging: the destination holds
/// the new bytes and staging the old ones (same length, so only the hash differs).
async fn swap_interrupted_in(at: CrashPoint) -> World {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"v1 bytes".to_vec(), t0());
    w.run(None).await.unwrap();
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", b"v2 bytes".to_vec(), t0());
    w.crash(at).await;
    let staged = w.staged();
    w.fs.write_staged(&staged, 0, b"v1 bytes").unwrap();
    w.fs.edit_file_in_place(&rel("a.txt"), b"v2 bytes".to_vec());
    w
}

#[tokio::test]
async fn swap_interrupted_while_staging_is_finished() {
    let w = swap_interrupted_in(CrashPoint::AfterDownloadStaged).await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.fs.read_file(&rel("a.txt")).unwrap(), b"v2 bytes");
}

#[tokio::test]
async fn swap_interrupted_after_verify_is_finished() {
    let w = swap_interrupted_in(CrashPoint::AfterVerifiedDurable).await;
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.fs.read_file(&rel("a.txt")).unwrap(), b"v2 bytes");
}

#[tokio::test]
async fn download_row_in_an_unknown_state_is_dropped() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterJournalPlanned).await;
    let row = w.rows().remove(0);
    w.db.remove_journal_op(row.op_id).unwrap();
    w.db.insert_journal_op(&OpJournalRow {
        state: "unknown".into(),
        ..row
    })
    .unwrap();
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
}
