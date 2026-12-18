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

use std::collections::HashMap;

use gdrox_core::{
    AccountId, EntryKind, FeedId, FileId, LocalFs, OpId, PlanContext, PlannedOp, ProfileSyncMode,
    RelPath, SafetyGate, SelectionMode, StateDb, SyncController, TreeState, VolumeRules,
    delete_held_item, execute_plan, plan,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

fn base_time() -> Timestamp {
    Timestamp::from_second(1_796_300_000).unwrap()
}

fn make_ctx(now: Timestamp, mode: ProfileSyncMode) -> PlanContext {
    PlanContext {
        now,
        device_name: "MacBook".into(),
        account_email: "user@example.com".into(),
        volume_rules: VolumeRules::macos_apfs_default(),
        sync_mode: mode,
        root_folder_id: FileId("root".into()),
    }
}

fn sync_remote_into_db(db: &StateDb, acct: &AccountId, remote: &SimRemote) {
    for item in remote.all_items() {
        db.upsert_remote_node(acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
}

fn build_state(db: &StateDb, acct: &AccountId, fs: &SimFs) -> TreeState {
    TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: db.list_remote_nodes(acct).unwrap(),
        local: fs.snapshot_local_rows(acct, 1),
        synced: db.list_synced_nodes(acct).unwrap(),
        selection_rules: db.list_selection_rules(acct).unwrap(),
    }
}

/// Phase 4 Scenario 1:
/// Local deletion of a top-level folder (`test2` + `test2/hello.txt`) holds for 30s without
/// re-downloading, then triggers a `local_to_remote` Safety Gate hold ("a top-level folder
/// disappeared"). Approving the hold moves both items to Google Drive Trash (`trashed=true`).
#[tokio::test]
async fn scenario_local_folder_and_file_delete_holds_30s_then_safety_gates_and_trashes_remotely() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let t0 = base_time();
    let ctx0 = make_ctx(t0, ProfileSyncMode::ReadWrite);

    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    // Create `test2/hello.txt` locally and sync to Drive.
    fs.seed_dir(RelPath::new(vec!["test2".into()]));
    fs.seed_file(
        RelPath::new(vec!["test2".into(), "hello.txt".into()]),
        b"goodbye".to_vec(),
    );
    let p0 = plan(&ctx0, &build_state(&db, &acct, &fs));
    execute_plan(&ctx0, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let test2_dir = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "test2" && !i.trashed)
        .expect("test2 created on Drive");
    let hello_file = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "hello.txt" && !i.trashed)
        .expect("hello.txt uploaded to Drive");

    // Capture local rows before deletion to simulate `disappeared_at` tracking.
    let mut missing_rows = fs.snapshot_local_rows(&acct, 1);
    for r in &mut missing_rows {
        r.disappeared_at = Some(t0);
    }

    // Delete `test2` locally.
    let _ = fs
        .hold(&RelPath::new(vec!["test2".into()]), OpId(900))
        .unwrap();
    assert!(!fs.all_paths().contains(&RelPath::new(vec!["test2".into()])));

    // At t0 + 15s (< 30s grace window): ZERO ops (neither re-downloaded nor trashed yet!).
    let ctx15 = make_ctx(
        t0 + SignedDuration::from_secs(15),
        ProfileSyncMode::ReadWrite,
    );
    let mut state15 = build_state(&db, &acct, &fs);
    state15.local.extend(missing_rows.clone());
    let p15 = plan(&ctx15, &state15);
    assert!(
        p15.ops.is_empty(),
        "must hold local disappearance for 30s without re-downloading, got {:?}",
        p15.ops
    );

    // At t0 + 35s (>= 30s): emits TrashRemote bottom-up, paused by Safety Gate (top-level folder).
    let ctx35 = make_ctx(
        t0 + SignedDuration::from_secs(35),
        ProfileSyncMode::ReadWrite,
    );
    let mut state35 = build_state(&db, &acct, &fs);
    state35.local.extend(missing_rows.clone());
    let p35 = plan(&ctx35, &state35);
    assert_eq!(p35.ops.len(), 2);
    assert!(
        p35.ops
            .iter()
            .all(|op| matches!(op, PlannedOp::TrashRemote { .. })),
        "expected TrashRemote ops, got {:?}",
        p35.ops
    );
    let writes_before = remote.write_calls();
    execute_plan(&ctx35, &acct, &p35, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    // Safety Gate held the top-level folder delete: zero Drive writes AND NOT re-downloaded locally!
    assert_eq!(remote.write_calls(), writes_before);
    assert!(!fs.all_paths().contains(&RelPath::new(vec!["test2".into()])));

    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].direction, "local_to_remote");
    assert_eq!(holds[0].item_count, 2);

    // User approves the Safety Hold -> moves `hello.txt` and `test2` to Google Drive Trash!
    SafetyGate::approve_hold(&db, &acct, holds[0].id, ctx35.now).unwrap();
    let p_exec = plan(&ctx35, &state35);
    execute_plan(&ctx35, &acct, &p_exec, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let after_items: HashMap<FileId, bool> = remote
        .all_items()
        .into_iter()
        .map(|i| (i.id, i.trashed))
        .collect();
    assert_eq!(after_items.get(&test2_dir.id), Some(&true));
    assert_eq!(after_items.get(&hello_file.id), Some(&true));
    assert!(db.list_synced_nodes(&acct).unwrap().is_empty());
    assert!(!fs.all_paths().contains(&RelPath::new(vec!["test2".into()])));

    // Clean convergence on subsequent cycle.
    let p_done = plan(&ctx35, &build_state(&db, &acct, &fs));
    assert!(p_done.ops.is_empty());
}

/// Phase 4 Scenario 2:
/// Rejecting a `local_to_remote` Safety Gate hold (`restore_hold`) restores the deleted files back
/// from Google Drive onto the local Mac instead of trashing them on Drive.
#[tokio::test]
async fn scenario_local_top_level_delete_safety_hold_restore_restores_from_drive() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-t", "root", "Projects", base_time());
    remote.put_file(
        "f-t1",
        "dir-t",
        "plan.md",
        "r1",
        b"important".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let _ = fs
        .hold(&RelPath::new(vec!["Projects".into()]), OpId(901))
        .unwrap();

    // Local delete triggers top-level folder Safety Hold.
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].direction, "local_to_remote");

    // User chooses "Restore / Keep Files" -> next sync re-downloads from Drive!
    SafetyGate::restore_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Projects".into(), "plan.md".into()]))
            .as_deref(),
        Some(b"important".as_slice())
    );
    assert!(remote.all_items().iter().all(|i| !i.trashed));
}

/// Mandatory Failure Scenario #9:
/// 5,000 files disappear locally -> Safety Gate holds every single remote trash while
/// non-destructive sync continues unaffected.
#[tokio::test]
async fn scenario_5000_files_disappear_locally_safety_gate_holds_every_remote_trash() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    // Seed 5,000 synced files inside `Docs/` directly into DB + SimRemote, and remove them locally.
    let dir = remote.put_folder("dir-docs", "root", "Docs", base_time());
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &dir, None)
        .unwrap();
    let dir_fp = fs.seed_dir(RelPath::new(vec!["Docs".into()]));
    db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
        account_id: acct.clone(),
        file_id: dir.id.clone(),
        local_file_id: dir_fp.local_file_id,
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: "Docs".into(),
        agreed_local_name: "Docs".into(),
        name_key: "docs".into(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: None,
        content_md5: None,
        revision_id: None,
        size: 0,
        mtime_nanos: dir_fp.mtime_nanos,
    })
    .unwrap();

    for i in 0..5_000u32 {
        let fid = format!("f-{i}");
        let name = format!("file-{i:04}.txt");
        let item = remote.put_file(&fid, "dir-docs", &name, "r1", b"x".to_vec(), base_time());
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, None)
            .unwrap();
        db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
            account_id: acct.clone(),
            file_id: item.id,
            local_file_id: gdrox_core::LocalFileId(i.to_le_bytes().to_vec()),
            agreed_parent_file_id: Some(FileId("dir-docs".into())),
            agreed_drive_name: name.clone(),
            agreed_local_name: name.clone(),
            name_key: name.to_lowercase(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: item.sha256,
            content_md5: None,
            revision_id: item.head_revision_id,
            size: 1,
            mtime_nanos: 1,
        })
        .unwrap();
    }

    // Also add 1 brand-new remote file to verify non-destructive sync continues during hold.
    let fresh = remote.put_file(
        "f-fresh",
        "dir-docs",
        "still-syncs.txt",
        "rf1",
        b"alive".to_vec(),
        base_time(),
    );
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &fresh, None)
        .unwrap();

    let p = plan(&ctx, &build_state(&db, &acct, &fs));
    let trash_count = p
        .ops
        .iter()
        .filter(|op| matches!(op, PlannedOp::TrashRemote { .. }))
        .count();
    assert_eq!(trash_count, 5_000);

    let writes_before = remote.write_calls();
    execute_plan(&ctx, &acct, &p, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // ZERO remote trashes executed; Safety Gate holds all 5,000!
    assert_eq!(remote.write_calls(), writes_before);
    assert!(remote.all_items().iter().all(|i| !i.trashed));
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].direction, "local_to_remote");
    assert_eq!(holds[0].item_count, 5_000);

    // Non-destructive download STILL completed!
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Docs".into(), "still-syncs.txt".into()]))
            .as_deref(),
        Some(b"alive".as_slice())
    );
}

/// Mandatory Failure Scenario #11:
/// Parent folder containing excluded or detached subfolders is deleted locally -> synced children
/// are trashed, while the remote parent folder and its excluded/detached subfolders survive!
#[tokio::test]
async fn scenario_parent_with_excluded_or_detached_subfolders_deleted_locally_preserves_remote_folders()
 {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-parent", "root", "Parent", base_time());
    remote.put_folder("dir-synced", "dir-parent", "SyncedChild", base_time());
    remote.put_file(
        "f-synced",
        "dir-synced",
        "visible.txt",
        "rs1",
        b"visible".to_vec(),
        base_time(),
    );
    remote.put_folder("dir-excluded", "dir-parent", "ExcludedSub", base_time());
    remote.put_file(
        "f-excluded",
        "dir-excluded",
        "hidden.txt",
        "re1",
        b"hidden".to_vec(),
        base_time(),
    );
    remote.put_folder("dir-detached", "dir-parent", "DetachedSub", base_time());
    remote.put_file(
        "f-detached",
        "dir-detached",
        "detached.txt",
        "rd1",
        b"detached".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    db.set_selection_rule(
        &acct,
        &FileId("dir-excluded".into()),
        SelectionMode::Exclude,
        None,
    )
    .unwrap();
    db.set_selection_rule(
        &acct,
        &FileId("dir-detached".into()),
        SelectionMode::Detached,
        None,
    )
    .unwrap();

    // Initial sync downloads only Parent/SyncedChild/visible.txt.
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // User deletes `Parent` locally!
    let _ = fs
        .hold(&RelPath::new(vec!["Parent".into()]), OpId(902))
        .unwrap();

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    // `Parent` MUST NOT be in TrashRemote because it holds excluded & detached descendants!
    assert!(
        !p1.ops.iter().any(|op| matches!(
            op,
            PlannedOp::TrashRemote { file_id, .. } if file_id.0 == "dir-parent"
        )),
        "remote parent with excluded/detached subfolders must NEVER be trashed"
    );

    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let trashed_map: HashMap<String, bool> = remote
        .all_items()
        .into_iter()
        .map(|i| (i.id.0, i.trashed))
        .collect();
    // Synced children were trashed.
    assert_eq!(trashed_map.get("f-synced"), Some(&true));
    assert_eq!(trashed_map.get("dir-synced"), Some(&true));
    // Parent + excluded + detached remote folders & files ALL SURVIVED!
    assert_eq!(trashed_map.get("dir-parent"), Some(&false));
    assert_eq!(trashed_map.get("dir-excluded"), Some(&false));
    assert_eq!(trashed_map.get("f-excluded"), Some(&false));
    assert_eq!(trashed_map.get("dir-detached"), Some(&false));
    assert_eq!(trashed_map.get("f-detached"), Some(&false));
}

/// Phase 4 Conflict Rule: Delete vs Edit -> Edit wins (re-downloads instead of trashing).
#[tokio::test]
async fn scenario_local_delete_vs_remote_edit_edit_wins_and_redownloads() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-sub", "root", "Sub", base_time());
    remote.put_file(
        "f1",
        "dir-sub",
        "doc.txt",
        "r1",
        b"v1".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Deleted locally AND edited remotely before sync!
    let _ = fs
        .hold(
            &RelPath::new(vec!["Sub".into(), "doc.txt".into()]),
            OpId(903),
        )
        .unwrap();
    remote.put_file(
        "f1",
        "dir-sub",
        "doc.txt",
        "r2",
        b"v2-edited-remotely".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Sub".into(), "doc.txt".into()]))
            .as_deref(),
        Some(b"v2-edited-remotely".as_slice())
    );
    let item = remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == "f1")
        .unwrap();
    assert!(!item.trashed);
}

/// Phase 4 Folder-Trash Freshness Guard:
/// If a new remote file is added inside a folder right before the folder is trashed, the executor
/// detects the surviving child and keeps the Drive folder alive so the new file is never swept up.
#[tokio::test]
async fn scenario_folder_trash_aborts_if_new_remote_child_appears_before_trash() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-wrap", "root", "Wrap", base_time());
    remote.put_folder("dir-sub", "dir-wrap", "Sub", base_time());
    remote.put_file("f-a", "dir-sub", "a.txt", "ra1", b"a".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Delete `Wrap/Sub` locally.
    let _ = fs
        .hold(&RelPath::new(vec!["Wrap".into(), "Sub".into()]), OpId(904))
        .unwrap();

    // Plan TrashRemote for Sub/a.txt and Sub.
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));

    // Before execution, a brand-new file arrives remotely inside `dir-sub` (known in remote_node).
    let fresh = remote.put_file(
        "f-new",
        "dir-sub",
        "fresh.txt",
        "rf1",
        b"brand new".to_vec(),
        base_time(),
    );
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &fresh, None)
        .unwrap();

    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let trashed_map: HashMap<String, bool> = remote
        .all_items()
        .into_iter()
        .map(|i| (i.id.0, i.trashed))
        .collect();
    assert_eq!(trashed_map.get("f-a"), Some(&true));
    // `dir-sub` MUST NOT be trashed because `f-new` is still inside it!
    assert_eq!(trashed_map.get("dir-sub"), Some(&false));
    assert_eq!(trashed_map.get("f-new"), Some(&false));
}

/// #119: the pull right before a folder trash must succeed. When it fails, the folder is not
/// trashed (a file just added on Drive would be swept into Trash); once it succeeds, the new
/// child is seen and the folder is kept.
#[tokio::test]
async fn scenario_folder_trash_waits_when_the_pre_trash_pull_fails() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-wrap", "root", "Wrap", base_time());
    remote.put_folder("dir-sub", "dir-wrap", "Sub", base_time());
    remote.put_file("f-a", "dir-sub", "a.txt", "ra1", b"a".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);
    db.save_cursor(
        &acct,
        &FeedId::MyDrive,
        &gdrox_core::PageToken("t0".into()),
        None,
    )
    .unwrap();
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let _ = fs
        .hold(&RelPath::new(vec!["Wrap".into(), "Sub".into()]), OpId(905))
        .unwrap();
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));

    // A file lands in `Sub` on Drive. Only the change feed knows about it.
    let fresh = remote.put_file(
        "f-new",
        "dir-sub",
        "fresh.txt",
        "rf1",
        b"brand new".to_vec(),
        base_time(),
    );
    remote.push_change(&FeedId::MyDrive, fresh);
    let trashed = |id: &str| {
        remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == id)
            .unwrap()
            .trashed
    };

    // 1. The pull fails: the folder op stops, nothing is trashed on stale data.
    remote.inject_next_changes_error(gdrox_sim::RemoteErrorKind::Transport("offline".into()));
    let res = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None).await;
    assert!(res.is_err(), "the folder trash must fail, got {res:?}");
    assert!(!trashed("dir-sub"));
    assert!(!trashed("f-new"));

    // 2. The pull succeeds: the new child is seen and the folder is kept.
    let _ = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None).await;
    assert!(!trashed("dir-sub"));
    assert!(!trashed("f-new"));
    assert!(
        db.list_remote_nodes(&acct)
            .unwrap()
            .iter()
            .any(|r| r.id.0 == "f-new"),
        "the pre-trash pull applied the change"
    );
}

/// #119: an expired cursor forces a re-listing; if Drive says that listing is incomplete, the
/// folder is kept even though the old cursor is still saved.
#[tokio::test]
async fn scenario_folder_trash_keeps_folder_when_relisting_is_incomplete() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(base_time(), ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-wrap", "root", "Wrap", base_time());
    remote.put_folder("dir-sub", "dir-wrap", "Sub", base_time());
    remote.put_file("f-a", "dir-sub", "a.txt", "ra1", b"a".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);
    db.save_cursor(
        &acct,
        &FeedId::MyDrive,
        &gdrox_core::PageToken("t0".into()),
        None,
    )
    .unwrap();
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let _ = fs
        .hold(&RelPath::new(vec!["Wrap".into(), "Sub".into()]), OpId(906))
        .unwrap();
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));

    remote.inject_next_changes_error(gdrox_sim::RemoteErrorKind::InvalidChangeToken);
    remote.set_incomplete_listing(true);
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let sub = remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == "dir-sub")
        .unwrap();
    assert!(
        !sub.trashed,
        "folder must be kept when its contents can't be confirmed"
    );
}

/// Holding Area UI/CLI Delete:
/// Permanently deleting a specific entry from the 30-day holding area purges via `PurgePermit`,
/// removes the DB row, and logs to `activity_log`.
#[tokio::test]
async fn scenario_delete_held_item_purges_via_safety_gate_and_logs_audit() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let now = base_time();

    let path = RelPath::new(vec!["old.txt".into()]);
    fs.seed_file(path.clone(), b"held bytes".to_vec());
    let held = fs.hold(&path, OpId(1)).unwrap();
    let id = db
        .record_held_item(&gdrox_core::HeldItemRow {
            id: 0,
            account_id: acct.clone(),
            file_id: Some(FileId("f-old".into())),
            original_rel_path: path.clone(),
            held_path: held.path.display().to_string(),
            reason: "remote_deleted_or_excluded".into(),
            reason_message: None,
            size_bytes: 10,
            held_at: now,
            expires_at: now + SignedDuration::from_hours(30 * 24),
            content_stamp: None,
        })
        .unwrap();
    assert_eq!(fs.held_count(), 1);
    assert_eq!(db.list_held_items(&acct).unwrap().len(), 1);

    let deleted = delete_held_item(&acct, id, now, &db, &fs).unwrap();
    assert_eq!(deleted.original_rel_path, path);
    assert_eq!(fs.held_count(), 0);
    assert!(db.list_held_items(&acct).unwrap().is_empty());

    let logs = db
        .query_activity(&acct, None, Some("holding_delete"), None, 10)
        .unwrap();
    assert_eq!(logs.len(), 1);
    // Keep unused import check happy across platforms.
    let _ = EntryKind::File;
}

/// "Empty Holding" deletes every held item of the account through the same gated, logged path.
#[tokio::test]
async fn scenario_empty_holding_deletes_every_held_item_and_logs_each() {
    let acct = AccountId("acct-1".into());
    let other = AccountId("acct-2".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let now = base_time();

    for (i, (owner, name)) in [(&acct, "a.txt"), (&acct, "b.txt"), (&other, "c.txt")]
        .into_iter()
        .enumerate()
    {
        let path = RelPath::new(vec![name.into()]);
        fs.seed_file(path.clone(), b"12345".to_vec());
        let held = fs.hold(&path, OpId(i as u64 + 1)).unwrap();
        db.record_held_item(&gdrox_core::HeldItemRow {
            id: 0,
            account_id: owner.clone(),
            file_id: None,
            original_rel_path: path,
            held_path: held.path.display().to_string(),
            reason: "test".into(),
            reason_message: None,
            size_bytes: 5,
            held_at: now,
            expires_at: now + SignedDuration::from_hours(30 * 24),
            content_stamp: None,
        })
        .unwrap();
    }

    let items = gdrox_core::empty_holding(&acct, now, &db, &fs).unwrap();
    assert_eq!(items, 2);
    assert!(db.list_held_items(&acct).unwrap().is_empty());
    assert_eq!(
        db.list_held_items(&other).unwrap().len(),
        1,
        "other accounts untouched"
    );
    assert_eq!(fs.held_count(), 1);
    let logs = db
        .query_activity(&acct, None, Some("holding_delete"), None, 10)
        .unwrap();
    assert_eq!(logs.len(), 2);
}
