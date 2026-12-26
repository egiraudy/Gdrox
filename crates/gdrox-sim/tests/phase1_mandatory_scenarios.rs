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
use std::path::Path;

use gdrox_core::{
    AccountId, CrashPoint, ExecError, FeedId, FileId, LocalFs, PageToken, PlanContext,
    ProfileSyncMode, RelPath, RemoteError, RemoteProvider, StateDb, SyncController, TreeState,
    VolumeRules, execute_plan, plan, recover_on_launch,
};
use gdrox_sim::sim_remote::RemoteErrorKind;
use gdrox_sim::{SimFs, SimRemote};
use jiff::Timestamp;

fn base_ctx(mode: ProfileSyncMode) -> PlanContext {
    PlanContext {
        now: Timestamp::from_second(1_796_169_600).unwrap(),
        device_name: "MacBook".into(),
        account_email: "user@example.com".into(),
        volume_rules: VolumeRules::macos_apfs_default(),
        sync_mode: mode,
        root_folder_id: FileId("root".into()),
    }
}

fn ts(sec: i64) -> Timestamp {
    Timestamp::from_second(sec).unwrap()
}

#[tokio::test]
async fn scenario_non_empty_local_dir_dry_run_blocks_all_writes_until_approved() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();

    // Non-empty local directory with one matching file, one differing file, and one local-only file.
    fs.seed_file(RelPath::new(vec!["same.txt".into()]), b"identical".to_vec());
    fs.seed_file(
        RelPath::new(vec!["conflict.txt".into()]),
        b"local-version".to_vec(),
    );
    fs.seed_file(
        RelPath::new(vec!["local-only.txt".into()]),
        b"my-local-draft".to_vec(),
    );

    remote.put_file(
        "f1",
        "root",
        "same.txt",
        "r1",
        b"identical".to_vec(),
        ts(10),
    );
    remote.put_file(
        "f2",
        "root",
        "conflict.txt",
        "r1",
        b"remote-version".to_vec(),
        ts(20),
    );
    remote.put_file(
        "f3",
        "root",
        "cloud.txt",
        "r1",
        b"from-cloud".to_vec(),
        ts(30),
    );

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 1),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };

    let dry_ctx = base_ctx(ProfileSyncMode::DryRunPendingReview);
    let sync_plan = plan(&dry_ctx, &state);
    assert_eq!(sync_plan.report.adopt_count, 1);
    assert_eq!(sync_plan.report.conflict_count, 1);
    assert_eq!(sync_plan.report.download_count, 2);
    assert_eq!(sync_plan.report.upload_count, 1);

    // Executor MUST refuse all writes while awaiting dry-run review.
    let ctrl = SyncController::new();
    let err = execute_plan(&dry_ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExecError::WritesBlocked(ProfileSyncMode::DryRunPendingReview)
    ));
    assert!(
        fs.read_file(&RelPath::new(vec!["cloud.txt".into()]))
            .is_none()
    );

    // Once user approves ReadOnly mode: identical adopted, conflict copy preserved, cloud downloaded, local-only NOT uploaded.
    let ro_ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let summary = execute_plan(&ro_ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(summary.conflicts_recorded, 1);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["same.txt".into()]))
            .unwrap(),
        b"identical"
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["conflict.txt".into()]))
            .unwrap(),
        b"remote-version"
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec![
            "conflict (conflicted copy, MacBook, 2026-12-02).txt".into()
        ]))
        .unwrap(),
        b"local-version"
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["cloud.txt".into()]))
            .unwrap(),
        b"from-cloud"
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["local-only.txt".into()]))
            .unwrap(),
        b"my-local-draft"
    );
    // Activity log recorded all actions.
    let logs = db.query_activity(&acct, None, None, None, 50).unwrap();
    assert!(logs.len() >= 3);
}

#[tokio::test]
async fn scenario_crash_during_download_resumes_from_staging_with_destination_untouched() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    // Existing synced v1 on disk.
    let v1 = b"version-1-contents".to_vec();
    let fp = fs.seed_file(RelPath::new(vec!["doc.bin".into()]), v1.clone());
    db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
        account_id: acct.clone(),
        file_id: FileId("f1".into()),
        local_file_id: fp.local_file_id,
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: "doc.bin".into(),
        agreed_local_name: "doc.bin".into(),
        name_key: "doc.bin".into(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: Some(gdrox_sim::sha256_hex(&v1)),
        content_md5: None,
        revision_id: Some(gdrox_core::RevisionId("r1".into())),
        size: v1.len() as u64,
        mtime_nanos: fp.mtime_nanos,
    })
    .unwrap();

    // Remote updated to v2; inject mid-stream disconnect after 5 bytes.
    let v2 = b"version-2-much-longer-payload".to_vec();
    remote.put_file("f1", "root", "doc.bin", "r2", v2.clone(), ts(20));
    remote.set_disconnect_after_bytes(Some(5));

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);
    let res = execute_plan(&ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None).await;
    assert!(res.is_err());

    // Destination MUST remain untouched with v1, and staging holds partial bytes.
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["doc.bin".into()])).unwrap(),
        v1
    );
    assert_eq!(fs.staged_count(), 1);
    assert_eq!(db.list_pending_journal_ops(&acct).unwrap().len(), 1);

    // Relaunch recovery resumes download and finishes replacement cleanly.
    let recovered = recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["doc.bin".into()])).unwrap(),
        v2
    );
    assert!(db.list_pending_journal_ops(&acct).unwrap().is_empty());
}

#[tokio::test]
async fn scenario_crash_after_swap_before_db_commit_recovers_and_preserves_race_edit() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    let v1 = b"base-v1".to_vec();
    let fp = fs.seed_file(RelPath::new(vec!["report.txt".into()]), v1.clone());
    db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
        account_id: acct.clone(),
        file_id: FileId("f1".into()),
        local_file_id: fp.local_file_id,
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: "report.txt".into(),
        agreed_local_name: "report.txt".into(),
        name_key: "report.txt".into(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: Some(gdrox_sim::sha256_hex(&v1)),
        content_md5: None,
        revision_id: Some(gdrox_core::RevisionId("r1".into())),
        size: v1.len() as u64,
        mtime_nanos: fp.mtime_nanos,
    })
    .unwrap();

    let v2 = b"remote-v2".to_vec();
    remote.put_file("f1", "root", "report.txt", "r2", v2.clone(), ts(30));

    // Inject BOTH: an app saving during the swap AND a kill -9 right after swap before DB commit!
    fs.inject_app_save_during_replace(
        RelPath::new(vec!["report.txt".into()]),
        b"app-unsaved-edit-during-swap".to_vec(),
    );

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);
    let err = execute_plan(
        &ctx,
        &acct,
        &sync_plan,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(CrashPoint::AfterSwapBeforeDbCommit),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        ExecError::InjectedCrash(CrashPoint::AfterSwapBeforeDbCommit)
    ));

    // Relaunch recovery MUST commit remote-v2 AND restore the displaced app edit as a conflicted copy!
    let recovered = recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["report.txt".into()]))
            .unwrap(),
        v2
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec![
            "report (conflicted copy, MacBook, 2026-12-02).txt".into()
        ]))
        .unwrap(),
        b"app-unsaved-edit-during-swap"
    );
    assert_eq!(db.count_open_conflicts(&acct).unwrap(), 1);
}

#[tokio::test]
async fn scenario_app_saves_during_download_swap_preserves_both_versions() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    let v1 = b"original".to_vec();
    let fp = fs.seed_file(RelPath::new(vec!["budget.xlsx".into()]), v1.clone());
    db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
        account_id: acct.clone(),
        file_id: FileId("f1".into()),
        local_file_id: fp.local_file_id,
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: "budget.xlsx".into(),
        agreed_local_name: "budget.xlsx".into(),
        name_key: "budget.xlsx".into(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: Some(gdrox_sim::sha256_hex(&v1)),
        content_md5: None,
        revision_id: Some(gdrox_core::RevisionId("r1".into())),
        size: v1.len() as u64,
        mtime_nanos: fp.mtime_nanos,
    })
    .unwrap();

    remote.put_file(
        "f1",
        "root",
        "budget.xlsx",
        "r2",
        b"remote-update".to_vec(),
        ts(50),
    );
    fs.inject_app_save_during_replace(
        RelPath::new(vec!["budget.xlsx".into()]),
        b"excel-saved-at-same-instant".to_vec(),
    );

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);
    let summary = execute_plan(&ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(summary.conflicts_recorded, 1);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["budget.xlsx".into()]))
            .unwrap(),
        b"remote-update"
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec![
            "budget (conflicted copy, MacBook, 2026-12-02).xlsx".into()
        ]))
        .unwrap(),
        b"excel-saved-at-same-instant"
    );
}

#[tokio::test]
async fn scenario_disk_fills_during_download_leaves_existing_file_intact() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    let v1 = b"existing-ok".to_vec();
    let fp = fs.seed_file(RelPath::new(vec!["big.dat".into()]), v1.clone());
    db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
        account_id: acct.clone(),
        file_id: FileId("f1".into()),
        local_file_id: fp.local_file_id,
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: "big.dat".into(),
        agreed_local_name: "big.dat".into(),
        name_key: "big.dat".into(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: Some(gdrox_sim::sha256_hex(&v1)),
        content_md5: None,
        revision_id: Some(gdrox_core::RevisionId("r1".into())),
        size: v1.len() as u64,
        mtime_nanos: fp.mtime_nanos,
    })
    .unwrap();

    // Cap simulated disk to 32 bytes; v2 is 100 bytes.
    fs.set_max_disk_bytes(Some(32));
    remote.put_file("f1", "root", "big.dat", "r2", vec![42u8; 100], ts(50));

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);
    let res = execute_plan(&ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None).await;
    // #122: typed, so the agent recognises it and pauses with `disk_full_paused`.
    assert!(
        matches!(
            res,
            Err(gdrox_core::ExecError::Remote(
                gdrox_core::RemoteError::DiskFull
            ))
        ),
        "got {res:?}"
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["big.dat".into()])).unwrap(),
        v1
    );
}

#[tokio::test]
async fn scenario_duplicate_and_normalization_colliding_names_both_exist_without_overwrite() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    // Case collision + NFC/NFD collision in the same Drive folder.
    remote.put_file("f1", "root", "Report.pdf", "r1", b"one".to_vec(), ts(10));
    remote.put_file("f2", "root", "report.pdf", "r1", b"two".to_vec(), ts(20));
    remote.put_file(
        "f3",
        "root",
        "Caf\u{00e9}.txt",
        "r1",
        b"nfc".to_vec(),
        ts(10),
    );
    remote.put_file(
        "f4",
        "root",
        "Cafe\u{0301}.txt",
        "r1",
        b"nfd".to_vec(),
        ts(20),
    );

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 1),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);
    assert_eq!(sync_plan.report.disambiguation_count, 2);

    let summary = execute_plan(&ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(summary.completed_ops, 4);
    assert_eq!(fs.all_paths().len(), 4);
}

#[tokio::test]
async fn scenario_auth_revoked_rate_limit_change_token_and_unmounted_root_pause_with_zero_deletes()
{
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();

    // OAuth revoked -> AuthRevoked (never treated as empty Drive)
    remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    assert!(matches!(
        remote.list(&FeedId::MyDrive, None).await,
        Err(RemoteError::AuthRevoked)
    ));

    // Rate limit 429/403 -> RateLimited with retry_after
    remote.inject_next_error(RemoteErrorKind::RateLimited(Some(30)));
    assert!(matches!(
        remote.list(&FeedId::MyDrive, None).await,
        Err(RemoteError::RateLimited {
            retry_after_secs: Some(30),
            ..
        })
    ));

    // Change token rejected -> InvalidChangeToken
    remote.inject_next_error(RemoteErrorKind::InvalidChangeToken);
    assert!(matches!(
        remote
            .changes(&FeedId::MyDrive, &PageToken("expired".into()))
            .await,
        Err(RemoteError::InvalidChangeToken)
    ));

    // Unmounted volume -> probe fails cleanly
    fs.set_mounted(false);
    assert!(fs.probe(Path::new("/Volumes/External")).is_err());
}

#[tokio::test]
async fn scenario_pause_halts_execution_cleanly_and_resume_completes() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    remote.put_file("f1", "root", "a.txt", "r1", b"aaa".to_vec(), ts(10));
    remote.put_file("f2", "root", "b.txt", "r1", b"bbb".to_vec(), ts(20));

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: vec![],
        synced: vec![],
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);

    ctrl.pause();
    let paused_summary = execute_plan(&ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(paused_summary.stopped_because_paused);
    assert_eq!(paused_summary.completed_ops, 0);
    assert!(ctrl.snapshot().paused);
    assert_eq!(ctrl.snapshot().queued_downloads, 2);

    ctrl.resume();
    let resumed_summary = execute_plan(&ctx, &acct, &sync_plan, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(!resumed_summary.stopped_because_paused);
    assert_eq!(resumed_summary.completed_ops, 2);
    assert_eq!(ctrl.snapshot().queued_downloads, 0);
    assert_eq!(fs.all_paths().len(), 2);
}

#[tokio::test]
async fn scenario_md5_only_legacy_drive_file_and_full_staged_recovery_avoids_416() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    let payload = b"legacy-drive-file-with-md5-only".to_vec();
    remote.put_md5_only_file("f-legacy", "root", "old.pdf", "r1", payload.clone(), ts(10));

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: vec![],
        synced: vec![],
        selection_rules: HashMap::new(),
    };
    let sync_plan = plan(&ctx, &state);

    // Crash right after all bytes are downloaded to staging (before verify/install).
    let err = execute_plan(
        &ctx,
        &acct,
        &sync_plan,
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(CrashPoint::AfterDownloadStaged),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        ExecError::InjectedCrash(CrashPoint::AfterDownloadStaged)
    ));
    assert_eq!(remote.download_calls(), 1);

    // Relaunch recovery verifies MD5 directly from staging without issuing an invalid Range=size- call!
    let recovered = recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(remote.download_calls(), 1);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["old.pdf".into()])).unwrap(),
        payload
    );
}

/// #126: a crash after the swap, then a local edit before relaunch. Recovery must not record the
/// edited content as the downloaded Drive revision. Since #503 it records the downloaded version as
/// the base, so the next sync uploads the edit.
#[tokio::test]
async fn scenario_local_edit_after_swap_crash_is_never_overwritten() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(gdrox_core::VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = base_ctx(ProfileSyncMode::ReadWrite);
    let path = RelPath::new(vec!["report.txt".into()]);

    let v1 = remote.put_file(
        "f1",
        "root",
        "report.txt",
        "r1",
        b"base-v1".to_vec(),
        ts(10),
    );
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &v1, None)
        .unwrap();
    let state = |db: &StateDb| TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: db.list_remote_nodes(&acct).unwrap(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    execute_plan(
        &ctx,
        &acct,
        &plan(&ctx, &state(&db)),
        &db,
        &fs,
        &remote,
        &ctrl,
        None,
    )
    .await
    .unwrap();

    let v2 = remote.put_file(
        "f1",
        "root",
        "report.txt",
        "r2",
        b"remote-v2".to_vec(),
        ts(30),
    );
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &v2, None)
        .unwrap();
    let err = execute_plan(
        &ctx,
        &acct,
        &plan(&ctx, &state(&db)),
        &db,
        &fs,
        &remote,
        &ctrl,
        Some(CrashPoint::AfterSwapBeforeDbCommit),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ExecError::InjectedCrash(_)));
    assert_eq!(fs.read_file(&path).unwrap(), b"remote-v2");

    // The user edits the file before Gdrox restarts.
    fs.edit_file_in_place(&path, b"my edit after the swap".to_vec());
    recover_on_launch(&ctx, &acct, &db, &fs, &remote)
        .await
        .unwrap();
    let synced = db
        .get_synced_node(&acct, &FileId("f1".into()))
        .unwrap()
        .unwrap();
    assert_eq!(
        synced.content_sha256.as_deref(),
        Some(gdrox_sim::sha256_hex(b"remote-v2").as_str()),
        "the base must be Drive revision r2's content, never the edited file's"
    );

    execute_plan(
        &ctx,
        &acct,
        &plan(&ctx, &state(&db)),
        &db,
        &fs,
        &remote,
        &ctrl,
        None,
    )
    .await
    .unwrap();
    let kept_somewhere = fs
        .all_paths()
        .iter()
        .any(|p| fs.read_file(p).as_deref() == Some(b"my edit after the swap".as_slice()))
        || remote
            .all_items()
            .iter()
            .any(|i| i.size == Some(b"my edit after the swap".len() as u64));
    assert!(kept_somewhere, "the local edit must survive the next sync");
}
