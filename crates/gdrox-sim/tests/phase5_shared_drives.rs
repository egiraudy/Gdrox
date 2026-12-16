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
    AccountId, EntryKind, FeedId, FileId, LocalFs, PlanContext, ProfileSyncMode, RelPath,
    SafetyGate, SelectionMode, StateDb, SyncController, TreeState, VolumeId, VolumeRules,
    db::LocalNodeRow, execute_plan, name_key, plan, rebuild_remote_index_no_deletes,
    should_poll_shared_drive, sync_shared_drives_discovery,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

fn base_time() -> Timestamp {
    "2026-12-03T16:00:00Z".parse().unwrap()
}

fn make_ctx(mode: ProfileSyncMode, now: Timestamp) -> PlanContext {
    PlanContext {
        now,
        device_name: "MacBook".into(),
        account_email: "user@example.com".into(),
        volume_rules: VolumeRules::macos_apfs_default(),
        sync_mode: mode,
        root_folder_id: FileId("root".into()),
    }
}

fn build_state(db: &StateDb, acct: &AccountId, fs: &SimFs) -> TreeState {
    let rules = VolumeRules::macos_apfs_default();
    let scan = fs
        .scan(&RelPath::root(), gdrox_core::Depth::Infinite)
        .unwrap();
    let local: Vec<LocalNodeRow> = scan
        .entries
        .into_iter()
        .map(|e| {
            let disk_name = e.rel_path.segments().last().cloned().unwrap_or_default();
            let (sha, md5) = if e.kind == EntryKind::File {
                let bytes = fs.read_file(&e.rel_path).unwrap_or_default();
                let (_, s, m) = gdrox_core::hash_bytes(&bytes);
                (Some(s), Some(m))
            } else {
                (None, None)
            };
            LocalNodeRow {
                account_id: acct.clone(),
                local_file_id: e.fingerprint.local_file_id,
                volume_id: VolumeId(b"sim-vol".to_vec()),
                parent_local_id: None,
                rel_path: e.rel_path,
                disk_name: disk_name.clone(),
                name_key: name_key(&disk_name, &rules),
                kind: e.kind,
                size: e.fingerprint.size,
                mtime_nanos: e.fingerprint.mtime_nanos,
                sha256: sha,
                md5,
                item_tag: e
                    .item_tag
                    .map(|t| format!("{}={}", t.key, String::from_utf8_lossy(&t.value))),
                last_scan_gen: 1,
                disappeared_at: None,
            }
        })
        .collect();
    TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: db.list_shared_drive_item_ids(acct).unwrap(),
        remote: db.list_remote_nodes(acct).unwrap(),
        local,
        synced: db.list_synced_nodes(acct).unwrap(),
        selection_rules: db.list_selection_rules(acct).unwrap(),
    }
}

#[tokio::test]
async fn shared_drives_use_isolated_feeds_default_excluded_and_sync_bidirectionally_when_enabled() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-sd".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    // Populate My Drive AND a Shared Drive ("0AEng" = "Engineering").
    remote.put_folder("dir-personal", "root", "Personal", base_time());
    remote.put_file(
        "f-personal",
        "dir-personal",
        "notes.txt",
        "r1",
        b"my-drive-notes".to_vec(),
        base_time(),
    );

    remote.put_shared_drive("0AEng", "Engineering", base_time());
    remote.put_file(
        "f-sd-1",
        "0AEng",
        "design.md",
        "r1",
        b"shared-drive-design".to_vec(),
        base_time(),
    );

    // 1. Rebuild MyDrive feed: must NOT include Shared Drive items.
    let my_count =
        rebuild_remote_index_no_deletes(&acct, &FeedId::MyDrive, None, base_time(), &db, &remote)
            .await
            .unwrap();
    assert_eq!(my_count, 2);

    // 2. Discover Shared Drives: newly discovered drive defaults to disabled + Excluded so
    //    nothing from Engineering downloads unexpectedly!
    let discovered =
        sync_shared_drives_discovery(&acct, &ctx.root_folder_id, base_time(), &db, &remote)
            .await
            .unwrap();
    assert_eq!(discovered.len(), 1);
    assert!(!discovered[0].enabled);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(
        fs.read_file(&RelPath::new(vec!["Personal".into(), "notes.txt".into()]))
            .is_some()
    );
    assert!(
        fs.read_file(&RelPath::new(vec![
            "Engineering".into(),
            "design.md".into()
        ]))
        .is_none(),
        "excluded Shared Drive must not download before user enables it"
    );

    // 3. User enables Shared Drive `0AEng` -> separate feed cursor created and Engineering syncs!
    let sd_id = FileId("0AEng".into());
    let sd_feed = FeedId::SharedDrive("0AEng".into());
    db.set_shared_drive_enabled(&acct, &sd_id, true).unwrap();
    db.set_selection_rule(&acct, &sd_id, SelectionMode::Include, None)
        .unwrap();
    let sd_count =
        rebuild_remote_index_no_deletes(&acct, &sd_feed, None, base_time(), &db, &remote)
            .await
            .unwrap();
    assert_eq!(sd_count, 1);

    // Verify independent cursor tokens exist for BOTH feeds!
    let (my_tok, _) = db.load_cursor(&acct, &FeedId::MyDrive).unwrap().unwrap();
    let (sd_tok, _) = db.load_cursor(&acct, &sd_feed).unwrap().unwrap();
    assert_ne!(my_tok.0, sd_tok.0);

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(
        fs.read_file(&RelPath::new(vec![
            "Engineering".into(),
            "design.md".into()
        ]))
        .unwrap(),
        b"shared-drive-design"
    );

    // 4. User creates a new local file inside Engineering/ -> uploads with parent_id == 0AEng!
    fs.seed_file(
        RelPath::new(vec!["Engineering".into(), "rfc.md".into()]),
        b"new-rfc".to_vec(),
    );
    let p2 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p2, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let uploaded = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "rfc.md")
        .expect("rfc.md uploaded to Shared Drive");
    assert_eq!(uploaded.parent_id, Some(FileId("0AEng".into())));
}

#[tokio::test]
async fn shared_drive_access_revoked_quarantines_local_copies_via_safety_gate() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-sd-rev".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    remote.put_shared_drive("0ATeam", "TeamDrive", base_time());
    remote.put_file(
        "f-team-1",
        "0ATeam",
        "handbook.pdf",
        "r1",
        b"team-handbook".to_vec(),
        base_time(),
    );

    sync_shared_drives_discovery(&acct, &ctx.root_folder_id, base_time(), &db, &remote)
        .await
        .unwrap();
    let sd_id = FileId("0ATeam".into());
    let sd_feed = FeedId::SharedDrive("0ATeam".into());
    db.set_shared_drive_enabled(&acct, &sd_id, true).unwrap();
    db.set_selection_rule(&acct, &sd_id, SelectionMode::Include, None)
        .unwrap();
    rebuild_remote_index_no_deletes(&acct, &sd_feed, None, base_time(), &db, &remote)
        .await
        .unwrap();

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let local_file = RelPath::new(vec!["TeamDrive".into(), "handbook.pdf".into()]);
    assert!(fs.read_file(&local_file).is_some());

    // Account loses access to the Shared Drive -> discovery marks its items revoked!
    remote.revoke_shared_drive("0ATeam");
    sync_shared_drives_discovery(
        &acct,
        &ctx.root_folder_id,
        base_time() + SignedDuration::from_mins(15),
        &db,
        &remote,
    )
    .await
    .unwrap();

    // Planner holds top-level folder removal in Safety Gate first; after approval, local copies
    // move into 30-day Holding with `shared_access_revoked` (zero silent unlinks!).
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert!(fs.read_file(&local_file).is_some());

    SafetyGate::approve_hold(&db, &acct, holds[0].id, base_time()).unwrap();
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let held = db.list_held_items(&acct).unwrap();
    assert!(
        held.iter()
            .any(|h| h.original_rel_path == local_file && h.reason == "shared_access_revoked"),
        "expected handbook.pdf quarantined in Holding with shared_access_revoked, got {held:?}"
    );
}

#[test]
fn quiet_shared_drives_poll_less_often_and_force_poll_runs_immediately() {
    let now = base_time();
    let active_row = gdrox_core::SharedDriveRow {
        account_id: AccountId("a".into()),
        drive_id: FileId("sd1".into()),
        name: "Active".into(),
        enabled: true,
        last_polled_at: Some(now - SignedDuration::from_secs(45)),
        last_activity_at: Some(now - SignedDuration::from_mins(2)),
    };
    let quiet_row = gdrox_core::SharedDriveRow {
        account_id: AccountId("a".into()),
        drive_id: FileId("sd2".into()),
        name: "Quiet".into(),
        enabled: true,
        last_polled_at: Some(now - SignedDuration::from_secs(45)),
        last_activity_at: Some(now - SignedDuration::from_hours(2)),
    };

    assert!(should_poll_shared_drive(&active_row, now, false));
    assert!(!should_poll_shared_drive(&quiet_row, now, false));
    assert!(should_poll_shared_drive(&quiet_row, now, true));
    assert!(should_poll_shared_drive(
        &quiet_row,
        now + SignedDuration::from_mins(6),
        false
    ));
    let at_600 = gdrox_core::SharedDriveRow {
        last_activity_at: Some(now - SignedDuration::from_secs(600)),
        ..quiet_row.clone()
    };
    let at_599 = gdrox_core::SharedDriveRow {
        last_activity_at: Some(now - SignedDuration::from_secs(599)),
        ..quiet_row
    };
    assert!(!should_poll_shared_drive(&at_600, now, false));
    assert!(should_poll_shared_drive(&at_599, now, false));
}

#[tokio::test]
async fn shared_drive_uploads_and_edits_preserve_shared_feed_for_revocation_and_folder_trash() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-sd-feed".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    remote.put_shared_drive("0ATeam", "TeamDrive", base_time());
    remote.put_folder("d-sub", "0ATeam", "Sub", base_time());
    remote.put_file(
        "f-team-1",
        "0ATeam",
        "handbook.pdf",
        "r1",
        b"team-handbook-v1".to_vec(),
        base_time(),
    );

    sync_shared_drives_discovery(&acct, &ctx.root_folder_id, base_time(), &db, &remote)
        .await
        .unwrap();
    let sd_id = FileId("0ATeam".into());
    let sd_feed = FeedId::SharedDrive("0ATeam".into());
    db.set_shared_drive_enabled(&acct, &sd_id, true).unwrap();
    db.set_selection_rule(&acct, &sd_id, SelectionMode::Include, None)
        .unwrap();
    rebuild_remote_index_no_deletes(&acct, &sd_feed, None, base_time(), &db, &remote)
        .await
        .unwrap();

    // Initial download of TeamDrive/handbook.pdf and TeamDrive/Sub/.
    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // 1. Upload a new local file AND edit an existing file inside TeamDrive/.
    let uploaded_rel = RelPath::new(vec!["TeamDrive".into(), "notes.md".into()]);
    let handbook_rel = RelPath::new(vec!["TeamDrive".into(), "handbook.pdf".into()]);
    fs.seed_file(uploaded_rel.clone(), b"local-upload".to_vec());
    fs.edit_file_in_place(&handbook_rel, b"team-handbook-v2".to_vec());

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Verify both uploaded and edited files kept `FeedId::SharedDrive("0ATeam")`.
    let notes_item = remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "notes.md")
        .expect("notes.md uploaded");
    assert_eq!(
        db.get_remote_feed_id(&acct, &notes_item.id).unwrap(),
        Some(sd_feed.clone())
    );
    assert_eq!(
        db.get_remote_feed_id(&acct, &FileId("f-team-1".into()))
            .unwrap(),
        Some(sd_feed.clone())
    );

    // 2. Delete TeamDrive/Sub locally, plan TrashRemote, then a brand-new remote child arrives
    //    in 0ATeam/Sub before execution -> pre-trash poll must read shared:0ATeam and abort trashing d-sub!
    fs.user_delete(&RelPath::new(vec!["TeamDrive".into(), "Sub".into()]));
    let p_trash = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p_trash.ops.iter().any(|op| matches!(
            op,
            gdrox_core::PlannedOp::TrashRemote { file_id, is_dir: true, .. } if file_id.0 == "d-sub"
        )),
        "expected TrashRemote for d-sub in plan"
    );

    let new_child = remote.put_file(
        "f-new-child",
        "d-sub",
        "brand-new.txt",
        "r1",
        b"fresh-remote-child".to_vec(),
        base_time() + SignedDuration::from_secs(5),
    );
    remote.push_change(&sd_feed, new_child);

    execute_plan(&ctx, &acct, &p_trash, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    for h in db.list_safety_holds(&acct, Some("pending")).unwrap() {
        SafetyGate::approve_hold(&db, &acct, h.id, base_time() + SignedDuration::from_secs(6))
            .unwrap();
    }
    execute_plan(&ctx, &acct, &p_trash, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let d_sub = remote
        .all_items()
        .into_iter()
        .find(|i| i.id == FileId("d-sub".into()))
        .expect("d-sub still present");
    assert!(
        !d_sub.trashed,
        "Shared Drive folder must NOT be trashed when a new remote child appeared in its Shared Drive feed"
    );

    // 3. Revoking access to 0ATeam must quarantine BOTH the edited handbook and the newly uploaded notes.md!
    remote.revoke_shared_drive("0ATeam");
    sync_shared_drives_discovery(
        &acct,
        &ctx.root_folder_id,
        base_time() + SignedDuration::from_mins(15),
        &db,
        &remote,
    )
    .await
    .unwrap();

    let ctx_rev = make_ctx(
        ProfileSyncMode::ReadWrite,
        base_time() + SignedDuration::from_mins(16),
    );
    let p_rev = plan(&ctx_rev, &build_state(&db, &acct, &fs));
    execute_plan(&ctx_rev, &acct, &p_rev, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    for h in db.list_safety_holds(&acct, Some("pending")).unwrap() {
        SafetyGate::approve_hold(
            &db,
            &acct,
            h.id,
            base_time() + SignedDuration::from_mins(16),
        )
        .unwrap();
    }
    execute_plan(&ctx_rev, &acct, &p_rev, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    let held = db.list_held_items(&acct).unwrap();
    assert!(
        held.iter()
            .any(|h| h.original_rel_path == uploaded_rel && h.reason == "shared_access_revoked"),
        "locally uploaded file in revoked Shared Drive must be quarantined: {held:?}"
    );
    assert!(
        held.iter()
            .any(|h| h.original_rel_path == handbook_rel && h.reason == "shared_access_revoked"),
        "locally edited file in revoked Shared Drive must be quarantined: {held:?}"
    );
}
