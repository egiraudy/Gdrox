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
    AccountId, FeedId, FileId, LocalFs, PlanContext, ProfileId, ProfileSyncMode, RelPath,
    SafetyGate, SelectionMode, SelectiveCrashPoint, SelectiveError, StateDb, SyncController,
    TreeState, UncheckOutcome, VolumeRules, compute_top_level_folder_sizes, detach_folder,
    execute_plan, plan, purge_expired_held_items, recheck_folder_preview, restore_held_item,
    uncheck_folder,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

fn base_ctx(now: Timestamp, mode: ProfileSyncMode) -> PlanContext {
    PlanContext {
        now,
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
async fn scenario_large_remote_deletion_held_by_safety_gate_while_non_destructive_sync_continues() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let now = ts(1_800_000_000);
    let ctx = base_ctx(now, ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    // Sync a folder containing 120 files (>100 rolling 10m threshold).
    remote.put_folder("dir-work", "root", "Work", ts(10));
    for i in 0..120 {
        remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &format!("file-{i:03}.txt"),
            "r1",
            format!("payload-{i}").into_bytes(),
            ts(20 + i),
        );
    }

    let state1 = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 1),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let p1 = plan(&ctx, &state1);
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(fs.all_paths().len(), 121);

    // Remotely trash 110 files AND add 1 brand new file in the same sync cycle!
    for i in 0..110 {
        remote.mark_trashed_remotely(&format!("f-{i}"));
    }
    remote.put_file(
        "f-brand-new",
        "dir-work",
        "new-arrival.txt",
        "r1",
        b"important-new-data".to_vec(),
        ts(500),
    );

    let state2 = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 2),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let p2 = plan(&ctx, &state2);
    let summary = execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Safety Gate MUST hold ALL 110 local removals while still downloading the new file!
    let hold_id = summary.safety_hold_id.expect("safety hold must trigger");
    assert_eq!(summary.safety_held_deletes, 110);
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Work".into(), "new-arrival.txt".into()]))
            .unwrap(),
        b"important-new-data"
    );
    // Every one of the 110 files is STILL intact on disk!
    for i in 0..110 {
        assert!(
            fs.read_file(&RelPath::new(vec![
                "Work".into(),
                format!("file-{i:03}.txt")
            ]))
            .is_some()
        );
    }

    // Explicitly approve this exact hold -> next cycle moves those 110 files to 30-day holding area!
    SafetyGate::approve_hold(&db, &acct, hold_id, now).unwrap();
    let state3 = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: fs.snapshot_local_rows(&acct, 3),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: HashMap::new(),
    };
    let p3 = plan(&ctx, &state3);
    let summary3 = execute_plan(&ctx, &acct, &p3, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(summary3.safety_held_deletes, 0);
    assert_eq!(fs.held_count(), 110);

    // Restoring a held item brings it right back onto disk intact!
    let held_items = db.list_held_items(&acct).unwrap();
    let first = &held_items[0];
    let restored_path = restore_held_item(&acct, first.id, now, 255, &db, &fs).unwrap();
    assert!(fs.read_file(&restored_path).is_some());
}

#[tokio::test]
async fn scenario_folder_uncheck_cleans_os_junk_blocks_dirty_and_survives_midway_crash_with_zero_remote_deletes()
 {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let now = ts(1_800_000_000);
    let ctx = base_ctx(now, ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    remote.put_folder("dir-docs", "root", "Docs", ts(10));
    remote.put_file(
        "f-clean",
        "dir-docs",
        "manual.pdf",
        "r1",
        b"pdf-bytes".to_vec(),
        ts(20),
    );
    for item in remote.all_items() {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: vec![],
        synced: vec![],
        selection_rules: HashMap::new(),
    };
    let p = plan(&ctx, &state);
    execute_plan(&ctx, &acct, &p, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Add Finder `.DS_Store` (disposable OS metadata) AND an unsynced dirty draft!
    fs.seed_file(
        RelPath::new(vec!["Docs".into(), ".DS_Store".into()]),
        b"finder-junk".to_vec(),
    );
    fs.seed_file(
        RelPath::new(vec!["Docs".into(), "unsaved-draft.txt".into()]),
        b"local-only-work".to_vec(),
    );

    // Uncheck MUST refuse while dirty file is present and report its path!
    let blocked = uncheck_folder(
        &acct,
        &FileId("dir-docs".into()),
        &RelPath::new(vec!["Docs".into()]),
        now,
        &db,
        &fs,
        None,
    )
    .unwrap();
    match blocked {
        UncheckOutcome::BlockedDirty { dirty_paths } => {
            assert_eq!(
                dirty_paths,
                vec![RelPath::new(vec![
                    "Docs".into(),
                    "unsaved-draft.txt".into()
                ])]
            );
        }
        other => panic!("expected BlockedDirty, got {other:?}"),
    }
    let blocked_msgs = journal_messages(&db, &acct, "selective_exclude");
    assert_eq!(blocked_msgs.len(), 1);
    assert_eq!(blocked_msgs[0].code, "journal_selective_blocked_dirty");
    assert_eq!(blocked_msgs[0].args["count"], "1");
    assert!(blocked_msgs[0].args["paths"].contains("unsaved-draft.txt"));

    // Remove the dirty draft (leaving `.DS_Store`!), then simulate a crash RIGHT AFTER Exclude commits!
    fs.hold(
        &RelPath::new(vec!["Docs".into(), "unsaved-draft.txt".into()]),
        gdrox_core::OpId(999),
    )
    .unwrap();

    let crash_err = uncheck_folder(
        &acct,
        &FileId("dir-docs".into()),
        &RelPath::new(vec!["Docs".into()]),
        now,
        &db,
        &fs,
        Some(SelectiveCrashPoint::AfterExcludeCommitted),
    )
    .unwrap_err();
    assert!(matches!(
        crash_err,
        SelectiveError::InjectedCrash(SelectiveCrashPoint::AfterExcludeCommitted)
    ));
    // Exclusion is ALREADY persisted in DB so no remote delete can ever be emitted on restart!
    assert_eq!(
        db.list_selection_rules(&acct)
            .unwrap()
            .get(&FileId("dir-docs".into())),
        Some(&SelectionMode::Exclude)
    );

    // Re-running uncheck completes cleanly (ignoring `.DS_Store`), purges held copy via PurgePermit!
    let ok = uncheck_folder(
        &acct,
        &FileId("dir-docs".into()),
        &RelPath::new(vec!["Docs".into()]),
        now,
        &db,
        &fs,
        None,
    )
    .unwrap();
    assert!(matches!(ok, UncheckOutcome::ExcludedAndPurged { .. }));
    let codes: Vec<String> = journal_messages(&db, &acct, "selective_exclude")
        .into_iter()
        .map(|m| m.code)
        .collect();
    assert!(codes.contains(&"journal_selective_removed_clean".to_string()));
    let removed = journal_messages(&db, &acct, "selective_exclude")
        .into_iter()
        .find(|m| m.code == "journal_selective_removed_clean")
        .unwrap();
    assert!(removed.args["count"].parse::<u64>().unwrap() >= 1);
    assert!(
        fs.stat(&RelPath::new(vec!["Docs".into()]))
            .unwrap()
            .is_none()
    );
    // Remote Drive folder and file remain completely untouched!
    assert!(remote.all_items().iter().all(|i| !i.trashed));
}

#[tokio::test]
async fn scenario_detach_tags_folder_keeps_files_and_recheck_produces_union_merge_preview() {
    let profile_id = ProfileId::new("personal").unwrap();
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let now = ts(1_800_000_000);
    let ctx = base_ctx(now, ProfileSyncMode::ReadOnly);
    let ctrl = SyncController::new();

    remote.put_folder("dir-photos", "root", "Photos", ts(10));
    remote.put_file(
        "f-img1",
        "dir-photos",
        "beach.jpg",
        "r1",
        b"jpeg-bytes-1".to_vec(),
        ts(20),
    );
    remote.put_file(
        "f-img2",
        "dir-photos",
        "mountain.jpg",
        "r1",
        b"jpeg-bytes-2".to_vec(),
        ts(30),
    );
    for item in remote.all_items() {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }

    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: vec![],
        synced: vec![],
        selection_rules: HashMap::new(),
    };
    let p = plan(&ctx, &state);
    execute_plan(&ctx, &acct, &p, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Detach folder -> keeps all local files, tags folder with `com.gdrox.detached`, removes synced rows.
    let detached = detach_folder(
        &profile_id,
        &acct,
        &FileId("dir-photos".into()),
        &RelPath::new(vec!["Photos".into()]),
        now,
        &db,
        &fs,
    )
    .unwrap();
    assert!(detached.local_copy_present);
    let kept = journal_messages(&db, &acct, "selective_detach");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].code, "journal_selective_detached_kept_local");
    assert!(
        detached
            .tag_value
            .as_deref()
            .unwrap()
            .starts_with("personal:dir-photos:")
    );

    // Detaching a folder that is NOT present on disk succeeds gracefully (warning, not error).
    let absent_detach = detach_folder(
        &profile_id,
        &acct,
        &FileId("dir-never-downloaded".into()),
        &RelPath::new(vec!["AbsentFolder".into()]),
        now,
        &db,
        &fs,
    )
    .unwrap();
    assert!(!absent_detach.local_copy_present);
    let detached_codes: Vec<String> = journal_messages(&db, &acct, "selective_detach")
        .into_iter()
        .map(|m| m.code)
        .collect();
    assert!(detached_codes.contains(&"journal_selective_detached_no_local".to_string()));
    assert!(absent_detach.tag_value.is_none());
    assert_eq!(
        db.list_selection_rules(&acct)
            .unwrap()
            .get(&FileId("dir-never-downloaded".into())),
        Some(&SelectionMode::Detached)
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Photos".into(), "beach.jpg".into()]))
            .unwrap(),
        b"jpeg-bytes-1"
    );
    let folder_stat = fs
        .stat(&RelPath::new(vec!["Photos".into()]))
        .unwrap()
        .unwrap();
    assert_eq!(
        folder_stat.item_tag.as_ref().map(|t| t.key.as_str()),
        Some("detached")
    );

    // While detached, user adds a new local file inside Photos; Drive adds a new remote file.
    fs.seed_file(
        RelPath::new(vec!["Photos".into(), "local-extra.jpg".into()]),
        b"added-offline".to_vec(),
    );
    let cloud_extra = remote.put_file(
        "f-img3",
        "dir-photos",
        "sunset.jpg",
        "r1",
        b"added-on-web".to_vec(),
        ts(60),
    );
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &cloud_extra, Some(2))
        .unwrap();

    // Re-check preview: union merge adopts identical beach.jpg & mountain.jpg + dir,
    // plans download for sunset.jpg, previews upload for local-extra.jpg, ZERO deletes!
    let preview = recheck_folder_preview(
        &base_ctx(now, ProfileSyncMode::DryRunPendingReview),
        &acct,
        &FileId("dir-photos".into()),
        fs.snapshot_local_rows(&acct, 3),
        &db,
    )
    .unwrap();
    assert_eq!(preview.report.adopt_count, 3); // Photos dir + beach.jpg + mountain.jpg
    assert_eq!(preview.report.download_count, 1); // sunset.jpg
    assert_eq!(preview.report.upload_count, 1); // local-extra.jpg
    assert_eq!(preview.report.conflict_count, 0);

    // Cached folder size helper computes total size from remote_node metadata.
    let sizes = compute_top_level_folder_sizes(
        &db.list_remote_nodes(&acct).unwrap(),
        &FileId("root".into()),
        &db.list_selection_rules(&acct).unwrap(),
    );
    assert_eq!(sizes.len(), 1);
    assert_eq!(sizes[0].name, "Photos");
    assert_eq!(sizes[0].total_files, 3);
    assert_eq!(sizes[0].effective_rule, SelectionMode::Detached);
}

#[tokio::test]
async fn scenario_holding_expiration_purge_is_suspended_while_paused_or_safety_hold_pending() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let now = ts(1_800_000_000);

    fs.seed_file(RelPath::new(vec!["old.txt".into()]), b"hello".to_vec());
    let held = fs
        .hold(&RelPath::new(vec!["old.txt".into()]), gdrox_core::OpId(1))
        .unwrap();
    db.record_held_item(&gdrox_core::HeldItemRow {
        id: 0,
        account_id: acct.clone(),
        file_id: Some(FileId("f1".into())),
        original_rel_path: RelPath::new(vec!["old.txt".into()]),
        held_path: held.path.display().to_string(),
        reason: "remote_deleted".into(),
        reason_message: None,
        size_bytes: 5,
        held_at: now - SignedDuration::from_hours(35 * 24),
        expires_at: now - SignedDuration::from_hours(5 * 24),
        content_stamp: None,
    })
    .unwrap();

    // While paused -> MUST purge 0 items!
    assert_eq!(
        purge_expired_held_items(&acct, true, now, &db, &fs).unwrap(),
        0
    );
    assert_eq!(fs.held_count(), 1);

    // While a pending safety hold exists -> MUST purge 0 items!
    let hold_id = db
        .insert_safety_hold(
            &acct,
            "remote_to_local",
            "mass delete",
            150,
            9999,
            "{}",
            now,
        )
        .unwrap();
    assert_eq!(
        purge_expired_held_items(&acct, false, now, &db, &fs).unwrap(),
        0
    );
    assert_eq!(fs.held_count(), 1);

    // Once unpaused AND no pending safety hold -> expired item purges cleanly via PurgePermit!
    db.update_safety_hold_status(hold_id, "restored").unwrap();
    assert_eq!(
        purge_expired_held_items(&acct, false, now, &db, &fs).unwrap(),
        1
    );
    assert_eq!(fs.held_count(), 0);
}

#[tokio::test]
async fn scenario_apply_folder_selection_batch_preserves_kept_subfolders_and_is_atomic_on_dirty() {
    let acct = AccountId("acct-batch".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let now = ts(1_800_000_000);

    let items = vec![
        remote.put_folder("dir-work", "root", "Work", now),
        remote.put_folder("dir-active", "dir-work", "Active", now),
        remote.put_folder("dir-active-old", "dir-active", "Old", now),
        remote.put_folder("dir-archive", "dir-work", "Archive", now),
        remote.put_file(
            "f-keep",
            "dir-active",
            "keep.bin",
            "r1",
            b"40GB-active-v1".to_vec(),
            now,
        ),
        remote.put_file(
            "f-nested-stale",
            "dir-active-old",
            "stale.txt",
            "r1",
            b"nested-stale".to_vec(),
            now,
        ),
        remote.put_file(
            "f-drop",
            "dir-archive",
            "drop.bin",
            "r1",
            b"old-archive".to_vec(),
            now,
        ),
        remote.put_file(
            "f-loose",
            "dir-work",
            "loose.txt",
            "r1",
            b"loose-work".to_vec(),
            now,
        ),
        remote.put_folder("dir-clean", "root", "CleanTop", now),
        remote.put_file(
            "f-clean",
            "dir-clean",
            "clean.txt",
            "r1",
            b"clean-bytes".to_vec(),
            now,
        ),
        remote.put_folder("dir-dirty", "root", "DirtyTop", now),
        remote.put_file(
            "f-dirty",
            "dir-dirty",
            "dirty.txt",
            "r1",
            b"dirty-v1".to_vec(),
            now,
        ),
    ];
    for item in items {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }

    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    let p0 = plan(
        &ctx,
        &TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: db.list_remote_nodes(&acct).unwrap(),
            local: fs.snapshot_local_rows(&acct, 1),
            synced: db.list_synced_nodes(&acct).unwrap(),
            selection_rules: db.list_selection_rules(&acct).unwrap(),
        },
    );
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Introduce local unsynced edits in Work/Active/keep.bin AND DirtyTop/dirty.txt.
    let keep_rel = RelPath::new(vec!["Work".into(), "Active".into(), "keep.bin".into()]);
    let drop_rel = RelPath::new(vec!["Work".into(), "Archive".into(), "drop.bin".into()]);
    let loose_rel = RelPath::new(vec!["Work".into(), "loose.txt".into()]);
    let clean_rel = RelPath::new(vec!["CleanTop".into(), "clean.txt".into()]);
    let dirty_rel = RelPath::new(vec!["DirtyTop".into(), "dirty.txt".into()]);
    fs.edit_file_in_place(&keep_rel, b"40GB-active-LOCAL-EDIT".to_vec());
    fs.edit_file_in_place(&dirty_rel, b"dirty-LOCAL-EDIT".to_vec());

    // 1. Atomic pre-check: excluding CleanTop + DirtyTop in one batch MUST abort before
    //    purging CleanTop or mutating any DB selection rule!
    let blocked = gdrox_core::apply_folder_selection_batch(
        &acct,
        &FileId("root".into()),
        &[
            gdrox_core::FolderSelectionChange {
                folder_id: FileId("dir-clean".into()),
                mode: gdrox_core::FolderSelectionChangeMode::Exclude,
            },
            gdrox_core::FolderSelectionChange {
                folder_id: FileId("dir-dirty".into()),
                mode: gdrox_core::FolderSelectionChangeMode::Exclude,
            },
        ],
        now,
        &db,
        &fs,
    )
    .unwrap();
    assert!(
        matches!(
            blocked,
            gdrox_core::ApplySelectionBatchOutcome::BlockedDirty { ref blocked }
                if blocked.len() == 1 && blocked[0].folder_name == "DirtyTop"
        ),
        "expected BlockedDirty on DirtyTop, got {blocked:?}"
    );
    assert_eq!(
        fs.read_file(&clean_rel),
        Some(b"clean-bytes".to_vec()),
        "CleanTop must NOT be purged when another folder in the same batch is dirty"
    );
    assert!(
        db.list_selection_rules(&acct).unwrap().is_empty(),
        "No selection rules may be mutated when a batch is blocked by dirty files"
    );

    // 2. Excluding Work while keeping Work/Active and excluding Work/Active/Old in one Save MUST
    //    succeed even though Work/Active/keep.bin has unsynced local edits, preserving Work/Active
    //    untouched while purging Work/Archive, Work/loose.txt, AND Work/Active/Old cleanly!
    let nested_stale_rel = RelPath::new(vec![
        "Work".into(),
        "Active".into(),
        "Old".into(),
        "stale.txt".into(),
    ]);
    let applied = gdrox_core::apply_folder_selection_batch(
        &acct,
        &FileId("root".into()),
        &[
            gdrox_core::FolderSelectionChange {
                folder_id: FileId("dir-work".into()),
                mode: gdrox_core::FolderSelectionChangeMode::Exclude,
            },
            gdrox_core::FolderSelectionChange {
                folder_id: FileId("dir-active".into()),
                mode: gdrox_core::FolderSelectionChangeMode::Include,
            },
            gdrox_core::FolderSelectionChange {
                folder_id: FileId("dir-active-old".into()),
                mode: gdrox_core::FolderSelectionChangeMode::Exclude,
            },
        ],
        now,
        &db,
        &fs,
    )
    .unwrap();
    assert!(
        matches!(
            applied,
            gdrox_core::ApplySelectionBatchOutcome::Applied {
                changes_applied: 3,
                purged_items,
                held_items: 0,
            } if purged_items >= 3
        ),
        "expected Applied with purged Work/Archive, Work/loose.txt & Work/Active/Old, got {applied:?}"
    );
    let saved = journal_messages(&db, &acct, "selective_include");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].code, "journal_selective_saved");

    assert_eq!(
        fs.read_file(&keep_rel),
        Some(b"40GB-active-LOCAL-EDIT".to_vec()),
        "Work/Active/keep.bin must remain untouched on disk with its local edits"
    );
    assert_eq!(
        fs.read_file(&nested_stale_rel),
        None,
        "Work/Active/Old/stale.txt must be purged even under a kept parent"
    );
    assert_eq!(
        fs.read_file(&drop_rel),
        None,
        "Work/Archive/drop.bin must be purged"
    );
    assert_eq!(
        fs.read_file(&loose_rel),
        None,
        "Work/loose.txt must be purged"
    );

    let rules = db.list_selection_rules(&acct).unwrap();
    assert_eq!(
        rules.get(&FileId("dir-work".into())),
        Some(&SelectionMode::Exclude)
    );
    assert_eq!(
        rules.get(&FileId("dir-active".into())),
        Some(&SelectionMode::Include)
    );
    assert_eq!(
        rules.get(&FileId("dir-active-old".into())),
        Some(&SelectionMode::Exclude)
    );
    assert_eq!(
        remote.write_calls(),
        0,
        "selective sync must never touch Google Drive"
    );

    // #236: what left the selection is no longer synced, so the next plan can't read its
    // absence from disk as a local delete; the kept folder and its parent stay synced.
    let summary = applied.summary();
    assert!(
        summary.starts_with("Saved 3 folder selection change(s)."),
        "{summary}"
    );
    assert!(summary.contains("clean local item(s)"), "{summary}");
    assert!(!summary.contains("Holding"), "{summary}");
    let synced: std::collections::HashSet<String> = db
        .list_synced_nodes(&acct)
        .unwrap()
        .into_iter()
        .map(|s| s.file_id.0)
        .collect();
    for gone in [
        "f-drop",
        "f-loose",
        "f-nested-stale",
        "dir-archive",
        "dir-active-old",
    ] {
        assert!(!synced.contains(gone), "{gone} still synced: {synced:?}");
    }
    for kept in ["f-keep", "dir-active", "dir-work", "f-clean", "f-dirty"] {
        assert!(synced.contains(kept), "{kept} dropped: {synced:?}");
    }
    let next = plan(
        &ctx,
        &TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: db.list_remote_nodes(&acct).unwrap(),
            local: fs.snapshot_local_rows(&acct, 2),
            synced: db.list_synced_nodes(&acct).unwrap(),
            selection_rules: db.list_selection_rules(&acct).unwrap(),
        },
    );
    assert!(
        !next
            .ops
            .iter()
            .any(|op| matches!(op, gdrox_core::PlannedOp::TrashRemote { .. })),
        "{:#?}",
        next.ops
    );
}

#[tokio::test]
async fn scenario_apply_folder_selection_batch_holds_temp_files_and_reports_every_blocked_folder() {
    let acct = AccountId("acct-temp".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let now = ts(1_800_000_000);

    let items = vec![
        remote.put_folder("dir-dev", "root", "Dev", now),
        remote.put_file(
            "f-build",
            "dir-dev",
            "build.xml",
            "r1",
            b"xml".to_vec(),
            now,
        ),
        remote.put_folder("dir-a", "root", "A", now),
        remote.put_file("f-a", "dir-a", "a.txt", "r1", b"a-v1".to_vec(), now),
        remote.put_folder("dir-b", "root", "B", now),
        remote.put_file("f-b", "dir-b", "b.txt", "r1", b"b-v1".to_vec(), now),
    ];
    for item in items {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    let p0 = plan(
        &ctx,
        &TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: db.list_remote_nodes(&acct).unwrap(),
            local: fs.snapshot_local_rows(&acct, 1),
            synced: db.list_synced_nodes(&acct).unwrap(),
            selection_rules: db.list_selection_rules(&acct).unwrap(),
        },
    );
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let rel = |segs: &[&str]| RelPath::new(segs.iter().map(|s| s.to_string()).collect());
    let backup = rel(&["Dev", "build.xml~"]);
    fs.seed_file(backup.clone(), b"editor-backup".to_vec());
    fs.edit_file_in_place(&rel(&["A", "a.txt"]), b"a-LOCAL-EDIT".to_vec());
    fs.seed_file(rel(&["B", "~$report.docx"]), b"lock".to_vec());
    let exclude = |id: &str| gdrox_core::FolderSelectionChange {
        folder_id: FileId(id.into()),
        mode: gdrox_core::FolderSelectionChangeMode::Exclude,
    };

    // 1. A and B block (unsynced edit, open-document lock); both are reported, nothing changes.
    let blocked = gdrox_core::apply_folder_selection_batch(
        &acct,
        &FileId("root".into()),
        &[exclude("dir-dev"), exclude("dir-a"), exclude("dir-b")],
        now,
        &db,
        &fs,
    )
    .unwrap();
    let gdrox_core::ApplySelectionBatchOutcome::BlockedDirty { blocked } = blocked else {
        panic!("expected BlockedDirty, got {blocked:?}");
    };
    let mut names: Vec<_> = blocked.iter().map(|b| b.folder_name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["A", "B"]);
    assert!(db.list_selection_rules(&acct).unwrap().is_empty());
    assert_eq!(fs.read_file(&backup), Some(b"editor-backup".to_vec()));
    let blocked_msgs = journal_messages(&db, &acct, "selective_exclude");
    assert_eq!(blocked_msgs.len(), 2);
    assert!(
        blocked_msgs
            .iter()
            .all(|m| m.code == "journal_selective_blocked_dirty" && m.args["count"] == "1")
    );

    // 2. Dev alone: the never-uploaded backup goes to Holding, the synced file is purged.
    let applied = gdrox_core::apply_folder_selection_batch(
        &acct,
        &FileId("root".into()),
        &[exclude("dir-dev")],
        now,
        &db,
        &fs,
    )
    .unwrap();
    assert!(
        matches!(
            applied,
            gdrox_core::ApplySelectionBatchOutcome::Applied {
                changes_applied: 1,
                held_items: 1,
                purged_items,
            } if purged_items >= 1
        ),
        "got {applied:?}"
    );
    assert_eq!(fs.read_file(&backup), None);
    assert_eq!(fs.read_file(&rel(&["Dev", "build.xml"])), None);
    let held = db.list_held_items(&acct).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].original_rel_path, backup);
    let reason_msg = held[0]
        .reason_message
        .clone()
        .expect("hold reason has a code");
    assert_eq!(reason_msg.code, "journal_held_unchecked_temp");
    assert_eq!(reason_msg.args["folder"], "Dev");
    let hold_entries = db
        .query_activity(&acct, None, Some("selective_exclude_hold"), None, 10)
        .unwrap();
    assert_eq!(hold_entries.len(), 1);
    assert_eq!(
        hold_entries[0].detail.as_deref(),
        Some(held[0].reason.as_str())
    );
    assert_eq!(hold_entries[0].detail_message.as_ref(), Some(&reason_msg));

    // 3. Restoring from Holding brings the backup's bytes back.
    let restored = restore_held_item(&acct, held[0].id, now, 255, &db, &fs).unwrap();
    assert_eq!(fs.read_file(&restored), Some(b"editor-backup".to_vec()));
}

async fn sync_once(
    ctx: &PlanContext,
    acct: &AccountId,
    db: &StateDb,
    fs: &SimFs,
    remote: &SimRemote,
    ctrl: &SyncController,
) {
    let p = plan(
        ctx,
        &TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: db.list_remote_nodes(acct).unwrap(),
            local: fs.snapshot_local_rows(acct, 1),
            synced: db.list_synced_nodes(acct).unwrap(),
            selection_rules: db.list_selection_rules(acct).unwrap(),
        },
    );
    execute_plan(ctx, acct, &p, db, fs, remote, ctrl, None)
        .await
        .unwrap();
}

/// #112: the files directly in My Drive can be unchecked alone. Folders keep syncing, Drive is
/// never touched, a dirty file blocks, and a file created locally at the top still uploads.
#[tokio::test]
async fn scenario_root_files_can_be_excluded_without_touching_folders() {
    let acct = AccountId("acct-root-files".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let now = ts(1_800_000_000);
    let root = FileId("root".into());
    let root_files = FileId(gdrox_core::ROOT_FILES_RULE_ID.into());

    let items = vec![
        remote.put_folder("dir-work", "root", "Work", now),
        remote.put_file("f-a", "dir-work", "a.txt", "r1", b"a".to_vec(), now),
        remote.put_file("f-notes", "root", "notes.txt", "r1", b"notes".to_vec(), now),
        remote.put_file("f-draft", "root", "draft.txt", "r1", b"draft".to_vec(), now),
    ];
    for item in items {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;

    let rel = |segs: &[&str]| RelPath::new(segs.iter().map(|s| s.to_string()).collect());
    let change = |mode| gdrox_core::FolderSelectionChange {
        folder_id: root_files.clone(),
        mode,
    };
    let tree = gdrox_core::build_folder_tree(
        &db.list_remote_nodes(&acct).unwrap(),
        &root,
        &db.list_selection_rules(&acct).unwrap(),
    );
    assert_eq!(tree[0].folder_id, root_files);
    assert_eq!((tree[0].total_files, tree[0].total_bytes), (2, 10));
    assert_eq!(tree[0].effective_rule, SelectionMode::Include);

    // 1. An unsynced local edit blocks the uncheck; nothing changes.
    fs.edit_file_in_place(&rel(&["draft.txt"]), b"draft-LOCAL".to_vec());
    let blocked = gdrox_core::apply_folder_selection_batch(
        &acct,
        &root,
        &[change(gdrox_core::FolderSelectionChangeMode::Exclude)],
        now,
        &db,
        &fs,
    )
    .unwrap();
    let gdrox_core::ApplySelectionBatchOutcome::BlockedDirty { blocked } = blocked else {
        panic!("expected BlockedDirty, got {blocked:?}");
    };
    assert_eq!(blocked[0].folder_name, gdrox_core::ROOT_FILES_ROW_NAME);
    assert_eq!(blocked[0].dirty_paths, vec![rel(&["draft.txt"])]);
    assert!(db.list_selection_rules(&acct).unwrap().is_empty());
    assert_eq!(fs.read_file(&rel(&["notes.txt"])), Some(b"notes".to_vec()));

    // 2. Once the edit is uploaded, the uncheck purges both local copies and keeps Work.
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;
    let applied = gdrox_core::apply_folder_selection_batch(
        &acct,
        &root,
        &[change(gdrox_core::FolderSelectionChangeMode::Exclude)],
        now,
        &db,
        &fs,
    )
    .unwrap();
    assert!(
        matches!(
            applied,
            gdrox_core::ApplySelectionBatchOutcome::Applied {
                purged_items: 2,
                ..
            }
        ),
        "got {applied:?}"
    );
    let writes = remote.write_calls();
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;
    assert_eq!(fs.read_file(&rel(&["notes.txt"])), None);
    assert_eq!(fs.read_file(&rel(&["draft.txt"])), None);
    assert_eq!(fs.read_file(&rel(&["Work", "a.txt"])), Some(b"a".to_vec()));
    assert_eq!(remote.write_calls(), writes, "Drive must not be touched");
    assert!(remote.all_items().iter().all(|i| !i.trashed));

    // 3. A file created locally at the top uploads and stays synced.
    fs.seed_file(rel(&["new.txt"]), b"new".to_vec());
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;
    let uploaded = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "new.txt")
        .expect("new.txt uploaded");
    assert_eq!(
        db.list_selection_rules(&acct).unwrap().get(&uploaded.id),
        Some(&SelectionMode::Include)
    );
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;
    assert_eq!(fs.read_file(&rel(&["new.txt"])), Some(b"new".to_vec()));
    assert!(db.list_held_items(&acct).unwrap().is_empty());

    // 4. Checking the row again counts the root files in the free-space check, then downloads them.
    let needed = gdrox_core::selection_download_bytes(
        &acct,
        &root,
        &[change(gdrox_core::FolderSelectionChangeMode::Include)],
        &db,
        &fs,
    )
    .unwrap();
    assert_eq!(needed, ("notes".len() + "draft-LOCAL".len()) as u64);
    gdrox_core::apply_folder_selection_batch(
        &acct,
        &root,
        &[change(gdrox_core::FolderSelectionChangeMode::Include)],
        now,
        &db,
        &fs,
    )
    .unwrap();
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;
    assert_eq!(fs.read_file(&rel(&["notes.txt"])), Some(b"notes".to_vec()));
}

/// #32: checking a folder verifies free space first. Files already on disk (union merge) don't
/// count, and a selection that doesn't fit changes nothing.
#[test]
fn scenario_folder_selection_refuses_downloads_that_do_not_fit() {
    let acct = AccountId("acct-space".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let now = ts(1_800_000_000);
    let gib = 1u64 << 30;

    let items = vec![
        remote.put_folder("dir-big", "root", "Big", now),
        remote.put_file("f-1", "dir-big", "one.bin", "r1", vec![0; 4000], now),
        remote.put_file("f-2", "dir-big", "two.bin", "r1", vec![0; 6000], now),
    ];
    for item in items {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    db.set_selection_rule(
        &acct,
        &FileId("dir-big".into()),
        SelectionMode::Exclude,
        None,
    )
    .unwrap();
    let include = [gdrox_core::FolderSelectionChange {
        folder_id: FileId("dir-big".into()),
        mode: gdrox_core::FolderSelectionChangeMode::Include,
    }];
    let save = || {
        gdrox_core::apply_folder_selection_batch(
            &acct,
            &FileId("root".into()),
            &include,
            now,
            &db,
            &fs,
        )
    };

    // 10,000 bytes to download but only the 1 GiB margin + 5,000 bytes free: refused, nothing saved.
    fs.set_max_disk_bytes(Some(gib + 5000));
    let err = save().unwrap_err();
    assert!(
        matches!(
            err,
            gdrox_core::SelectiveError::InsufficientSpace { needed: 10_000, .. }
        ),
        "{err:?}"
    );
    assert_eq!(
        db.list_selection_rules(&acct).unwrap()[&FileId("dir-big".into())],
        SelectionMode::Exclude
    );

    // `two.bin` is already on disk at the same path and size, so only 4,000 bytes are needed.
    let rel = |s: &[&str]| RelPath::new(s.iter().map(|x| x.to_string()).collect());
    fs.seed_dir(rel(&["Big"]));
    fs.seed_file(rel(&["Big", "two.bin"]), vec![0; 6000]);
    fs.set_max_disk_bytes(Some(gib + 6000 + 4000));
    assert!(matches!(
        save().unwrap(),
        gdrox_core::ApplySelectionBatchOutcome::Applied { .. }
    ));
    assert_eq!(
        db.list_selection_rules(&acct).unwrap()[&FileId("dir-big".into())],
        SelectionMode::Include
    );
}

/// Downloads `Docs/manual.pdf` so the folder is clean and synced, ready to be unchecked.
async fn synced_docs_folder() -> (AccountId, StateDb, SimFs, RelPath) {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctx = base_ctx(ts(1_800_000_000), ProfileSyncMode::ReadOnly);
    remote.put_folder("dir-docs", "root", "Docs", ts(10));
    remote.put_file(
        "f-clean",
        "dir-docs",
        "manual.pdf",
        "r1",
        b"pdf".to_vec(),
        ts(20),
    );
    for item in remote.all_items() {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: remote.all_items(),
        local: vec![],
        synced: vec![],
        selection_rules: HashMap::new(),
    };
    execute_plan(
        &ctx,
        &acct,
        &plan(&ctx, &state),
        &db,
        &fs,
        &remote,
        &SyncController::new(),
        None,
    )
    .await
    .unwrap();
    let file = RelPath::new(vec!["Docs".into(), "manual.pdf".into()]);
    assert!(fs.read_file(&file).is_some());
    (acct, db, fs, file)
}

/// #120: a file saved after the safety check but before the move to Holding is never purged.
#[tokio::test]
async fn scenario_uncheck_keeps_folder_in_holding_when_a_file_changes_before_the_hold() {
    let (acct, db, fs, file) = synced_docs_folder().await;
    fs.inject_edit_before_next_hold(file.clone(), b"unsaved new work".to_vec());

    let out = uncheck_folder(
        &acct,
        &FileId("dir-docs".into()),
        &RelPath::new(vec!["Docs".into()]),
        ts(1_800_000_000),
        &db,
        &fs,
        None,
    )
    .unwrap();

    assert_eq!(
        out,
        UncheckOutcome::ExcludedAndKeptInHolding {
            changed_paths: vec![file]
        }
    );
    assert_eq!(fs.held_count(), 1, "held folder must not be purged");
    let held = db.list_held_items(&acct).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].original_rel_path, RelPath::new(vec!["Docs".into()]));
    assert_eq!(held[0].size_bytes, b"unsaved new work".len() as u64);
    let reason_msg = held[0]
        .reason_message
        .clone()
        .expect("hold reason has a code");
    assert_eq!(reason_msg.code, "journal_held_unchecked_changed");
    assert!(reason_msg.args["paths"].contains("manual.pdf"));
    let hold_entries = db
        .query_activity(&acct, None, Some("selective_exclude_hold"), None, 10)
        .unwrap();
    assert_eq!(hold_entries.len(), 1);
    assert_eq!(
        hold_entries[0].detail.as_deref(),
        Some(held[0].reason.as_str())
    );
    assert_eq!(hold_entries[0].detail_message.as_ref(), Some(&reason_msg));
}

/// #120: the same protection in the batch Save used by the app.
#[tokio::test]
async fn scenario_batch_uncheck_keeps_folder_in_holding_when_a_file_changes_before_the_hold() {
    let (acct, db, fs, file) = synced_docs_folder().await;
    fs.inject_edit_before_next_hold(file, b"unsaved new work".to_vec());

    let out = gdrox_core::apply_folder_selection_batch(
        &acct,
        &FileId("root".into()),
        &[gdrox_core::FolderSelectionChange {
            folder_id: FileId("dir-docs".into()),
            mode: gdrox_core::FolderSelectionChangeMode::Exclude,
        }],
        ts(1_800_000_000),
        &db,
        &fs,
    )
    .unwrap();

    assert!(
        matches!(
            out,
            gdrox_core::ApplySelectionBatchOutcome::Applied {
                purged_items: 0,
                held_items: 1,
                ..
            }
        ),
        "got {out:?}"
    );
    assert_eq!(fs.held_count(), 1, "held folder must not be purged");
    assert_eq!(db.list_held_items(&acct).unwrap().len(), 1);
}

/// #123: the root-files row going from its own Include to inheriting an excluded root is
/// purged cleanly through the Safety Gate (it used to panic after holding the files and
/// deleting their rows). A Save naming the root itself is refused before anything moves.
#[tokio::test]
async fn scenario_root_files_inheriting_an_excluded_root_purge_without_panic() {
    let acct = AccountId("acct-root-rule".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let now = ts(1_800_000_000);
    let root = FileId("root".into());
    let root_files = FileId(gdrox_core::ROOT_FILES_RULE_ID.into());
    for item in [
        remote.put_folder("dir-work", "root", "Work", now),
        remote.put_file("f-notes", "root", "notes.txt", "r1", b"notes".to_vec(), now),
    ] {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    db.set_selection_rule(&acct, &root_files, SelectionMode::Include, None)
        .unwrap();
    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    sync_once(&ctx, &acct, &db, &fs, &remote, &SyncController::new()).await;
    let notes = RelPath::new(vec!["notes.txt".into()]);
    assert!(fs.read_file(&notes).is_some());
    let batch = |folder_id: &FileId, mode| {
        gdrox_core::apply_folder_selection_batch(
            &acct,
            &root,
            &[gdrox_core::FolderSelectionChange {
                folder_id: folder_id.clone(),
                mode,
            }],
            now,
            &db,
            &fs,
        )
    };

    // The root itself can't be changed through a Save.
    let res = batch(&root, gdrox_core::FolderSelectionChangeMode::Exclude);
    assert!(
        matches!(res, Err(gdrox_core::SelectiveError::FolderNotFound(_))),
        "{res:?}"
    );
    assert!(fs.read_file(&notes).is_some());

    // The root is excluded some other way; the row then drops its own Include.
    db.set_selection_rule(&acct, &root, SelectionMode::Exclude, None)
        .unwrap();
    let res = batch(&root_files, gdrox_core::FolderSelectionChangeMode::Inherit);
    assert!(res.is_ok(), "{res:?}");
    assert!(
        fs.read_file(&notes).is_none(),
        "inherited Exclude removes the local copy"
    );
}

/// #124: uploading a local edit sends the file's Drive MIME type, so a PDF stays a PDF.
#[tokio::test]
async fn scenario_edit_upload_keeps_the_drive_mime_type() {
    let acct = AccountId("acct-mime".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let now = ts(1_800_000_000);
    let mut pdf = remote.put_file("f-pdf", "root", "report.pdf", "r1", b"%PDF-1".to_vec(), now);
    pdf.mime_type = "application/pdf".into();
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &pdf, Some(1))
        .unwrap();
    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;

    fs.edit_file_in_place(
        &RelPath::new(vec!["report.pdf".into()]),
        b"%PDF-2 edited".to_vec(),
    );
    sync_once(&ctx, &acct, &db, &fs, &remote, &ctrl).await;

    assert_eq!(
        remote.last_update_mime_type(),
        Some(Some("application/pdf".to_string()))
    );
}

/// #127 setup: `Archive` folder plus files at the top of My Drive, all downloaded, Write Mode.
async fn synced_with_archive(
    files: &[(&str, &str, &[u8])],
) -> (AccountId, StateDb, SimFs, SimRemote, PlanContext) {
    let acct = AccountId("acct-move".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let now = ts(1_800_000_000);
    let mut items = vec![remote.put_folder("dir-archive", "root", "Archive", now)];
    for (id, name, bytes) in files {
        items.push(remote.put_file(id, "root", name, "r1", bytes.to_vec(), now));
    }
    for item in items {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    sync_once(&ctx, &acct, &db, &fs, &remote, &SyncController::new()).await;
    (acct, db, fs, remote, ctx)
}

fn remote_item(remote: &SimRemote, id: &str) -> gdrox_core::RemoteItem {
    remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == id)
        .unwrap()
}

/// #127: moving a file shown locally with a disambiguation suffix doesn't rename it on Drive.
#[tokio::test]
async fn scenario_moving_a_disambiguated_file_keeps_its_drive_name() {
    let (acct, db, fs, remote, ctx) =
        synced_with_archive(&[("f-1", "Budget.pdf", b"one"), ("f-2", "Budget.pdf", b"two")]).await;
    let synced = db.list_synced_nodes(&acct).unwrap();
    let dis = synced
        .iter()
        .find(|s| s.was_disambiguated)
        .expect("one is disambiguated");
    assert_ne!(dis.agreed_local_name, "Budget.pdf");
    let from = RelPath::new(vec![dis.agreed_local_name.clone()]);
    let to = RelPath::new(vec!["Archive".into(), dis.agreed_local_name.clone()]);
    fs.user_rename(&from, &to);

    sync_once(&ctx, &acct, &db, &fs, &remote, &SyncController::new()).await;

    let moved = remote_item(&remote, &dis.file_id.0);
    assert_eq!(moved.parent_id, Some(FileId("dir-archive".into())));
    assert_eq!(
        moved.name, "Budget.pdf",
        "Drive name must not take the local suffix"
    );
}

/// #127: moved on this Mac while edited on Drive: the downloaded revision is recorded at the
/// new location, so nothing moves back or re-syncs.
#[tokio::test]
async fn scenario_local_move_with_drive_edit_records_the_new_location() {
    let (acct, db, fs, remote, ctx) = synced_with_archive(&[("f-n", "notes.txt", b"v1")]).await;
    fs.user_rename(
        &RelPath::new(vec!["notes.txt".into()]),
        &RelPath::new(vec!["Archive".into(), "notes.txt".into()]),
    );
    let edited = remote.put_file(
        "f-n",
        "root",
        "notes.txt",
        "r2",
        b"v2 from drive".to_vec(),
        ts(1_800_000_100),
    );
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &edited, Some(2))
        .unwrap();

    for _ in 0..2 {
        sync_once(&ctx, &acct, &db, &fs, &remote, &SyncController::new()).await;
    }

    let s = db
        .get_synced_node(&acct, &FileId("f-n".into()))
        .unwrap()
        .unwrap();
    assert_eq!(s.agreed_parent_file_id, Some(FileId("dir-archive".into())));
    assert_eq!(s.revision_id.as_ref().map(|r| r.0.as_str()), Some("r2"));
    assert_eq!(
        remote_item(&remote, "f-n").parent_id,
        Some(FileId("dir-archive".into()))
    );
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Archive".into(), "notes.txt".into()]))
            .unwrap(),
        b"v2 from drive"
    );
}

/// #127: moved on Drive while edited on this Mac: the upload is recorded at the new location.
#[tokio::test]
async fn scenario_drive_move_with_local_edit_records_the_new_location() {
    let (acct, db, fs, remote, ctx) = synced_with_archive(&[("f-n", "notes.txt", b"v1")]).await;
    let moved = gdrox_core::RemoteProvider::update_metadata(
        &remote,
        &FileId("f-n".into()),
        &gdrox_core::MetadataChange {
            name: None,
            add_parent: Some(FileId("dir-archive".into())),
            remove_parent: Some(FileId("root".into())),
        },
    )
    .await
    .unwrap();
    db.upsert_remote_node(&acct, &FeedId::MyDrive, &moved, Some(2))
        .unwrap();
    fs.edit_file_in_place(
        &RelPath::new(vec!["notes.txt".into()]),
        b"v2 from mac".to_vec(),
    );

    for _ in 0..2 {
        sync_once(&ctx, &acct, &db, &fs, &remote, &SyncController::new()).await;
    }

    let s = db
        .get_synced_node(&acct, &FileId("f-n".into()))
        .unwrap()
        .unwrap();
    assert_eq!(s.agreed_parent_file_id, Some(FileId("dir-archive".into())));
    assert_eq!(
        fs.read_file(&RelPath::new(vec!["Archive".into(), "notes.txt".into()]))
            .unwrap(),
        b"v2 from mac"
    );
    assert_eq!(
        remote_item(&remote, "f-n").size,
        Some(b"v2 from mac".len() as u64)
    );
}

/// #147: `gdrox select` and the `SelectFolder` request resolve their target with
/// `find_selectable_folder` and apply it with `apply_folder_selection_batch`, like the app's Save.
#[tokio::test]
async fn scenario_one_folder_select_uses_the_checked_batch_path() {
    use gdrox_core::{
        FolderSelectionChange, FolderSelectionChangeMode as Mode, ROOT_FILES_ROW_NAME,
        ROOT_FILES_RULE_ID, apply_folder_selection_batch, find_selectable_folder,
    };
    let acct = AccountId("acct-select".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let now = ts(1_800_000_000);
    let root = FileId("root".into());
    for item in [
        remote.put_folder("dir-work", "root", "Work", now),
        remote.put_folder("dir-active", "dir-work", "Active", now),
        remote.put_file("f-a", "dir-active", "a.txt", "r1", b"active".to_vec(), now),
        remote.put_file("f-old", "dir-work", "old.txt", "r1", b"old".to_vec(), now),
        // A file with a folder's name, and a second folder named "Notes".
        remote.put_file("f-work", "root", "Work", "r1", b"file".to_vec(), now),
        remote.put_folder("dir-notes-1", "root", "Notes", now),
        remote.put_folder("dir-notes-2", "dir-work", "Notes", now),
        gdrox_core::RemoteItem {
            trashed: true,
            ..remote.put_folder("dir-work-trashed", "dir-notes-1", "Work", now)
        },
    ] {
        db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, Some(1))
            .unwrap();
    }
    let ctx = base_ctx(now, ProfileSyncMode::ReadWrite);
    let state = |db: &StateDb| TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: db.list_remote_nodes(&acct).unwrap(),
        local: fs.snapshot_local_rows(&acct, 1),
        synced: db.list_synced_nodes(&acct).unwrap(),
        selection_rules: db.list_selection_rules(&acct).unwrap(),
    };
    let p0 = plan(&ctx, &state(&db));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let nodes = db.list_remote_nodes(&acct).unwrap();
    let one = |id: &FileId, mode| {
        apply_folder_selection_batch(
            &acct,
            &root,
            &[FolderSelectionChange {
                folder_id: id.clone(),
                mode,
            }],
            now,
            &db,
            &fs,
        )
        .unwrap()
    };

    // Name lookup: the folder wins over a file of the same name; shared names are refused.
    let (work, _) = find_selectable_folder(&nodes, "Work").unwrap();
    assert_eq!(work, FileId("dir-work".into()));
    assert!(matches!(
        find_selectable_folder(&nodes, "Notes"),
        Err(SelectiveError::AmbiguousFolderName(_, 2))
    ));
    assert!(matches!(
        find_selectable_folder(&nodes, "f-work"),
        Err(SelectiveError::FolderNotFound(_))
    ));

    // Excluding Work keeps the explicitly included Work/Active subfolder.
    db.set_selection_rule(
        &acct,
        &FileId("dir-active".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    one(&work, Mode::Exclude);
    let a_rel = RelPath::new(vec!["Work".into(), "Active".into(), "a.txt".into()]);
    let old_rel = RelPath::new(vec!["Work".into(), "old.txt".into()]);
    assert_eq!(fs.read_file(&a_rel), Some(b"active".to_vec()));
    assert_eq!(fs.read_file(&old_rel), None);

    // Root files resolve by ID or row name and can be excluded.
    let (rf, _) = find_selectable_folder(&nodes, ROOT_FILES_ROW_NAME).unwrap();
    assert_eq!(rf.0, ROOT_FILES_RULE_ID);
    assert_eq!(
        find_selectable_folder(&nodes, ROOT_FILES_RULE_ID)
            .unwrap()
            .0,
        rf
    );
    one(&rf, Mode::Exclude);
    assert!(
        db.get_synced_node(&acct, &FileId("f-work".into()))
            .unwrap()
            .is_none(),
        "the top-level file is no longer synced"
    );

    // Inherit runs the free-space check: Work would download again but the disk is full.
    fs.set_max_disk_bytes(Some(0));
    let err = apply_folder_selection_batch(
        &acct,
        &root,
        &[FolderSelectionChange {
            folder_id: work.clone(),
            mode: Mode::Inherit,
        }],
        now,
        &db,
        &fs,
    )
    .unwrap_err();
    assert!(
        matches!(err, SelectiveError::InsufficientSpace { .. }),
        "{err:?}"
    );
    assert!(
        db.list_selection_rules(&acct).unwrap().contains_key(&work),
        "a refused inherit keeps the exclude rule"
    );
}

/// #169: one expired Holding item that can't be removed doesn't stop the others; it stays
/// listed for the next pass, and the error is still reported.
#[tokio::test]
async fn holding_expiry_purge_goes_past_a_stuck_item() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let now = ts(1_800_000_000);

    let mut held_paths = Vec::new();
    for (i, name) in ["a.txt", "b.txt", "c.txt"].iter().enumerate() {
        let path = RelPath::new(vec![name.to_string()]);
        fs.seed_file(path.clone(), b"x".to_vec());
        let held = fs.hold(&path, gdrox_core::OpId(i as u64 + 1)).unwrap();
        db.record_held_item(&gdrox_core::HeldItemRow {
            id: 0,
            account_id: acct.clone(),
            file_id: Some(FileId(format!("f{i}"))),
            original_rel_path: path,
            held_path: held.path.display().to_string(),
            reason: "remote_deleted".into(),
            reason_message: None,
            size_bytes: 1,
            held_at: now - SignedDuration::from_hours((40 - i as i64) * 24),
            expires_at: now - SignedDuration::from_hours((10 - i as i64) * 24),
            content_stamp: None,
        })
        .unwrap();
        held_paths.push(held.path);
    }
    // Held items are listed newest first, so the last one recorded is tried first.
    fs.inject_purge_failure(held_paths[2].clone());

    let err = purge_expired_held_items(&acct, false, now, &db, &fs).unwrap_err();
    assert!(err.to_string().contains("permission denied"), "{err}");
    assert_eq!(fs.held_count(), 1, "the other two are purged");
    let left = db.list_expired_held_items(&acct, now).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].held_path, held_paths[2].display().to_string());
}

/// #366: the code and args of every Journal entry for `action`, newest first. Each entry must
/// also keep its English `detail`, which the CLI prints.
fn journal_messages(
    db: &StateDb,
    acct: &AccountId,
    action: &str,
) -> Vec<gdrox_core::types::LocalizedMessage> {
    db.query_activity(acct, None, Some(action), None, 20)
        .unwrap()
        .into_iter()
        .map(|e| {
            assert!(e.detail.is_some(), "{action} lost its English detail");
            e.detail_message
                .unwrap_or_else(|| panic!("{action} entry has no code"))
        })
        .collect()
}

/// #366: a folder that was never downloaded is journaled as already absent.
#[tokio::test]
async fn scenario_uncheck_of_an_absent_folder_is_journaled_with_a_code() {
    let acct = AccountId("acct1".into());
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let out = uncheck_folder(
        &acct,
        &FileId("dir-ghost".into()),
        &RelPath::new(vec!["Ghost".into()]),
        ts(1_800_000_000),
        &db,
        &fs,
        None,
    )
    .unwrap();
    assert_eq!(out, UncheckOutcome::ExcludedAlreadyAbsent);
    let msgs = journal_messages(&db, &acct, "selective_exclude");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].code, "journal_selective_excluded_absent");
}
