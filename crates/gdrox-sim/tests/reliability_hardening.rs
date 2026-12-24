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

use gdrox_core::{
    AccountId, ChangeEntry, ConflictError, ConflictResolution, EchoTracker, ExecOptions, FeedId,
    FileId, LocalFs, OpId, PageToken, PlanContext, PlannedOp, ProfileSyncMode, RelPath, RemoteItem,
    RemoteProvider, SafetyPreconditions, StateDb, SyncController, TreeState, VolumeRules,
    execute_plan, execute_plan_with_options, plan, rebuild_remote_index_no_deletes,
    resolve_conflict,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

fn base_time() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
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

/// Mandatory Failure Scenario #7:
/// Change token rejected -> rebuilds the remote index cleanly (start_token before list)
/// with ZERO inferred deletes and advances the cursor cleanly.
#[tokio::test]
async fn scenario_change_token_rejected_rebuilds_index_with_zero_inferred_deletes() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-docs", "root", "Docs", base_time());
    remote.put_file(
        "f-keep",
        "dir-docs",
        "keep.txt",
        "r1",
        b"important".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Inject expired change token error and verify rebuild_remote_index_no_deletes recovers
    // without inferring any local or remote deletions.
    remote.inject_next_error(gdrox_sim::RemoteErrorKind::InvalidChangeToken);
    let err = remote
        .changes(&FeedId::MyDrive, &PageToken("expired".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, gdrox_core::RemoteError::InvalidChangeToken));

    let count = rebuild_remote_index_no_deletes(
        &acct,
        &FeedId::MyDrive,
        Some("42"),
        base_time(),
        &db,
        &remote,
    )
    .await
    .unwrap();
    assert_eq!(count, 2);

    let (saved_tok, saved_wtok) = db.load_cursor(&acct, &FeedId::MyDrive).unwrap().unwrap();
    assert!(!saved_tok.0.is_empty());
    assert_eq!(saved_wtok.as_deref(), Some("42"));

    // Plan after rebuild has ZERO deletes (neither HoldLocal nor TrashRemote).
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p1.ops.is_empty(),
        "expected zero ops after rebuild, got {:?}",
        p1.ops
    );
    assert_eq!(fs.held_count(), 0);
}

/// Mandatory Failure Scenario #8:
/// Unmounted/unverified root preconditions (`root_verified = false`) force SafetyGate to hold
/// every deletion in BOTH directions (`HoldLocal` and `TrashRemote`).
#[tokio::test]
async fn scenario_unmounted_root_preconditions_block_all_deletes() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-sub", "root", "Sub", base_time());
    remote.put_file("f1", "dir-sub", "a.txt", "r1", b"aaa".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Remove locally, then execute with `root_verified = false` (simulating unverified root).
    let _ = fs
        .hold(
            &RelPath::new(vec!["Sub".into(), "a.txt".into()]),
            gdrox_core::OpId(900),
        )
        .unwrap();
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p1.ops
            .iter()
            .any(|o| matches!(o, PlannedOp::TrashRemote { .. }))
    );

    let writes_before = remote.write_calls();
    let opts = ExecOptions {
        preconditions: SafetyPreconditions {
            root_verified: false,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: false,
        },
        ..ExecOptions::default()
    };
    let summary = execute_plan_with_options(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, &opts)
        .await
        .unwrap();
    assert_eq!(summary.safety_held_deletes, 1);
    assert_eq!(remote.write_calls(), writes_before);
    assert!(remote.all_items().iter().all(|i| !i.trashed));
}

/// Mandatory Failure Scenario #13:
/// Shared access revoked (`removed=true, item=None` in transactional `apply_change_page_tx` for
/// a non-owned item) quarantines the local copy into the 30-day holding area with reason
/// `"shared_access_revoked"`.
#[tokio::test]
async fn scenario_shared_access_revoked_quarantines_local_copy_with_explanation() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-shared", "root", "SharedFolder", base_time());
    let mut shared_file: RemoteItem = remote.put_file(
        "f-shared",
        "dir-shared",
        "partner.pdf",
        "rs1",
        b"shared bytes".to_vec(),
        base_time(),
    );
    shared_file.owned_by_me = false;
    shared_file.can_trash = false;
    db.upsert_remote_node(
        &acct,
        &FeedId::MyDrive,
        &remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "dir-shared")
            .unwrap(),
        None,
    )
    .unwrap();
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &shared_file, None)
        .unwrap();

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(
        fs.read_file(&RelPath::new(vec![
            "SharedFolder".into(),
            "partner.pdf".into(),
        ]))
        .is_some()
    );

    // Drive changes feed reports `removed = true` with `item = None` (access lost!) + next cursor in one tx.
    let applied = db
        .apply_change_page_tx(
            &acct,
            &FeedId::MyDrive,
            &[ChangeEntry {
                file_id: FileId("f-shared".into()),
                removed: true,
                item: None,
            }],
            Some(&PageToken("tok-2".into())),
            Some("100"),
        )
        .unwrap();
    assert_eq!(applied, 1);

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Local copy was quarantined into 30-day holding with explicit `shared_access_revoked` reason!
    let held = db.list_held_items(&acct).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].reason, "shared_access_revoked");
    assert_eq!(
        held[0].original_rel_path,
        RelPath::new(vec!["SharedFolder".into(), "partner.pdf".into()])
    );
}

/// Ransomware Burst Guard:
/// Sudden burst of >= 20 local file renames changing extensions (e.g. `.txt` -> `.locked`)
/// pauses uploads via Safety Gate with `direction = "upload_ransomware_guard"`.
#[tokio::test]
async fn scenario_ransomware_extension_burst_pauses_uploads() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-work", "root", "Work", base_time());
    for i in 0..25u32 {
        remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &format!("doc-{i:02}.txt"),
            "r1",
            format!("content {i}").into_bytes(),
            base_time(),
        );
    }
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Simulate ransomware renaming 25 files to `.locked`!
    for i in 0..25u32 {
        fs.user_rename(
            &RelPath::new(vec!["Work".into(), format!("doc-{i:02}.txt")]),
            &RelPath::new(vec!["Work".into(), format!("doc-{i:02}.locked")]),
        );
    }

    let writes_before = remote.write_calls();
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let summary = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert_eq!(remote.write_calls(), writes_before);
    assert!(summary.safety_held_deletes >= 25);
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].direction, "upload_ransomware_guard");
}

/// #175: an approved ransomware-guard hold is spent only when its renames run, and an approved
/// plan runs them all without stopping at the slice limit, so nothing is held a second time.
/// In Read Only mode (renames deferred) the approval stays.
#[tokio::test]
async fn approved_upload_guard_is_spent_only_when_its_ops_run() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-work", "root", "Work", base_time());
    for i in 0..25u32 {
        remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &format!("doc-{i:02}.txt"),
            "r1",
            format!("content {i}").into_bytes(),
            base_time(),
        );
    }
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    for i in 0..25u32 {
        fs.user_rename(
            &RelPath::new(vec!["Work".into(), format!("doc-{i:02}.txt")]),
            &RelPath::new(vec!["Work".into(), format!("doc-{i:02}.locked")]),
        );
    }
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let hold_id = db.list_safety_holds(&acct, Some("pending")).unwrap()[0].id;
    gdrox_core::SafetyGate::approve_hold(&db, &acct, hold_id, base_time()).unwrap();

    // Read Only: the renames are deferred, so the approval is not used up.
    let ro = make_ctx(ProfileSyncMode::ReadOnly);
    let p_ro = plan(&ro, &build_state(&db, &acct, &fs));
    execute_plan(&ro, &acct, &p_ro, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        db.get_safety_hold(hold_id).unwrap().unwrap().status,
        "approved"
    );

    // Read & Write with a slice limit that would stop after the first op.
    let opts = ExecOptions {
        yield_after: Some(std::time::Duration::ZERO),
        ..ExecOptions::default()
    };
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    let s = execute_plan_with_options(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, &opts)
        .await
        .unwrap();
    assert!(!s.yielded_for_refresh, "{s:?}");
    assert_eq!(
        db.get_safety_hold(hold_id).unwrap().unwrap().status,
        "executed"
    );
    let locked = remote
        .all_items()
        .iter()
        .filter(|r| r.name.ends_with(".locked"))
        .count();
    assert_eq!(locked, 25, "every approved rename reached Drive");
    assert!(
        db.list_safety_holds(&acct, Some("pending"))
            .unwrap()
            .is_empty()
    );
}

/// Echo Suppression:
/// Agent-initiated downloads and uploads record exact fingerprints/revisions in `EchoTracker`
/// so matching echoes are suppressed while subsequent user edits are NOT suppressed.
#[tokio::test]
async fn scenario_echo_tracker_records_agent_local_writes_and_remote_uploads() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let echo = EchoTracker::default();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_file(
        "f-down",
        "root",
        "down.txt",
        "rd1",
        b"from drive".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    fs.seed_file(RelPath::new(vec!["up.txt".into()]), b"from mac".to_vec());

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    let opts = ExecOptions {
        echo: Some(&echo),
        ..ExecOptions::default()
    };
    execute_plan_with_options(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, &opts)
        .await
        .unwrap();

    // Downloaded file's exact fingerprint is consumed once as an echo.
    let down_path = RelPath::new(vec!["down.txt".into()]);
    let down_fp = fs.stat(&down_path).unwrap().unwrap().fingerprint;
    assert!(echo.consume_local_echo(&down_path, &down_fp));
    // Second observation (or edited fingerprint) is NOT suppressed.
    assert!(!echo.consume_local_echo(&down_path, &down_fp));

    // Uploaded file's (file_id, head_revision_id) is consumed once as a remote echo.
    let up_item = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "up.txt")
        .unwrap();
    let up_rev = up_item.head_revision_id.unwrap();
    assert!(echo.consume_remote_echo(&up_item.id, &up_rev));
    assert!(!echo.consume_remote_echo(&up_item.id, &up_rev));
}

/// Conflict Resolution Hardening:
/// - `DeleteAgain` resolves `edit_vs_delete` by holding local copy and trashing Drive copy via SafetyGate.
/// - Modifying a conflicted file on disk after recording returns `ConflictError::ModifiedSinceShown`.
#[tokio::test]
async fn scenario_conflict_delete_again_and_stale_modification_guard() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-notes", "root", "Notes", base_time());
    remote.put_file(
        "f-note",
        "dir-notes",
        "draft.txt",
        "r1",
        b"v1".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Edit locally while trashed remotely -> edit wins + edit_vs_delete conflict recorded.
    let note_path = RelPath::new(vec!["Notes".into(), "draft.txt".into()]);
    fs.edit_file_in_place(&note_path, b"local edit".to_vec());
    remote.mark_trashed_remotely("f-note");
    sync_remote_into_db(&db, &acct, &remote);

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let conflicts = db.list_conflicts(&acct, Some("open")).unwrap();
    assert_eq!(conflicts.len(), 1);
    let cid = conflicts[0].id;
    let reuploaded_id = conflicts[0].conflicted_copy_file_id.clone().unwrap();

    // Resolve with DeleteAgain -> holds local copy (30d) + trashes re-uploaded Drive copy via SafetyGate.
    let msg = resolve_conflict(
        &acct,
        cid,
        ConflictResolution::DeleteAgain,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions::default(),
        base_time(),
        &db,
        &fs,
        &remote,
    )
    .await
    .unwrap();
    assert!(msg.contains("deleted again"));
    assert!(fs.read_file(&note_path).is_none());
    assert_eq!(fs.held_count(), 1);
    let trashed = remote
        .all_items()
        .into_iter()
        .find(|i| i.id == reuploaded_id)
        .unwrap()
        .trashed;
    assert!(trashed, "DeleteAgain must trash re-uploaded Drive copy");
    // The index must not keep offering the trashed copy before `changes.list` reports it (#253).
    if let Some(row) = db.get_remote_node(&acct, &reuploaded_id).unwrap() {
        assert!(
            row.trashed,
            "remote_node must record the discarded copy as trashed"
        );
    }
    // Journal op cleaned up cleanly.
    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());

    // Now verify stale-modification guard on KeepRemote:
    remote.put_file(
        "f-c2",
        "dir-notes",
        "c2.txt",
        "r1",
        b"base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let c2_path = RelPath::new(vec!["Notes".into(), "c2.txt".into()]);
    fs.edit_file_in_place(&c2_path, b"local-v2".to_vec());
    remote.put_file(
        "f-c2",
        "dir-notes",
        "c2.txt",
        "r2",
        b"remote-v2".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p3 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p3, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let open = db.list_conflicts(&acct, Some("open")).unwrap();
    assert_eq!(open.len(), 1);
    let copy_path = gdrox_core::resolve_conflict_paths(&acct, &open[0], &db, &fs)
        .unwrap()
        .conflicted_copy_path
        .unwrap();
    // User edits conflicted copy on disk AFTER conflict was recorded -> KeepRemote must refuse!
    fs.edit_file_in_place(&copy_path, b"user kept editing after conflict!".to_vec());
    let err = resolve_conflict(
        &acct,
        open[0].id,
        ConflictResolution::KeepRemote,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions::default(),
        base_time(),
        &db,
        &fs,
        &remote,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ConflictError::ModifiedSinceShown));
}

/// Corrupt DB Recovery:
/// `StateDb::open_or_rebuild_union` quarantines a corrupt SQLite file, opens a clean DB, and
/// signals `rebuilt = true` so the planner runs in union mode with zero deletes.
#[test]
fn scenario_corrupt_db_rebuilds_in_union_mode_with_zero_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    std::fs::write(&db_path, b"not a valid sqlite database at all!!!").unwrap();

    let (db, rebuilt) = StateDb::open_or_rebuild_union(&db_path).unwrap();
    assert!(rebuilt, "corrupt DB must trigger union rebuild");
    db.quick_check().unwrap();
}

#[tokio::test]
async fn scenario_crash_between_swap_and_hold_keeps_the_displaced_local_edit() {
    let acct = AccountId("acct-swap-crash".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let notes = RelPath::new(vec!["notes.txt".into()]);

    remote.put_file(
        "f-sc",
        "root",
        "notes.txt",
        "r1",
        b"v1-base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Drive moves to r2. An app saves a local edit as the swap runs, then the agent dies after
    // the swap but before the displaced edit reaches the holding area.
    remote.put_file(
        "f-sc",
        "root",
        "notes.txt",
        "r2",
        b"v2-remote".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    fs.inject_app_save_during_replace(notes.clone(), b"LOCAL-EDIT-DURING-SWAP".to_vec());
    fs.inject_crash_after_swap(notes.clone());
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crashed = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None).await;
    assert!(
        crashed.is_err(),
        "expected the simulated crash after the swap"
    );
    assert_eq!(fs.read_file(&notes), Some(b"v2-remote".to_vec()));

    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    assert_eq!(fs.read_file(&notes), Some(b"v2-remote".to_vec()));
    assert!(
        fs.all_paths()
            .iter()
            .any(|p| fs.read_file(p) == Some(b"LOCAL-EDIT-DURING-SWAP".to_vec())),
        "recovery must keep the displaced edit as a conflicted copy, not discard it; paths={:?}",
        fs.all_paths()
    );
    let next = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        next.ops.iter().all(|op| !matches!(
            op,
            PlannedOp::DownloadNew { .. } | PlannedOp::DownloadReplace { .. }
        )),
        "the finished download must not be planned again: {:?}",
        next.ops
    );
}

#[tokio::test]
async fn scenario_recovery_keeps_local_edit_when_the_move_into_holding_fails_after_the_swap() {
    // #311: launch recovery installs a verified download over a file the user edited while the
    // agent was stopped. The swap succeeds, then moving the old version into Holding fails (full
    // disk). The old version, which is the user's edit, must be kept, not discarded as staging.
    let acct = AccountId("acct-311-recovery".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let notes = RelPath::new(vec!["notes.txt".into()]);

    remote.put_file(
        "f-311",
        "root",
        "notes.txt",
        "r1",
        b"v1-base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    remote.put_file(
        "f-311",
        "root",
        "notes.txt",
        "r2",
        b"v2-remote".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crashed = execute_plan(
        &ctx,
        &acct,
        &p1,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(gdrox_core::CrashPoint::AfterVerifiedDurable),
    )
    .await;
    assert!(
        crashed.is_err(),
        "expected the injected crash after verified"
    );

    fs.edit_file_in_place(&notes, b"USER-EDIT-WHILE-STOPPED".to_vec());
    fs.inject_hold_failure_after_swap(notes.clone());
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    assert_eq!(fs.read_file(&notes), Some(b"v2-remote".to_vec()));
    assert!(
        fs.all_paths()
            .iter()
            .any(|p| fs.read_file(p) == Some(b"USER-EDIT-WHILE-STOPPED".to_vec())),
        "recovery must keep the user's edit as a conflicted copy when Holding can't be written; paths={:?}",
        fs.all_paths()
    );
    assert_eq!(
        db.list_conflicts(&acct, Some("open")).unwrap().len(),
        1,
        "the kept edit is recorded as a conflict"
    );
    let next = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        next.ops.iter().all(|op| !matches!(
            op,
            PlannedOp::DownloadNew { .. } | PlannedOp::DownloadReplace { .. }
        )),
        "the recovered download must not be planned again: {:?}",
        next.ops
    );
}

#[tokio::test]
async fn recovery_keeps_the_staging_path_on_the_swapped_row_when_it_fails_after_the_swap() {
    // A download interrupted after staging, whose row lost its staging path, is recovered over
    // an existing file. The swap works, then the check of the displaced old version fails. The
    // row is kept as "swapped" and must still name the staging path that now holds the old
    // version, so the next launch knows the old version is there and holds it instead of losing
    // track of it.
    let acct = AccountId("acct-238-swapped".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let notes = RelPath::new(vec!["notes.txt".into()]);

    remote.put_file(
        "f-238s",
        "root",
        "notes.txt",
        "r1",
        b"v1-base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    remote.put_file(
        "f-238s",
        "root",
        "notes.txt",
        "r2",
        b"v2-remote".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crashed = execute_plan(
        &ctx,
        &acct,
        &p1,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(gdrox_core::CrashPoint::AfterDownloadStaged),
    )
    .await;
    assert!(
        crashed.is_err(),
        "expected the injected crash after staging"
    );
    // The interrupted row has lost its staging path, so recovery opens staging afresh and must
    // record that path itself on the row it writes after the swap.
    let mut row = db.list_pending_journal_ops(&acct).unwrap().remove(0);
    row.staging_path = None;
    db.insert_journal_op(&row).unwrap();

    fs.inject_hash_held_failure();
    let first = gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote).await;
    assert!(
        first.is_err(),
        "the failed check must stop recovery: {first:?}"
    );
    assert_eq!(fs.read_file(&notes), Some(b"v2-remote".to_vec()));
    let rows = db.list_pending_journal_ops(&acct).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].state, "swapped");
    assert!(
        rows[0].staging_path.is_some(),
        "the swapped row must keep the staging path of the displaced old version"
    );

    // The next launch finishes the job and the old version is held, not lost.
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());
    assert_eq!(db.list_held_items(&acct).unwrap().len(), 1);
}

#[tokio::test]
async fn scenario_download_keeps_old_version_when_the_move_into_holding_fails_after_the_swap() {
    // #311, normal download path: the swap succeeds and the move into Holding fails. The old
    // version is still kept (held where the swap left it), and the download is not redone.
    let acct = AccountId("acct-311-download".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let notes = RelPath::new(vec!["notes.txt".into()]);

    remote.put_file(
        "f-311b",
        "root",
        "notes.txt",
        "r1",
        b"v1-base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    remote.put_file(
        "f-311b",
        "root",
        "notes.txt",
        "r2",
        b"v2-remote".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    fs.inject_hold_failure_after_swap(notes.clone());
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    // Whether this cycle finishes the download or leaves it to launch recovery, the old version
    // must survive both.
    let _ = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None).await;
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    assert_eq!(fs.read_file(&notes), Some(b"v2-remote".to_vec()));
    let held = db.list_held_items(&acct).unwrap();
    assert_eq!(held.len(), 1, "the old version is held: {held:?}");
    assert_eq!(
        held[0].expires_at,
        held[0].held_at + SignedDuration::from_hours(30 * 24)
    );
    let (size, _, _) = fs
        .hash_held(&gdrox_core::Held {
            op: OpId(0),
            path: std::path::PathBuf::from(&held[0].held_path),
            original_path: notes.clone(),
        })
        .expect("the held old version is still on disk");
    assert_eq!(size, b"v1-base".len() as u64);
    let next = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        next.ops.iter().all(|op| !matches!(
            op,
            PlannedOp::DownloadNew { .. } | PlannedOp::DownloadReplace { .. }
        )),
        "the finished download must not be planned again: {:?}",
        next.ops
    );
}

#[tokio::test]
async fn scenario_crash_recovery_preserves_displaced_local_edit_and_hashes_md5_only_files() {
    let acct = AccountId("acct-rec".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    // Part A: Crash after "verified" while an app saved local edits onto the file before recovery.
    remote.put_file(
        "f-disp",
        "root",
        "notes.txt",
        "r1",
        b"v1-base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Remote updates to r2; download crashes right after state == "verified".
    remote.put_file(
        "f-disp",
        "root",
        "notes.txt",
        "r2",
        b"v2-remote".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crash_res = execute_plan(
        &ctx,
        &acct,
        &p1,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(gdrox_core::CrashPoint::AfterVerifiedDurable),
    )
    .await;
    assert!(crash_res.is_err(), "expected injected crash after verified");

    // Before recovery runs, user saves a local edit into notes.txt!
    let notes_path = RelPath::new(vec!["notes.txt".into()]);
    fs.edit_file_in_place(&notes_path, b"USER-LOCAL-EDIT-BEFORE-RECOVERY".to_vec());

    // Launch recovery replaces notes.txt with v2-remote AND must preserve USER-LOCAL-EDIT as a conflict!
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    assert_eq!(fs.read_file(&notes_path), Some(b"v2-remote".to_vec()));
    let conflict_preserved = fs
        .all_paths()
        .iter()
        .any(|p| fs.read_file(p) == Some(b"USER-LOCAL-EDIT-BEFORE-RECOVERY".to_vec()));
    assert!(
        conflict_preserved,
        "crash recovery in 'verified' state must preserve displaced local edits as conflicted copy; paths={:?}",
        fs.all_paths()
    );
    assert!(
        !db.list_conflicts(&acct, Some("open")).unwrap().is_empty(),
        "expected conflict row recorded for displaced local edit during recovery"
    );

    // Part B: MD5-only remote file crashes in "swapped" state -> recovery must compute real
    // content_sha256 (never empty string Some("")) so next plan produces 0 ops.
    remote.put_md5_only_file(
        "f-md5",
        "root",
        "legacy.bin",
        "rm1",
        b"legacy-v1".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p_md5_0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p_md5_0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    remote.put_md5_only_file(
        "f-md5",
        "root",
        "legacy.bin",
        "rm2",
        b"legacy-v2-md5-only".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p_md5_1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crash_swap = execute_plan(
        &ctx,
        &acct,
        &p_md5_1,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(gdrox_core::CrashPoint::AfterSwapBeforeDbCommit),
    )
    .await;
    assert!(crash_swap.is_err(), "expected injected crash after swap");

    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    let md5_synced = db
        .list_synced_nodes(&acct)
        .unwrap()
        .into_iter()
        .find(|s| s.file_id == FileId("f-md5".into()))
        .expect("f-md5 synced_node");
    let (_, expected_sha, _) = gdrox_core::hash_bytes(b"legacy-v2-md5-only");
    assert_eq!(
        md5_synced.content_sha256.as_deref(),
        Some(expected_sha.as_str()),
        "swapped recovery must hash the installed MD5-only file instead of storing empty SHA-256"
    );
}

#[tokio::test]
async fn scenario_upload_transport_error_and_offline_recovery_keep_resumable_session() {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct MemHost(Mutex<HashMap<(String, String), String>>);
    impl gdrox_core::Host for MemHost {
        fn get_secret(
            &self,
            profile: &gdrox_core::ProfileId,
            key: &str,
        ) -> Result<Option<String>, gdrox_core::HostError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(&(profile.as_str().to_string(), key.to_string()))
                .cloned())
        }
        fn set_secret(
            &self,
            profile: &gdrox_core::ProfileId,
            key: &str,
            value: &str,
        ) -> Result<(), gdrox_core::HostError> {
            self.0.lock().unwrap().insert(
                (profile.as_str().to_string(), key.to_string()),
                value.into(),
            );
            Ok(())
        }
        fn delete_secret(
            &self,
            profile: &gdrox_core::ProfileId,
            key: &str,
        ) -> Result<(), gdrox_core::HostError> {
            self.0
                .lock()
                .unwrap()
                .remove(&(profile.as_str().to_string(), key.to_string()));
            Ok(())
        }
        fn list_secret_keys(
            &self,
            profile: &gdrox_core::ProfileId,
        ) -> Result<Vec<String>, gdrox_core::HostError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .keys()
                .filter(|(p, _)| p == profile.as_str())
                .map(|(_, k)| k.clone())
                .collect())
        }
        fn data_dir(&self) -> Result<PathBuf, gdrox_core::HostError> {
            Ok(PathBuf::from("/tmp"))
        }
        fn socket_path(&self, _: &gdrox_core::ProfileId) -> Result<PathBuf, gdrox_core::HostError> {
            Ok(PathBuf::from("/tmp/gdrox.sock"))
        }
        fn open_google_url(&self, _: &str) -> Result<(), gdrox_core::HostError> {
            Ok(())
        }
        fn conditions(&self) -> gdrox_core::HostConditions {
            gdrox_core::HostConditions {
                network_online: true,
                network_metered: false,
                on_battery: false,
            }
        }
    }

    let acct = AccountId("acct-up".into());
    let pid = gdrox_core::ProfileId::new("prof-up").unwrap();
    let host = MemHost(Mutex::new(HashMap::new()));
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    fs.seed_file(
        RelPath::new(vec!["big.bin".into()]),
        b"big-upload-bytes".to_vec(),
    );
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));

    // Inject a Transport drop during upload: journaled session URI, snapshot, and journal op MUST survive!
    remote.inject_next_upload_error(gdrox_sim::RemoteErrorKind::Transport(
        "Wi-Fi dropped mid-upload".into(),
    ));
    let opts = ExecOptions {
        host: Some((&host, &pid)),
        ..ExecOptions::default()
    };
    let err = execute_plan_with_options(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, &opts).await;
    assert!(err.is_err(), "expected transport error");

    let pending_after_drop = db.list_pending_journal_ops(&acct).unwrap();
    assert_eq!(
        pending_after_drop.len(),
        1,
        "journal op must stay pending after Transport drop so resumable upload can resume"
    );

    let session_uri = pending_after_drop[0]
        .upload_session_uri
        .clone()
        .expect("resumable session URI must stay recorded on the journal op");
    assert!(!session_uri.starts_with("upload_session_op_"));
    assert!(
        gdrox_core::Host::list_secret_keys(&host, &pid)
            .unwrap()
            .is_empty(),
        "#82: upload sessions must not touch the keychain"
    );

    // #82: launch cleanup removes every legacy keychain session item, never other secrets.
    for key in ["upload_session_op_999", "oauth_tokens_v1"] {
        gdrox_core::Host::set_secret(&host, &pid, key, "x").unwrap();
    }
    assert_eq!(
        gdrox_core::remove_keychain_upload_sessions(&host, &pid).unwrap(),
        1
    );
    assert_eq!(
        gdrox_core::Host::list_secret_keys(&host, &pid).unwrap(),
        ["oauth_tokens_v1".to_string()]
    );

    // Launch recovery while STILL offline (Transport error) MUST keep session URI & journal op intact!
    remote.inject_next_error(gdrox_sim::RemoteErrorKind::Transport(
        "still offline on launch".into(),
    ));
    let _ = gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote).await;

    let pending = db.list_pending_journal_ops(&acct).unwrap();
    assert_eq!(
        pending[0].upload_session_uri.as_deref(),
        Some(session_uri.as_str()),
        "offline launch recovery must NOT drop the persisted resumable upload session URI"
    );
    assert_eq!(
        pending.len(),
        1,
        "offline launch recovery must keep pending upload journal row for when network returns"
    );

    // Once back online, recovery resumes and commits the upload cleanly!
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());
    assert!(remote.all_items().iter().any(|i| i.name == "big.bin"));
}

/// #126: the upload landed before the crash, but Drive's metadata isn't visible yet, so recovery
/// resumes and Drive answers 409 for the reserved ID. Recovery commits the existing file instead
/// of dropping the row, so the next sync doesn't upload a duplicate.
#[tokio::test]
async fn scenario_upload_reply_lost_then_409_on_resume_never_duplicates() {
    let acct = AccountId("acct-up409".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let bytes = b"big-upload-bytes".to_vec();
    fs.seed_file(RelPath::new(vec!["big.bin".into()]), bytes.clone());

    // The upload drops mid-transfer, leaving a journal row with its session and snapshot.
    remote.inject_next_upload_error(gdrox_sim::RemoteErrorKind::Transport("dropped".into()));
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
            .await
            .is_err()
    );
    let row = db.list_pending_journal_ops(&acct).unwrap().remove(0);
    let reserved = row.reserved_file_id.clone().expect("reserved id");

    // It actually landed on Drive, but metadata says "not found" once (not visible yet).
    remote.put_file(&reserved.0, "root", "big.bin", "r1", bytes, base_time());
    remote.inject_next_error(gdrox_sim::RemoteErrorKind::NotFound);
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());
    assert!(
        db.get_synced_node(&acct, &reserved).unwrap().is_some(),
        "committed"
    );
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let copies = remote
        .all_items()
        .into_iter()
        .filter(|i| i.name == "big.bin")
        .count();
    assert_eq!(copies, 1, "no duplicate upload");
}

#[tokio::test]
async fn scenario_concurrent_downloads_and_uploads_overlap_and_report_active_transfers() {
    use gdrox_core::{
        ChangePage, ExportType, FileId, ItemPage, LocalFs, MetadataChange, PageToken, RemoteError,
        RemoteItem, RemoteProvider, Revision, RevisionId, SessionJournal, Staged, UploadRequest,
        UploadSession, VolumeRules,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    struct LatencyRemote {
        inner: SimRemote,
        ctrl: Arc<SyncController>,
        in_flight_dl: AtomicUsize,
        peak_dl: AtomicUsize,
        in_flight_ul: AtomicUsize,
        peak_ul: AtomicUsize,
        peak_reported_active: AtomicU64,
    }

    impl LatencyRemote {
        fn record_active(&self) {
            let active = self.ctrl.snapshot().active_transfers;
            self.peak_reported_active
                .fetch_max(active, Ordering::SeqCst);
        }
    }

    impl RemoteProvider for LatencyRemote {
        async fn start_token(&self, feed: &FeedId) -> Result<PageToken, RemoteError> {
            self.inner.start_token(feed).await
        }
        async fn changes(
            &self,
            feed: &FeedId,
            after: &PageToken,
        ) -> Result<ChangePage, RemoteError> {
            self.inner.changes(feed, after).await
        }
        async fn list(
            &self,
            feed: &FeedId,
            page: Option<&PageToken>,
        ) -> Result<ItemPage, RemoteError> {
            self.inner.list(feed, page).await
        }
        async fn metadata(&self, id: &FileId) -> Result<RemoteItem, RemoteError> {
            self.inner.metadata(id).await
        }
        async fn revisions(&self, id: &FileId) -> Result<Vec<Revision>, RemoteError> {
            self.inner.revisions(id).await
        }
        async fn list_shared_drives(
            &self,
        ) -> Result<Vec<gdrox_core::SharedDriveInfo>, RemoteError> {
            self.inner.list_shared_drives().await
        }
        async fn download(
            &self,
            id: &FileId,
            rev: &RevisionId,
            offset: u64,
            fs: &dyn LocalFs,
            to: &Staged,
        ) -> Result<u64, RemoteError> {
            let cur = self.in_flight_dl.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_dl.fetch_max(cur, Ordering::SeqCst);
            self.record_active();
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.record_active();
            let res = self.inner.download(id, rev, offset, fs, to).await;
            self.in_flight_dl.fetch_sub(1, Ordering::SeqCst);
            res
        }
        async fn export(
            &self,
            id: &FileId,
            format: ExportType,
            fs: &dyn LocalFs,
            to: &Staged,
        ) -> Result<u64, RemoteError> {
            self.inner.export(id, format, fs, to).await
        }
        async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, RemoteError> {
            self.inner.reserve_ids(count).await
        }
        async fn create_folder(
            &self,
            reserved_id: &FileId,
            parent_id: &FileId,
            name: &str,
        ) -> Result<RemoteItem, RemoteError> {
            self.inner.create_folder(reserved_id, parent_id, name).await
        }
        async fn upload(
            &self,
            req: &UploadRequest,
            fs: &dyn LocalFs,
            resume: Option<&UploadSession>,
            journal: &dyn SessionJournal,
        ) -> Result<RemoteItem, RemoteError> {
            let cur = self.in_flight_ul.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_ul.fetch_max(cur, Ordering::SeqCst);
            self.record_active();
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.record_active();
            let res = self.inner.upload(req, fs, resume, journal).await;
            self.in_flight_ul.fetch_sub(1, Ordering::SeqCst);
            res
        }
        async fn update_metadata(
            &self,
            id: &FileId,
            change: &MetadataChange,
        ) -> Result<RemoteItem, RemoteError> {
            self.inner.update_metadata(id, change).await
        }
        async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), RemoteError> {
            self.inner.set_trashed(id, trashed).await
        }
    }

    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-conc".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let ctrl = SyncController::new();
    let inner = SimRemote::new();
    for i in 0..8 {
        inner.put_file(
            &format!("dl-{i}"),
            "root",
            &format!("dl-{i}.bin"),
            "r1",
            format!("download-payload-{i}").into_bytes(),
            base_time(),
        );
    }
    sync_remote_into_db(&db, &acct, &inner);

    let remote = LatencyRemote {
        inner,
        ctrl: ctrl.clone(),
        in_flight_dl: AtomicUsize::new(0),
        peak_dl: AtomicUsize::new(0),
        in_flight_ul: AtomicUsize::new(0),
        peak_ul: AtomicUsize::new(0),
        peak_reported_active: AtomicU64::new(0),
    };

    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let p_dl = plan(&ctx, &build_state(&db, &acct, &fs));
    let s_dl = execute_plan_with_options(
        &ctx,
        &acct,
        &p_dl,
        &db,
        &fs,
        &remote,
        &ctrl,
        &ExecOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(s_dl.completed_ops, 8);
    assert!(
        remote.peak_dl.load(Ordering::SeqCst) >= 2,
        "downloads must run concurrently (peak_dl={})",
        remote.peak_dl.load(Ordering::SeqCst)
    );
    assert!(
        remote.peak_reported_active.load(Ordering::SeqCst) >= 2,
        "SyncController must report active_transfers > 1 during concurrent downloads (peak={})",
        remote.peak_reported_active.load(Ordering::SeqCst)
    );

    // Now seed 8 local files across 2 folders and verify uploads run concurrently too.
    fs.seed_dir(RelPath::new(vec!["A".into()]));
    fs.seed_dir(RelPath::new(vec!["B".into()]));
    for i in 0..4 {
        fs.seed_file(
            RelPath::new(vec!["A".into(), format!("a-{i}.txt")]),
            format!("upload-a-{i}").into_bytes(),
        );
        fs.seed_file(
            RelPath::new(vec!["B".into(), format!("b-{i}.txt")]),
            format!("upload-b-{i}").into_bytes(),
        );
    }
    let p_ul = plan(&ctx, &build_state(&db, &acct, &fs));
    let s_ul = execute_plan_with_options(
        &ctx,
        &acct,
        &p_ul,
        &db,
        &fs,
        &remote,
        &ctrl,
        &ExecOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(s_ul.completed_ops, 10); // 2 CreateRemoteDir + 8 UploadNew
    assert!(
        remote.peak_ul.load(Ordering::SeqCst) >= 2,
        "uploads must run concurrently (peak_ul={})",
        remote.peak_ul.load(Ordering::SeqCst)
    );
    assert_eq!(ctrl.snapshot().active_transfers, 0);

    // Part C: Verify dirty-signal yielding stops launching new ops cleanly mid-backlog so
    // discovery/re-planning can run without waiting for the entire backlog to finish.
    let dirty_signal = std::sync::atomic::AtomicBool::new(false);
    for i in 0..8 {
        fs.seed_file(
            RelPath::new(vec!["A".into(), format!("slice-{i}.txt")]),
            format!("slice-payload-{i}").into_bytes(),
        );
    }
    let p_slice = plan(&ctx, &build_state(&db, &acct, &fs));
    // Trigger yield_signal after 10ms while max_concurrent_uploads=2 (each takes 40ms).
    let sig_ref = &dirty_signal;
    let slice_opts = ExecOptions {
        max_concurrent_uploads: 2,
        yield_signal: Some(sig_ref),
        ..ExecOptions::default()
    };
    let (res, _) = tokio::join!(
        execute_plan_with_options(&ctx, &acct, &p_slice, &db, &fs, &remote, &ctrl, &slice_opts),
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            sig_ref.store(true, Ordering::SeqCst);
        }
    );
    let s_yield = res.unwrap();
    assert!(
        s_yield.yielded_for_refresh,
        "executor must yield cleanly when dirty signal fires mid-backlog"
    );
    assert!(
        s_yield.completed_ops >= 1 && s_yield.completed_ops < 8,
        "expected partial progress before yield, got completed_ops={}",
        s_yield.completed_ops
    );
    assert_eq!(ctrl.snapshot().active_transfers, 0);

    // A new file added mid-backlog is immediately discovered and synced on the next cycle!
    dirty_signal.store(false, Ordering::SeqCst);
    fs.seed_file(
        RelPath::new(vec!["A".into(), "urgent-new.txt".into()]),
        b"discovered-mid-backlog".to_vec(),
    );
    let p_resume = plan(&ctx, &build_state(&db, &acct, &fs));
    let s_resume = execute_plan_with_options(
        &ctx,
        &acct,
        &p_resume,
        &db,
        &fs,
        &remote,
        &ctrl,
        &ExecOptions::default(),
    )
    .await
    .unwrap();
    assert!(!s_resume.yielded_for_refresh);
    assert_eq!(s_yield.completed_ops + s_resume.completed_ops, 9);
    assert!(
        remote
            .inner
            .all_items()
            .iter()
            .any(|i| i.name == "urgent-new.txt"),
        "file created mid-backlog must be discovered and uploaded after slice yield"
    );
}

#[tokio::test]
async fn scenario_deferred_ops_still_decrement_pending_folder_counts() {
    use gdrox_core::VolumeRules;

    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-defer".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();

    // Sync an existing folder "Work" first so it has a Drive FileId.
    remote.put_folder("folder-work", "root", "Work", base_time());
    sync_remote_into_db(&db, &acct, &remote);
    let rw_ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let p0 = plan(&rw_ctx, &build_state(&db, &acct, &fs));
    execute_plan(&rw_ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Create a local subfolder inside "Work" while in ReadOnly mode -> CreateRemoteDir is deferred!
    fs.seed_dir(RelPath::new(vec!["Work".into(), "LocalOnly".into()]));
    let ro_ctx = make_ctx(ProfileSyncMode::ReadOnly);
    let p1 = plan(&ro_ctx, &build_state(&db, &acct, &fs));
    assert!(
        !p1.ops.is_empty(),
        "expected CreateRemoteDir op in ReadOnly plan"
    );

    let summary = execute_plan(&ro_ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(summary.deferred_ops >= 1);
    assert!(
        ctrl.pending_folders_snapshot().pending_by_folder.is_empty(),
        "deferred op via continue must still decrement pending_by_folder (got {:?})",
        ctrl.pending_folders_snapshot().pending_by_folder
    );
}

#[tokio::test]
async fn scenario_poll_feed_changes_applies_removed_none_consumes_echo_and_rebuilds_invalid_token()
{
    use gdrox_core::{ChangeEntry, EchoTracker, PageToken, RevisionId, poll_feed_changes};
    use gdrox_sim::RemoteErrorKind;

    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-poll".into());
    let remote = SimRemote::new();
    let echo = EchoTracker::default();

    // Seed two remote items and bootstrap the initial cursor via poll_feed_changes (no cursor yet).
    let item_keep = remote.put_file(
        "f-keep",
        "root",
        "keep.txt",
        "rev-1",
        b"keep-bytes".to_vec(),
        base_time(),
    );
    remote.put_file(
        "f-remove",
        "root",
        "remove.txt",
        "rev-1",
        b"bye".to_vec(),
        base_time(),
    );
    let initial = poll_feed_changes(
        &acct,
        &FeedId::MyDrive,
        Some("42"),
        Some(&echo),
        base_time(),
        &db,
        &remote,
    )
    .await
    .unwrap();
    assert_eq!(initial, 2);
    assert!(db.load_cursor(&acct, &FeedId::MyDrive).unwrap().is_some());

    // Record an agent upload echo for (f-keep, rev-1) and push both that change AND a
    // `removed=true, item=None` change (lost access / Drive purge).
    echo.record_remote_upload(&FileId("f-keep".into()), &RevisionId("rev-1".into()));
    remote.push_change_entry(
        &FeedId::MyDrive,
        ChangeEntry {
            file_id: FileId("f-keep".into()),
            removed: false,
            item: Some(item_keep),
        },
    );
    remote.push_change_entry(
        &FeedId::MyDrive,
        ChangeEntry {
            file_id: FileId("f-remove".into()),
            removed: true,
            item: None,
        },
    );

    let applied = poll_feed_changes(
        &acct,
        &FeedId::MyDrive,
        Some("99"),
        Some(&echo),
        base_time(),
        &db,
        &remote,
    )
    .await
    .unwrap();
    assert_eq!(applied, 2);
    assert!(
        !echo.consume_remote_echo(&FileId("f-keep".into()), &RevisionId("rev-1".into())),
        "poll_feed_changes must consume matching remote upload echo"
    );
    let removed_row = db
        .get_remote_node(&acct, &FileId("f-remove".into()))
        .unwrap()
        .expect("removed=true with item=None must mark existing row trashed, not vanish silently");
    assert!(removed_row.trashed);

    // Inject InvalidChangeToken -> poll_feed_changes must rebuild index with zero inferred deletes.
    remote.inject_next_error(RemoteErrorKind::InvalidChangeToken);
    let prev_tok: PageToken = db.load_cursor(&acct, &FeedId::MyDrive).unwrap().unwrap().0;
    let rebuilt = poll_feed_changes(
        &acct,
        &FeedId::MyDrive,
        Some("100"),
        Some(&echo),
        base_time(),
        &db,
        &remote,
    )
    .await
    .unwrap();
    assert!(rebuilt >= 1);
    let new_tok = db.load_cursor(&acct, &FeedId::MyDrive).unwrap().unwrap().0;
    assert_ne!(new_tok, prev_tok, "rebuild must save fresh start_token");
}

#[tokio::test]
async fn scenario_default_8_download_6_upload_workers_report_live_active_worker_files() {
    use gdrox_core::{
        ActiveWorkerInfo, ExecOptions, ExportType, LocalFs, MetadataChange, PageToken, RemoteError,
        RemoteItem, RemoteProvider, Revision, RevisionId, SessionJournal, Staged, UploadRequest,
        UploadSession, VolumeRules, WorkerDirection, execute_plan_with_options,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct WorkerObserverRemote {
        inner: SimRemote,
        ctrl: Arc<SyncController>,
        in_flight_dl: AtomicUsize,
        peak_dl: AtomicUsize,
        in_flight_ul: AtomicUsize,
        peak_ul: AtomicUsize,
        observed_dl: Mutex<Vec<ActiveWorkerInfo>>,
        observed_ul: Mutex<Vec<ActiveWorkerInfo>>,
    }

    impl WorkerObserverRemote {
        fn capture(&self, dir: WorkerDirection) {
            let snap = self.ctrl.snapshot();
            assert_eq!(snap.max_download_workers, 8);
            assert_eq!(snap.max_upload_workers, 6);
            let target = match dir {
                WorkerDirection::Download => &self.observed_dl,
                WorkerDirection::Upload => &self.observed_ul,
            };
            let mut g = target.lock().unwrap();
            for w in snap.active_workers {
                if w.direction == dir && !g.contains(&w) {
                    g.push(w);
                }
            }
        }
    }

    impl RemoteProvider for WorkerObserverRemote {
        async fn start_token(&self, feed: &FeedId) -> Result<PageToken, RemoteError> {
            self.inner.start_token(feed).await
        }
        async fn changes(
            &self,
            feed: &FeedId,
            after: &PageToken,
        ) -> Result<gdrox_core::ChangePage, RemoteError> {
            self.inner.changes(feed, after).await
        }
        async fn list(
            &self,
            feed: &FeedId,
            page: Option<&PageToken>,
        ) -> Result<gdrox_core::ItemPage, RemoteError> {
            self.inner.list(feed, page).await
        }
        async fn metadata(&self, id: &FileId) -> Result<RemoteItem, RemoteError> {
            self.inner.metadata(id).await
        }
        async fn revisions(&self, id: &FileId) -> Result<Vec<Revision>, RemoteError> {
            self.inner.revisions(id).await
        }
        async fn list_shared_drives(
            &self,
        ) -> Result<Vec<gdrox_core::SharedDriveInfo>, RemoteError> {
            self.inner.list_shared_drives().await
        }
        async fn download(
            &self,
            id: &FileId,
            rev: &RevisionId,
            offset: u64,
            fs: &dyn LocalFs,
            to: &Staged,
        ) -> Result<u64, RemoteError> {
            let cur = self.in_flight_dl.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_dl.fetch_max(cur, Ordering::SeqCst);
            self.capture(WorkerDirection::Download);
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.capture(WorkerDirection::Download);
            let res = self.inner.download(id, rev, offset, fs, to).await;
            self.in_flight_dl.fetch_sub(1, Ordering::SeqCst);
            res
        }
        async fn export(
            &self,
            id: &FileId,
            format: ExportType,
            fs: &dyn LocalFs,
            to: &Staged,
        ) -> Result<u64, RemoteError> {
            self.inner.export(id, format, fs, to).await
        }
        async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, RemoteError> {
            self.inner.reserve_ids(count).await
        }
        async fn create_folder(
            &self,
            reserved_id: &FileId,
            parent_id: &FileId,
            name: &str,
        ) -> Result<RemoteItem, RemoteError> {
            self.inner.create_folder(reserved_id, parent_id, name).await
        }
        async fn upload(
            &self,
            req: &UploadRequest,
            fs: &dyn LocalFs,
            resume: Option<&UploadSession>,
            journal: &dyn SessionJournal,
        ) -> Result<RemoteItem, RemoteError> {
            let cur = self.in_flight_ul.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_ul.fetch_max(cur, Ordering::SeqCst);
            self.capture(WorkerDirection::Upload);
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.capture(WorkerDirection::Upload);
            let res = self.inner.upload(req, fs, resume, journal).await;
            self.in_flight_ul.fetch_sub(1, Ordering::SeqCst);
            res
        }
        async fn update_metadata(
            &self,
            id: &FileId,
            change: &MetadataChange,
        ) -> Result<RemoteItem, RemoteError> {
            self.inner.update_metadata(id, change).await
        }
        async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), RemoteError> {
            self.inner.set_trashed(id, trashed).await
        }
    }

    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-workers-8-6".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let ctrl = SyncController::new();
    let inner = SimRemote::new();

    // Seed 10 remote files -> default 8 concurrent download workers should all be active.
    for i in 0..10 {
        inner.put_file(
            &format!("dl-{i}"),
            "root",
            &format!("dl-{i}.bin"),
            "r1",
            format!("download-data-{i:02}").into_bytes(),
            base_time(),
        );
    }
    sync_remote_into_db(&db, &acct, &inner);

    let remote = WorkerObserverRemote {
        inner,
        ctrl: ctrl.clone(),
        in_flight_dl: AtomicUsize::new(0),
        peak_dl: AtomicUsize::new(0),
        in_flight_ul: AtomicUsize::new(0),
        peak_ul: AtomicUsize::new(0),
        observed_dl: Mutex::new(Vec::new()),
        observed_ul: Mutex::new(Vec::new()),
    };

    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let p_dl = plan(&ctx, &build_state(&db, &acct, &fs));
    let s_dl = execute_plan_with_options(
        &ctx,
        &acct,
        &p_dl,
        &db,
        &fs,
        &remote,
        &ctrl,
        &ExecOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(s_dl.completed_ops, 10);
    assert_eq!(
        remote.peak_dl.load(Ordering::SeqCst),
        8,
        "default download concurrency must run 8 workers in parallel"
    );
    let dl_seen = remote.observed_dl.lock().unwrap().clone();
    assert!(
        dl_seen.iter().any(|w| w.worker_id == 8),
        "expected worker slot #8 to be reported in active_workers (got {dl_seen:?})"
    );
    assert!(
        dl_seen.iter().all(|w| (1..=8).contains(&w.worker_id)
            && w.direction == WorkerDirection::Download
            && w.rel_path.ends_with(".bin")
            && w.size_bytes == 16),
        "unexpected download worker metadata: {dl_seen:?}"
    );
    assert!(
        ctrl.snapshot().active_workers.is_empty(),
        "active_workers must clear after downloads complete"
    );

    // Seed 8 local files across 2 folders -> default 6 concurrent upload workers should all be active.
    fs.seed_dir(RelPath::new(vec!["Docs".into()]));
    fs.seed_dir(RelPath::new(vec!["Media".into()]));
    for i in 0..4 {
        fs.seed_file(
            RelPath::new(vec!["Docs".into(), format!("doc-{i}.txt")]),
            format!("upload-doc-{i:02}").into_bytes(),
        );
        fs.seed_file(
            RelPath::new(vec!["Media".into(), format!("clip-{i}.txt")]),
            format!("upload-vid-{i:02}").into_bytes(),
        );
    }
    let p_ul = plan(&ctx, &build_state(&db, &acct, &fs));
    let s_ul = execute_plan_with_options(
        &ctx,
        &acct,
        &p_ul,
        &db,
        &fs,
        &remote,
        &ctrl,
        &ExecOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(s_ul.completed_ops, 10); // 2 dirs + 8 files
    assert_eq!(
        remote.peak_ul.load(Ordering::SeqCst),
        6,
        "default upload concurrency must run 6 workers in parallel"
    );
    let ul_seen = remote.observed_ul.lock().unwrap().clone();
    assert!(
        ul_seen.iter().any(|w| w.worker_id == 6),
        "expected upload worker slot #6 to be reported in active_workers (got {ul_seen:?})"
    );
    assert!(
        ul_seen.iter().all(|w| (1..=6).contains(&w.worker_id)
            && w.direction == WorkerDirection::Upload
            && w.rel_path.ends_with(".txt")
            && w.size_bytes == 13),
        "unexpected upload worker metadata: {ul_seen:?}"
    );
    assert!(
        ctrl.snapshot().active_workers.is_empty(),
        "active_workers must clear after uploads complete"
    );
}

/// #197: in My Drive only the owner may trash; `canTrash` alone is not enough.
#[tokio::test]
async fn my_drive_file_needs_its_owner_to_be_trashed() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let path = RelPath::new(vec!["Shared".into(), "partner.pdf".into()]);

    remote.put_folder("dir-shared", "root", "Shared", base_time());
    remote.put_file(
        "f-shared",
        "dir-shared",
        "partner.pdf",
        "rs1",
        b"theirs".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(fs.read_file(&path).is_some());

    // Shared with me in My Drive: Drive may still report canTrash, but only an owner trashes
    // there (#197).
    remote.set_ownership("f-shared", false, true);
    let mut missing = fs.snapshot_local_rows(&acct, 1);
    missing.retain(|r| r.rel_path == path);
    for r in &mut missing {
        r.disappeared_at = Some(base_time());
    }
    let _ = fs.hold(&path, OpId(900)).unwrap();

    let later = PlanContext {
        now: base_time() + SignedDuration::from_secs(35),
        ..make_ctx(ProfileSyncMode::ReadWrite)
    };
    let mut state = build_state(&db, &acct, &fs);
    state.local.extend(missing.clone());
    let p1 = plan(&later, &state);
    assert!(
        p1.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::TrashRemote { .. })),
        "{:?}",
        p1.ops
    );
    let writes = remote.write_calls();
    execute_plan(&later, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        remote.write_calls(),
        writes,
        "a non-owned file must never be trashed"
    );
    assert!(
        !remote
            .all_items()
            .iter()
            .any(|i| i.id.0 == "f-shared" && i.trashed)
    );
    let denied = db
        .query_activity(&acct, None, Some("trash_remote_denied"), None, 10)
        .unwrap();
    assert_eq!(denied.len(), 1);
}

/// #30: deleting locally a Drive file the user doesn't own never trashes it. Whether the index
/// already knows it isn't trashable (planner) or only Drive does (executor re-check), the file is
/// restored locally, the refusal is logged once, and no trash is retried.
#[tokio::test]
async fn scenario_local_delete_of_non_owned_file_restores_it_without_trashing() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let path = RelPath::new(vec!["Shared".into(), "partner.pdf".into()]);

    remote.put_folder("dir-shared", "root", "Shared", base_time());
    remote.put_file(
        "f-shared",
        "dir-shared",
        "partner.pdf",
        "rs1",
        b"theirs".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(fs.read_file(&path).is_some());

    // Ownership changed on Drive only; the local index still says the file is trashable.
    remote.mark_not_owned("f-shared");
    let mut missing = fs.snapshot_local_rows(&acct, 1);
    missing.retain(|r| r.rel_path == path);
    for r in &mut missing {
        r.disappeared_at = Some(base_time());
    }
    let _ = fs.hold(&path, OpId(900)).unwrap();

    let later = PlanContext {
        now: base_time() + SignedDuration::from_secs(35),
        ..make_ctx(ProfileSyncMode::ReadWrite)
    };
    let mut state = build_state(&db, &acct, &fs);
    state.local.extend(missing.clone());
    let p1 = plan(&later, &state);
    assert!(
        p1.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::TrashRemote { .. })),
        "{:?}",
        p1.ops
    );
    let writes = remote.write_calls();
    execute_plan(&later, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        remote.write_calls(),
        writes,
        "a non-owned file must never be trashed"
    );
    assert!(
        !remote
            .all_items()
            .iter()
            .any(|i| i.id.0 == "f-shared" && i.trashed)
    );
    let denied = db
        .query_activity(&acct, None, Some("trash_remote_denied"), None, 10)
        .unwrap();
    assert_eq!(denied.len(), 1);

    // Next cycle: the index now knows, so the planner restores it instead of retrying the trash.
    let mut state = build_state(&db, &acct, &fs);
    state.local.extend(missing);
    let p2 = plan(&later, &state);
    assert!(
        !p2.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::TrashRemote { .. })),
        "{:?}",
        p2.ops
    );
    assert!(
        p2.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::DownloadNew { .. })),
        "{:?}",
        p2.ops
    );
    execute_plan(&later, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(fs.read_file(&path).as_deref(), Some(&b"theirs"[..]));
    assert_eq!(remote.write_calls(), writes);
}

/// #31 / invariant 2: a rebuild whose listing Drive flags `incompleteSearch` must not advance the
/// cursor (so the next poll rebuilds again) and infers no deletions; a later complete listing
/// advances it.
#[tokio::test]
async fn scenario_incomplete_search_rebuild_keeps_cursor_and_infers_no_deletes() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);

    remote.put_folder("dir-docs", "root", "Docs", base_time());
    remote.put_file(
        "f-keep",
        "dir-docs",
        "keep.txt",
        "r1",
        b"important".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    remote.set_incomplete_listing(true);
    rebuild_remote_index_no_deletes(
        &acct,
        &FeedId::MyDrive,
        Some("7"),
        base_time(),
        &db,
        &remote,
    )
    .await
    .unwrap();
    assert!(
        db.load_cursor(&acct, &FeedId::MyDrive).unwrap().is_none(),
        "an incomplete listing must not save a cursor"
    );
    let rebuilt = db
        .query_activity(&acct, None, Some("index_rebuilt"), None, 10)
        .unwrap();
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(rebuilt[0].outcome, "incomplete");
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(p1.ops.is_empty(), "no deletions inferred, got {:?}", p1.ops);

    remote.set_incomplete_listing(false);
    rebuild_remote_index_no_deletes(
        &acct,
        &FeedId::MyDrive,
        Some("8"),
        base_time(),
        &db,
        &remote,
    )
    .await
    .unwrap();
    let (tok, wtok) = db.load_cursor(&acct, &FeedId::MyDrive).unwrap().unwrap();
    assert!(!tok.0.is_empty());
    assert_eq!(wtok.as_deref(), Some("8"));
}

// #125: Restore on each Safety Gate hold type ends the hold for good: two more cycles open no
// new identical hold.

async fn cycle(ctx: &PlanContext, acct: &AccountId, db: &StateDb, fs: &SimFs, remote: &SimRemote) {
    let p = plan(ctx, &build_state(db, acct, fs));
    execute_plan(ctx, acct, &p, db, fs, remote, &SyncController::new(), None)
        .await
        .unwrap();
}

/// Restores the one pending hold (which must be `direction`), runs two more cycles and checks
/// no hold was opened again.
async fn restore_and_run_two_cycles(
    direction: &str,
    ctx: &PlanContext,
    acct: &AccountId,
    db: &StateDb,
    fs: &SimFs,
    remote: &SimRemote,
) {
    let pending = db.list_safety_holds(acct, Some("pending")).unwrap();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].direction, direction);
    gdrox_core::SafetyGate::restore_hold(db, acct, pending[0].id, base_time()).unwrap();
    assert!(
        gdrox_core::SafetyGate::restore_hold(db, acct, pending[0].id, base_time()).is_err(),
        "a hold that isn't pending can't be restored again"
    );
    for _ in 0..2 {
        cycle(ctx, acct, db, fs, remote).await;
    }
    let pending = db.list_safety_holds(acct, Some("pending")).unwrap();
    assert!(pending.is_empty(), "hold opened again: {pending:?}");
}

/// Three files in the top-level `Work` folder, downloaded.
async fn synced_work_folder(ctx: &PlanContext) -> (AccountId, StateDb, SimFs, SimRemote) {
    let acct = AccountId("acct-restore".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    remote.put_folder("dir-work", "root", "Work", base_time());
    for i in 0..3 {
        let name = format!("doc-{i}.txt");
        remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &name,
            "r1",
            name.clone().into_bytes(),
            base_time(),
        );
    }
    sync_remote_into_db(&db, &acct, &remote);
    cycle(ctx, &acct, &db, &fs, &remote).await;
    (acct, db, fs, remote)
}

#[tokio::test]
async fn scenario_restore_local_delete_hold_downloads_again_and_stays_closed() {
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let (acct, db, fs, remote) = synced_work_folder(&ctx).await;
    fs.user_delete(&RelPath::new(vec!["Work".into()]));
    cycle(&ctx, &acct, &db, &fs, &remote).await;

    restore_and_run_two_cycles("local_to_remote", &ctx, &acct, &db, &fs, &remote).await;
    assert!(
        fs.read_file(&RelPath::new(vec!["Work".into(), "doc-0.txt".into()]))
            .is_some()
    );
    assert!(remote.all_items().iter().all(|i| !i.trashed));
}

#[tokio::test]
async fn scenario_restore_remote_delete_hold_keeps_local_files_and_stays_closed() {
    let ctx = make_ctx(ProfileSyncMode::ReadOnly);
    let (acct, db, fs, remote) = synced_work_folder(&ctx).await;
    remote
        .set_trashed(&FileId("dir-work".into()), true)
        .await
        .unwrap();
    sync_remote_into_db(&db, &acct, &remote);
    cycle(&ctx, &acct, &db, &fs, &remote).await;

    restore_and_run_two_cycles("remote_to_local", &ctx, &acct, &db, &fs, &remote).await;
    assert!(
        fs.read_file(&RelPath::new(vec!["Work".into(), "doc-0.txt".into()]))
            .is_some()
    );
}

#[tokio::test]
async fn scenario_keep_paused_on_ransomware_hold_stays_paused_without_a_new_hold() {
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let acct = AccountId("acct-restore".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    remote.put_folder("dir-work", "root", "Work", base_time());
    for i in 0..25u32 {
        let name = format!("doc-{i:02}.txt");
        remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &name,
            "r1",
            name.clone().into_bytes(),
            base_time(),
        );
    }
    sync_remote_into_db(&db, &acct, &remote);
    cycle(&ctx, &acct, &db, &fs, &remote).await;
    for i in 0..25u32 {
        fs.user_rename(
            &RelPath::new(vec!["Work".into(), format!("doc-{i:02}.txt")]),
            &RelPath::new(vec!["Work".into(), format!("doc-{i:02}.locked")]),
        );
    }
    let writes_before = remote.write_calls();
    cycle(&ctx, &acct, &db, &fs, &remote).await;

    restore_and_run_two_cycles("upload_ransomware_guard", &ctx, &acct, &db, &fs, &remote).await;
    assert_eq!(
        remote.write_calls(),
        writes_before,
        "still nothing uploaded"
    );

    // Changing their mind later: the kept-paused hold can still be allowed.
    let kept = db.list_safety_holds(&acct, Some("restored")).unwrap();
    gdrox_core::SafetyGate::approve_hold(&db, &acct, kept[0].id, base_time()).unwrap();
    cycle(&ctx, &acct, &db, &fs, &remote).await;
    assert!(
        remote.write_calls() > writes_before,
        "allowed uploads now go through"
    );
}

#[tokio::test]
async fn scenario_keep_paused_on_merge_hold_stays_paused_without_a_new_hold() {
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let acct = AccountId("acct-restore".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    remote.put_folder("dir-archive", "root", "Archive", base_time());
    sync_remote_into_db(&db, &acct, &remote);
    db.set_selection_rule(
        &acct,
        &FileId("root".into()),
        gdrox_core::SelectionMode::Exclude,
        None,
    )
    .unwrap();
    fs.seed_dir(RelPath::new(vec!["Archive".into()]));
    for i in 0..101u32 {
        fs.seed_file(
            RelPath::new(vec!["Archive".into(), format!("new-{i:03}.txt")]),
            format!("new {i}").into_bytes(),
        );
    }
    let writes_before = remote.write_calls();
    cycle(&ctx, &acct, &db, &fs, &remote).await;

    restore_and_run_two_cycles("upload_merge_guard", &ctx, &acct, &db, &fs, &remote).await;
    assert_eq!(
        remote.write_calls(),
        writes_before,
        "still nothing uploaded"
    );
}

/// #138: the staging file is gone when Gdrox restarts mid-download (cleaned up or never
/// flushed). Recovery starts the download over and installs it, with the Drive modified time,
/// instead of failing the whole recovery.
#[tokio::test]
async fn scenario_staging_recovery_with_missing_staging_file_redownloads() {
    let acct = AccountId("acct-138a".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file(
        "f-a",
        "root",
        "a.txt",
        "r1",
        b"drive bytes".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crash = Some(gdrox_core::CrashPoint::AfterDownloadStaged);
    assert!(
        execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, crash)
            .await
            .is_err()
    );
    let row = db.list_pending_journal_ops(&acct).unwrap().remove(0);
    assert_eq!(row.state, "staging");
    fs.discard_staged(&gdrox_core::Staged {
        op: OpId(row.op_id as u64),
        path: row.staging_path.clone().unwrap().into(),
    })
    .unwrap();

    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    assert_eq!(
        fs.read_file(&RelPath::new(vec!["a.txt".into()])).unwrap(),
        b"drive bytes"
    );
    assert!(
        db.get_synced_node(&acct, &FileId("f-a".into()))
            .unwrap()
            .is_some()
    );
    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());
    assert_eq!(
        fs.last_prepared_mtime(),
        Some(Some(base_time().as_nanosecond())),
        "recovery sets the Drive modified time like a normal download"
    );
}

/// #138: the swap during recovery stops midway. The row is kept as "partial" for the next
/// launch to inspect, and the local file is left alone.
#[tokio::test]
async fn scenario_verified_recovery_keeps_a_partial_replace_for_inspection() {
    let acct = AccountId("acct-138b".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file("f-b", "root", "b.txt", "r1", b"v1".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    remote.put_file(
        "f-b",
        "root",
        "b.txt",
        "r2",
        b"v2 from drive".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let crash = Some(gdrox_core::CrashPoint::AfterVerifiedDurable);
    assert!(
        execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, crash)
            .await
            .is_err()
    );

    fs.inject_partial_on_next_replace();
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    let rows = db.list_pending_journal_ops(&acct).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "partial");
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["b.txt".into()])).unwrap(),
        b"v1"
    );
}

/// #138: an update upload is resumed after a crash, and someone edited the file on Drive in
/// the gap. Recovery runs the same revision check as a normal upload and keeps their edit.
#[tokio::test]
async fn scenario_resumed_update_upload_detects_a_concurrent_drive_edit() {
    let acct = AccountId("acct-138c".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file("f-c", "root", "c.txt", "r1", b"v1".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    fs.edit_file_in_place(&RelPath::new(vec!["c.txt".into()]), b"my edit".to_vec());
    remote.inject_next_upload_error(gdrox_sim::RemoteErrorKind::Transport("dropped".into()));
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
            .await
            .is_err()
    );
    assert_eq!(
        db.list_pending_journal_ops(&acct).unwrap()[0].op_type,
        "upload_update"
    );

    remote.inject_concurrent_revision_on_next_upload("f-c", "r-theirs", b"their edit".to_vec());
    gdrox_core::recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();

    let open = db.list_conflicts(&acct, Some("open")).unwrap();
    assert_eq!(open.len(), 1, "their edit is kept as a conflicted copy");
    assert_eq!(open[0].kind, "revision_race_conflict");
    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());
}

/// #144 setup: `shared.txt` edited on both sides, so an edit/edit conflict is open.
async fn open_edit_conflict(
    acct: &AccountId,
) -> (
    StateDb,
    SimFs,
    SimRemote,
    PlanContext,
    gdrox_core::db::ConflictRow,
) {
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file(
        "f-s",
        "root",
        "shared.txt",
        "r1",
        b"base".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, acct, &fs));
    execute_plan(&ctx, acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    fs.edit_file_in_place(&RelPath::new(vec!["shared.txt".into()]), b"mine".to_vec());
    remote.put_file(
        "f-s",
        "root",
        "shared.txt",
        "r2",
        b"theirs".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, acct, &remote);
    let p1 = plan(&ctx, &build_state(&db, acct, &fs));
    execute_plan(&ctx, acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let conflict = db.list_conflicts(acct, Some("open")).unwrap().remove(0);
    (db, fs, remote, ctx, conflict)
}

/// #144: Drive moved on after the conflict was shown. Keep local refuses and changes nothing,
/// instead of overwriting that newer Drive edit.
#[tokio::test]
async fn scenario_keep_local_refuses_when_drive_changed_since_shown() {
    let acct = AccountId("acct-144a".into());
    let (db, fs, remote, _ctx, conflict) = open_edit_conflict(&acct).await;
    remote.put_file(
        "f-s",
        "root",
        "shared.txt",
        "r3",
        b"newer on drive".to_vec(),
        base_time(),
    );

    let err = resolve_conflict(
        &acct,
        conflict.id,
        ConflictResolution::KeepLocal,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions::default(),
        base_time(),
        &db,
        &fs,
        &remote,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, ConflictError::RemoteChangedSinceShown),
        "{err}"
    );
    assert_eq!(
        remote.read_head_bytes("f-s").as_deref(),
        Some(b"newer on drive".as_slice())
    );
    assert_eq!(db.list_conflicts(&acct, Some("open")).unwrap().len(), 1);
    assert_eq!(fs.held_count(), 0, "nothing moved on disk");
}

/// #144: the Safety Gate pauses moving the Drive copy to Trash (here: the Drive index is being
/// rebuilt). The conflict stays open and nothing changes, instead of "resolved" with the copy
/// left on Drive.
#[tokio::test]
async fn scenario_safety_gate_pause_leaves_the_conflict_open() {
    let acct = AccountId("acct-144b".into());
    let (db, fs, remote, _ctx, conflict) = open_edit_conflict(&acct).await;
    let copy_id = conflict
        .conflicted_copy_file_id
        .clone()
        .expect("copy on Drive");

    let err = resolve_conflict(
        &acct,
        conflict.id,
        ConflictResolution::KeepRemote,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions {
            rebuild_in_progress: true,
            ..Default::default()
        },
        base_time(),
        &db,
        &fs,
        &remote,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, ConflictError::HeldBySafetyGate { .. }),
        "{err}"
    );
    assert_eq!(db.list_conflicts(&acct, Some("open")).unwrap().len(), 1);
    assert_eq!(fs.held_count(), 0, "the local copy stays in place");
    let copy = remote
        .all_items()
        .into_iter()
        .find(|i| i.id == copy_id)
        .unwrap();
    assert!(!copy.trashed);
}

/// #144: a conflicted copy that was never synced (here a revision-race copy) is still checked
/// against what the user was shown, the last scan, before Keep remote moves it away.
#[tokio::test]
async fn scenario_edited_unsynced_conflict_copy_is_not_discarded() {
    let acct = AccountId("acct-144c".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file("f-r", "root", "race.txt", "r1", b"v1".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    fs.edit_file_in_place(&RelPath::new(vec!["race.txt".into()]), b"mine".to_vec());
    remote.inject_concurrent_revision_on_next_upload("f-r", "r-theirs", b"theirs".to_vec());
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let conflict = db.list_conflicts(&acct, Some("open")).unwrap().remove(0);
    assert!(conflict.conflicted_copy_file_id.is_none());

    // The agent saves each scan; the user then keeps editing the copy.
    db.upsert_local_nodes_batch(&fs.snapshot_local_rows(&acct, 3))
        .unwrap();
    let copy_path = gdrox_core::resolve_conflict_paths(&acct, &conflict, &db, &fs)
        .unwrap()
        .conflicted_copy_path
        .unwrap();
    fs.edit_file_in_place(&copy_path, b"theirs, plus my notes".to_vec());

    let err = resolve_conflict(
        &acct,
        conflict.id,
        ConflictResolution::KeepRemote,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions::default(),
        base_time(),
        &db,
        &fs,
        &remote,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ConflictError::ModifiedSinceShown), "{err}");
    assert_eq!(fs.read_file(&copy_path).unwrap(), b"theirs, plus my notes");
}

/// #144: on a revision-race conflict the recorded remote revision is the missed one, while
/// Drive's head is our own upload. Keep local must still work there.
#[tokio::test]
async fn scenario_keep_local_works_on_a_revision_race_conflict() {
    let acct = AccountId("acct-144d".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file("f-r", "root", "race.txt", "r1", b"v1".to_vec(), base_time());
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    fs.edit_file_in_place(&RelPath::new(vec!["race.txt".into()]), b"mine".to_vec());
    remote.inject_concurrent_revision_on_next_upload("f-r", "r-theirs", b"theirs".to_vec());
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let conflict = db.list_conflicts(&acct, Some("open")).unwrap().remove(0);

    resolve_conflict(
        &acct,
        conflict.id,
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
    assert_eq!(
        remote.read_head_bytes("f-r").as_deref(),
        Some(b"theirs".as_slice())
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["race.txt".into()]))
            .unwrap(),
        b"theirs"
    );
}

/// A file deleted on this Mac in Read Only mode is downloaded again; the activity entry says
/// why instead of looking like an ordinary new download.
#[tokio::test]
async fn scenario_read_only_restore_of_a_local_delete_is_explained() {
    let acct = AccountId("acct-ro-note".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadOnly);
    remote.put_file(
        "f-pdf",
        "root",
        "minutes.pdf",
        "r1",
        b"pdf".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let path = RelPath::new(vec!["minutes.pdf".into()]);
    fs.user_delete(&path);
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert_eq!(fs.read_file(&path).unwrap(), b"pdf");
    let restored = db
        .query_activity(&acct, None, Some("restore_deleted"), None, 10)
        .unwrap();
    assert_eq!(restored.len(), 1);
    assert!(
        restored[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("Read Only")
    );
    assert_eq!(
        restored[0].detail_message,
        Some(gdrox_core::types::LocalizedMessage::new(
            "journal_restore_read_only"
        ))
    );
    let first = db
        .query_activity(&acct, None, Some("download_new"), None, 10)
        .unwrap();
    assert_eq!(first.len(), 1, "the first download stays a plain download");
}

/// #160: an approved delete hold survives a sync slice that yields on earlier ops before any of
/// its deletes run, instead of being used up and reopened with a doubled delete count.
#[tokio::test]
async fn scenario_approved_hold_survives_a_slice_that_yields_before_its_deletes() {
    use gdrox_core::SafetyGate;
    let acct = AccountId("acct-hold-yield".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let t = base_time();
    for i in 0..105 {
        remote.put_file(
            &format!("f-{i}"),
            "root",
            &format!("p{i}.jpg"),
            "r1",
            b"x".to_vec(),
            t,
        );
    }
    for name in ["a.txt", "b.txt"] {
        remote.put_file(&format!("f-{name}"), "root", name, "r1", b"y".to_vec(), t);
    }
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // 105 local deletes trip the 100-item limit; the user approves the hold.
    for i in 0..105 {
        fs.user_delete(&RelPath::new(vec![format!("p{i}.jpg")]));
    }
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let held = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let hold_id = held.safety_hold_id.expect("105 deletes are held");
    SafetyGate::approve_hold(&db, &acct, hold_id, t).unwrap();

    // Renames queued ahead of the trashes; the slice yields after the first op.
    for name in ["a", "b"] {
        fs.user_rename(
            &RelPath::new(vec![format!("{name}.txt")]),
            &RelPath::new(vec![format!("{name}2.txt")]),
        );
    }
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    let first_trash = p2
        .ops
        .iter()
        .position(|op| matches!(op, PlannedOp::TrashRemote { .. }))
        .unwrap();
    assert!(
        first_trash > 0,
        "the plan must have work before the trashes"
    );
    let opts = ExecOptions {
        yield_after: Some(std::time::Duration::ZERO),
        ..ExecOptions::default()
    };
    let s2 = execute_plan_with_options(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, &opts)
        .await
        .unwrap();
    assert!(s2.yielded_for_refresh);
    let trashed = || remote.all_items().iter().filter(|r| r.trashed).count();
    assert_eq!(trashed(), 0, "the slice ended before any trash");
    assert_eq!(
        db.get_safety_hold(hold_id).unwrap().unwrap().status,
        "approved"
    );
    let since = t - SignedDuration::from_hours(1);
    assert_eq!(
        db.sum_delete_ledger(&acct, "local_to_remote", since)
            .unwrap()
            .0,
        0
    );

    // The next run trashes everything under the same approval, with no new hold.
    let p3 = plan(&ctx, &build_state(&db, &acct, &fs));
    let s3 = execute_plan(&ctx, &acct, &p3, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(s3.safety_hold_id, None, "no new hold");
    assert_eq!(trashed(), 105);
    assert_eq!(
        db.get_safety_hold(hold_id).unwrap().unwrap().status,
        "executed"
    );
    assert_eq!(
        db.sum_delete_ledger(&acct, "local_to_remote", since)
            .unwrap()
            .0,
        105
    );
}

/// #148 end to end: a folder trashed on Drive (one change event; its children keep untrashed
/// rows) with a file edited on this Mac. The edit wins: the folder is created again on Drive,
/// the edited file is uploaded into it and recorded as a conflict; the unedited file is held.
#[tokio::test]
async fn scenario_edit_inside_a_folder_trashed_on_drive_wins() {
    let acct = AccountId("acct-trashed-parent".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    let t = base_time();
    remote.put_folder("dir-w", "root", "Work", t);
    remote.put_file("f-edit", "dir-w", "edit.txt", "r1", b"old".to_vec(), t);
    remote.put_file("f-same", "dir-w", "same.txt", "r1", b"same".to_vec(), t);
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let edit = RelPath::new(vec!["Work".into(), "edit.txt".into()]);
    let same = RelPath::new(vec!["Work".into(), "same.txt".into()]);
    fs.edit_file_in_place(&edit, b"my edit".to_vec());
    remote
        .set_trashed(&FileId("dir-w".into()), true)
        .await
        .unwrap();
    let mut folder = db
        .list_remote_nodes(&acct)
        .unwrap()
        .into_iter()
        .find(|r| r.id.0 == "dir-w")
        .unwrap();
    folder.trashed = true;
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &folder, None)
        .unwrap();

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    let s1 = execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    assert_eq!(
        fs.read_file(&edit),
        Some(b"my edit".to_vec()),
        "the edit stays"
    );
    assert_eq!(fs.read_file(&same), None, "the unedited file is held");
    assert_eq!(s1.conflicts_recorded, 1);
    let items = remote.all_items();
    let new_folder = items
        .iter()
        .find(|r| r.name == "Work" && !r.trashed && r.id.0 != "dir-w")
        .expect("Work is created again on Drive");
    assert!(
        items.iter().any(|r| r.name == "edit.txt"
            && !r.trashed
            && r.id.0 != "f-edit"
            && r.parent_id.as_ref() == Some(&new_folder.id)),
        "the edit is uploaded into the new folder"
    );
    assert_eq!(db.list_held_items(&acct).unwrap().len(), 1);
}

/// #197: renaming a disambiguated item only on this Mac is enough: the next cycle carries the
/// rename to Drive through the ordinary rename path and clears the disambiguation.
#[tokio::test]
async fn local_rename_of_a_disambiguated_item_reaches_drive() {
    let acct = AccountId("acct-1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite);
    remote.put_file(
        "f1",
        "root",
        "Report.pdf",
        "r1",
        b"one".to_vec(),
        base_time(),
    );
    remote.put_file(
        "f2",
        "root",
        "report.pdf",
        "r1",
        b"two".to_vec(),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let dup = db
        .list_disambiguated_synced_nodes(&acct)
        .unwrap()
        .pop()
        .expect("one of the two is disambiguated");

    let from = RelPath::new(vec![dup.agreed_local_name.clone()]);
    let to = RelPath::new(vec!["Report final.pdf".into()]);
    let fp = fs.stat(&from).unwrap().unwrap().fingerprint;
    fs.rename(&from, &to, &fp).unwrap();

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p1.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::MoveOrRenameRemote { file_id, .. } if *file_id == dup.file_id)),
        "{:?}",
        p1.ops
    );
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let on_drive = remote
        .all_items()
        .into_iter()
        .find(|i| i.id == dup.file_id)
        .unwrap();
    assert_eq!(on_drive.name, "Report final.pdf");
    let synced = db.get_synced_node(&acct, &dup.file_id).unwrap().unwrap();
    assert!(!synced.was_disambiguated);
    assert_eq!(synced.agreed_local_name, "Report final.pdf");
}
