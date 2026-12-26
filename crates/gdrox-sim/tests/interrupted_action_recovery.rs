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

//! #503: the agent is killed after acting on Drive or disk but before recording it, and the user
//! changes the file before the restart. Launch recovery recognises the agent's own interrupted
//! action and records it, so the user's later change syncs as an ordinary change: no conflicted
//! copy, no second file and no reverted rename.

use gdrox_core::{
    AccountId, CrashPoint, ExecError, ExecOptions, FeedId, FileId, PlanContext, ProfileSyncMode,
    RelPath, StateDb, SyncController, TreeState, VolumeRules, execute_plan_with_options, plan,
    recover_on_launch,
};
use gdrox_sim::{RemoteErrorKind, SimFs, SimRemote, sha256_hex};
use jiff::Timestamp;

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn rel(name: &str) -> RelPath {
    RelPath::new(vec![name.into()])
}

const DRIVE: &[u8] = b"drive bytes";
const EDIT: &[u8] = b"edited after the restart";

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

    /// Pulls Drive's current state, plans and runs the plan, crashing at `crash_at`.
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
            matches!(self.run(Some(at)).await, Err(ExecError::InjectedCrash(p)) if p == at),
            "expected a crash at {at:?}"
        );
    }

    /// Restarts: launch recovery, then sync cycles until nothing is left to do.
    async fn restart_and_settle(&self) {
        recover_on_launch(&self.ctx, &self.acct, &self.db, &self.fs, &self.remote)
            .await
            .unwrap();
        for _ in 0..4 {
            self.run(None).await.unwrap();
        }
        assert!(
            self.db
                .list_pending_journal_ops(&self.acct)
                .unwrap()
                .is_empty(),
            "journal rows left behind"
        );
    }

    async fn recover(&self) -> Result<u64, ExecError> {
        recover_on_launch(&self.ctx, &self.acct, &self.db, &self.fs, &self.remote).await
    }

    fn rows(&self) -> Vec<gdrox_core::db::OpJournalRow> {
        self.db.list_pending_journal_ops(&self.acct).unwrap()
    }

    fn agreed_name(&self, id: &str) -> String {
        self.db
            .get_synced_node(&self.acct, &FileId(id.into()))
            .unwrap()
            .unwrap()
            .agreed_drive_name
    }

    /// The names of the files on Drive, sorted.
    fn drive_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .remote
            .all_items()
            .into_iter()
            .filter(|i| !i.trashed && i.id.0 != "root")
            .map(|i| i.name)
            .collect();
        names.sort();
        names
    }

    fn drive_sha(&self, id: &str) -> Option<String> {
        self.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == id)
            .and_then(|i| i.sha256)
    }

    fn local_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .fs
            .all_paths()
            .into_iter()
            .map(|p| p.to_string())
            .collect();
        names.sort();
        names
    }
}

/// Renamed a→b, pushed to Drive, killed before recording it, then renamed b→c: `c` everywhere.
#[tokio::test]
async fn rename_after_an_unrecorded_drive_rename_is_not_reverted() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.crash(CrashPoint::AfterRemoteMoveBeforeDbCommit).await;
    assert_eq!(w.drive_names(), ["b.txt"]);
    w.fs.user_rename(&rel("b.txt"), &rel("c.txt"));

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["c.txt"]);
    assert_eq!(w.local_names(), ["c.txt"]);
}

/// A Drive rename sent but not recorded, and the file renamed again on Drive before the restart:
/// what Drive shows is not the agent's rename, so recovery records nothing and Drive's own rename
/// syncs as usual.
#[tokio::test]
async fn unrecorded_drive_rename_overtaken_on_drive_is_not_recorded() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.crash(CrashPoint::AfterRemoteMoveBeforeDbCommit).await;
    w.remote
        .put_file("f-a", "root", "z.txt", "r1", DRIVE.to_vec(), t0());

    assert_eq!(w.recover().await.unwrap(), 1);
    assert_eq!(w.agreed_name("f-a"), "a.txt");
    assert!(w.rows().is_empty());
}

/// Gone from Drive: nothing to record, and the row goes (it is not kept as if offline).
#[tokio::test]
async fn unrecorded_drive_rename_of_an_item_gone_from_drive_drops_the_row() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.crash(CrashPoint::AfterRemoteMoveBeforeDbCommit).await;

    w.remote.inject_next_error(RemoteErrorKind::NotFound);
    assert_eq!(w.recover().await.unwrap(), 1);
    assert!(w.rows().is_empty());
    assert_eq!(w.agreed_name("f-a"), "a.txt");
}

/// Moved to another folder on Drive since: not the agent's move, so nothing is recorded.
#[tokio::test]
async fn unrecorded_drive_rename_moved_elsewhere_on_drive_is_not_recorded() {
    let w = World::new();
    w.remote.put_folder("d-x", "root", "x", t0());
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.crash(CrashPoint::AfterRemoteMoveBeforeDbCommit).await;
    w.remote
        .put_file("f-a", "d-x", "b.txt", "r1", DRIVE.to_vec(), t0());

    w.recover().await.unwrap();
    assert_eq!(w.agreed_name("f-a"), "a.txt");
}

/// Offline at launch: the row stays for the next launch, which records the rename.
#[tokio::test]
async fn unrecorded_drive_rename_check_offline_keeps_the_row() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.crash(CrashPoint::AfterRemoteMoveBeforeDbCommit).await;

    w.remote
        .inject_next_error(RemoteErrorKind::Transport("offline".into()));
    w.recover().await.unwrap();
    assert_eq!(w.rows().len(), 1);
    assert_eq!(w.agreed_name("f-a"), "a.txt");

    w.recover().await.unwrap();
    assert!(w.rows().is_empty());
    assert_eq!(w.agreed_name("f-a"), "b.txt");
}

/// A revoked sign-in stops recovery and keeps the row.
#[tokio::test]
async fn unrecorded_drive_rename_check_auth_revoked_stops_and_keeps_the_row() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.crash(CrashPoint::AfterRemoteMoveBeforeDbCommit).await;

    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    assert!(w.recover().await.is_err());
    assert_eq!(w.rows().len(), 1);
    assert_eq!(w.agreed_name("f-a"), "a.txt");
}

/// A Drive rename that succeeds leaves no journal row behind.
#[tokio::test]
async fn recorded_drive_rename_leaves_no_row() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.run(None).await.unwrap();
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.run(None).await.unwrap();
    assert!(w.rows().is_empty());
    assert_eq!(w.agreed_name("f-a"), "b.txt");
}

/// A new download installed, killed before recording it, then edited: one file, edit uploaded.
#[tokio::test]
async fn edit_after_an_unrecorded_new_download_is_uploaded() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.edit_file_in_place(&rel("a.txt"), EDIT.to_vec());

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["a.txt"]);
    assert_eq!(w.local_names(), ["a.txt"]);
    assert_eq!(w.drive_sha("f-a"), Some(sha256_hex(EDIT)));
}

/// A new download installed, killed before recording it, then renamed: one file, renamed on Drive.
#[tokio::test]
async fn rename_after_an_unrecorded_new_download_renames_it_on_drive() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["b.txt"]);
    assert_eq!(w.local_names(), ["b.txt"]);
    assert_eq!(w.drive_sha("f-a"), Some(sha256_hex(DRIVE)));
}

/// An updated download swapped in, killed before recording it, then edited: one file, edit
/// uploaded on top of the downloaded revision.
#[tokio::test]
async fn edit_after_an_unrecorded_updated_download_is_uploaded() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"v1".to_vec(), t0());
    w.run(None).await.unwrap();
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.edit_file_in_place(&rel("a.txt"), EDIT.to_vec());

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["a.txt"]);
    assert_eq!(w.local_names(), ["a.txt"]);
    assert_eq!(w.drive_sha("f-a"), Some(sha256_hex(EDIT)));
}

/// Renamed away, and a new file then created under the old name: the downloaded file is found by
/// its local ID, so it is renamed on Drive and the new file is uploaded as a new file.
#[tokio::test]
async fn new_file_at_the_path_of_a_renamed_unrecorded_download_is_not_taken_for_it() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    w.fs.seed_file(rel("a.txt"), EDIT.to_vec());

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["a.txt", "b.txt"]);
    assert_eq!(w.local_names(), ["a.txt", "b.txt"]);
    assert_eq!(w.agreed_name("f-a"), "b.txt");
    assert_eq!(w.drive_sha("f-a"), Some(sha256_hex(DRIVE)));
}

/// An app that saves by replacing the file gives it a new local ID: the same path is accepted
/// because the journal shows the install finished.
#[tokio::test]
async fn replace_save_after_an_unrecorded_new_download_is_uploaded() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;
    w.fs.user_delete(&rel("a.txt"));
    w.fs.seed_file(rel("a.txt"), EDIT.to_vec());

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["a.txt"]);
    assert_eq!(w.local_names(), ["a.txt"]);
    assert_eq!(w.drive_sha("f-a"), Some(sha256_hex(EDIT)));
}

/// Already correct before #503, kept as a guard: nothing touched, nothing duplicated.
#[tokio::test]
async fn untouched_unrecorded_new_download_is_recorded() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", DRIVE.to_vec(), t0());
    w.crash(CrashPoint::AfterSwapBeforeDbCommit).await;

    w.restart_and_settle().await;
    assert_eq!(w.drive_names(), ["a.txt"]);
    assert_eq!(w.local_names(), ["a.txt"]);
    assert_eq!(w.drive_sha("f-a"), Some(sha256_hex(DRIVE)));
}
