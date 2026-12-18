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

//! #239: small `StateDb` helpers no other test pinned down (each test here fails under at least
//! one `cargo mutants` mutant of `db.rs`): selection rule removal, Shared Drive flags, the
//! counters the status screens show, and audit log ids.

use gdrox_core::db::SyncedNodeRow;
use gdrox_core::types::LocalFileId;
use gdrox_core::{AccountId, FileId, HeldItemRow, RelPath, SelectionMode, StateDb};
use jiff::Timestamp;

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn acct(name: &str) -> AccountId {
    AccountId(name.into())
}

fn rule_folders(db: &StateDb, account: &AccountId) -> Vec<String> {
    let mut ids: Vec<String> = db
        .list_selection_rules(account)
        .unwrap()
        .into_iter()
        .map(|r| r.0.0)
        .collect();
    ids.sort();
    ids
}

#[test]
fn deleting_a_selection_rule_removes_only_that_folder() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("acct-1");
    for id in ["f-1", "f-2"] {
        db.set_selection_rule(&a, &FileId(id.into()), SelectionMode::Exclude, None)
            .unwrap();
    }
    db.delete_selection_rule(&a, &FileId("f-1".into())).unwrap();
    assert_eq!(rule_folders(&db, &a), vec!["f-2".to_string()]);
}

#[test]
fn clearing_selection_rules_removes_only_that_account() {
    let db = StateDb::open_in_memory().unwrap();
    let (a, b) = (acct("acct-1"), acct("acct-2"));
    db.set_selection_rule(&a, &FileId("f-1".into()), SelectionMode::Exclude, None)
        .unwrap();
    db.set_selection_rule(&b, &FileId("f-2".into()), SelectionMode::Exclude, None)
        .unwrap();
    db.clear_selection_rules(&a).unwrap();
    assert!(rule_folders(&db, &a).is_empty());
    assert_eq!(rule_folders(&db, &b), vec!["f-2".to_string()]);
}

#[test]
fn enabling_a_shared_drive_reports_whether_it_exists() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("acct-1");
    let drive = FileId("sd-1".into());
    assert!(
        !db.set_shared_drive_enabled(&a, &drive, true).unwrap(),
        "unknown drive: nothing updated"
    );
    db.upsert_shared_drive(&a, &drive, "Team", false).unwrap();
    assert!(db.set_shared_drive_enabled(&a, &drive, true).unwrap());
    assert!(db.list_shared_drives(&a).unwrap()[0].enabled);
}

#[test]
fn polling_a_shared_drive_records_when_and_whether_it_changed() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("acct-1");
    let drive = FileId("sd-1".into());
    db.upsert_shared_drive(&a, &drive, "Team", true).unwrap();

    db.touch_shared_drive_poll(&a, &drive, t0(), false).unwrap();
    let row = &db.list_shared_drives(&a).unwrap()[0];
    assert_eq!(row.last_polled_at, Some(t0()));
    assert_eq!(row.last_activity_at, None, "no changes: no activity");

    let later = t0() + jiff::SignedDuration::from_secs(60);
    db.touch_shared_drive_poll(&a, &drive, later, true).unwrap();
    let row = &db.list_shared_drives(&a).unwrap()[0];
    assert_eq!(row.last_polled_at, Some(later));
    assert_eq!(row.last_activity_at, Some(later));
}

#[test]
fn audit_log_entries_get_distinct_increasing_ids() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("acct-1");
    let ids: Vec<i64> = (0..3)
        .map(|i| {
            db.append_audit_log(
                &a,
                t0(),
                "trash_remote",
                Some(&FileId(format!("f-{i}"))),
                None,
                "test",
            )
            .unwrap()
        })
        .collect();
    assert!(ids[0] > 0);
    assert!(ids[0] < ids[1] && ids[1] < ids[2], "{ids:?}");
}

#[test]
fn open_conflicts_are_counted_per_account() {
    let db = StateDb::open_in_memory().unwrap();
    let (a, b) = (acct("acct-1"), acct("acct-2"));
    assert_eq!(db.count_open_conflicts(&a).unwrap(), 0);
    for i in 0..2 {
        db.record_conflict(
            &a,
            &FileId(format!("f-{i}")),
            None,
            "edit_edit",
            None,
            None,
            t0(),
        )
        .unwrap();
    }
    db.record_conflict(
        &b,
        &FileId("f-9".into()),
        None,
        "edit_edit",
        None,
        None,
        t0(),
    )
    .unwrap();
    assert_eq!(db.count_open_conflicts(&a).unwrap(), 2);
}

fn held(account: &AccountId, i: u64) -> HeldItemRow {
    HeldItemRow {
        id: 0,
        account_id: account.clone(),
        file_id: Some(FileId(format!("f-{i}"))),
        original_rel_path: RelPath::new(vec![format!("doc{i}.txt")]),
        held_path: format!("/holding/doc{i}.txt"),
        reason: "deleted_on_drive".into(),
        reason_message: None,
        size_bytes: 10,
        held_at: t0(),
        expires_at: t0() + jiff::SignedDuration::from_hours(24 * 30),
        content_stamp: None,
    }
}

#[test]
fn held_items_are_counted_per_account() {
    let db = StateDb::open_in_memory().unwrap();
    let (a, b) = (acct("acct-1"), acct("acct-2"));
    assert_eq!(db.count_held_items(&a).unwrap(), 0);
    for i in 0..2 {
        db.record_held_item(&held(&a, i)).unwrap();
    }
    db.record_held_item(&held(&b, 9)).unwrap();
    assert_eq!(db.count_held_items(&a).unwrap(), 2);
}

#[test]
fn safety_holds_are_counted_by_status() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("acct-1");
    assert_eq!(db.count_safety_holds(&a, None).unwrap(), 0);
    let ids: Vec<i64> = (0..3)
        .map(|_| {
            db.insert_safety_hold(&a, "upload_ransomware_guard", "test", 1, 1, "[]", t0())
                .unwrap()
        })
        .collect();
    db.update_safety_hold_status(ids[0], "approved").unwrap();
    assert_eq!(db.count_safety_holds(&a, None).unwrap(), 3);
    assert_eq!(db.count_safety_holds(&a, Some("pending")).unwrap(), 2);
}

fn synced(account: &AccountId, i: u64) -> SyncedNodeRow {
    let name = format!("doc{i}.txt");
    SyncedNodeRow {
        account_id: account.clone(),
        file_id: FileId(format!("f-{i}")),
        local_file_id: LocalFileId(format!("l-{i}").into_bytes()),
        agreed_parent_file_id: Some(FileId("root".into())),
        agreed_drive_name: name.clone(),
        agreed_local_name: name.clone(),
        name_key: name,
        is_stub: false,
        was_disambiguated: false,
        content_sha256: None,
        content_md5: None,
        revision_id: None,
        size: 0,
        mtime_nanos: 0,
    }
}

#[test]
fn synced_items_are_counted_per_account() {
    let db = StateDb::open_in_memory().unwrap();
    let (a, b) = (acct("acct-1"), acct("acct-2"));
    assert_eq!(db.count_synced_items(&a).unwrap(), 0);
    for i in 0..2 {
        db.upsert_synced_node(&synced(&a, i)).unwrap();
    }
    db.upsert_synced_node(&synced(&b, 9)).unwrap();
    assert_eq!(db.count_synced_items(&a).unwrap(), 2);
}
