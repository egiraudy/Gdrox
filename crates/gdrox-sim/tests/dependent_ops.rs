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

//! #151: Drive-side changes whose ops depend on each other complete in one sync cycle.

use gdrox_core::{
    AccountId, FeedId, FileId, PlanContext, ProfileSyncMode, RelPath, StateDb, SyncController,
    TreeState, VolumeRules, execute_plan, plan,
};
use gdrox_core::{ExecOptions, execute_plan_with_options};
use gdrox_sim::{SimFs, SimRemote};
use jiff::Timestamp;

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

struct World {
    acct: AccountId,
    db: StateDb,
    fs: SimFs,
    remote: SimRemote,
    ctrl: std::sync::Arc<SyncController>,
    ctx: PlanContext,
}

impl World {
    fn new() -> Self {
        Self {
            acct: AccountId("acct-deps".into()),
            db: StateDb::open_in_memory().unwrap(),
            fs: SimFs::new(VolumeRules::macos_apfs_default()),
            remote: SimRemote::new(),
            ctrl: SyncController::new(),
            ctx: PlanContext {
                now: t0(),
                device_name: "MacBook".into(),
                account_email: "user@example.com".into(),
                volume_rules: VolumeRules::macos_apfs_default(),
                sync_mode: ProfileSyncMode::ReadWrite,
                root_folder_id: FileId("root".into()),
            },
        }
    }

    /// Indexes Drive as it is now, plans and executes one cycle; panics if the cycle errors.
    async fn cycle(&self) -> gdrox_core::ExecutionSummary {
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
        let p = plan(&self.ctx, &state);
        execute_plan(
            &self.ctx,
            &self.acct,
            &p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("cycle failed: {e}\nplan: {:#?}", p.ops))
    }

    fn paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.fs.all_paths().iter().map(|p| p.to_string()).collect();
        v.sort();
        v
    }

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.fs
            .read_file(&RelPath::new(path.split('/').map(String::from).collect()))
    }
}

/// Drive renames `OldDir` to `NewDir` and adds `NewDir/Sub/new.txt`.
#[tokio::test]
async fn renamed_folder_with_a_new_subfolder_syncs_in_one_cycle() {
    let w = World::new();
    w.remote.put_folder("d-old", "root", "OldDir", t0());
    w.remote
        .put_file("f-a", "d-old", "a.txt", "r1", b"a".to_vec(), t0());
    w.cycle().await;

    w.remote.put_folder("d-old", "root", "NewDir", t0());
    w.remote.put_folder("d-sub", "d-old", "Sub", t0());
    w.remote
        .put_file("f-new", "d-sub", "new.txt", "r1", b"n".to_vec(), t0());
    let s = w.cycle().await;

    assert_eq!(
        w.paths(),
        ["NewDir", "NewDir/Sub", "NewDir/Sub/new.txt", "NewDir/a.txt"],
        "{s:?}"
    );
}

/// Drive trashes `A.txt` and renames `B.txt` to `A.txt`.
#[tokio::test]
async fn rename_into_a_name_freed_by_a_delete_syncs_in_one_cycle() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "A.txt", "r1", b"old A".to_vec(), t0());
    w.remote
        .put_file("f-b", "root", "B.txt", "r1", b"B".to_vec(), t0());
    w.cycle().await;

    w.remote.mark_trashed_remotely("f-a");
    w.remote
        .put_file("f-b", "root", "A.txt", "r1", b"B".to_vec(), t0());
    let s = w.cycle().await;

    assert_eq!(w.paths(), ["A.txt"], "{s:?}");
    assert_eq!(w.read("A.txt"), Some(b"B".to_vec()));
    assert_eq!(
        w.db.list_held_items(&w.acct).unwrap().len(),
        1,
        "old A is held"
    );
}

/// Drive renames folder `P` to `P2` and the file inside it from `c.txt` to `c2.txt`.
#[tokio::test]
async fn parent_and_child_renamed_together_sync_in_one_cycle() {
    let w = World::new();
    w.remote.put_folder("d-p", "root", "P", t0());
    w.remote
        .put_file("f-c", "d-p", "c.txt", "r1", b"c".to_vec(), t0());
    w.cycle().await;

    w.remote.put_folder("d-p", "root", "P2", t0());
    w.remote
        .put_file("f-c", "d-p", "c2.txt", "r1", b"c".to_vec(), t0());
    let s = w.cycle().await;

    assert_eq!(w.paths(), ["P2", "P2/c2.txt"], "{s:?}");
}

fn rel(path: &str) -> RelPath {
    RelPath::new(path.split('/').map(String::from).collect())
}

/// Path of the one local item whose name contains "conflicted copy" and starts with `stem`.
fn conflicted(w: &World, stem: &str) -> String {
    let hits: Vec<String> = w
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(stem) && p.contains("conflicted copy") && !p.contains('/'))
        .collect();
    assert_eq!(hits.len(), 1, "{:?}", w.paths());
    hits[0].clone()
}

/// A new Google Doc on Drive named `Notes` (its local stub is `Notes.gdoc`) meets a new real
/// `Notes.gdoc` file on this Mac. Drive keeps the name: the local file moves to a conflicted copy
/// in the same cycle, nothing is lost, and the copy uploads on the next cycle.
#[tokio::test]
async fn new_drive_doc_and_new_local_gdoc_file_both_survive() {
    let w = World::new();
    w.cycle().await;
    w.remote.put_stub(
        "doc-1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    w.fs.seed_file(rel("Notes.gdoc"), b"my own bytes".to_vec());
    let s = w.cycle().await;

    assert_eq!(s.conflicts_recorded, 1, "{s:?}");
    let copy = conflicted(&w, "Notes");
    assert_eq!(w.read(&copy), Some(b"my own bytes".to_vec()));
    assert_ne!(
        w.read("Notes.gdoc"),
        Some(b"my own bytes".to_vec()),
        "the stub took the name"
    );
    assert_eq!(w.paths().len(), 2, "{:?}", w.paths());

    w.cycle().await;
    let names: Vec<String> = w
        .remote
        .all_items()
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert!(names.contains(&copy), "the copy is uploaded: {names:?}");
}

/// A new Drive folder `X` meets a new local file `X`, and a new Drive file `Y` meets a new local
/// folder `Y`. Drive keeps both names, both local items move to conflicted copies in the same
/// cycle with their contents, and they upload on the next cycle.
#[tokio::test]
async fn new_file_versus_new_folder_with_the_same_name_both_survive() {
    let w = World::new();
    w.cycle().await;
    w.remote.put_folder("d-x", "root", "X", t0());
    w.remote
        .put_file("f-in-x", "d-x", "inner.txt", "r1", b"i".to_vec(), t0());
    w.remote
        .put_file("f-y", "root", "Y", "r1", b"drive Y".to_vec(), t0());
    w.fs.seed_file(rel("X"), b"local X".to_vec());
    w.fs.seed_dir(rel("Y"));
    w.fs.seed_file(rel("Y/local.txt"), b"l".to_vec());
    let s = w.cycle().await;

    assert_eq!(s.conflicts_recorded, 2, "{s:?} {:?}", w.paths());
    assert_eq!(w.read("X/inner.txt"), Some(b"i".to_vec()));
    assert_eq!(w.read("Y"), Some(b"drive Y".to_vec()));
    let x_copy = conflicted(&w, "X");
    let y_copy = conflicted(&w, "Y");
    assert_eq!(w.read(&x_copy), Some(b"local X".to_vec()));
    assert_eq!(w.read(&format!("{y_copy}/local.txt")), Some(b"l".to_vec()));

    w.cycle().await;
    let names: Vec<String> = w
        .remote
        .all_items()
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert!(
        names.contains(&x_copy) && names.contains(&y_copy),
        "{names:?}"
    );
    assert!(names.contains(&"local.txt".to_string()), "{names:?}");
}

/// A local file created at a new Drive folder's path after the scan is never taken for the
/// folder: that cycle defers the folder, and the next one keeps the file as a conflicted copy.
#[tokio::test]
async fn a_file_created_after_the_scan_is_not_taken_for_a_new_folder() {
    let w = World::new();
    w.cycle().await;
    w.remote.put_folder("d-x", "root", "X", t0());
    for item in w.remote.all_items() {
        w.db.upsert_remote_node(&w.acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 1),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    w.fs.seed_file(rel("X"), b"late".to_vec());
    execute_plan(&w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, None)
        .await
        .unwrap();
    assert_eq!(w.read("X"), Some(b"late".to_vec()), "the file is untouched");
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("d-x".into()))
            .unwrap()
            .is_none()
    );

    w.cycle().await;
    assert_eq!(w.read(&conflicted(&w, "X")), Some(b"late".to_vec()));
    assert!(w.paths().contains(&"X".to_string()));
}

/// #168: a second edit-vs-edit conflict on the same file on the same day gets its own
/// conflicted-copy name instead of failing the cycle on the first copy's name.
#[tokio::test]
async fn two_conflicts_on_one_file_on_one_day_keep_both_copies() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"v1".to_vec(), t0());
    w.cycle().await;
    assert_eq!(w.read("a.txt"), Some(b"v1".to_vec()));

    for (round, (local, drive, rev)) in [("local 1", "drive 2", "r2"), ("local 2", "drive 3", "r3")]
        .into_iter()
        .enumerate()
    {
        w.fs.edit_file_in_place(&rel("a.txt"), local.as_bytes().to_vec());
        w.remote
            .put_file("f-a", "root", "a.txt", rev, drive.as_bytes().to_vec(), t0());
        let s = w.cycle().await;
        assert_eq!(
            s.conflicts_recorded,
            1,
            "round {round}: {s:?} {:?}",
            w.paths()
        );
        assert_eq!(w.read("a.txt"), Some(drive.as_bytes().to_vec()));
        w.cycle().await; // uploads the copy
    }

    let copies: Vec<String> = w
        .paths()
        .into_iter()
        .filter(|p| p.contains("conflicted copy"))
        .collect();
    assert_eq!(copies.len(), 2, "{copies:?}");
    let contents: Vec<Vec<u8>> = copies.iter().map(|p| w.read(p).unwrap()).collect();
    assert!(contents.contains(&b"local 1".to_vec()) && contents.contains(&b"local 2".to_vec()));
    assert!(copies.iter().any(|p| p.contains(", 2)")), "{copies:?}");
}

/// #170: a crash in the middle of untangling a rename cycle leaves a synced file under its
/// `.gdrox-cycle-*` temporary name. The next cycle puts it where Drive says, and never pushes
/// the temporary name to Drive.
#[tokio::test]
async fn a_leftover_cycle_temp_name_is_finished_not_uploaded() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("f-b", "root", "b.txt", "r1", b"B".to_vec(), t0());
    w.cycle().await;

    // Drive swaps the names; the crash came right after a.txt moved to its temp name.
    w.remote
        .put_file("f-a", "root", "b.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("f-b", "root", "a.txt", "r1", b"B".to_vec(), t0());
    w.fs.user_rename(&rel("a.txt"), &rel(".gdrox-cycle-0-f-a"));
    w.cycle().await;
    w.cycle().await;

    assert_eq!(w.paths(), vec!["a.txt", "b.txt"], "{:?}", w.paths());
    assert_eq!(w.read("a.txt"), Some(b"B".to_vec()));
    assert_eq!(w.read("b.txt"), Some(b"A".to_vec()));
    let names: Vec<String> = w
        .remote
        .all_items()
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with(".gdrox-cycle-")),
        "{names:?}"
    );
}

/// #170: same, with no change on Drive: the file goes back to its agreed name.
#[tokio::test]
async fn a_leftover_cycle_temp_name_goes_back_when_drive_is_unchanged() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;
    w.fs.user_rename(&rel("a.txt"), &rel(".gdrox-cycle-2-f-a"));
    w.cycle().await;
    w.cycle().await;

    assert_eq!(w.paths(), vec!["a.txt"], "{:?}", w.paths());
    let names: Vec<String> = w
        .remote
        .all_items()
        .iter()
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(names, vec!["a.txt"]);
}

/// #170: a temp name with no synced file behind it (its row lost) is never uploaded.
#[tokio::test]
async fn an_unsynced_cycle_temp_file_is_not_uploaded() {
    let w = World::new();
    w.cycle().await;
    w.fs.seed_file(rel(".gdrox-cycle-1-gone"), b"x".to_vec());
    w.cycle().await;
    assert!(
        w.remote
            .all_items()
            .iter()
            .all(|r| !r.name.starts_with(".gdrox-cycle-"))
    );
    assert_eq!(
        w.read(".gdrox-cycle-1-gone"),
        Some(b"x".to_vec()),
        "left alone, not deleted"
    );
}

/// #172: a file renamed on this Mac and, after the plan was made, renamed on Drive too. The
/// planned Drive rename must not overwrite Drive's newer name: it is deferred, and the next
/// cycle applies the spec's rule (Drive wins, the local file follows).
#[tokio::test]
async fn a_drive_rename_after_planning_is_not_overwritten() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename(&rel("a.txt"), &rel("mine.txt"));
    for item in w.remote.all_items() {
        w.db.upsert_remote_node(&w.acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 1),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    // Someone renames it on Drive between the pull and the run.
    w.remote
        .put_file("f-a", "root", "theirs.txt", "r1", b"A".to_vec(), t0());
    let s = execute_plan(&w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, None)
        .await
        .unwrap();
    assert!(s.deferred_ops >= 1, "{s:?}");
    let name = |w: &World| {
        w.remote
            .all_items()
            .into_iter()
            .find(|r| r.id.0 == "f-a")
            .unwrap()
            .name
    };
    assert_eq!(name(&w), "theirs.txt", "Drive's newer name is kept");

    w.cycle().await;
    assert_eq!(name(&w), "theirs.txt");
    assert_eq!(
        w.paths(),
        vec!["theirs.txt"],
        "the local file follows Drive"
    );
}

/// #172: same, when Drive moves the file to another folder after the plan was made.
#[tokio::test]
async fn a_drive_move_after_planning_is_not_overwritten() {
    let w = World::new();
    w.remote.put_folder("d-x", "root", "X", t0());
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename(&rel("a.txt"), &rel("mine.txt"));
    for item in w.remote.all_items() {
        w.db.upsert_remote_node(&w.acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 1),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    w.remote
        .put_file("f-a", "d-x", "a.txt", "r1", b"A".to_vec(), t0());
    execute_plan(&w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, None)
        .await
        .unwrap();
    w.cycle().await;

    let item = w
        .remote
        .all_items()
        .into_iter()
        .find(|r| r.id.0 == "f-a")
        .unwrap();
    assert_eq!(
        (item.parent_id.unwrap().0, item.name),
        ("d-x".into(), "a.txt".into())
    );
    assert!(
        w.paths().contains(&"X/a.txt".to_string()),
        "{:?}",
        w.paths()
    );
}

/// #173: a file deleted on this Mac while it was edited on Drive. The edit wins and the file
/// comes back, with one edit-vs-delete conflict whose "Delete again" moves it to Drive Trash.
#[tokio::test]
async fn local_delete_vs_drive_edit_restores_with_a_conflict() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;

    w.fs.user_delete(&rel("a.txt"));
    w.remote
        .put_file("f-a", "root", "a.txt", "r2", b"A edited".to_vec(), t0());
    w.cycle().await;
    assert_eq!(
        w.read("a.txt").as_deref(),
        Some(&b"A edited"[..]),
        "edit wins"
    );
    let open = w.db.list_conflicts(&w.acct, Some("open")).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].kind, "edit_vs_delete");

    // A quiet cycle records nothing more.
    w.cycle().await;
    assert_eq!(w.db.list_conflicts(&w.acct, Some("open")).unwrap().len(), 1);

    gdrox_core::resolve_conflict(
        &w.acct,
        open[0].id,
        gdrox_core::ConflictResolution::DeleteAgain,
        ProfileSyncMode::ReadWrite,
        gdrox_core::SafetyPreconditions::default(),
        t0(),
        &w.db,
        &w.fs,
        &w.remote,
    )
    .await
    .unwrap();
    assert!(w.read("a.txt").is_none());
    let item = w
        .remote
        .all_items()
        .into_iter()
        .find(|r| r.id.0 == "f-a")
        .unwrap();
    assert!(item.trashed, "Delete again moves it to Drive Trash");
    w.cycle().await;
    assert!(w.read("a.txt").is_none(), "stays deleted");
}

/// #173: deleted on this Mac with no Drive edit, in Read Only mode: restored, but that's not
/// a conflict (nothing to choose; the restore note explains it).
#[tokio::test]
async fn read_only_restore_without_a_drive_edit_is_not_a_conflict() {
    let mut w = World::new();
    w.ctx.sync_mode = ProfileSyncMode::ReadOnly;
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;
    w.fs.user_delete(&rel("a.txt"));
    w.cycle().await;
    assert_eq!(w.read("a.txt").as_deref(), Some(&b"A"[..]));
    assert!(
        w.db.list_conflicts(&w.acct, Some("open"))
            .unwrap()
            .is_empty()
    );
}

/// #173: in Write Mode, a deleted file that isn't yours to trash and wasn't edited on Drive is
/// restored without a conflict: only a Drive edit makes it one.
#[tokio::test]
async fn restore_of_an_unedited_file_not_yours_is_not_a_conflict() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote.mark_not_owned("f-a");
    w.cycle().await;
    w.fs.user_delete(&rel("a.txt"));
    w.cycle().await;
    assert_eq!(w.read("a.txt").as_deref(), Some(&b"A"[..]));
    assert!(
        w.db.list_conflicts(&w.acct, Some("open"))
            .unwrap()
            .is_empty()
    );
}

/// #186: a synced file moved into a folder created locally in the same cycle is moved on Drive
/// (same file ID), not deleted and uploaded again.
#[tokio::test]
async fn move_into_a_new_local_folder_is_a_drive_move() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;

    w.fs.seed_dir(rel("New"));
    w.fs.user_rename(
        &rel("a.txt"),
        &RelPath::new(vec!["New".into(), "a.txt".into()]),
    );
    w.cycle().await;
    w.cycle().await;

    let items = w.remote.all_items();
    let a = items.iter().find(|r| r.id.0 == "f-a").unwrap();
    assert!(!a.trashed, "moved, not trashed: {items:#?}");
    let new = items
        .iter()
        .find(|r| r.name == "New" && !r.trashed)
        .unwrap();
    assert_eq!(a.parent_id.as_ref(), Some(&new.id));
    assert_eq!(
        items
            .iter()
            .filter(|r| r.name == "a.txt" && !r.trashed)
            .count(),
        1
    );
}

/// #186: `A` renamed to `B` and a new `A` created with `c.txt`, all in one cycle: `c.txt` lands
/// in a new Drive folder `A`, and `B` keeps its contents.
#[tokio::test]
async fn folder_renamed_and_recreated_keeps_uploads_in_the_new_folder() {
    let w = World::new();
    w.remote.put_folder("d-a", "root", "A", t0());
    w.remote
        .put_file("f-b", "d-a", "b.txt", "r1", b"B".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename_tree(&rel("A"), &rel("B"));
    w.fs.seed_dir(rel("A"));
    w.fs.seed_file(
        RelPath::new(vec!["A".into(), "c.txt".into()]),
        b"C".to_vec(),
    );
    w.cycle().await;
    w.cycle().await;

    let items = w.remote.all_items();
    let live = |n: &str| items.iter().find(|r| r.name == n && !r.trashed).cloned();
    let old = items.iter().find(|r| r.id.0 == "d-a").unwrap();
    assert_eq!(old.name, "B", "{items:#?}");
    assert_eq!(live("b.txt").unwrap().parent_id.unwrap().0, "d-a");
    let new_a = live("A").expect("a new Drive folder A");
    assert_ne!(new_a.id.0, "d-a");
    assert_eq!(live("c.txt").unwrap().parent_id, Some(new_a.id));
    assert_eq!(w.paths(), ["A", "A/c.txt", "B", "B/b.txt"]);
}

/// #188 crash helpers: runs one cycle, then puts `file_id`'s synced row back as it was before,
/// as if the process died after the disk or Drive change and before the database commit.
async fn cycle_then_lose_commit(w: &World, file_id: &str) {
    let fid = FileId(file_id.into());
    let before = w.db.get_synced_node(&w.acct, &fid).unwrap();
    w.cycle().await;
    match before {
        Some(row) => {
            w.db.delete_synced_node(&w.acct, &fid).unwrap();
            w.db.upsert_synced_node(&row).unwrap();
        }
        None => {
            w.db.delete_synced_node(&w.acct, &fid).unwrap();
        }
    }
}

fn drive_name(w: &World, id: &str) -> String {
    w.remote
        .all_items()
        .into_iter()
        .find(|r| r.id.0 == id)
        .unwrap()
        .name
}

/// #188: crash after a local rename reached Drive, before the database recorded it. Later
/// renames on this Mac still reach Drive (the stale row must not make Drive "win").
#[tokio::test]
async fn crash_after_drive_rename_converges() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;
    w.fs.user_rename(&rel("a.txt"), &rel("b.txt"));
    cycle_then_lose_commit(&w, "f-a").await;
    assert_eq!(drive_name(&w, "f-a"), "b.txt");

    w.cycle().await;
    w.fs.user_rename(&rel("b.txt"), &rel("c.txt"));
    w.cycle().await;
    assert_eq!(drive_name(&w, "f-a"), "c.txt");
    assert_eq!(w.paths(), ["c.txt"]);
}

/// #188: crash after a Drive rename reached this Mac, before the database recorded it.
#[tokio::test]
async fn crash_after_local_rename_converges() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;
    w.remote
        .put_file("f-a", "root", "b.txt", "r1", b"A".to_vec(), t0());
    cycle_then_lose_commit(&w, "f-a").await;
    assert_eq!(w.paths(), ["b.txt"]);

    w.cycle().await;
    w.fs.user_rename(&rel("b.txt"), &rel("c.txt"));
    w.cycle().await;
    assert_eq!(drive_name(&w, "f-a"), "c.txt");
    assert_eq!(w.paths(), ["c.txt"]);
}

/// #188: crash after a Google Doc's shortcut file was written, before the database recorded it.
/// The shortcut must not be uploaded as a file of its own or turned into a conflict.
#[tokio::test]
async fn crash_after_stub_write_converges() {
    let w = World::new();
    w.remote.put_stub(
        "doc-1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    cycle_then_lose_commit(&w, "doc-1").await;
    assert_eq!(w.paths(), ["Notes.gdoc"]);

    w.cycle().await;
    w.cycle().await;
    assert_eq!(w.paths(), ["Notes.gdoc"]);
    assert_eq!(w.remote.all_items().len(), 1, "{:#?}", w.remote.all_items());
    assert!(
        w.db.list_conflicts(&w.acct, Some("open"))
            .unwrap()
            .is_empty()
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("doc-1".into()))
            .unwrap()
            .is_some()
    );
}

/// #188: crash after a file was moved to Holding (Drive trashed it), before it was recorded.
/// Recovery records it, so it is listed, restorable and expires like any held item.
#[tokio::test]
async fn crash_after_hold_is_recorded_by_recovery() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.cycle().await;
    w.remote.mark_trashed_remotely("f-a");
    for item in w.remote.all_items() {
        w.db.upsert_remote_node(&w.acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 1),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    let opts = gdrox_core::ExecOptions {
        crash_at: Some(gdrox_core::CrashPoint::AfterHoldBeforeDbCommit),
        ..Default::default()
    };
    let crashed = gdrox_core::execute_plan_with_options(
        &w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, &opts,
    )
    .await;
    assert!(crashed.is_err(), "{crashed:?}");
    assert!(w.paths().is_empty(), "the file is in Holding");
    assert!(
        w.db.list_held_items(&w.acct).unwrap().is_empty(),
        "not recorded yet"
    );

    gdrox_core::recover_on_launch(&w.ctx, &w.acct, &w.db, &w.fs, &w.remote)
        .await
        .unwrap();
    let held = w.db.list_held_items(&w.acct).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].original_rel_path, rel("a.txt"));
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("f-a".into()))
            .unwrap()
            .is_none()
    );

    // Recovery again changes nothing, and the next cycle is quiet.
    gdrox_core::recover_on_launch(&w.ctx, &w.acct, &w.db, &w.fs, &w.remote)
        .await
        .unwrap();
    assert_eq!(w.db.list_held_items(&w.acct).unwrap().len(), 1);
    w.cycle().await;
    assert!(w.paths().is_empty());
}

/// #188: a shortcut rewrite whose swap fails leaves no staged temp file, and the next cycle
/// finishes it.
#[tokio::test]
async fn failed_stub_swap_leaves_no_temp_file() {
    let w = World::new();
    w.remote.put_stub(
        "doc-1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    cycle_then_lose_commit(&w, "doc-1").await;
    w.fs.inject_partial_on_next_replace();
    let s = w.cycle().await;
    assert!(s.deferred_ops >= 1, "{s:?}");
    assert_eq!(w.fs.staged_count(), 0);
    w.cycle().await;
    assert_eq!(w.paths(), ["Notes.gdoc"]);
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("doc-1".into()))
            .unwrap()
            .is_some()
    );
}

/// #192: a file deleted here whose bytes reappear elsewhere under a new inode (copy then delete,
/// another volume) is the same Drive file moved, not a trash plus a fresh upload.
#[tokio::test]
async fn same_bytes_under_a_new_inode_are_a_drive_move() {
    let w = World::new();
    w.remote.put_folder("d-docs", "root", "Docs", t0());
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"unique bytes".to_vec(), t0());
    w.cycle().await;

    w.fs.user_delete(&rel("a.txt"));
    w.fs.seed_file(
        RelPath::new(vec!["Docs".into(), "b.txt".into()]),
        b"unique bytes".to_vec(),
    );
    w.cycle().await;

    let items = w.remote.all_items();
    let a = items.iter().find(|r| r.id.0 == "f-a").unwrap();
    assert!(!a.trashed, "moved, not trashed: {items:#?}");
    assert_eq!(a.name, "b.txt");
    assert_eq!(a.parent_id.as_ref().map(|p| p.0.as_str()), Some("d-docs"));
    let live_files = items
        .iter()
        .filter(|r| !r.trashed && r.mime_type != gdrox_core::stubs::FOLDER_MIME_TYPE)
        .count();
    assert_eq!(live_files, 1, "no extra upload: {items:#?}");
    // Settled: a second cycle changes nothing.
    assert_eq!(w.cycle().await.completed_ops, 0);
}

/// #192: two new files with the deleted file's bytes: no guessing, trash plus uploads.
#[tokio::test]
async fn two_identical_candidates_fall_back_to_trash_and_upload() {
    let w = World::new();
    w.remote
        .put_file("f-a", "root", "a.txt", "r1", b"unique bytes".to_vec(), t0());
    w.cycle().await;

    w.fs.user_delete(&rel("a.txt"));
    w.fs.seed_file(rel("b.txt"), b"unique bytes".to_vec());
    w.fs.seed_file(rel("c.txt"), b"unique bytes".to_vec());
    w.cycle().await;

    let items = w.remote.all_items();
    assert!(items.iter().find(|r| r.id.0 == "f-a").unwrap().trashed);
    let live: Vec<_> = items
        .iter()
        .filter(|r| !r.trashed)
        .map(|r| &r.name)
        .collect();
    assert_eq!(live.len(), 2, "{live:?}");
}

/// #248: an ignored backup (`report.pdf~`) holding the deleted file's bytes is not where the
/// file went: Drive keeps its name, and the backup never reaches Drive.
#[tokio::test]
async fn deleted_file_is_not_matched_to_an_ignored_backup() {
    let w = World::new();
    w.remote
        .put_file("f", "root", "report.pdf", "r1", b"pdf bytes".to_vec(), t0());
    w.cycle().await;

    w.fs.seed_file(rel("report.pdf~"), b"pdf bytes".to_vec());
    w.fs.user_delete(&rel("report.pdf"));
    w.cycle().await;

    let items = w.remote.all_items();
    assert!(
        items.iter().all(|r| r.name != "report.pdf~"),
        "the backup's name reached Drive: {items:#?}"
    );
    let f = items.iter().find(|r| r.id.0 == "f").unwrap();
    assert_eq!(f.name, "report.pdf");
    assert!(f.trashed, "deleted here, so trashed on Drive: {items:#?}");
}

/// #248: an ignored backup with the same bytes doesn't make a real move ambiguous.
#[tokio::test]
async fn ignored_backup_does_not_hide_a_real_move() {
    let w = World::new();
    w.remote.put_folder("d-docs", "root", "Docs", t0());
    w.remote
        .put_file("f", "root", "report.pdf", "r1", b"pdf bytes".to_vec(), t0());
    w.cycle().await;

    w.fs.seed_file(rel("report.pdf~"), b"pdf bytes".to_vec());
    w.fs.user_delete(&rel("report.pdf"));
    w.fs.seed_file(
        RelPath::new(vec!["Docs".into(), "report.pdf".into()]),
        b"pdf bytes".to_vec(),
    );
    w.cycle().await;

    let items = w.remote.all_items();
    let f = items.iter().find(|r| r.id.0 == "f").unwrap();
    assert!(!f.trashed, "moved, not trashed: {items:#?}");
    assert_eq!(f.parent_id.as_ref().map(|p| p.0.as_str()), Some("d-docs"));
    assert_eq!(f.name, "report.pdf");
    let live_files = items
        .iter()
        .filter(|r| !r.trashed && r.mime_type != gdrox_core::stubs::FOLDER_MIME_TYPE)
        .count();
    assert_eq!(live_files, 1, "no extra upload: {items:#?}");
}

/// #193: a package (`Report.pages`) edited, added to and trimmed here goes to Drive in one
/// slice, even when the slice budget is used up after the first op: someone opening it
/// elsewhere never sees it half updated.
#[tokio::test]
async fn package_changes_never_straddle_a_slice() {
    let w = World::new();
    w.remote.put_folder("d-pkg", "root", "Report.pages", t0());
    w.remote.put_folder("d-data", "d-pkg", "Data", t0());
    w.remote
        .put_file("f-index", "d-pkg", "Index.xml", "r1", b"v1".to_vec(), t0());
    w.remote.put_file(
        "f-prev",
        "d-pkg",
        "preview.jpg",
        "r1",
        b"jpg".to_vec(),
        t0(),
    );
    w.remote
        .put_file("f-x", "d-pkg", "x.txt", "r1", b"x".to_vec(), t0());
    w.remote
        .put_file("f-y", "d-pkg", "y.txt", "r1", b"y".to_vec(), t0());
    w.cycle().await;

    let pkg = |p: &[&str]| {
        let mut segs = vec!["Report.pages".to_string()];
        segs.extend(p.iter().map(|s| s.to_string()));
        RelPath::new(segs)
    };
    w.fs.seed_file(pkg(&["Index.xml"]), b"v2 edited".to_vec());
    w.fs.seed_file(pkg(&["Data", "new.png"]), b"png".to_vec());
    w.fs.user_delete(&pkg(&["preview.jpg"]));
    // Renames go to Drive one op at a time, outside the transfer batches.
    w.fs.user_rename(&pkg(&["x.txt"]), &pkg(&["x2.txt"]));
    w.fs.user_rename(&pkg(&["y.txt"]), &pkg(&["y2.txt"]));
    // Drive work outside the package, so the slice has somewhere to stop.
    w.remote
        .put_file("f-out", "root", "outside.txt", "r1", b"out".to_vec(), t0());

    for item in w.remote.all_items() {
        w.db.upsert_remote_node(&w.acct, &FeedId::MyDrive, &item, None)
            .unwrap();
    }
    let state = TreeState {
        detached_local_ids: Default::default(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 1),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    let opts = ExecOptions {
        yield_after: Some(std::time::Duration::ZERO),
        ..ExecOptions::default()
    };
    execute_plan_with_options(&w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, &opts)
        .await
        .unwrap();

    let items = w.remote.all_items();
    let trashed = items.iter().find(|r| r.id.0 == "f-prev").unwrap().trashed;
    let edited = items
        .iter()
        .find(|r| r.id.0 == "f-index")
        .is_some_and(|r| r.size == Some(9));
    let added = items.iter().any(|r| r.name == "new.png" && !r.trashed);
    let renamed = |id: &str, to: &str| items.iter().any(|r| r.id.0 == id && r.name == to);
    let (rx, ry) = (renamed("f-x", "x2.txt"), renamed("f-y", "y2.txt"));
    let done = [trashed, edited, added, rx, ry];
    assert!(
        done.iter().all(|d| *d) || done.iter().all(|d| !*d),
        "package half applied: trash/edit/add/rename x/rename y = {done:?}\nplan: {:#?}",
        p.ops
    );
}
