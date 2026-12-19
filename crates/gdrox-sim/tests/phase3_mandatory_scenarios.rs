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
use std::sync::Arc;

use gdrox_core::{
    AccountId, ConflictResolution, CrashPoint, ExecError, ExecOptions, FeedId, FileId, PlanContext,
    PlannedOp, ProfileSyncMode, RelPath, RemoteProvider, SafetyGate, SelectionMode, StateDb,
    SyncController, TreeState, VolumeRules, execute_plan, execute_plan_with_options, plan,
    recover_on_launch, resolve_conflict,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::Timestamp;

fn base_time() -> Timestamp {
    Timestamp::from_second(1_796_200_000).unwrap()
}

fn make_ctx(mode: ProfileSyncMode) -> PlanContext {
    PlanContext {
        now: base_time(),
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

/// Phase 3 Mandatory Scenario 1:
/// Writes remain strictly blocked until the initial dry-run report is approved AND Write Mode
/// (`ReadWrite`) is explicitly enabled.
#[tokio::test]
async fn scenario_writes_blocked_until_approved_and_write_mode_enabled() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();

    fs.seed_dir(RelPath::new(vec!["LocalFolder".into()]));
    fs.seed_file(
        RelPath::new(vec!["LocalFolder".into(), "new.txt".into()]),
        b"local-only-content".to_vec(),
    );

    // 1. DryRunPendingReview -> hard-blocked (zero writes).
    let dry_ctx = make_ctx(ProfileSyncMode::DryRunPendingReview);
    let dry_plan = plan(&dry_ctx, &build_state(&db, &acct, &fs));
    assert_eq!(dry_plan.report.upload_count, 2); // dir + file
    let err = execute_plan(&dry_ctx, &acct, &dry_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExecError::WritesBlocked(ProfileSyncMode::DryRunPendingReview)
    ));
    assert_eq!(remote.write_calls(), 0);

    // 2. ReadOnly -> outbound writes still deferred, zero Drive writes.
    let ro_ctx = make_ctx(ProfileSyncMode::ReadOnly);
    let ro_plan = plan(&ro_ctx, &build_state(&db, &acct, &fs));
    let ro_sum = execute_plan(&ro_ctx, &acct, &ro_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(ro_sum.deferred_ops, 2);
    assert_eq!(remote.write_calls(), 0);

    // 3. ReadWrite -> folder created first, then file uploaded into it!
    let rw_ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let rw_plan = plan(&rw_ctx, &build_state(&db, &acct, &fs));
    let rw_sum = execute_plan(&rw_ctx, &acct, &rw_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(rw_sum.completed_ops, 2);
    assert_eq!(remote.write_calls(), 2);

    let items = remote.all_items();
    assert_eq!(items.len(), 2);
    let folder = items.iter().find(|i| i.name == "LocalFolder").unwrap();
    let file = items.iter().find(|i| i.name == "new.txt").unwrap();
    assert_eq!(file.parent_id.as_ref(), Some(&folder.id));
    assert_eq!(
        remote.read_head_bytes(&file.id.0).as_deref(),
        Some(b"local-only-content".as_slice())
    );
}

/// Phase 3 Mandatory Scenario 2:
/// Upload succeeds on Drive, but the reply is lost before SQLite commit -> recovery verifies
/// by `reserved_file_id` + checksum and commits with ZERO duplicate files.
#[tokio::test]
async fn scenario_upload_reply_lost_recovers_with_zero_duplicate_file() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    fs.seed_file(
        RelPath::new(vec!["proposal.txt".into()]),
        b"important-proposal-v1".to_vec(),
    );

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let err = execute_plan(
        &ctx,
        &acct,
        &p1,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(CrashPoint::AfterUploadReplyLost),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        ExecError::InjectedCrash(CrashPoint::AfterUploadReplyLost)
    ));
    // Remote HAS the file, but synced_node does not yet.
    assert_eq!(remote.all_items().len(), 1);
    assert!(db.list_synced_nodes(&acct).unwrap().is_empty());

    // Launch recovery checks `remote.metadata(&reserved_file_id)`, verifies hash, and commits.
    let recovered = recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(db.list_synced_nodes(&acct).unwrap().len(), 1);

    // Subsequent sync pass is a complete no-op with ZERO duplicate upload!
    let writes_before = remote.write_calls();
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(p2.ops.is_empty());
    let sum2 = execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum2.completed_ops, 0);
    assert_eq!(remote.write_calls(), writes_before);
    assert_eq!(remote.all_items().len(), 1);
}

/// Phase 3 Mandatory Scenario 3:
/// File changes on disk mid-upload -> the COW snapshot uploads v1 consistently, and the next
/// sync pass automatically detects and uploads v2.
#[tokio::test]
async fn scenario_file_changes_during_upload_uploads_clone_then_queues_v2() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = Arc::new(SimFs::new(VolumeRules::macos_apfs_default()));
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    let path = RelPath::new(vec!["notes.txt".into()]);
    fs.seed_file(path.clone(), b"version-1-snapshot".to_vec());

    // Mutate `notes.txt` on disk WHILE v1 is being uploaded!
    let fs_hook = fs.clone();
    let path_hook = path.clone();
    remote.set_next_upload_hook(move || {
        fs_hook.edit_file_in_place(&path_hook, b"version-2-saved-mid-upload".to_vec());
    });

    // Pass 1: uploads consistent v1 snapshot.
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let sum1 = execute_plan(&ctx, &acct, &p1, &db, fs.as_ref(), &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum1.completed_ops, 1);
    let fid = remote.all_items()[0].id.clone();
    assert_eq!(
        remote.read_head_bytes(&fid.0).as_deref(),
        Some(b"version-1-snapshot".as_slice())
    );

    // Pass 2: automatically sees disk has v2 != synced v1 and uploads v2 to the SAME fileId!
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert_eq!(p2.report.upload_count, 1);
    let sum2 = execute_plan(&ctx, &acct, &p2, &db, fs.as_ref(), &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum2.completed_ops, 1);
    assert_eq!(remote.all_items().len(), 1);
    assert_eq!(
        remote.read_head_bytes(&fid.0).as_deref(),
        Some(b"version-2-saved-mid-upload".as_slice())
    );
}

/// Phase 3 Mandatory Scenario 4:
/// Remote file is deleted/trashed during upload -> local edit is preserved, uploaded as a
/// new Drive file, and an `edit_vs_delete` conflict is recorded.
#[tokio::test]
async fn scenario_remote_file_deleted_during_upload_preserves_edit_and_records_conflict() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_file(
        "f-draft",
        "root",
        "draft.txt",
        "r1",
        b"v1".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    // Initial download to establish synced baseline.
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // User edits locally, while on Drive someone trashes `f-draft` BEFORE upload runs!
    let path = RelPath::new(vec!["draft.txt".into()]);
    fs.edit_file_in_place(&path, b"v2-important-local-edit".to_vec());
    remote.mark_trashed_remotely("f-draft");

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let sum1 = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum1.completed_ops, 1);
    assert_eq!(sum1.conflicts_recorded, 1);

    // Local file is intact on disk, and a new non-trashed Drive file holds the preserved edit!
    assert_eq!(
        fs.read_file(&path).as_deref(),
        Some(b"v2-important-local-edit".as_slice())
    );
    let active_remote: Vec<_> = remote
        .all_items()
        .into_iter()
        .filter(|i| !i.trashed && i.name == "draft.txt")
        .collect();
    assert_eq!(active_remote.len(), 1);
    assert_ne!(active_remote[0].id, FileId("f-draft".into()));
    assert_eq!(
        remote.read_head_bytes(&active_remote[0].id.0).as_deref(),
        Some(b"v2-important-local-edit".as_slice())
    );
    let conflicts = db.list_conflicts(&acct, Some("open")).unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].kind, "edit_vs_delete");
}

/// Phase 3 Mandatory Scenario 5:
/// Case-only rename on case-insensitive APFS (`Report.txt` -> `report.txt`) updates Drive
/// metadata in place and preserves the exact same `fileId`.
#[tokio::test]
async fn scenario_case_only_rename_preserves_same_file_id() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_file(
        "f-rep",
        "root",
        "Report.txt",
        "r1",
        b"annual-report".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // User performs a case-only rename locally.
    fs.user_rename(
        &RelPath::new(vec!["Report.txt".into()]),
        &RelPath::new(vec!["report.txt".into()]),
    );

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let sum1 = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum1.completed_ops, 1);

    let meta = remote.metadata(&FileId("f-rep".into())).await.unwrap();
    assert_eq!(meta.name, "report.txt");
    assert_eq!(remote.all_items().len(), 1);
}

/// Phase 3 Mandatory Scenario 6:
/// Save-by-rename (atomic editor save creating a new inode at the same path) updates the
/// existing `fileId` in place instead of deleting or creating a duplicate file.
#[tokio::test]
async fn scenario_save_by_rename_inode_replacement_preserves_file_id() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_file(
        "f-doc",
        "root",
        "doc.txt",
        "r1",
        b"old".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // `seed_file` allocates a brand-new inode at `doc.txt` (same as atomic save-by-rename).
    fs.seed_file(
        RelPath::new(vec!["doc.txt".into()]),
        b"new-via-atomic-save".to_vec(),
    );

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let sum1 = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum1.completed_ops, 1);
    assert_eq!(remote.all_items().len(), 1);
    assert_eq!(
        remote.read_head_bytes("f-doc").as_deref(),
        Some(b"new-via-atomic-save".as_slice())
    );
}

/// Phase 3 Mandatory Scenario 7:
/// Concurrent edit-vs-edit conflict preserves both versions, supports journaled `KeepLocal`
/// resolution, AND post-upload revision-race detection catches an intermediate remote revision.
#[tokio::test]
async fn scenario_concurrent_edits_revision_race_and_keep_local_resolution() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_file(
        "f-shared",
        "root",
        "shared.txt",
        "r1",
        b"base-v1".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Part A: Both local and remote edit `shared.txt` with different contents.
    fs.edit_file_in_place(
        &RelPath::new(vec!["shared.txt".into()]),
        b"local-edit".to_vec(),
    );
    remote.put_file(
        "f-shared",
        "root",
        "shared.txt",
        "r2",
        b"remote-edit".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let sum1 = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum1.conflicts_recorded, 1);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["shared.txt".into()]))
            .as_deref(),
        Some(b"remote-edit".as_slice())
    );

    let open = db.list_conflicts(&acct, Some("open")).unwrap();
    assert_eq!(open.len(), 1);
    let conflict_id = open[0].id;

    // Resolve with `KeepLocal`: local version promoted to `shared.txt`, uploaded as new revision,
    // and displaced remote version safely preserved in 30-day holding area!
    let msg = resolve_conflict(
        &acct,
        conflict_id,
        ConflictResolution::KeepLocal,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions::default(),
        base_time(),
        &db,
        &fs,
        &remote,
    )
    .await
    .unwrap();
    assert!(msg.contains("promoted local version"));
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["shared.txt".into()]))
            .as_deref(),
        Some(b"local-edit".as_slice())
    );
    assert_eq!(
        remote.read_head_bytes("f-shared").as_deref(),
        Some(b"local-edit".as_slice())
    );
    assert!(db.list_conflicts(&acct, Some("open")).unwrap().is_empty());
    assert!(fs.held_count() >= 1);

    // Part B: Post-upload revision race (unknown revision slips in between base and our upload).
    fs.edit_file_in_place(
        &RelPath::new(vec!["shared.txt".into()]),
        b"local-edit-2".to_vec(),
    );
    remote.inject_concurrent_revision_on_next_upload(
        "f-shared",
        "r-concurrent-sneak",
        b"sneaky-remote-revision".to_vec(),
    );
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    let sum2 = execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(sum2.conflicts_recorded, 1);
    let race_conflicts = db.list_conflicts(&acct, Some("open")).unwrap();
    assert_eq!(race_conflicts.len(), 1);
    assert_eq!(race_conflicts[0].kind, "revision_race_conflict");
}

/// Phase 3 Mandatory Scenario 8:
/// Rename cycle (`a.txt` <-> `b.txt`) breaks cleanly via temporary sibling name without clobbering.
#[tokio::test]
async fn scenario_rename_cycle_breaks_cleanly_without_clobber() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_file("fa", "root", "a.txt", "ra1", b"AAA".to_vec(), base_time());
    remote.put_file("fb", "root", "b.txt", "rb1", b"BBB".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Remotely swap names: fa -> b.txt, fb -> a.txt!
    remote.put_file("fa", "root", "b.txt", "ra1", b"AAA".to_vec(), base_time());
    remote.put_file("fb", "root", "a.txt", "rb1", b"BBB".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: db.list_remote_nodes(&acct).unwrap(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let p1 = plan(&ctx, &state);
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert_eq!(
        fs.read_file(&RelPath::new(vec!["a.txt".into()])).as_deref(),
        Some(b"BBB".as_slice())
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["b.txt".into()])).as_deref(),
        Some(b"AAA".as_slice())
    );
}

/// Phase 3 Regression:
/// When selective sync excludes the Drive root (`root = Exclude`, specific folders = `Include`),
/// creating a new top-level local folder + file (or loose root file) must still be detected,
/// uploaded, and marked `SelectionMode::Include` so subsequent cycles keep them synced instead
/// of moving them to holding — while a new local folder colliding with an excluded remote folder
/// merges into it: its contents upload into the excluded Drive folder, nothing else downloads (#79).
#[tokio::test]
async fn scenario_new_top_level_folder_and_file_upload_when_root_selectively_excluded() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    // Remote has an included folder (`Work`) and an excluded folder (`Archive`).
    remote.put_folder("dir-work", "root", "Work", base_time());
    remote.put_file(
        "f-work-1",
        "dir-work",
        "spec.txt",
        "rw1",
        b"work spec".to_vec(),
        base_time(),
    );
    remote.put_folder("dir-archive", "root", "Archive", base_time());
    remote.put_file(
        "f-arch-1",
        "dir-archive",
        "old.txt",
        "ra1",
        b"old archive".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    // Mirrors `gdrox config --include Work`: root is Exclude, Work is Include.
    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();
    db.set_selection_rule(
        &acct,
        &FileId("dir-work".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();

    // Initial sync downloads only `Work`, never `Archive`.
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(
        fs.read_file(&RelPath::new(vec!["Work".into(), "spec.txt".into()]))
            .is_some()
    );
    assert!(
        fs.read_file(&RelPath::new(vec!["Archive".into(), "old.txt".into()]))
            .is_none()
    );

    // User creates a new top-level folder `test` + `test/test.txt`, plus a loose file `note.txt`.
    fs.seed_dir(RelPath::new(vec!["test".into()]));
    fs.seed_file(
        RelPath::new(vec!["test".into(), "test.txt".into()]),
        b"hello from new folder".to_vec(),
    );
    fs.seed_file(
        RelPath::new(vec!["note.txt".into()]),
        b"loose root note".to_vec(),
    );

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert_eq!(p1.report.upload_count, 3);
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let remote_items = remote.all_items();
    let test_dir = remote_items
        .iter()
        .find(|i| i.name == "test" && i.parent_id == Some(FileId("root".into())))
        .expect("new top-level folder `test` must be created on Drive");
    let test_file = remote_items
        .iter()
        .find(|i| i.name == "test.txt" && i.parent_id == Some(test_dir.id.clone()))
        .expect("`test/test.txt` must be uploaded inside `test`");
    let note_file = remote_items
        .iter()
        .find(|i| i.name == "note.txt" && i.parent_id == Some(FileId("root".into())))
        .expect("loose root file `note.txt` must be uploaded");

    // Newly uploaded top-level items under excluded root must be explicitly marked Include.
    let rules = db.list_selection_rules(&acct).unwrap();
    assert_eq!(
        rules.get(&FileId("root".into())),
        Some(&SelectionMode::Exclude)
    );
    assert_eq!(rules.get(&test_dir.id), Some(&SelectionMode::Include));
    assert_eq!(rules.get(&note_file.id), Some(&SelectionMode::Include));
    // Child inside `test` inherits Include from `test` (no redundant rule needed).
    assert_eq!(rules.get(&test_file.id), None);

    // Subsequent cycle must be a clean no-op with ZERO holds/deletes and Archive still excluded.
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p2.ops.is_empty(),
        "expected clean convergence on next cycle, got {:?}",
        p2.ops
    );
    assert_eq!(fs.held_count(), 0);

    // Selective sync merge (#79): creating local `Archive/child.txt` where the excluded remote
    // `Archive` lives uploads `child.txt` INTO `Archive`, without renaming or downloading `old.txt`.
    fs.seed_dir(RelPath::new(vec!["Archive".into()]));
    fs.seed_file(
        RelPath::new(vec!["Archive".into(), "child.txt".into()]),
        b"conflict child".to_vec(),
    );
    let p3 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert_eq!(p3.report.upload_count, 1);
    execute_plan(&ctx, &acct, &p3, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let archive_items = remote.all_items();
    assert!(
        !archive_items
            .iter()
            .any(|i| i.name.contains("selective sync conflict")),
        "no conflict folder may be created"
    );
    let child = archive_items
        .iter()
        .find(|i| i.name == "child.txt" && i.parent_id == Some(FileId("dir-archive".into())))
        .expect("`child.txt` must be uploaded into the existing excluded `Archive` folder");
    let rules = db.list_selection_rules(&acct).unwrap();
    assert_eq!(rules.get(&child.id), Some(&SelectionMode::Include));
    assert_eq!(rules.get(&FileId("dir-archive".into())), None);

    // Next pass adopts `Archive` as a bridge folder; `old.txt` stays excluded.
    let p_adopt = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p_adopt, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(
        fs.read_file(&RelPath::new(vec!["Archive".into(), "old.txt".into()]))
            .is_none()
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Archive".into(), "child.txt".into()]))
            .as_deref(),
        Some(b"conflict child".as_slice())
    );
    assert_eq!(fs.held_count(), 0);

    // Converges cleanly on the following pass.
    let p4 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p4.ops.is_empty(),
        "expected clean convergence after selective-sync merge upload, got {:?}",
        p4.ops
    );
}

/// Phase 3 Regression:
/// When a synced top-level folder (`/test`) and child (`/test/test.txt`) are trashed in Google
/// Drive while running in `ReadWrite` mode, the planner must NEVER re-upload them as new items
/// (neither before nor while the top-level-folder Safety Gate hold is pending). Once the Safety
/// Gate hold is approved, both are moved cleanly to the 30-day holding area and local copies are
/// removed.
#[tokio::test]
async fn scenario_remote_trash_of_top_level_folder_never_reuploads_and_holds_after_safety_approval()
{
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    // Root is Exclude (selective sync mode).
    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    // Create `/test` + `/test/test.txt` locally and upload them to Drive.
    fs.seed_dir(RelPath::new(vec!["test".into()]));
    fs.seed_file(
        RelPath::new(vec!["test".into(), "test.txt".into()]),
        b"delete me from drive".to_vec(),
    );
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let test_dir = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "test" && !i.trashed)
        .expect("`test` uploaded");
    let test_file = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "test.txt" && !i.trashed)
        .expect("`test.txt` uploaded");
    let writes_before_trash = remote.write_calls();

    // User moves `/test` (and `/test/test.txt`) to Trash in Google Drive.
    remote.mark_trashed_remotely(&test_dir.id.0);
    remote.mark_trashed_remotely(&test_file.id.0);
    sync_remote_into_db(&db, &acct, &remote);

    // Next cycle in ReadWrite mode must plan ONLY HoldLocal ops — ZERO CreateRemoteDir / UploadNew!
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p1.ops
            .iter()
            .all(|op| matches!(op, PlannedOp::HoldLocal { .. })),
        "expected only HoldLocal ops after remote trash, got {:?}",
        p1.ops
    );
    assert_eq!(p1.ops.len(), 2);

    // Safety Gate pauses removal because a top-level folder disappeared — zero Drive writes!
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        remote.write_calls(),
        writes_before_trash,
        "must never re-upload trashed folder while waiting on safety gate"
    );
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].item_count, 2);

    // A repeated sync cycle while the hold is still pending also performs zero Drive writes.
    let p1_again = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1_again, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(remote.write_calls(), writes_before_trash);

    // User approves the Safety Hold -> local `/test` and `/test/test.txt` move to 30-day holding!
    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    // A download arrives at the same time: approved holds must come before transfers, since the
    // agent re-plans after each time slice and a long download backlog starved them, using up the
    // approval and re-opening the same hold forever.
    remote.put_folder("d-keep", "root", "keep", base_time());
    remote.put_file(
        "f-new",
        "d-keep",
        "new.txt",
        "r1",
        b"new".to_vec(),
        base_time(),
    );
    db.set_selection_rule(
        &acct,
        &FileId("d-keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    sync_remote_into_db(&db, &acct, &remote);
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    let first_hold = p2
        .ops
        .iter()
        .position(|op| matches!(op, PlannedOp::HoldLocal { .. }));
    let first_download = p2
        .ops
        .iter()
        .position(|op| matches!(op, PlannedOp::DownloadNew { .. }));
    assert!(
        matches!((first_hold, first_download), (Some(h), Some(d)) if h < d),
        "holds must be planned before downloads, got {:?}",
        p2.ops
    );
    // A slice that ends after the first op must still run every approved hold, before any
    // download (the Safety Gate used to append allowed deletions after all transfers).
    let downloads_before = remote.download_calls();
    let opts = ExecOptions {
        yield_after: Some(std::time::Duration::ZERO),
        ..ExecOptions::default()
    };
    let summary = execute_plan_with_options(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, &opts)
        .await
        .unwrap();
    assert!(summary.yielded_for_refresh);
    assert_eq!(
        fs.held_count(),
        2,
        "both approved holds run within the slice"
    );
    assert_eq!(
        remote.download_calls(),
        downloads_before,
        "download waits for the next slice"
    );
    let p2_rest = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p2_rest, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(
        db.list_safety_holds(&acct, Some("pending"))
            .unwrap()
            .is_empty(),
        "no hold re-opened"
    );

    assert!(
        fs.read_file(&RelPath::new(vec!["test".into(), "test.txt".into()]))
            .is_none()
    );
    assert!(!fs.all_paths().contains(&RelPath::new(vec!["test".into()])));
    assert_eq!(fs.held_count(), 2);
    assert_eq!(remote.write_calls(), writes_before_trash);

    // Following cycle converges with zero ops and zero duplicate folders on Drive.
    let p3 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p3.ops.is_empty(),
        "expected clean convergence after holding trashed folder, got {:?}",
        p3.ops
    );
}

/// Phase 3 Regression:
/// If a synced local directory disappears and is recreated with a new inode (e.g. deleted locally
/// before Phase 4 remote trash is enabled, then restored from Drive), `synced_node.local_file_id`
/// MUST refresh to the new inode so a subsequent remote trash matches cleanly without leaving
/// orphaned `synced_node` rows or UNIQUE constraint errors.
#[tokio::test]
async fn scenario_recreated_local_dir_refreshes_inode_and_prunes_orphaned_synced_rows() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    // Create and upload `/test` + `/test/test.txt`.
    fs.seed_dir(RelPath::new(vec!["test".into()]));
    fs.seed_file(
        RelPath::new(vec!["test".into(), "test.txt".into()]),
        b"payload".to_vec(),
    );
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let test_dir = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "test" && !i.trashed)
        .expect("`test` uploaded");
    let test_file = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "test.txt" && !i.trashed)
        .expect("`test.txt` uploaded");
    let orig_dir_inode = db
        .list_synced_nodes(&acct)
        .unwrap()
        .into_iter()
        .find(|s| s.file_id == test_dir.id)
        .unwrap()
        .local_file_id;

    // Simulate user deleting `/test` locally (e.g. moving to Mac Trash): hold removes it from SimFs.
    let _ = gdrox_core::LocalFs::hold(
        &fs,
        &RelPath::new(vec!["test".into()]),
        gdrox_core::OpId(999),
    )
    .unwrap();
    assert!(!fs.all_paths().contains(&RelPath::new(vec!["test".into()])));

    // Sync in ReadOnly mode restores `/test` and `/test/test.txt` with a NEW directory inode and refreshes `synced_node`!
    let ro_ctx = make_ctx(ProfileSyncMode::ReadOnly);
    let p1 = plan(&ro_ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ro_ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let refreshed_dir_inode = db
        .list_synced_nodes(&acct)
        .unwrap()
        .into_iter()
        .find(|s| s.file_id == test_dir.id)
        .unwrap()
        .local_file_id;
    assert_ne!(
        refreshed_dir_inode, orig_dir_inode,
        "recreated local directory must update synced_node.local_file_id to the new inode"
    );

    // Now trash `/test` and `/test/test.txt` remotely -> must plan ONLY HoldLocal and zero re-uploads.
    let writes_before = remote.write_calls();
    remote.mark_trashed_remotely(&test_dir.id.0);
    remote.mark_trashed_remotely(&test_file.id.0);
    sync_remote_into_db(&db, &acct, &remote);

    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p2.ops
            .iter()
            .all(|op| matches!(op, PlannedOp::HoldLocal { .. })),
        "expected only HoldLocal ops after remote trash, got {:?}",
        p2.ops
    );
    execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(remote.write_calls(), writes_before);

    // Approve top-level folder Safety Hold -> removes both locally and deletes synced_node rows.
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    let p3 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p3, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert!(db.list_synced_nodes(&acct).unwrap().is_empty());
    assert!(plan(&ctx, &build_state(&db, &acct, &fs)).ops.is_empty());
}

/// #53: holding a folder records the bytes inside it, not the folder entry's own size.
#[tokio::test]
async fn hold_local_folder_records_the_size_of_its_contents() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    let rel = |s: &[&str]| RelPath::new(s.iter().map(|x| x.to_string()).collect());
    fs.seed_dir(rel(&["Work"]));
    fs.seed_dir(rel(&["Work", "Sub"]));
    fs.seed_dir(rel(&["Work", "Sub", "Deeper"]));
    fs.seed_file(rel(&["Work", "Sub", "a.bin"]), vec![0; 300]);
    fs.seed_file(rel(&["Work", "Sub", "Deeper", "b.bin"]), vec![0; 700]);

    let plan = gdrox_core::SyncPlan {
        ops: vec![PlannedOp::HoldLocal {
            file_id: FileId("dir-sub".into()),
            rel_path: rel(&["Work", "Sub"]),
            size: 224,
            is_dir: true,
            reason: "remote_deleted_or_excluded".into(),
        }],
        report: Default::default(),
        queue_preview: Default::default(),
    };
    execute_plan(&ctx, &acct, &plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let held = db.list_held_items(&acct).unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].size_bytes, 1000);
    assert_eq!(
        held[0].expires_at,
        held[0].held_at + jiff::SignedDuration::from_hours(30 * 24)
    );
}

/// #81: merging a large local folder into a same-named excluded Drive folder waits in the Safety
/// Gate (`upload_merge_guard`) and uploads nothing until approved. A file sharing a name with an
/// excluded file already in that folder is reported, and both are kept on Drive.
#[tokio::test]
async fn scenario_large_merge_into_excluded_folder_waits_for_approval() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-archive", "root", "Archive", base_time());
    remote.put_file(
        "f-old",
        "dir-archive",
        "old.txt",
        "r1",
        b"cloud copy".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    // 100 new files plus one named like the excluded `old.txt`: 101 items, over the 100 limit.
    fs.seed_dir(RelPath::new(vec!["Archive".into()]));
    for i in 0..100u32 {
        fs.seed_file(
            RelPath::new(vec!["Archive".into(), format!("new-{i:03}.txt")]),
            format!("new {i}").into_bytes(),
        );
    }
    fs.seed_file(
        RelPath::new(vec!["Archive".into(), "old.txt".into()]),
        b"mac copy".to_vec(),
    );

    let writes_before = remote.write_calls();
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(p1.ops.iter().any(|op| matches!(
        op,
        PlannedOp::MergeIntoExcluded {
            same_name_files: 1,
            ..
        }
    )));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        remote.write_calls(),
        writes_before,
        "nothing uploads before approval"
    );
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].direction, "upload_merge_guard");
    assert_eq!(holds[0].item_count, 101);
    assert!(holds[0].reason.contains("1 file(s) share a name"));

    // Re-planning while held reuses the same hold.
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        db.list_safety_holds(&acct, Some("pending")).unwrap().len(),
        1
    );

    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    let p3 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p3, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let in_archive: Vec<_> = remote
        .all_items()
        .into_iter()
        .filter(|i| i.parent_id == Some(FileId("dir-archive".into())) && !i.trashed)
        .collect();
    assert_eq!(
        in_archive.len(),
        102,
        "100 new files plus both copies of old.txt"
    );
    assert_eq!(in_archive.iter().filter(|i| i.name == "old.txt").count(), 2);
    let merges = db
        .query_activity(&acct, None, Some("selective_merge"), None, 10)
        .unwrap();
    assert_eq!(merges.len(), 1);
    assert!(
        merges[0]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("1 file(s) share a name")
    );
    assert_eq!(
        merges[0].detail_message,
        Some(
            gdrox_core::types::LocalizedMessage::new("journal_selective_merge")
                .with_arg("same_name", 1)
        )
    );

    // Converges: the next passes adopt `Archive` as a bridge and then change nothing.
    let p4 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p4, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let p5 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(p5.ops.is_empty(), "expected convergence, got {:?}", p5.ops);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Archive".into(), "old.txt".into()]))
            .as_deref(),
        Some(b"mac copy".as_slice()),
        "the local file is never replaced by the excluded cloud copy"
    );
}

/// #174: after a small merge has made an excluded Drive folder a bridge, a large upload into
/// that same folder still waits in the Safety Gate (`upload_merge_guard`).
#[tokio::test]
async fn large_upload_into_a_bridged_excluded_folder_still_waits() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let cycle = || async {
        sync_remote_into_db(&db, &acct, &remote);
        let p = plan(&ctx, &build_state(&db, &acct, &fs));
        execute_plan(&ctx, &acct, &p, &db, &fs, &remote, &ctrl, None)
            .await
            .unwrap();
    };

    remote.put_folder("dir-archive", "root", "Archive", base_time());
    remote.put_file(
        "f-old",
        "dir-archive",
        "old.txt",
        "r1",
        b"cloud".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    // A small merge (one file) goes through and leaves `Archive` as a bridge.
    fs.seed_dir(RelPath::new(vec!["Archive".into()]));
    fs.seed_file(
        RelPath::new(vec!["Archive".into(), "first.txt".into()]),
        b"1".to_vec(),
    );
    for _ in 0..3 {
        cycle().await;
    }
    assert!(
        db.list_safety_holds(&acct, Some("pending"))
            .unwrap()
            .is_empty()
    );
    assert!(remote.all_items().iter().any(|i| i.name == "first.txt"));

    // Then 101 new files land in the same excluded folder.
    for i in 0..101u32 {
        fs.seed_file(
            RelPath::new(vec!["Archive".into(), format!("bulk-{i:03}.txt")]),
            b"x".to_vec(),
        );
    }
    let writes_before = remote.write_calls();
    cycle().await;
    assert_eq!(
        remote.write_calls(),
        writes_before,
        "nothing uploads before approval"
    );
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert_eq!(holds[0].direction, "upload_merge_guard");
    assert_eq!(holds[0].item_count, 101);

    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    cycle().await;
    let bulk = remote
        .all_items()
        .into_iter()
        .filter(|i| i.name.starts_with("bulk-"))
        .count();
    assert_eq!(bulk, 101);
    cycle().await;
    assert!(
        db.list_safety_holds(&acct, Some("pending"))
            .unwrap()
            .is_empty()
    );
}

/// #252: approving a merge into an excluded folder covers exactly the files it listed. A file
/// added after the approval asks again and uploads nothing until that is approved too.
#[tokio::test]
async fn approved_merge_does_not_cover_a_file_added_later() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let cycle = || async {
        let p = plan(&ctx, &build_state(&db, &acct, &fs));
        execute_plan(&ctx, &acct, &p, &db, &fs, &remote, &ctrl, None)
            .await
            .unwrap();
    };

    remote.put_folder("dir-archive", "root", "Archive", base_time());
    sync_remote_into_db(&db, &acct, &remote);
    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    fs.seed_dir(RelPath::new(vec!["Archive".into()]));
    for i in 0..101u32 {
        fs.seed_file(
            RelPath::new(vec!["Archive".into(), format!("new-{i:03}.txt")]),
            b"x".to_vec(),
        );
    }
    cycle().await;
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert_eq!(holds[0].item_count, 101);
    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();

    // One more file lands before the approved uploads run.
    fs.seed_file(
        RelPath::new(vec!["Archive".into(), "late.txt".into()]),
        b"late".to_vec(),
    );
    let writes_before = remote.write_calls();
    cycle().await;
    assert_eq!(
        remote.write_calls(),
        writes_before,
        "the changed set uploads nothing until approved again"
    );
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1, "a new prompt appears: {holds:?}");
    assert_eq!(holds[0].item_count, 102);

    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    cycle().await;
    assert!(remote.all_items().iter().any(|i| i.name == "late.txt"));
}
