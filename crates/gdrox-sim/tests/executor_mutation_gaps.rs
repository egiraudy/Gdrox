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

//! #238: executor branches that write files or the database and that no other test pinned down
//! (each test here fails under at least one `cargo mutants` mutant of `executor.rs`).

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use gdrox_core::db::SyncedNodeRow;
use gdrox_core::types::LocalFileId;
use gdrox_core::{
    AccountId, ExecError, ExecOptions, ExecutionSummary, FeedId, FileId, PlanContext, PlannedOp,
    ProfileSyncMode, RelPath, SafetyGate, SelectionMode, StateDb, SyncController, SyncPlan,
    TreeState, VolumeRules, compute_pending_by_folder, execute_plan_with_options, hash_bytes, plan,
    recover_on_launch, sync_shared_drives_discovery,
};
use gdrox_sim::{SimFs, SimRemote, sha256_hex};
use jiff::Timestamp;

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn rel(segs: &[&str]) -> RelPath {
    RelPath::new(segs.iter().map(|s| s.to_string()).collect())
}

struct World {
    acct: AccountId,
    ctx: PlanContext,
    db: StateDb,
    fs: SimFs,
    remote: SimRemote,
    ctrl: std::sync::Arc<SyncController>,
}

impl World {
    fn new() -> Self {
        Self {
            acct: AccountId("acct-1".into()),
            ctx: PlanContext {
                now: t0(),
                device_name: "MacBook".into(),
                account_email: "user@example.com".into(),
                volume_rules: VolumeRules::macos_apfs_default(),
                sync_mode: ProfileSyncMode::ReadWrite,
                root_folder_id: FileId("root".into()),
            },
            db: StateDb::open_in_memory().unwrap(),
            fs: SimFs::new(VolumeRules::macos_apfs_default()),
            remote: SimRemote::new(),
            ctrl: SyncController::new(),
        }
    }

    /// Indexes Drive and plans from the current state.
    fn plan(&self) -> SyncPlan {
        for item in self.remote.all_items() {
            self.db
                .upsert_remote_node(&self.acct, &FeedId::MyDrive, &item, None)
                .unwrap();
        }
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: self.db.list_remote_nodes(&self.acct).unwrap(),
            local: self.fs.snapshot_local_rows(&self.acct, 1),
            synced: self.db.list_synced_nodes(&self.acct).unwrap(),
            selection_rules: self.db.list_selection_rules(&self.acct).unwrap(),
        };
        plan(&self.ctx, &state)
    }

    async fn exec(&self, p: &SyncPlan) -> Result<ExecutionSummary, ExecError> {
        execute_plan_with_options(
            &self.ctx,
            &self.acct,
            p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            &ExecOptions::default(),
        )
        .await
    }

    async fn run(&self) -> Result<ExecutionSummary, ExecError> {
        self.exec(&self.plan()).await
    }

    fn id(s: &str) -> FileId {
        FileId(s.into())
    }

    fn activity(&self, action: &str) -> usize {
        self.db
            .query_activity(&self.acct, None, Some(action), None, 50)
            .unwrap()
            .len()
    }

    fn conflict_kinds(&self) -> Vec<String> {
        self.db
            .list_conflicts(&self.acct, Some("open"))
            .unwrap()
            .into_iter()
            .map(|c| c.kind)
            .collect()
    }
}

// ---- run_journaled_download ----------------------------------------------------------------

/// An empty Drive file is still fetched: the zero-size branch must not skip the transfer.
#[tokio::test]
async fn empty_drive_file_is_downloaded() {
    let w = World::new();
    w.remote
        .put_file("f-e", "root", "empty.txt", "r1", Vec::new(), t0());
    let s = w.run().await.unwrap();
    assert_eq!(s.completed_ops, 1, "{s:?}");
    assert_eq!(w.remote.download_calls(), 1);
    assert_eq!(w.fs.read_file(&rel(&["empty.txt"])), Some(Vec::new()));
    let synced = w.db.get_synced_node(&w.acct, &World::id("f-e")).unwrap();
    let synced = synced.unwrap();
    assert_eq!(synced.content_sha256, Some(sha256_hex(b"")));
    assert_eq!(synced.content_md5, Some(hash_bytes(b"").2));
}

/// A replacement that stops midway is kept for inspection and counted as waiting, not done.
#[tokio::test]
async fn partial_replace_is_counted_as_deferred() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"v1".to_vec(), t0());
    w.run().await.unwrap();
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", b"v2".to_vec(), t0());
    w.fs.inject_partial_on_next_replace();
    let s = w.run().await.unwrap();
    assert_eq!((s.completed_ops, s.deferred_ops), (0, 1), "{s:?}");
    assert_eq!(w.activity("replace_partial"), 1);
}

/// The path of a new Drive file got taken after planning: the download waits for a later cycle
/// without fetching anything.
#[tokio::test]
async fn new_download_onto_a_taken_path_is_deferred_without_a_transfer() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"drive".to_vec(), t0());
    let p = w.plan();
    w.fs.seed_file(rel(&["a.txt"]), b"local".to_vec());
    let s = w.exec(&p).await.unwrap();
    assert_eq!((s.completed_ops, s.deferred_ops), (0, 1), "{s:?}");
    assert_eq!(w.remote.download_calls(), 0);
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])), Some(b"local".to_vec()));
}

// ---- commit_download_synced ----------------------------------------------------------------

/// Deleted here while Drive got a new revision with the same bytes: the restore still counts as
/// "edit beat delete", because the revision alone changed (#173).
#[tokio::test]
async fn new_revision_alone_makes_a_restore_an_edit_vs_delete_conflict() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"same".to_vec(), t0());
    w.run().await.unwrap();
    w.fs.user_delete(&rel(&["a.txt"]));
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", b"same".to_vec(), t0());
    w.run().await.unwrap();
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])), Some(b"same".to_vec()));
    assert_eq!(w.activity("restore_deleted"), 1);
    assert_eq!(w.conflict_kinds(), ["edit_vs_delete"]);
}

// ---- compute_pending_by_folder -------------------------------------------------------------

fn synced_dir(id: &str, parent: &str, name: &str) -> SyncedNodeRow {
    SyncedNodeRow {
        account_id: AccountId("acct-1".into()),
        file_id: FileId(id.into()),
        local_file_id: LocalFileId(id.as_bytes().to_vec()),
        agreed_parent_file_id: Some(FileId(parent.into())),
        agreed_drive_name: name.into(),
        agreed_local_name: name.into(),
        name_key: name.to_lowercase(),
        is_stub: false,
        was_disambiguated: false,
        content_sha256: None,
        content_md5: None,
        revision_id: None,
        size: 0,
        mtime_nanos: 0,
    }
}

/// A new item in a folder Drive doesn't know yet counts toward its nearest synced ancestor,
/// found by the full path from the sync root.
#[test]
fn pending_upload_without_a_drive_parent_counts_toward_its_nearest_synced_folder() {
    let synced = [
        synced_dir("d-a", "root", "A"),
        synced_dir("d-b", "d-a", "B"),
        // A broken parent loop must not hang the count.
        synced_dir("d-x", "d-y", "X"),
        synced_dir("d-y", "d-x", "Y"),
    ];
    let ops = [PlannedOp::UploadNew {
        rel_path: rel(&["A", "B", "New", "n.txt"]),
        local_file_id: LocalFileId(vec![9]),
        parent_file_id: None,
        parent_rel_path: rel(&["A", "B", "New"]),
        drive_name: "n.txt".into(),
        local_name: "n.txt".into(),
        name_key: "n.txt".into(),
        size: 1,
        is_dir: false,
    }];
    let (counts, per_op) = compute_pending_by_folder(&ops, &[], &synced, &World::id("root"));
    assert_eq!(per_op, [Some(World::id("d-b"))]);
    assert_eq!(counts, HashMap::from([(World::id("d-b"), 1)]));
}

// ---- run_journaled_trash_remote ------------------------------------------------------------

/// Deleted here, then changed on Drive between planning and the trash: the edit wins.
async fn trash_after_drive_change(md5_only: bool, change: impl FnOnce(&SimRemote)) -> World {
    let w = World::new();
    if md5_only {
        w.remote
            .put_md5_only_file("f-a", "root", "a.txt", "r1", b"base".to_vec(), t0());
    } else {
        w.remote
            .put_file("f-a", "root", "a.txt", "r1", b"base".to_vec(), t0());
    }
    w.run().await.unwrap();
    w.fs.user_delete(&rel(&["a.txt"]));
    let p = w.plan();
    assert!(
        p.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::TrashRemote { .. })),
        "{:?}",
        p.ops
    );
    change(&w.remote);
    let writes = w.remote.write_calls();
    let s = w.exec(&p).await.unwrap();
    assert_eq!((s.completed_ops, s.deferred_ops), (0, 1), "{s:?}");
    assert_eq!(w.remote.write_calls(), writes, "nothing trashed");
    assert!(w.remote.all_items().iter().all(|r| !r.trashed));
    assert_eq!(w.activity("trash_remote_aborted"), 1);
    w
}

#[tokio::test]
async fn trash_is_aborted_when_only_the_drive_revision_changed() {
    trash_after_drive_change(false, |r| {
        r.put_file("f-a", "root", "a.txt", "r2", b"base".to_vec(), t0());
    })
    .await;
}

#[tokio::test]
async fn trash_is_aborted_when_only_the_drive_checksum_changed() {
    trash_after_drive_change(false, |r| {
        r.put_file("f-a", "root", "a.txt", "r1", b"edit".to_vec(), t0());
    })
    .await;
}

// ---- ensure_included_if_parent_excluded ----------------------------------------------------

/// Only chosen folders sync (the root is excluded, `Docs` included). New folders made inside
/// `Docs` inherit its rule through every level, so none gets a rule of its own.
#[tokio::test]
async fn new_nested_folders_in_an_included_folder_get_no_rule_of_their_own() {
    let w = World::new();
    w.remote.put_folder("d-docs", "root", "Docs", t0());
    w.db.set_selection_rule(&w.acct, &World::id("root"), SelectionMode::Exclude, None)
        .unwrap();
    w.db.set_selection_rule(&w.acct, &World::id("d-docs"), SelectionMode::Include, None)
        .unwrap();
    w.run().await.unwrap();
    w.fs.seed_dir(rel(&["Docs", "A"]));
    w.fs.seed_dir(rel(&["Docs", "A", "B"]));
    w.fs.seed_file(rel(&["Docs", "A", "B", "c.txt"]), b"c".to_vec());
    for _ in 0..3 {
        w.run().await.unwrap();
    }
    let names: Vec<String> = w.remote.all_items().into_iter().map(|r| r.name).collect();
    assert!(names.contains(&"c.txt".to_string()), "{names:?}");
    let rules = w.db.list_selection_rules(&w.acct).unwrap();
    assert_eq!(rules.len(), 2, "{rules:?}");
}

// ---- sync_shared_drives_discovery ----------------------------------------------------------

/// A new Shared Drive starts excluded, a choice made earlier survives rediscovery, and only a
/// lost drive that had synced items is reported as revoked.
#[tokio::test]
async fn shared_drive_discovery_keeps_choices_and_reports_only_revoked_drives_with_items() {
    let w = World::new();
    let root = World::id("root");
    w.remote.put_shared_drive("0ANew", "New", t0());
    w.remote.put_shared_drive("0AKept", "Kept", t0());
    w.remote.put_shared_drive("0ALost", "Lost", t0());
    w.db.set_selection_rule(&w.acct, &World::id("0AKept"), SelectionMode::Include, None)
        .unwrap();
    // Known from an earlier run, but nothing of it was ever indexed.
    w.db.upsert_shared_drive(&w.acct, &World::id("0AEmpty"), "Empty", false)
        .unwrap();
    sync_shared_drives_discovery(&w.acct, &root, t0(), &w.db, &w.remote)
        .await
        .unwrap();
    let rules = w.db.list_selection_rules(&w.acct).unwrap();
    assert_eq!(
        rules.get(&World::id("0ANew")),
        Some(&SelectionMode::Exclude)
    );
    assert_eq!(
        rules.get(&World::id("0AKept")),
        Some(&SelectionMode::Include)
    );

    w.remote.revoke_shared_drive("0ALost");
    sync_shared_drives_discovery(&w.acct, &root, t0(), &w.db, &w.remote)
        .await
        .unwrap();
    let revoked: Vec<Option<FileId>> =
        w.db.query_activity(&w.acct, None, Some("shared_drive_access_revoked"), None, 10)
            .unwrap()
            .into_iter()
            .map(|a| a.file_id)
            .collect();
    assert_eq!(revoked, [Some(World::id("0ALost"))]);
}

// ---- verify_staged -------------------------------------------------------------------------

/// Drive gave no checksum, only a size: a download of another size is never installed.
#[tokio::test]
async fn unhashed_download_of_the_wrong_size_is_not_installed() {
    let w = World::new();
    w.remote
        .put_unhashed_file("f-u", "root", "u.bin", "r1", b"12345".to_vec(), t0());
    let p = w.plan();
    w.remote
        .put_unhashed_file("f-u", "root", "u.bin", "r1", b"1234567".to_vec(), t0());
    let res = w.exec(&p).await;
    assert!(w.fs.read_file(&rel(&["u.bin"])).is_none(), "{res:?}");
    assert!(
        w.db.get_synced_node(&w.acct, &World::id("f-u"))
            .unwrap()
            .is_none()
    );
}

/// Deleted here but not ours to trash, and unchanged on Drive: it comes back as a plain restore,
/// with no conflict to resolve.
#[tokio::test]
async fn unchanged_file_restored_after_a_denied_trash_is_no_conflict() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"same".to_vec(), t0());
    w.run().await.unwrap();
    w.remote.mark_not_owned("f-a");
    w.fs.user_delete(&rel(&["a.txt"]));
    for _ in 0..2 {
        w.run().await.unwrap();
    }
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])), Some(b"same".to_vec()));
    assert_eq!(w.activity("restore_deleted"), 1);
    assert!(w.conflict_kinds().is_empty(), "{:?}", w.conflict_kinds());
}

#[tokio::test]
async fn trash_is_aborted_when_only_the_drive_md5_changed() {
    trash_after_drive_change(true, |r| {
        r.put_md5_only_file("f-a", "root", "a.txt", "r1", b"edit".to_vec(), t0());
    })
    .await;
}

// ---- recover_interrupted_swap --------------------------------------------------------------

/// A replacement cut off mid-transfer, where the old and new versions have the same size: the
/// partial staging file is not mistaken for a displaced old version, and recovery finishes the
/// download instead of marking the old bytes as the new revision.
#[tokio::test]
async fn partial_replace_of_a_same_size_file_resumes_on_launch() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"old-version".to_vec(), t0());
    w.run().await.unwrap();
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", b"new-version".to_vec(), t0());
    w.remote.set_disconnect_after_bytes(Some(4));
    assert!(w.run().await.is_err());
    w.remote.set_disconnect_after_bytes(None);
    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"old-version".to_vec())
    );

    recover_on_launch(&w.ctx, &w.acct, &w.db, &w.fs, &w.remote)
        .await
        .unwrap();
    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"new-version".to_vec())
    );
    let synced = w.db.get_synced_node(&w.acct, &World::id("f-a")).unwrap();
    assert_eq!(
        synced.unwrap().content_sha256,
        Some(sha256_hex(b"new-version"))
    );
}

/// A new file's download cut off mid-transfer, then the same bytes put at its path before launch
/// (copied in by hand, say): no swap ever ran for a new file, so the partial staging file is not
/// taken for a displaced old version. Recovery resumes the transfer, and the four bytes it had
/// are never kept as a version of the file.
#[tokio::test]
async fn partial_new_download_is_not_taken_for_an_interrupted_swap() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"new-version".to_vec(), t0());
    w.remote.set_disconnect_after_bytes(Some(4));
    assert!(w.run().await.is_err());
    w.remote.set_disconnect_after_bytes(None);
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])), None);
    w.fs.seed_file(rel(&["a.txt"]), b"new-version".to_vec());

    recover_on_launch(&w.ctx, &w.acct, &w.db, &w.fs, &w.remote)
        .await
        .unwrap();
    assert_eq!(w.remote.download_calls(), 2, "the transfer resumes");
    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"new-version".to_vec())
    );
    assert!(
        !w.fs.all_recoverable_contents().contains(&b"new-".to_vec()),
        "the partial transfer is kept as a version of the file"
    );
}

// ---- run_journaled_upload_new --------------------------------------------------------------

/// Drive already holds the reserved ID with the same bytes (an earlier attempt landed, its reply
/// was lost): the 409 is an idempotent retry, so the existing file is adopted, not a mismatch.
#[tokio::test]
async fn upload_conflict_on_a_matching_reserved_id_adopts_the_existing_file() {
    let w = World::new();
    w.fs.seed_file(rel(&["a.txt"]), b"local".to_vec());
    let p = w.plan();
    // The first ID the simulator reserves; nothing else has asked it for one yet.
    let reserved = "sim-id-1-0";
    w.remote
        .put_file(reserved, "root", "a.txt", "r9", b"local".to_vec(), t0());
    let s = w.exec(&p).await.unwrap();
    assert_eq!(s.completed_ops, 1, "{s:?}");
    let synced = w.db.get_synced_node(&w.acct, &World::id(reserved)).unwrap();
    assert_eq!(synced.unwrap().content_sha256, Some(sha256_hex(b"local")));
    assert_eq!(w.remote.all_items().len(), 1);
}

// ---- run_journaled_upload_update -----------------------------------------------------------

/// Drive got a new revision between planning and the upload: the local edit goes up as a
/// conflicted copy, and the summary counts one finished op and one conflict.
#[tokio::test]
async fn drive_change_before_an_edit_upload_counts_one_op_and_one_conflict() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"v1".to_vec(), t0());
    w.run().await.unwrap();
    w.fs.seed_file(rel(&["a.txt"]), b"local edit".to_vec());
    let p = w.plan();
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    let s = w.exec(&p).await.unwrap();
    assert_eq!((s.completed_ops, s.conflicts_recorded), (1, 1), "{s:?}");
    assert_eq!(w.conflict_kinds(), ["pre_upload_edit_conflict"]);
}

// ---- execute_plan_with_options -------------------------------------------------------------

/// An approved ransomware-guard plan ignores a raised yield signal as it ignores the slice limit
/// (#175): stopping midway would spend the approval and hold the rest again.
#[tokio::test]
async fn approved_upload_guard_runs_through_a_raised_yield_signal() {
    let w = World::new();
    w.remote.put_folder("dir-work", "root", "Work", t0());
    for i in 0..25u32 {
        w.remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &format!("doc-{i:02}.txt"),
            "r1",
            format!("content {i}").into_bytes(),
            t0(),
        );
    }
    w.run().await.unwrap();
    for i in 0..25u32 {
        w.fs.user_rename(
            &rel(&["Work", &format!("doc-{i:02}.txt")]),
            &rel(&["Work", &format!("doc-{i:02}.locked")]),
        );
    }
    w.run().await.unwrap();
    let holds = w.db.list_safety_holds(&w.acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1, "the renames are held");
    let hold_id = holds[0].id;
    SafetyGate::approve_hold(&w.db, &w.acct, hold_id, t0()).unwrap();

    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..ExecOptions::default()
    };
    let p = w.plan();
    let s = execute_plan_with_options(&w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, &opts)
        .await
        .unwrap();
    assert!(!s.yielded_for_refresh, "{s:?}");
    assert_eq!(
        w.db.get_safety_hold(hold_id).unwrap().unwrap().status,
        "executed"
    );
    let locked = w.remote.all_items();
    let locked = locked.iter().filter(|r| r.name.ends_with(".locked"));
    assert_eq!(locked.count(), 25, "every approved rename reached Drive");
}

// ---- ActiveFolderResetGuard / PendingFolderDecrementGuard ----------------------------------

/// A serial op that fails for good leaves no folder marked active for the app, but keeps the
/// failed op counted as pending in its folder: it hasn't happened, and the next cycle retries it.
#[tokio::test]
async fn failed_serial_op_clears_the_active_folder_but_keeps_it_pending() {
    use gdrox_sim::RemoteErrorKind;

    let w = World::new();
    w.remote.put_folder("dir-work", "root", "Work", t0());
    w.run().await.unwrap();
    w.fs.seed_dir(rel(&["Work", "New"]));
    let p = w.plan();
    assert!(
        p.ops
            .iter()
            .any(|op| matches!(op, PlannedOp::CreateRemoteDir { .. })),
        "{:?}",
        p.ops
    );
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    let err = w.exec(&p).await.unwrap_err();
    assert!(matches!(err, ExecError::Remote(_)), "{err:?}");
    let folders = w.ctrl.pending_folders_snapshot();
    assert_eq!(folders.active_folder_id, None, "{folders:?}");
    assert_eq!(
        folders.pending_by_folder.get(&World::id("dir-work")),
        Some(&1),
        "{folders:?}"
    );
}

/// A serial op that succeeds is no longer counted as pending in its folder.
#[tokio::test]
async fn finished_serial_op_is_no_longer_pending_in_its_folder() {
    let w = World::new();
    w.remote.put_folder("dir-work", "root", "Work", t0());
    w.run().await.unwrap();
    w.fs.seed_dir(rel(&["Work", "New"]));
    let s = w.run().await.unwrap();
    assert_eq!(s.completed_ops, 1, "{s:?}");
    let folders = w.ctrl.pending_folders_snapshot();
    assert!(folders.pending_by_folder.is_empty(), "{folders:?}");
}

// ---- execute_plan_with_options: what each op adds to the summary ---------------------------

/// One synced file per kind of local or Drive change, then the change itself: `a.txt` edited
/// here, `b.txt` renamed here, `c.txt` deleted here, `d.txt` edited here and trashed on Drive,
/// `e.txt` renamed on Drive, `f.txt` trashed on Drive, a new Google Doc, and a new local file.
async fn one_change_of_each_kind() -> (World, SyncPlan) {
    let w = World::new();
    for (id, name) in [
        ("f-a", "a.txt"),
        ("f-b", "b.txt"),
        ("f-c", "c.txt"),
        ("f-d", "d.txt"),
        ("f-e", "e.txt"),
        ("f-f", "f.txt"),
    ] {
        w.remote
            .put_file(id, "root", name, "r1", name.as_bytes().to_vec(), t0());
    }
    w.run().await.unwrap();

    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"a, edited".to_vec());
    w.fs.user_rename(&rel(&["b.txt"]), &rel(&["b2.txt"]));
    w.fs.user_delete(&rel(&["c.txt"]));
    w.fs.edit_file_in_place(&rel(&["d.txt"]), b"d, edited".to_vec());
    w.remote.mark_trashed_remotely("f-d");
    w.remote
        .put_file("f-e", "root", "e2.txt", "r1", b"e.txt".to_vec(), t0());
    w.remote.mark_trashed_remotely("f-f");
    w.remote.put_stub(
        "doc-1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    w.fs.seed_file(rel(&["n.txt"]), b"new".to_vec());

    let p = w.plan();
    let kinds: Vec<&str> = p
        .ops
        .iter()
        .map(|op| match op {
            PlannedOp::UploadUpdate { .. } => "upload_update",
            PlannedOp::MoveOrRenameRemote { .. } => "rename_remote",
            PlannedOp::TrashRemote { .. } => "trash_remote",
            PlannedOp::ResolveEditVsDelete { .. } => "edit_vs_delete",
            PlannedOp::RenameLocal { .. } => "rename_local",
            PlannedOp::HoldLocal { .. } => "hold_local",
            PlannedOp::WriteLocalStub { .. } => "stub",
            PlannedOp::UploadNew { .. } => "upload_new",
            _ => "other",
        })
        .collect();
    let mut sorted = kinds.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        [
            "edit_vs_delete",
            "hold_local",
            "rename_local",
            "rename_remote",
            "stub",
            "trash_remote",
            "upload_new",
            "upload_update"
        ],
        "{:#?}",
        p.ops
    );
    (w, p)
}

/// Each finished op counts once in `completed_ops`, whatever kind it is.
#[tokio::test]
async fn every_finished_op_counts_once() {
    let (w, p) = one_change_of_each_kind().await;
    let s = w.exec(&p).await.unwrap();
    assert_eq!(s.completed_ops, 8, "{s:?}");
    assert_eq!(s.deferred_ops, 0, "{s:?}");
    assert_eq!(s.conflicts_recorded, 1, "{s:?}");
}

/// A read-only profile writes nothing to Drive: each op that would is deferred and counted
/// once, and only the ops that change this Mac run.
#[tokio::test]
async fn read_only_profile_defers_each_drive_write_once() {
    let (w, p) = one_change_of_each_kind().await;
    let writes = w.remote.write_calls();
    let ctx = PlanContext {
        sync_mode: ProfileSyncMode::ReadOnly,
        ..w.ctx.clone()
    };
    let s = execute_plan_with_options(
        &ctx,
        &w.acct,
        &p,
        &w.db,
        &w.fs,
        &w.remote,
        &w.ctrl,
        &ExecOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(w.remote.write_calls(), writes, "no Drive writes");
    // Upload update, Drive rename, Drive trash, edit-vs-delete re-upload and new upload.
    assert_eq!(s.deferred_ops, 5, "{s:?}");
    // Local rename, hold and shortcut.
    assert_eq!(s.completed_ops, 3, "{s:?}");
}

/// Folder `N` with `N/Sub` and `N/n.txt` made here: without the op that makes `N` on Drive,
/// `N/Sub` and `N/n.txt` have no Drive parent yet, so each is deferred once.
#[tokio::test]
async fn items_under_a_folder_not_yet_on_drive_are_deferred() {
    let w = World::new();
    w.run().await.unwrap();
    w.fs.seed_dir(rel(&["N"]));
    w.fs.seed_dir(rel(&["N", "Sub"]));
    w.fs.seed_file(rel(&["N", "n.txt"]), b"new".to_vec());
    let mut p = w.plan();
    p.ops.retain(
        |op| !matches!(op, PlannedOp::CreateRemoteDir { rel_path, .. } if *rel_path == rel(&["N"])),
    );
    let mut uploads: Vec<bool> = p
        .ops
        .iter()
        .map(|op| matches!(op, PlannedOp::UploadNew { .. }))
        .collect();
    uploads.sort_unstable();
    assert_eq!(uploads, [false, true], "{:#?}", p.ops);
    let s = w.exec(&p).await.unwrap();
    assert_eq!((s.completed_ops, s.deferred_ops), (0, 2), "{s:?}");
    assert!(w.remote.all_items().is_empty(), "no Drive folder made");
}

/// Renamed here, then gone from Drive or trashed there before the rename ran: the rename waits
/// for the next cycle, counted once as deferred.
async fn rename_after_drive_change(change: impl FnOnce(&mut SyncPlan, &SimRemote)) {
    let w = World::new();
    w.remote
        .put_file("f-b", "root", "b.txt", "r1", b"B".to_vec(), t0());
    w.run().await.unwrap();
    w.fs.user_rename(&rel(&["b.txt"]), &rel(&["b2.txt"]));
    let mut p = w.plan();
    assert!(
        matches!(p.ops[..], [PlannedOp::MoveOrRenameRemote { .. }]),
        "{:#?}",
        p.ops
    );
    change(&mut p, &w.remote);
    let writes = w.remote.write_calls();
    let s = w.exec(&p).await.unwrap();
    assert_eq!((s.completed_ops, s.deferred_ops), (0, 1), "{s:?}");
    assert_eq!(w.remote.write_calls(), writes, "nothing renamed");
    assert_eq!(drive_name(&w, "f-b"), "b.txt");
}

fn drive_name(w: &World, id: &str) -> String {
    let items = w.remote.all_items();
    items.into_iter().find(|r| r.id.0 == id).unwrap().name
}

#[tokio::test]
async fn rename_of_a_file_drive_no_longer_has_is_deferred() {
    rename_after_drive_change(|p, _| {
        if let PlannedOp::MoveOrRenameRemote { file_id, .. } = &mut p.ops[0] {
            *file_id = World::id("f-gone");
        }
    })
    .await;
}

/// A move into a folder made here that isn't on Drive yet (its op hasn't run).
#[tokio::test]
async fn move_into_a_folder_not_yet_on_drive_is_deferred() {
    rename_after_drive_change(|p, _| {
        if let PlannedOp::MoveOrRenameRemote {
            new_parent_file_id,
            new_parent_rel_path,
            ..
        } = &mut p.ops[0]
        {
            *new_parent_file_id = None;
            *new_parent_rel_path = rel(&["N"]);
        }
    })
    .await;
}

#[tokio::test]
async fn rename_of_a_file_trashed_on_drive_is_deferred() {
    rename_after_drive_change(|_, r| r.mark_trashed_remotely("f-b")).await;
}

/// Deletes the Safety Gate holds still count as pending in their folder, where the app shows
/// them, even when nothing else in that folder is pending.
#[tokio::test]
async fn held_deletes_stay_pending_in_their_folder() {
    let w = World::new();
    w.remote.put_folder("dir-work", "root", "Work", t0());
    for i in 0..25u32 {
        w.remote.put_file(
            &format!("f-{i}"),
            "dir-work",
            &format!("doc-{i:02}.txt"),
            "r1",
            format!("content {i}").into_bytes(),
            t0(),
        );
    }
    w.run().await.unwrap();
    for i in 0..25u32 {
        w.fs.user_delete(&rel(&["Work", &format!("doc-{i:02}.txt")]));
    }
    let s = w.run().await.unwrap();
    assert_eq!(s.safety_held_deletes, 25, "{s:?}");
    let folders = w.ctrl.pending_folders_snapshot();
    assert_eq!(
        folders.pending_by_folder.get(&World::id("dir-work")),
        Some(&25),
        "{folders:?}"
    );
}

/// A file in a new Google Doc's place that starts with the exact shortcut this Mac would write,
/// but goes on past it, is the user's file, not a leftover of our own write (#188): it is kept
/// whole as a conflicted copy, not overwritten by the shortcut.
#[tokio::test]
async fn file_that_only_starts_with_the_shortcut_is_kept() {
    let probe = World::new();
    probe.remote.put_stub(
        "doc-1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    probe.run().await.unwrap();
    let shortcut = probe.fs.read_file(&rel(&["Notes.gdoc"])).unwrap();

    let w = World::new();
    let mut mine = shortcut.clone();
    mine.extend_from_slice(b" and my own notes");
    w.fs.seed_file(rel(&["Notes.gdoc"]), mine.clone());
    w.remote.put_stub(
        "doc-1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    w.run().await.unwrap();
    let copy = rel(&["Notes (conflicted copy, MacBook, 2026-12-04).gdoc"]);
    assert_eq!(w.fs.all_paths(), [copy.clone(), rel(&["Notes.gdoc"])]);
    assert_eq!(
        w.fs.read_file(&copy),
        Some(mine),
        "kept as a conflicted copy"
    );
    assert_eq!(w.fs.read_file(&rel(&["Notes.gdoc"])), Some(shortcut));
}

/// A small local folder merged into a same-named excluded Drive folder, with no name shared with
/// a file already there: its activity entry claims no shared names.
#[tokio::test]
async fn merge_into_an_excluded_folder_without_shared_names_reports_none() {
    let w = World::new();
    w.remote.put_folder("dir-archive", "root", "Archive", t0());
    w.remote.put_file(
        "f-old",
        "dir-archive",
        "old.txt",
        "r1",
        b"cloud copy".to_vec(),
        t0(),
    );
    w.db.set_selection_rule(&w.acct, &World::id("root"), SelectionMode::Exclude, None)
        .unwrap();
    w.fs.seed_dir(rel(&["Archive"]));
    w.fs.seed_file(rel(&["Archive", "new.txt"]), b"mac copy".to_vec());
    let p = w.plan();
    assert!(
        p.ops.iter().any(|op| matches!(
            op,
            PlannedOp::MergeIntoExcluded {
                same_name_files: 0,
                ..
            }
        )),
        "{:#?}",
        p.ops
    );
    w.exec(&p).await.unwrap();
    let merges =
        w.db.query_activity(&w.acct, None, Some("selective_merge"), None, 10)
            .unwrap();
    assert_eq!(merges.len(), 1, "{merges:?}");
    let detail = merges[0].detail.as_deref().unwrap_or_default();
    assert!(!detail.contains("share a name"), "{detail}");
}
