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

//! #239: `db.rs` branches no other test pinned down (each test here fails under at least one
//! `cargo mutants` mutant of `db.rs`): which local node changes are written on a scan, how local
//! and remote rows read back, which journal ops a reconfiguration discards, how a Drive change
//! page is applied, and which errors count as a damaged database.

use gdrox_core::db::{LocalNodeRow, OpJournalRow, local_node_needs_upsert};
use gdrox_core::types::{LocalFileId, VolumeId};
use gdrox_core::{
    AccountId, ChangeEntry, DbError, EntryKind, FeedId, FileId, PageToken, RelPath, RemoteItem,
    StateDb,
};
use jiff::Timestamp;

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn acct(name: &str) -> AccountId {
    AccountId(name.into())
}

fn local_node(account: &AccountId, id: u8, kind: EntryKind) -> LocalNodeRow {
    LocalNodeRow {
        account_id: account.clone(),
        local_file_id: LocalFileId(vec![id]),
        volume_id: VolumeId(vec![9]),
        parent_local_id: Some(LocalFileId(vec![0])),
        rel_path: RelPath::new(vec!["docs".into(), format!("n{id}")]),
        disk_name: format!("n{id}"),
        name_key: format!("n{id}"),
        kind,
        size: 10,
        mtime_nanos: 1_000,
        sha256: Some("sha".into()),
        md5: Some("md5".into()),
        item_tag: Some("tag".into()),
        last_scan_gen: 1,
        disappeared_at: None,
    }
}

fn remote(id: &str) -> RemoteItem {
    RemoteItem {
        id: FileId(id.into()),
        parent_id: Some(FileId("root".into())),
        name: format!("{id}.txt"),
        mime_type: "text/plain".into(),
        size: Some(3),
        sha256: None,
        md5: Some("m".into()),
        head_revision_id: None,
        version: Some(1),
        trashed: false,
        created_time: Some(t0()),
        modified_time: Some(t0()),
        can_trash: true,
        can_edit: true,
        owned_by_me: true,
        resource_key: None,
        shortcut_target_id: None,
    }
}

/// A field name and how to change it.
type FieldChange = (&'static str, fn(&mut LocalNodeRow));

#[test]
fn a_local_node_is_written_only_when_a_stored_field_changes() {
    let a = acct("a");
    let prev = local_node(&a, 1, EntryKind::File);
    assert!(
        local_node_needs_upsert(None, &prev),
        "a new node is written"
    );

    // Only the scan generation moved: nothing to write.
    let mut same = prev.clone();
    same.last_scan_gen = 7;
    assert!(!local_node_needs_upsert(Some(&prev), &same));

    // Each stored field, changed alone, is written.
    let changes: Vec<FieldChange> = vec![
        ("volume_id", |n| n.volume_id = VolumeId(vec![8])),
        ("parent_local_id", |n| n.parent_local_id = None),
        ("rel_path", |n| {
            n.rel_path = RelPath::new(vec!["other".into()])
        }),
        ("disk_name", |n| n.disk_name = "renamed".into()),
        ("name_key", |n| n.name_key = "renamed".into()),
        ("kind", |n| n.kind = EntryKind::Directory),
        ("size", |n| n.size = 11),
        ("mtime_nanos", |n| n.mtime_nanos = 2_000),
        ("sha256", |n| n.sha256 = None),
        ("md5", |n| n.md5 = None),
        ("item_tag", |n| n.item_tag = Some("tag2".into())),
        ("disappeared_at", |n| n.disappeared_at = Some(t0())),
    ];
    for (field, change) in changes {
        let mut next = prev.clone();
        change(&mut next);
        assert!(
            local_node_needs_upsert(Some(&prev), &next),
            "a change to {field} must be written"
        );
    }
}

#[test]
fn local_nodes_read_back_with_their_kind() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("a");
    let kinds = [
        (1, EntryKind::File),
        (2, EntryKind::Directory),
        (3, EntryKind::Symlink),
        (4, EntryKind::Package),
    ];
    for (id, kind) in kinds {
        db.upsert_local_node(&local_node(&a, id, kind)).unwrap();
    }
    for (id, kind) in kinds {
        let row = db
            .get_local_node_by_id(&a, &LocalFileId(vec![id]))
            .unwrap()
            .expect("stored node");
        assert_eq!(row.kind, kind, "node {id}");
        assert_eq!(row, local_node(&a, id, kind));
    }
}

#[test]
fn remote_flags_read_back_as_stored() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("a");
    let mut on = remote("on");
    on.trashed = true;
    let mut off = remote("off");
    off.can_trash = false;
    off.can_edit = false;
    off.owned_by_me = false;
    for item in [&on, &off] {
        db.upsert_remote_node(&a, &FeedId::MyDrive, item, None)
            .unwrap();
    }
    let read = |id: &str| db.get_remote_node(&a, &FileId(id.into())).unwrap().unwrap();
    let got_on = read("on");
    assert!(got_on.trashed && got_on.can_trash && got_on.can_edit && got_on.owned_by_me);
    let got_off = read("off");
    assert!(!got_off.trashed);
    assert!(!got_off.can_trash && !got_off.can_edit && !got_off.owned_by_me);
    assert_eq!(got_on, on);
    assert_eq!(got_off, off);
}

fn op(account: &AccountId, op_id: i64, state: &str, staging_path: Option<&str>) -> OpJournalRow {
    OpJournalRow {
        op_id,
        account_id: account.clone(),
        op_type: "download".into(),
        file_id: Some(FileId(format!("f{op_id}"))),
        state: state.into(),
        preconditions_json: "{}".into(),
        reserved_file_id: None,
        upload_session_uri: None,
        staging_path: staging_path.map(str::to_string),
        updated_at: t0(),
    }
}

#[test]
fn reconfiguring_discards_only_planned_and_staging_ops_of_that_account() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("a");
    let b = acct("b");
    db.insert_journal_op(&op(&a, 1, "planned", Some("/stage/1")))
        .unwrap();
    db.insert_journal_op(&op(&a, 2, "staging", Some("/stage/2")))
        .unwrap();
    db.insert_journal_op(&op(&a, 3, "staging", None)).unwrap();
    db.insert_journal_op(&op(&a, 4, "installed", Some("/stage/4")))
        .unwrap();
    db.insert_journal_op(&op(&b, 5, "planned", Some("/stage/5")))
        .unwrap();

    let mut paths = db.discard_uninstalled_journal_ops(&a).unwrap();
    paths.sort();
    assert_eq!(paths, vec!["/stage/1".to_string(), "/stage/2".to_string()]);

    let left = |acc: &AccountId| -> Vec<i64> {
        db.list_pending_journal_ops(acc)
            .unwrap()
            .into_iter()
            .map(|o| o.op_id)
            .collect()
    };
    assert_eq!(left(&a), vec![4], "only the installed op stays");
    assert_eq!(left(&b), vec![5], "another account's ops are untouched");
    assert!(db.discard_uninstalled_journal_ops(&a).unwrap().is_empty());
}

#[test]
fn a_change_page_stores_items_trashes_removals_and_counts_what_it_applied() {
    let db = StateDb::open_in_memory().unwrap();
    let a = acct("a");
    let feed = FeedId::MyDrive;
    db.upsert_remote_node(&a, &feed, &remote("known"), None)
        .unwrap();

    let changes = vec![
        // A plain update keeps the item live.
        ChangeEntry {
            file_id: FileId("live".into()),
            removed: false,
            item: Some(remote("live")),
        },
        // A removal that still carries its item is stored trashed.
        ChangeEntry {
            file_id: FileId("gone".into()),
            removed: true,
            item: Some(remote("gone")),
        },
        // A removal without an item trashes the row we have...
        ChangeEntry {
            file_id: FileId("known".into()),
            removed: true,
            item: None,
        },
        // ...and is not counted when we never had that file.
        ChangeEntry {
            file_id: FileId("never-seen".into()),
            removed: true,
            item: None,
        },
    ];
    let token = PageToken("next".into());
    let applied = db
        .apply_change_page_tx(&a, &feed, &changes, Some(&token), None)
        .unwrap();
    assert_eq!(applied, 3);

    let read = |id: &str| db.get_remote_node(&a, &FileId(id.into())).unwrap();
    assert!(!read("live").unwrap().trashed);
    assert!(read("gone").unwrap().trashed);
    assert!(read("known").unwrap().trashed);
    assert!(read("never-seen").is_none());
    assert_eq!(db.load_cursor(&a, &feed).unwrap().unwrap().0, token);

    // A page of removals for files we never had applies nothing.
    let only_unknown = vec![ChangeEntry {
        file_id: FileId("never-seen".into()),
        removed: true,
        item: None,
    }];
    assert_eq!(
        db.apply_change_page_tx(&a, &feed, &only_unknown, None, None)
            .unwrap(),
        0
    );
}

#[test]
fn only_a_damaged_file_counts_as_corruption() {
    assert!(DbError::Corrupt("page 3: btree".into()).is_corruption());
    assert!(!DbError::InvalidData("bad json".into()).is_corruption());
    assert!(!DbError::NewerSchema(99).is_corruption());

    let db = StateDb::open_in_memory().unwrap();
    db.quick_check()
        .expect("a healthy database passes quick_check");
}
