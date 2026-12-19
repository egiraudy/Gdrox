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
    SafetyGate, SelectionMode, StateDb, StubKind, StubPayload, SyncController, TreeState, VolumeId,
    VolumeRules, db::LocalNodeRow, execute_plan, name_key, plan,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

fn base_time() -> Timestamp {
    "2026-12-03T15:00:00Z".parse().unwrap()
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
        shared_drive_items: Default::default(),
        remote: db.list_remote_nodes(acct).unwrap(),
        local,
        synced: db.list_synced_nodes(acct).unwrap(),
        selection_rules: db.list_selection_rules(acct).unwrap(),
    }
}

fn sync_remote_into_db(db: &StateDb, acct: &AccountId, remote: &SimRemote) {
    for item in remote.all_items() {
        db.upsert_remote_node(acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
}

#[tokio::test]
async fn stub_tamper_restores_stub_and_tags_file_id_without_uploading() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-stub".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    remote.put_folder("dir-docs", "root", "Docs", base_time());
    remote.put_stub(
        "gdoc-1",
        "dir-docs",
        "Roadmap",
        "application/vnd.google-apps.document",
        Some("rk-abc"),
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let stub_path = RelPath::new(vec!["Docs".into(), "Roadmap.gdoc".into()]);
    let original_bytes = fs.read_file(&stub_path).unwrap();
    let parsed: StubPayload = serde_json::from_slice(&original_bytes).unwrap();
    assert_eq!(parsed.doc_id, "gdoc-1");
    assert_eq!(
        parsed.open_url_with_hints(),
        "https://docs.google.com/document/d/gdoc-1/edit?authuser=user%40example.com&resourcekey=rk-abc"
    );

    // Verify item_tag stores canonical Drive file_id.
    let entry = fs.stat(&stub_path).unwrap().unwrap();
    assert_eq!(entry.item_tag.as_ref().unwrap().key, "file_id");
    assert_eq!(entry.item_tag.as_ref().unwrap().value, b"gdoc-1");

    // User tampers with the JSON inside Roadmap.gdoc -> Gdrox restores the stub and uploads nothing!
    let writes_before = remote.write_calls();
    fs.edit_file_in_place(
        &stub_path,
        b"{\"url\":\"https://evil.example.com\"}\n".to_vec(),
    );
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert_eq!(remote.write_calls(), writes_before);
    assert_eq!(fs.read_file(&stub_path).unwrap(), original_bytes);
    let held = db.list_held_items(&acct).unwrap();
    assert_eq!(
        held.len(),
        1,
        "displaced stub must be recorded in held_item"
    );
    assert_eq!(held[0].file_id, Some(FileId("gdoc-1".into())));
    assert_eq!(held[0].original_rel_path, stub_path);
    assert_eq!(held[0].reason, "replaced_version");
    assert_eq!(
        held[0].size_bytes,
        b"{\"url\":\"https://evil.example.com\"}\n".len() as u64
    );
    assert_eq!(held[0].held_at, ctx.now);
    assert_eq!(
        held[0].expires_at,
        ctx.now + jiff::SignedDuration::from_hours(30 * 24)
    );
}

#[tokio::test]
async fn single_stub_deletion_always_triggers_safety_gate_confirmation() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-stub-del".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    remote.put_folder("dir-docs", "root", "Docs", base_time());
    remote.put_stub(
        "gsheet-1",
        "dir-docs",
        "Budget",
        "application/vnd.google-apps.spreadsheet",
        None,
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Delete the single nested stub file locally.
    let stub_path = RelPath::new(vec!["Docs".into(), "Budget.gsheet".into()]);
    fs.user_delete(&stub_path);

    // Even a SINGLE stub deletion inside a subfolder MUST pause in Safety Gate for confirmation!
    let ctx2 = make_ctx(
        ProfileSyncMode::ReadWrite,
        base_time() + SignedDuration::from_secs(60),
    );
    let p1 = plan(&ctx2, &build_state(&db, &acct, &fs));
    execute_plan(&ctx2, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // Still NOT trashed on Drive while hold is pending.
    assert!(
        !remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "gsheet-1")
            .unwrap()
            .trashed
    );
    let holds = db.list_safety_holds(&acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].direction, "local_to_remote");
    assert!(holds[0].reason.contains("Google Workspace stub"));

    // After explicit user approval, Drive document moves to Trash.
    SafetyGate::approve_hold(&db, &acct, holds[0].id, ctx2.now).unwrap();
    execute_plan(&ctx2, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();
    assert!(
        remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "gsheet-1")
            .unwrap()
            .trashed
    );
}

#[tokio::test]
async fn duplicated_stub_json_is_not_uploaded_while_real_gdoc_file_uploads_normally() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-dup-stub".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    remote.put_folder("dir-docs", "root", "Docs", base_time());
    remote.put_stub(
        "gdoc-orig",
        "dir-docs",
        "Spec",
        "application/vnd.google-apps.document",
        None,
        base_time(),
    );
    sync_remote_into_db(&db, &acct, &remote);

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // 1. User duplicates Spec.gdoc locally in Finder (exact stub JSON referencing gdoc-orig).
    let stub_bytes = fs
        .read_file(&RelPath::new(vec!["Docs".into(), "Spec.gdoc".into()]))
        .unwrap();
    fs.seed_file(
        RelPath::new(vec!["Docs".into(), "Spec copy.gdoc".into()]),
        stub_bytes,
    );

    // 2. User also creates a REAL binary/text file named `RealNotes.gdoc` (not a stub JSON).
    fs.seed_file(
        RelPath::new(vec!["Docs".into(), "RealNotes.gdoc".into()]),
        b"plain text notes, not a stub json".to_vec(),
    );

    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p1, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    // `Spec copy.gdoc` must NOT be uploaded to Drive, and must be flagged in activity_log.
    let all_remote = remote.all_items();
    assert!(
        !all_remote.iter().any(|r| r.name.contains("Spec copy")),
        "duplicated stub JSON must not be uploaded as a raw Drive file"
    );
    assert!(
        all_remote.iter().any(|r| r.name == "RealNotes.gdoc"),
        "real non-stub file named .gdoc must upload normally with .gdoc kept"
    );
    let logs = db
        .query_activity(&acct, None, Some("stub_duplicate_local"), None, 10)
        .unwrap();
    assert_eq!(logs.len(), 1);
}

#[tokio::test]
async fn macos_package_bundle_syncs_as_folder_with_grouped_children() {
    let db = StateDb::open_in_memory().unwrap();
    let acct = AccountId("acct-pkg".into());
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    let ctx = make_ctx(ProfileSyncMode::ReadWrite, base_time());

    // Simulate root excluded (selective sync active) and user creates a `.pages` package locally.
    db.set_selection_rule(&acct, &FileId("root".into()), SelectionMode::Exclude, None)
        .unwrap();

    fs.seed_package(RelPath::new(vec!["Proposal.pages".into()]));
    fs.seed_file(
        RelPath::new(vec!["Proposal.pages".into(), "index.zip".into()]),
        b"pages-index-data".to_vec(),
    );
    fs.seed_file(
        RelPath::new(vec!["Proposal.pages".into(), "preview.jpg".into()]),
        b"pages-preview-jpg".to_vec(),
    );

    let p0 = plan(&ctx, &build_state(&db, &acct, &fs));
    execute_plan(&ctx, &acct, &p0, &db, &fs, &remote, &ctrl, None)
        .await
        .unwrap();

    let all_remote = remote.all_items();
    let pkg_folder = all_remote
        .iter()
        .find(|r| r.name == "Proposal.pages")
        .expect("Proposal.pages created as Drive folder");
    assert_eq!(pkg_folder.mime_type, gdrox_core::FOLDER_MIME_TYPE);

    let children: Vec<_> = all_remote
        .iter()
        .filter(|r| r.parent_id.as_ref() == Some(&pkg_folder.id))
        .collect();
    assert_eq!(children.len(), 2);

    // Activity log notes macOS package metadata caveat.
    let logs = db
        .query_activity(&acct, None, Some("create_remote_dir"), None, 10)
        .unwrap();
    assert!(
        logs.iter()
            .any(|l| l.detail.as_deref().unwrap_or("").contains("macOS package"))
    );
    // The same entry carries a code, so the app can show it in the active language (#365).
    assert!(logs.iter().any(|l| l.detail_message
        == Some(gdrox_core::types::LocalizedMessage::new(
            "journal_package_note"
        ))));

    // Subsequent sync cycle is completely converged (zero ops).
    let p1 = plan(&ctx, &build_state(&db, &acct, &fs));
    assert!(
        p1.ops.is_empty(),
        "expected zero ops after package upload, got {:?}",
        p1.ops
    );

    // Also verify StubKind::Map URL uses allowed mymaps.google.com host.
    let map_url = StubKind::Map.open_url(&FileId("m1".into()), None);
    assert!(map_url.starts_with("https://mymaps.google.com/"));
}
