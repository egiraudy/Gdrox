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

//! #228: launch recovery of a journaled Drive trash or folder create interrupted by a crash,
//! for every state Drive can be in afterwards. Each test writes the journal row the executor
//! leaves before calling Drive, then runs `recover_on_launch`.

use gdrox_core::db::{OpJournalRow, SyncedNodeRow};
use gdrox_core::{
    AccountId, ExecError, FeedId, FileId, LocalFileId, PlanContext, ProfileSyncMode, RelPath,
    RemoteError, SelectionMode, StateDb, VolumeRules, name_key, recover_on_launch,
};
use gdrox_sim::sim_remote::RemoteErrorKind;
use gdrox_sim::{SimFs, SimRemote};
use jiff::Timestamp;
use serde_json::json;

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn ctx() -> PlanContext {
    PlanContext {
        now: t0(),
        device_name: "MacBook".into(),
        account_email: "user@example.com".into(),
        volume_rules: VolumeRules::macos_apfs_default(),
        sync_mode: ProfileSyncMode::ReadWrite,
        root_folder_id: FileId("root".into()),
    }
}

struct World {
    acct: AccountId,
    db: StateDb,
    fs: SimFs,
    remote: SimRemote,
}

fn world() -> World {
    World {
        acct: AccountId("acct-1".into()),
        db: StateDb::open_in_memory().unwrap(),
        fs: SimFs::new(VolumeRules::macos_apfs_default()),
        remote: SimRemote::new(),
    }
}

fn journal(w: &World, op_type: &str, file_id: &str, pre: serde_json::Value) {
    w.db.insert_journal_op(&OpJournalRow {
        op_id: w.db.next_op_id().unwrap(),
        account_id: w.acct.clone(),
        op_type: op_type.into(),
        file_id: Some(FileId(file_id.into())),
        state: "sending".into(),
        preconditions_json: pre.to_string(),
        reserved_file_id: (op_type == "create_remote_dir").then(|| FileId(file_id.into())),
        upload_session_uri: None,
        staging_path: None,
        updated_at: t0(),
    })
    .unwrap();
}

fn synced(w: &World, file_id: &str, name: &str) {
    w.db.upsert_synced_node(&SyncedNodeRow {
        account_id: w.acct.clone(),
        file_id: FileId(file_id.into()),
        local_file_id: LocalFileId(file_id.as_bytes().to_vec()),
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: name.into(),
        agreed_local_name: name.into(),
        name_key: name_key(name, &VolumeRules::macos_apfs_default()),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: None,
        content_md5: None,
        revision_id: None,
        size: 3,
        mtime_nanos: 0,
    })
    .unwrap();
}

async fn recover(w: &World) -> Result<u64, ExecError> {
    recover_on_launch(&ctx(), &w.acct, &w.db, &w.fs, &w.remote).await
}

fn has_synced(w: &World, file_id: &str) -> bool {
    w.db.get_synced_node(&w.acct, &FileId(file_id.into()))
        .unwrap()
        .is_some()
}

fn pending(w: &World) -> usize {
    w.db.list_pending_journal_ops(&w.acct).unwrap().len()
}

// ---- trash_remote ------------------------------------------------------------------------

/// A folder trash interrupted after the journal row: Drive may or may not have trashed it.
fn trash_world() -> World {
    let w = world();
    w.remote.put_folder("d1", "root", "Old", t0());
    w.db.upsert_remote_node(&w.acct, &FeedId::MyDrive, &w.remote.all_items()[0], None)
        .unwrap();
    synced(&w, "d1", "Old");
    w.db.set_selection_rule(&w.acct, &FileId("d1".into()), SelectionMode::Include, None)
        .unwrap();
    journal(
        &w,
        "trash_remote",
        "d1",
        json!({"file_id": "d1", "rel_path": RelPath::new(vec!["Old".into()]), "size": 0, "is_dir": true}),
    );
    w
}

#[tokio::test]
async fn trash_that_reached_drive_is_finished() {
    let w = trash_world();
    w.remote.mark_trashed_remotely("d1");
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(
        !has_synced(&w, "d1"),
        "the trashed folder is no longer synced"
    );
    assert!(
        !w.db
            .list_selection_rules(&w.acct)
            .unwrap()
            .contains_key(&FileId("d1".into()))
    );
    let remote =
        w.db.get_remote_node(&w.acct, &FileId("d1".into()))
            .unwrap()
            .unwrap();
    assert!(remote.trashed, "the index records the trash");
    assert_eq!(pending(&w), 0);
}

#[tokio::test]
async fn trash_that_never_reached_drive_keeps_the_item() {
    let w = trash_world();
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(
        has_synced(&w, "d1"),
        "a folder Drive still has stays synced"
    );
    assert!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .contains_key(&FileId("d1".into()))
    );
    assert_eq!(pending(&w), 0, "the stale journal row is dropped");
}

#[tokio::test]
async fn trash_of_an_item_gone_from_drive_is_finished() {
    let w = trash_world();
    w.remote.inject_next_error(RemoteErrorKind::NotFound);
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(!has_synced(&w, "d1"));
    assert!(
        !w.db
            .list_selection_rules(&w.acct)
            .unwrap()
            .contains_key(&FileId("d1".into()))
    );
    assert_eq!(pending(&w), 0);
}

#[tokio::test]
async fn interrupted_trash_recovery_keeps_its_journal_row() {
    let w = trash_world();
    w.remote.inject_next_error(RemoteErrorKind::Interrupted);
    let err = recover(&w).await.unwrap_err();
    assert!(
        matches!(err, ExecError::Remote(RemoteError::Interrupted)),
        "{err:?}"
    );
    assert!(has_synced(&w, "d1"));
    assert_eq!(pending(&w), 1, "retried at the next launch");
}

#[tokio::test]
async fn trash_recovery_with_auth_revoked_stops_and_keeps_its_journal_row() {
    let w = trash_world();
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    let err = recover(&w).await.unwrap_err();
    assert!(
        matches!(err, ExecError::Remote(RemoteError::AuthRevoked)),
        "{err:?}"
    );
    assert!(has_synced(&w, "d1"));
    assert_eq!(
        pending(&w),
        1,
        "retried after the user signs in again (#250)"
    );
}

#[tokio::test]
async fn trash_recovery_after_another_error_drops_the_row_and_keeps_the_item() {
    let w = trash_world();
    w.remote
        .inject_next_error(RemoteErrorKind::Transport("reset".into()));
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(has_synced(&w, "d1"), "unknown state: nothing is forgotten");
    assert_eq!(pending(&w), 0);
}

// ---- create_remote_dir -------------------------------------------------------------------

/// A folder create with reserved ID `n1` interrupted after the journal row.
fn create_world() -> World {
    let w = world();
    let nk = name_key("New", &VolumeRules::macos_apfs_default());
    journal(
        &w,
        "create_remote_dir",
        "n1",
        json!({
            "reserved_file_id": "n1",
            "parent_file_id": "root",
            "rel_path": RelPath::new(vec!["New".into()]),
            "local_file_id": LocalFileId(b"loc-n1".to_vec()),
            "drive_name": "New",
            "local_name": "New",
            "name_key": nk,
        }),
    );
    w
}

#[tokio::test]
async fn created_folder_found_on_drive_is_adopted() {
    let w = create_world();
    w.remote.put_folder("n1", "root", "New", t0());
    assert_eq!(recover(&w).await.unwrap(), 1);
    let s =
        w.db.get_synced_node(&w.acct, &FileId("n1".into()))
            .unwrap()
            .expect("adopted");
    assert_eq!(s.agreed_local_name, "New");
    assert_eq!(s.agreed_parent_file_id, Some(FileId("root".into())));
    assert_eq!(s.local_file_id, LocalFileId(b"loc-n1".to_vec()));
    assert!(
        w.db.get_remote_node(&w.acct, &FileId("n1".into()))
            .unwrap()
            .is_some()
    );
    assert_eq!(pending(&w), 0);
}

#[tokio::test]
async fn created_folder_already_trashed_is_not_adopted() {
    let w = create_world();
    w.remote.put_folder("n1", "root", "New", t0());
    w.remote.mark_trashed_remotely("n1");
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(!has_synced(&w, "n1"));
    assert_eq!(pending(&w), 0);
}

#[tokio::test]
async fn folder_create_that_never_reached_drive_leaves_nothing() {
    let w = create_world();
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(!has_synced(&w, "n1"));
    assert!(
        w.db.get_remote_node(&w.acct, &FileId("n1".into()))
            .unwrap()
            .is_none()
    );
    assert_eq!(pending(&w), 0);
}

#[tokio::test]
async fn created_folder_whose_name_was_taken_meanwhile_is_not_adopted() {
    let w = create_world();
    w.remote.put_folder("n1", "root", "New", t0());
    synced(&w, "other", "New");
    assert_eq!(recover(&w).await.unwrap(), 1);
    assert!(!has_synced(&w, "n1"), "the slot belongs to another item");
    assert!(has_synced(&w, "other"));
}

#[tokio::test]
async fn interrupted_folder_create_recovery_keeps_its_journal_row() {
    let w = create_world();
    w.remote.put_folder("n1", "root", "New", t0());
    w.remote.inject_next_error(RemoteErrorKind::Interrupted);
    let err = recover(&w).await.unwrap_err();
    assert!(
        matches!(err, ExecError::Remote(RemoteError::Interrupted)),
        "{err:?}"
    );
    assert!(!has_synced(&w, "n1"));
    assert_eq!(pending(&w), 1);
}

#[tokio::test]
async fn folder_create_recovery_with_auth_revoked_stops_and_keeps_its_journal_row() {
    let w = create_world();
    w.remote.put_folder("n1", "root", "New", t0());
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    let err = recover(&w).await.unwrap_err();
    assert!(
        matches!(err, ExecError::Remote(RemoteError::AuthRevoked)),
        "{err:?}"
    );
    assert!(!has_synced(&w, "n1"));
    assert_eq!(
        pending(&w),
        1,
        "retried after the user signs in again (#250)"
    );
}
