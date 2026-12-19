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

//! #244: Drive renames a synced item and creates a new item under the old name in the same pass.
//! The new item must not take over the local entry the renamed item still owns.

use gdrox_core::{
    AccountId, ExecError, ExecutionSummary, FeedId, FileId, PlanContext, PlannedOp,
    ProfileSyncMode, RelPath, SafetyGate, StateDb, SyncController, SyncPlan, TreeState,
    VolumeRules, execute_plan, name_key, plan,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

fn t0() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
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

    async fn cycle(&mut self) -> Result<SyncPlan, ExecError> {
        self.cycle_with_summary().await.map(|(p, _)| p)
    }

    async fn cycle_with_summary(&mut self) -> Result<(SyncPlan, ExecutionSummary), ExecError> {
        self.ctx.now += SignedDuration::from_secs(60);
        let p = self.plan();
        let summary = self.execute(&p).await?;
        Ok((p, summary))
    }

    async fn execute(&self, p: &SyncPlan) -> Result<ExecutionSummary, ExecError> {
        execute_plan(
            &self.ctx,
            &self.acct,
            p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            None,
        )
        .await
    }

    /// Runs cycles until a plan is empty; every cycle must succeed.
    async fn converge(&mut self) {
        for i in 0..5 {
            let p = self
                .cycle()
                .await
                .unwrap_or_else(|e| panic!("cycle {i} failed: {e:?}"));
            if p.ops.is_empty() {
                return;
            }
        }
        panic!(
            "no convergence after 5 cycles; next plan: {:?}",
            self.plan().ops
        );
    }

    fn paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.fs.all_paths().iter().map(|p| p.to_string()).collect();
        v.sort();
        v
    }

    fn open_conflicts(&self) -> usize {
        self.db
            .list_conflicts(&self.acct, Some("open"))
            .unwrap()
            .len()
    }
}

/// The bytes of every local file.
fn contents(w: &World) -> Vec<Vec<u8>> {
    w.paths()
        .iter()
        .filter_map(|p| w.fs.read_file(&rel(&p.split('/').collect::<Vec<_>>())))
        .collect()
}

#[tokio::test]
async fn folder_renamed_on_drive_and_a_new_folder_takes_its_old_name() {
    let mut w = World::new();
    w.remote.put_folder("f1", "root", "A", t0());
    w.remote
        .put_file("x", "f1", "x.txt", "r1", b"x".to_vec(), t0());
    w.converge().await;

    w.remote.put_folder("f1", "root", "B", t0());
    w.remote.put_folder("f2", "root", "A", t0());
    // First cycle: the new folder waits (counted as deferred) while f1 is renamed out of the way.
    let (_, first) = w.cycle_with_summary().await.unwrap();
    assert_eq!(first.deferred_ops, 1);
    assert_eq!(w.paths(), ["B", "B/x.txt"]);
    w.converge().await;

    assert_eq!(w.paths(), ["A", "B", "B/x.txt"]);
    assert_eq!(w.fs.read_file(&rel(&["B", "x.txt"])).unwrap(), b"x");
    assert_eq!(w.open_conflicts(), 0);
    let synced = w.db.list_synced_nodes(&w.acct).unwrap();
    assert_eq!(synced.len(), 3, "f1, f2 and x each own one local entry");
    let f1 = synced.iter().find(|s| s.file_id.0 == "f1").unwrap();
    assert_eq!(f1.agreed_local_name, "B");
}

#[tokio::test]
async fn new_folder_under_the_reused_name_keeps_its_contents_on_drive() {
    let mut w = World::new();
    w.remote.put_folder("f1", "root", "A", t0());
    w.remote
        .put_file("x", "f1", "x.txt", "r1", b"x".to_vec(), t0());
    w.converge().await;

    w.remote.put_folder("f1", "root", "B", t0());
    w.remote.put_folder("f2", "root", "A", t0());
    w.remote.put_folder("sub", "f2", "S", t0());
    w.remote
        .put_file("y", "sub", "y.txt", "r1", b"y".to_vec(), t0());
    // First cycle: the new folder, S inside it and y.txt inside S all wait for the rename.
    let (_, first) = w.cycle_with_summary().await.unwrap();
    assert_eq!(first.deferred_ops, 3);
    w.converge().await;

    assert_eq!(w.paths(), ["A", "A/S", "A/S/y.txt", "B", "B/x.txt"]);
    let parent_of = |id: &str| {
        w.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == id)
            .and_then(|i| i.parent_id)
            .map(|p| p.0)
    };
    assert_eq!(
        parent_of("sub").as_deref(),
        Some("f2"),
        "S never moves on Drive"
    );
    assert_eq!(parent_of("y").as_deref(), Some("sub"));
    assert_eq!(w.open_conflicts(), 0);
}

#[tokio::test]
async fn file_renamed_on_drive_and_a_new_file_with_same_bytes_takes_its_old_name() {
    let mut w = World::new();
    w.remote
        .put_file("f1", "root", "a.txt", "r1", b"same".to_vec(), t0());
    w.converge().await;

    w.remote
        .put_file("f1", "root", "b.txt", "r1", b"same".to_vec(), t0());
    w.remote
        .put_file("f2", "root", "a.txt", "r1", b"same".to_vec(), t0());
    w.converge().await;

    assert_eq!(w.paths(), ["a.txt", "b.txt"]);
    assert_eq!(w.open_conflicts(), 0);
    let synced = w.db.list_synced_nodes(&w.acct).unwrap();
    let name_of = |id: &str| {
        synced
            .iter()
            .find(|s| s.file_id.0 == id)
            .map(|s| s.agreed_local_name.clone())
    };
    assert_eq!(name_of("f1").as_deref(), Some("b.txt"));
    assert_eq!(name_of("f2").as_deref(), Some("a.txt"));
    assert_ne!(
        synced[0].local_file_id, synced[1].local_file_id,
        "two Drive files must not share one local file"
    );
}

#[tokio::test]
async fn file_renamed_on_drive_and_a_new_file_with_other_bytes_takes_its_old_name() {
    let mut w = World::new();
    w.remote
        .put_file("f1", "root", "a.txt", "r1", b"old".to_vec(), t0());
    w.converge().await;

    w.remote
        .put_file("f1", "root", "b.txt", "r1", b"old".to_vec(), t0());
    w.remote
        .put_file("f2", "root", "a.txt", "r1", b"new".to_vec(), t0());
    w.converge().await;

    assert_eq!(w.paths(), ["a.txt", "b.txt"]);
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"new");
    assert_eq!(w.fs.read_file(&rel(&["b.txt"])).unwrap(), b"old");
    assert_eq!(w.open_conflicts(), 0, "a rename is not a conflict");
}

/// The renamed item's new name is taken by an unsynced local file, so its rename waits. The new
/// item under the old name waits too, instead of failing every cycle on the occupied path.
#[tokio::test]
async fn new_file_waits_while_the_renamed_files_new_name_is_taken_locally() {
    let mut w = World::new();
    w.remote
        .put_file("f1", "root", "a.txt", "r1", b"old".to_vec(), t0());
    w.converge().await;

    w.fs.seed_file(rel(&["b.txt"]), b"mine".to_vec());
    w.remote
        .put_file("f1", "root", "b.txt", "r1", b"old".to_vec(), t0());
    w.remote
        .put_file("f2", "root", "a.txt", "r1", b"new".to_vec(), t0());
    // First cycle: the rename and the new file's download wait.
    let (_, first) = w.cycle_with_summary().await.unwrap();
    assert_eq!(first.deferred_ops, 2);
    w.converge().await;

    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"new");
    assert!(
        contents(&w).contains(&b"old".to_vec()),
        "the renamed file is kept"
    );
    assert!(
        contents(&w).contains(&b"mine".to_vec()),
        "the local file is kept"
    );
}

#[tokio::test]
async fn new_doc_waits_while_the_renamed_docs_new_name_is_taken_locally() {
    let mut w = World::new();
    let doc = "application/vnd.google-apps.document";
    w.remote.put_stub("d1", "root", "Doc", doc, None, t0());
    w.converge().await;

    w.fs.seed_file(rel(&["Doc2.gdoc"]), b"mine".to_vec());
    w.remote.put_stub("d1", "root", "Doc2", doc, None, t0());
    w.remote.put_stub("d2", "root", "Doc", doc, None, t0());
    // First cycle: the rename, d1's rewrite and d2's write wait.
    let (_, first) = w.cycle_with_summary().await.unwrap();
    assert_eq!(first.deferred_ops, 3);
    w.converge().await;

    let synced = w.db.list_synced_nodes(&w.acct).unwrap();
    assert!(synced.iter().any(|s| s.file_id.0 == "d1"));
    assert!(synced.iter().any(|s| s.file_id.0 == "d2"));
    assert!(
        contents(&w).contains(&b"mine".to_vec()),
        "the local file is kept"
    );
}

/// #273: a Doc renamed on Drive to a name an unsynced local file already has must not overwrite
/// that file while its own local rename waits.
#[tokio::test]
async fn doc_renamed_on_drive_never_overwrites_a_local_file_with_its_new_name() {
    let mut w = World::new();
    let doc = "application/vnd.google-apps.document";
    w.remote.put_stub("d1", "root", "Doc", doc, None, t0());
    w.converge().await;

    w.fs.seed_file(rel(&["Doc2.gdoc"]), b"mine".to_vec());
    w.remote.put_stub("d1", "root", "Doc2", doc, None, t0());
    // First cycle: the rename and the shortcut rewrite wait; the local file is untouched.
    let (_, first) = w.cycle_with_summary().await.unwrap();
    assert_eq!(first.deferred_ops, 2);
    assert_eq!(w.fs.read_file(&rel(&["Doc2.gdoc"])).unwrap(), b"mine");
    w.converge().await;
    assert!(
        contents(&w).contains(&b"mine".to_vec()),
        "the local file is kept"
    );
}

/// #273's check still lets a shortcut rewritten as a new file at its own place be repaired.
#[tokio::test]
async fn doc_shortcut_rewritten_as_a_new_file_is_still_repaired() {
    let mut w = World::new();
    let doc = "application/vnd.google-apps.document";
    w.remote.put_stub("d1", "root", "Doc", doc, None, t0());
    w.converge().await;

    w.fs.user_delete(&rel(&["Doc.gdoc"]));
    w.fs.seed_file(rel(&["Doc.gdoc"]), b"{\"edited\":true}".to_vec());
    w.converge().await;

    let head = w.fs.read_file(&rel(&["Doc.gdoc"])).unwrap();
    assert!(String::from_utf8_lossy(&head).contains("\"doc_id\": \"d1\""));
}

/// A file appears at a new folder's path after the plan was made: the folder and everything
/// planned inside it wait, and the next plan moves the file to a conflicted copy (#151, #244).
#[tokio::test]
async fn file_appearing_at_a_new_folders_path_defers_the_folder_and_its_contents() {
    let mut w = World::new();
    w.converge().await;
    w.remote.put_folder("n", "root", "N", t0());
    w.remote.put_folder("s", "n", "S", t0());
    w.remote
        .put_file("y", "s", "y.txt", "r1", b"y".to_vec(), t0());

    w.ctx.now += SignedDuration::from_secs(60);
    let p = w.plan();
    w.fs.seed_file(rel(&["N"]), b"mine".to_vec());
    let first = w.execute(&p).await.unwrap();
    assert_eq!(first.deferred_ops, 3, "N, S and y.txt wait");
    assert_eq!(w.paths(), ["N"]);

    w.converge().await;
    assert!(w.paths().contains(&"N/S/y.txt".to_string()));
    assert!(
        contents(&w).contains(&b"mine".to_vec()),
        "the local file is kept"
    );
}

/// #274: a new file whose path stays occupied (the trashed folder there waits in the Safety Gate)
/// is not downloaded again every cycle while it waits, and is installed once the path is free.
#[tokio::test]
async fn blocked_new_download_is_not_fetched_while_its_path_stays_occupied() {
    let mut w = World::new();
    w.remote.put_folder("f1", "root", "A", t0());
    w.remote
        .put_file("x", "f1", "x.txt", "r1", b"x".to_vec(), t0());
    w.converge().await;

    w.remote.mark_trashed_remotely("f1");
    w.remote.mark_trashed_remotely("x");
    w.remote
        .put_file("f2", "root", "A", "r1", b"new".to_vec(), t0());
    let before = w.remote.download_calls();
    for _ in 0..3 {
        let (_, s) = w.cycle_with_summary().await.unwrap();
        assert_eq!(
            s.deferred_ops, 1,
            "the download waits for the folder's hold"
        );
    }
    assert_eq!(
        w.remote.download_calls(),
        before,
        "nothing is downloaded while the path is occupied"
    );
    assert_eq!(w.paths(), ["A", "A/x.txt"]);

    let holds = w.db.list_safety_holds(&w.acct, Some("pending")).unwrap();
    assert_eq!(holds.len(), 1);
    SafetyGate::approve_hold(&w.db, &w.acct, holds[0].id, w.ctx.now).unwrap();
    w.converge().await;
    assert_eq!(w.remote.download_calls(), before + 1);
    assert_eq!(w.paths(), ["A"]);
    assert_eq!(w.fs.read_file(&rel(&["A"])).unwrap(), b"new");
}

/// #247: on Drive `a.txt` is trashed, `b.txt` is renamed to `a.txt` and `c.txt` to `b.txt`, in
/// one pass. Every file must end at its new name, with no `.gdrox-cycle-*` name left behind.
#[tokio::test]
async fn rename_chain_into_a_freed_name_lands_every_file() {
    let mut w = World::new();
    for (id, name) in [("fa", "a.txt"), ("fb", "b.txt"), ("fc", "c.txt")] {
        w.remote
            .put_file(id, "root", name, "r1", name.as_bytes().to_vec(), t0());
    }
    w.converge().await;
    w.remote.mark_trashed_remotely("fa");
    w.remote
        .put_file("fb", "root", "a.txt", "r1", b"b.txt".to_vec(), t0());
    w.remote
        .put_file("fc", "root", "b.txt", "r1", b"c.txt".to_vec(), t0());

    w.cycle().await.unwrap();
    assert_eq!(w.paths(), ["a.txt", "b.txt"], "after one cycle");
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"b.txt");
    assert_eq!(w.fs.read_file(&rel(&["b.txt"])).unwrap(), b"c.txt");
    w.converge().await;
    assert_eq!(w.paths(), ["a.txt", "b.txt"]);
}

/// Puts a synced file under a cycle-breaking temp name, as the first stage of a rename leaves it
/// when the second stage could not run: the temp name is recorded as the agreed local name.
fn leave_in_temp(w: &World, file_id: &str, from: &str, temp: &str) {
    w.fs.user_rename(&rel(&[from]), &rel(&[temp]));
    let mut row =
        w.db.get_synced_node(&w.acct, &FileId(file_id.into()))
            .unwrap()
            .unwrap();
    row.agreed_local_name = temp.into();
    row.name_key = name_key(temp, &w.ctx.volume_rules);
    w.db.upsert_synced_node(&row).unwrap();
}

/// #247: a file left under a `.gdrox-cycle-*` name with that name recorded moves on to its
/// Drive name on the next cycle.
#[tokio::test]
async fn a_recorded_cycle_temp_name_moves_on_to_the_drive_name() {
    let mut w = World::new();
    w.remote
        .put_file("fc", "root", "c.txt", "r1", b"c".to_vec(), t0());
    w.converge().await;
    leave_in_temp(&w, "fc", "c.txt", ".gdrox-cycle-1-fc");

    w.converge().await;
    assert_eq!(w.paths(), ["c.txt"]);
}

/// #247 review: on Drive `P/X/c.txt` moves out as `P/b.txt`, folder `X` is trashed and `b.txt`
/// is renamed to `X`. The file must leave `X` before the hold sweeps it (#151), even though its
/// rename is chained behind the one into the freed name.
#[tokio::test]
async fn a_chained_move_out_of_a_held_folder_leaves_before_the_hold() {
    let mut w = World::new();
    w.remote.put_folder("fp", "root", "P", t0());
    w.remote.put_folder("fx", "fp", "X", t0());
    w.remote
        .put_file("fc", "fx", "c.txt", "r1", b"C".to_vec(), t0());
    w.remote
        .put_file("fb", "fp", "b.txt", "r1", b"B".to_vec(), t0());
    // Enough other files that trashing X (not a top-level folder) stays under the Safety Gate's
    // limits, so the hold runs in the same cycle as the renames.
    for i in 0..30 {
        w.remote.put_file(
            &format!("z{i}"),
            "fp",
            &format!("{i}.txt"),
            "r1",
            vec![b'z'],
            t0(),
        );
    }
    w.converge().await;
    w.remote
        .put_file("fc", "fp", "b.txt", "r1", b"C".to_vec(), t0());
    w.remote.mark_trashed_remotely("fx");
    w.remote
        .put_file("fb", "fp", "X", "r1", b"B".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["P", "b.txt"])).unwrap(), b"C");
    assert_eq!(w.fs.read_file(&rel(&["P", "X"])).unwrap(), b"B");
    assert!(!w.paths().iter().any(|p| p.contains(".gdrox-cycle-")));
    let fc = w
        .remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == "fc")
        .unwrap();
    assert!(!fc.trashed, "the moved-out file was trashed on Drive");
}

/// #247 review: while the hold on a trashed top-level folder `X` waits for approval, a file
/// moving out of it waits under one temp name in its target's folder, not nested deeper each
/// cycle, and lands once the hold is approved.
#[tokio::test]
async fn a_move_out_of_a_pending_hold_waits_under_one_temp_name() {
    let mut w = World::new();
    w.remote.put_folder("fx", "root", "X", t0());
    w.remote
        .put_file("fc", "fx", "c.txt", "r1", b"C".to_vec(), t0());
    w.remote
        .put_file("fb", "root", "b.txt", "r1", b"B".to_vec(), t0());
    w.converge().await;
    w.remote
        .put_file("fc", "root", "b.txt", "r1", b"C".to_vec(), t0());
    w.remote.mark_trashed_remotely("fx");
    w.remote
        .put_file("fb", "root", "X", "r1", b"B".to_vec(), t0());

    for _ in 0..3 {
        w.cycle().await.unwrap();
        let temps: Vec<String> = w
            .paths()
            .into_iter()
            .filter(|p| p.contains(".gdrox-cycle-"))
            .collect();
        assert!(
            temps.iter().all(|p| !p.contains('/')),
            "temp name nested: {temps:?}"
        );
    }
    for h in w.db.list_safety_holds(&w.acct, Some("pending")).unwrap() {
        SafetyGate::approve_hold(&w.db, &w.acct, h.id, w.ctx.now).unwrap();
    }
    w.converge().await;
    assert_eq!(w.paths(), ["X", "b.txt"]);
    assert_eq!(w.fs.read_file(&rel(&["b.txt"])).unwrap(), b"C");
    assert_eq!(w.fs.read_file(&rel(&["X"])).unwrap(), b"B");
}

/// Thirty small files in `parent`, so trashing one folder beside them stays under the Safety
/// Gate's limits and its hold runs in the same cycle as the renames.
fn add_fillers(w: &World, parent: &str) {
    for i in 0..30 {
        w.remote.put_file(
            &format!("z{i}"),
            parent,
            &format!("{i}.txt"),
            "r1",
            vec![b'z'],
            t0(),
        );
    }
}

fn is_live_on_drive(w: &World, id: &str) -> bool {
    w.remote
        .all_items()
        .into_iter()
        .any(|i| i.id.0 == id && !i.trashed)
}

/// #284 A: on Drive folder `P/X` is trashed and its file `c.txt` moves up to take the name `X`.
/// The file must leave `X` before the hold sweeps it, and land at `P/X` once the hold has run.
#[tokio::test]
async fn a_file_moved_out_of_a_trashed_folder_into_its_name_lands() {
    let mut w = World::new();
    w.remote.put_folder("fp", "root", "P", t0());
    w.remote.put_folder("fx", "fp", "X", t0());
    w.remote
        .put_file("fc", "fx", "c.txt", "r1", b"C".to_vec(), t0());
    add_fillers(&w, "fp");
    w.converge().await;
    w.remote.mark_trashed_remotely("fx");
    w.remote
        .put_file("fc", "fp", "X", "r1", b"C".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["P", "X"])).unwrap(), b"C");
    assert!(
        is_live_on_drive(&w, "fc"),
        "the moved file was trashed on Drive"
    );
    assert!(!w.paths().iter().any(|p| p.contains(".gdrox-cycle-")));
}

/// #284 B: folders `P/F` and `P/G` are trashed; `G/c.txt` moves up as `F` and `P/e.txt` is
/// renamed `G`. Both files land and stay live on Drive.
#[tokio::test]
async fn files_moved_into_names_freed_by_other_holds_land() {
    let mut w = World::new();
    w.remote.put_folder("fp", "root", "P", t0());
    w.remote.put_folder("ff", "fp", "F", t0());
    w.remote.put_folder("fg", "fp", "G", t0());
    w.remote
        .put_file("fc", "fg", "c.txt", "r1", b"C".to_vec(), t0());
    w.remote
        .put_file("fe", "fp", "e.txt", "r1", b"E".to_vec(), t0());
    add_fillers(&w, "fp");
    w.converge().await;
    w.remote.mark_trashed_remotely("ff");
    w.remote.mark_trashed_remotely("fg");
    w.remote
        .put_file("fc", "fp", "F", "r1", b"C".to_vec(), t0());
    w.remote
        .put_file("fe", "fp", "G", "r1", b"E".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["P", "F"])).unwrap(), b"C");
    assert_eq!(w.fs.read_file(&rel(&["P", "G"])).unwrap(), b"E");
    assert!(
        is_live_on_drive(&w, "fc"),
        "the moved file was trashed on Drive"
    );
    assert!(is_live_on_drive(&w, "fe"));
    assert!(!w.paths().iter().any(|p| p.contains(".gdrox-cycle-")));
}

/// #285: on Drive folders `D` and `E` swap names while their same-named files `a.txt` swap
/// folders. Every cycle must succeed and end with the files in their new folders.
#[tokio::test]
async fn folders_swapping_names_while_their_files_swap_converge() {
    let mut w = World::new();
    w.remote.put_folder("fd", "root", "D", t0());
    w.remote.put_folder("fe", "root", "E", t0());
    w.remote
        .put_file("fa", "fd", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fe", "a.txt", "r1", b"B".to_vec(), t0());
    w.converge().await;
    w.remote.put_folder("fd", "root", "E", t0());
    w.remote.put_folder("fe", "root", "D", t0());
    w.remote
        .put_file("fa", "fe", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fd", "a.txt", "r1", b"B".to_vec(), t0());

    w.converge().await;
    // fa now lives in fe, which is named D; fb in fd, named E.
    assert_eq!(w.fs.read_file(&rel(&["D", "a.txt"])).unwrap(), b"A");
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"B");
    assert!(!w.paths().iter().any(|p| p.contains(".gdrox-cycle-")));
    // Drive keeps its own change: nothing was moved back.
    let parent = |id: &str| {
        w.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == id)
            .and_then(|i| i.parent_id)
            .map(|p| p.0)
    };
    assert_eq!(parent("fa").as_deref(), Some("fe"));
    assert_eq!(parent("fb").as_deref(), Some("fd"));
}

/// #294: `a.txt` and `b.txt` swap names in `D` on this Mac and on Drive alike. Both are already
/// where Drive has them; recording that must not break the unique name key in between.
#[tokio::test]
async fn an_alike_swap_on_both_sides_is_recorded() {
    let mut w = World::new();
    w.remote.put_folder("fd", "root", "D", t0());
    w.remote
        .put_file("fa", "fd", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fd", "b.txt", "r1", b"B".to_vec(), t0());
    w.converge().await;
    w.fs.user_rename(&rel(&["D", "a.txt"]), &rel(&["D", "t"]));
    w.fs.user_rename(&rel(&["D", "b.txt"]), &rel(&["D", "a.txt"]));
    w.fs.user_rename(&rel(&["D", "t"]), &rel(&["D", "b.txt"]));
    w.remote
        .put_file("fa", "fd", "b.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fd", "a.txt", "r1", b"B".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["D", "a.txt"])).unwrap(), b"B");
    assert_eq!(w.fs.read_file(&rel(&["D", "b.txt"])).unwrap(), b"A");
    let names: Vec<(String, String)> = w
        .remote
        .all_items()
        .into_iter()
        .filter(|i| i.id.0 == "fa" || i.id.0 == "fb")
        .map(|i| (i.id.0, i.name))
        .collect();
    assert!(names.contains(&("fa".into(), "b.txt".into())), "{names:?}");
    assert!(names.contains(&("fb".into(), "a.txt".into())), "{names:?}");
}

/// #294: on both sides `E/a.txt` is renamed `E/b.txt`, then `D/a.txt` moves into `E/a.txt`. The
/// move takes a name the rename frees; recording both must succeed.
#[tokio::test]
async fn an_alike_chain_on_both_sides_is_recorded() {
    let mut w = World::new();
    w.remote.put_folder("fd", "root", "D", t0());
    w.remote.put_folder("fe", "root", "E", t0());
    w.remote
        .put_file("fa", "fd", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fe", "a.txt", "r1", b"B".to_vec(), t0());
    w.converge().await;
    w.fs.user_rename(&rel(&["E", "a.txt"]), &rel(&["E", "b.txt"]));
    w.fs.user_rename(&rel(&["D", "a.txt"]), &rel(&["E", "a.txt"]));
    w.remote
        .put_file("fb", "fe", "b.txt", "r1", b"B".to_vec(), t0());
    w.remote
        .put_file("fa", "fe", "a.txt", "r1", b"A".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A");
    assert_eq!(w.fs.read_file(&rel(&["E", "b.txt"])).unwrap(), b"B");
}

/// #296 setup: `D/a.txt` (`fa`, bytes A) and `E/a.txt` (`fb`, bytes B), synced.
async fn two_a_files() -> World {
    let mut w = World::new();
    w.remote.put_folder("fd", "root", "D", t0());
    w.remote.put_folder("fe", "root", "E", t0());
    w.remote
        .put_file("fa", "fd", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fe", "a.txt", "r1", b"B".to_vec(), t0());
    w.converge().await;
    w
}

/// #296 (1): on this Mac `E/a.txt` becomes `E/b.txt` and `D/a.txt` moves to `E/a.txt`; on Drive
/// only `fa` moves. `fa` is adopted at a name `fb`'s rename on Drive frees in the same plan.
#[tokio::test]
async fn an_adoption_waits_for_a_drive_rename_that_frees_its_name() {
    let mut w = two_a_files().await;
    w.fs.user_rename(&rel(&["E", "a.txt"]), &rel(&["E", "b.txt"]));
    w.fs.user_rename(&rel(&["D", "a.txt"]), &rel(&["E", "a.txt"]));
    w.remote
        .put_file("fa", "fe", "a.txt", "r1", b"A".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A");
    assert_eq!(w.fs.read_file(&rel(&["E", "b.txt"])).unwrap(), b"B");
    let fb = w
        .remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == "fb")
        .unwrap();
    assert_eq!((fb.name.as_str(), fb.trashed), ("b.txt", false));
}

/// #296 (2): `E/a.txt` is deleted on both sides and `D/a.txt` moves to `E/a.txt` on both sides.
/// `fa` is adopted at a name the prune of `fb`'s row frees.
#[tokio::test]
async fn an_adoption_waits_for_a_prune_that_frees_its_name() {
    let mut w = two_a_files().await;
    w.fs.user_delete(&rel(&["E", "a.txt"]));
    w.remote.mark_trashed_remotely("fb");
    w.fs.user_rename(&rel(&["D", "a.txt"]), &rel(&["E", "a.txt"]));
    w.remote
        .put_file("fa", "fe", "a.txt", "r1", b"A".to_vec(), t0());

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A");
    assert!(is_live_on_drive(&w, "fa"));
}

/// #296 (3): on Drive `fb` is renamed `E/b.txt` and `fa` moves to `E/a.txt`; on this Mac
/// `D/a.txt` moves onto `E/a.txt`, replacing `fb`. `fa` is adopted at a name `fb`'s trash frees.
#[tokio::test]
async fn an_adoption_waits_for_a_trash_that_frees_its_name() {
    let mut w = two_a_files().await;
    w.remote
        .put_file("fb", "fe", "b.txt", "r1", b"B".to_vec(), t0());
    w.remote
        .put_file("fa", "fe", "a.txt", "r1", b"A".to_vec(), t0());
    w.fs.user_delete(&rel(&["E", "a.txt"]));
    w.fs.user_rename(&rel(&["D", "a.txt"]), &rel(&["E", "a.txt"]));

    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A");
    assert!(is_live_on_drive(&w, "fa"));
}

/// #296: `fa` adopted as `E/a.txt`, the name `fb`'s row holds, as a hand-built plan.
fn adopt_fa_as_fbs_name(w: &World) -> PlannedOp {
    let fa =
        w.db.get_synced_node(&w.acct, &FileId("fa".into()))
            .unwrap()
            .unwrap();
    PlannedOp::AdoptFile {
        file_id: fa.file_id,
        parent_file_id: Some(FileId("fe".into())),
        local_file_id: fa.local_file_id,
        rel_path: rel(&["E", "a.txt"]),
        drive_name: "a.txt".into(),
        local_name: "a.txt".into(),
        name_key: "a.txt".into(),
        was_disambiguated: false,
        sha256: fa.content_sha256,
        md5: fa.content_md5,
        revision_id: fa.revision_id,
        size: fa.size,
        mtime_nanos: fa.mtime_nanos,
    }
}

/// #296: a held adoption is recorded once a later op of the plan frees its name, and counted.
#[tokio::test]
async fn a_held_adoption_is_recorded_after_the_op_that_frees_its_name() {
    let w = two_a_files().await;
    let mut p = w.plan();
    p.ops = vec![
        adopt_fa_as_fbs_name(&w),
        PlannedOp::PruneOrphanSynced {
            file_id: FileId("fb".into()),
        },
    ];
    let summary = w.execute(&p).await.unwrap();
    assert_eq!((summary.completed_ops, summary.deferred_ops), (2, 0));
    let fa =
        w.db.get_synced_node(&w.acct, &FileId("fa".into()))
            .unwrap()
            .unwrap();
    assert_eq!(fa.agreed_parent_file_id, Some(FileId("fe".into())));
}

/// #296: an adoption whose name nothing in the plan frees is deferred, not failed and not lost.
#[tokio::test]
async fn an_adoption_whose_name_stays_taken_is_deferred() {
    let w = two_a_files().await;
    let mut p = w.plan();
    p.ops = vec![adopt_fa_as_fbs_name(&w)];
    let summary = w.execute(&p).await.unwrap();
    assert_eq!((summary.completed_ops, summary.deferred_ops), (0, 1));
    // The same deferral next cycle is not logged again (Read Only can repeat it for ever).
    w.execute(&p).await.unwrap();
    let fa =
        w.db.get_synced_node(&w.acct, &FileId("fa".into()))
            .unwrap()
            .unwrap();
    assert_eq!(fa.agreed_parent_file_id, Some(FileId("fd".into())));
    let deferred: Vec<_> =
        w.db.query_activity(&w.acct, None, Some("adopt_file"), None, 10)
            .unwrap()
            .into_iter()
            .filter(|e| e.outcome == "deferred")
            .collect();
    assert_eq!(deferred.len(), 1, "{deferred:?}");
    assert_eq!(
        deferred[0].detail.as_deref(),
        Some("another synced item still holds this name")
    );
    assert_eq!(
        deferred[0].detail_message,
        Some(gdrox_core::types::LocalizedMessage::new(
            "journal_name_held"
        ))
    );
}

/// #296 review: a held adoption retried at the end of the plan must not write over the row a
/// later download of the same file already recorded, or the user's next edit becomes a conflict.
#[tokio::test]
async fn a_held_adoption_retry_keeps_the_row_a_later_download_wrote() {
    let mut w = two_a_files().await;
    w.fs.user_rename(&rel(&["E", "a.txt"]), &rel(&["E", "b.txt"]));
    w.fs.user_rename(&rel(&["D", "a.txt"]), &rel(&["E", "a.txt"]));
    w.remote
        .put_file("fa", "fe", "a.txt", "r2", b"A2".to_vec(), t0());
    w.fs.seed_file(rel(&["D", "new.txt"]), b"N".to_vec());

    let (p, summary) = w.cycle_with_summary().await.unwrap();
    assert_eq!(p.ops.len(), 4);
    assert_eq!((summary.completed_ops, summary.deferred_ops), (4, 0));
    let fa =
        w.db.get_synced_node(&w.acct, &FileId("fa".into()))
            .unwrap()
            .unwrap();
    assert_eq!(fa.revision_id.map(|r| r.0), Some("r2".into()));

    w.fs.edit_file_in_place(&rel(&["E", "a.txt"]), b"A3".to_vec());
    w.converge().await;
    assert_eq!(w.open_conflicts(), 0);
    assert_eq!(w.remote.read_head_bytes("fa").unwrap(), b"A3");
}

/// #296: a deferral is logged unless the file's newest entry is that same deferral; an entry
/// that differs in its outcome alone does not count.
#[tokio::test]
async fn a_deferral_after_another_outcome_is_logged() {
    let w = two_a_files().await;
    let detail = "another synced item still holds this name";
    w.db.record_activity(
        &w.acct,
        w.ctx.now,
        "adopt_file",
        Some(&FileId("fa".into())),
        Some(&rel(&["E", "a.txt"])),
        None,
        "ok",
        Some(detail),
    )
    .unwrap();
    let mut p = w.plan();
    p.ops = vec![adopt_fa_as_fbs_name(&w)];
    w.execute(&p).await.unwrap();
    let latest =
        w.db.latest_activity_for_file(&w.acct, &FileId("fa".into()))
            .unwrap();
    assert_eq!(
        latest,
        Some(("adopt_file".into(), "deferred".into(), Some(detail.into())))
    );
}

/// #299: in Read Only, Drive moves `fa` into the name this Mac freed by renaming `E/a.txt` to
/// `E/b.txt`. That rename is never pushed, so `fb`'s synced row keeps the name. Every cycle runs,
/// the new content waits (logged once), and lands once Write Mode pushes the rename.
#[tokio::test]
async fn read_only_download_waits_for_a_name_a_local_rename_freed() {
    let mut w = two_a_files().await;
    w.ctx.sync_mode = ProfileSyncMode::ReadOnly;
    w.fs.user_rename(&rel(&["E", "a.txt"]), &rel(&["E", "b.txt"]));
    w.remote
        .put_file("fa", "fe", "a.txt", "r2", b"A2".to_vec(), t0());

    for i in 0..3 {
        let (_, s) = w
            .cycle_with_summary()
            .await
            .unwrap_or_else(|e| panic!("cycle {i} failed: {e:?}"));
        assert_eq!(s.completed_ops, 0, "cycle {i}");
    }
    assert_eq!(w.paths(), ["D", "E", "E/a.txt", "E/b.txt"]);
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A");
    let fa =
        w.db.get_synced_node(&w.acct, &FileId("fa".into()))
            .unwrap()
            .unwrap();
    assert_eq!(fa.agreed_parent_file_id, Some(FileId("fd".into())));
    let waits: Vec<_> =
        w.db.query_activity(&w.acct, None, None, None, 50)
            .unwrap()
            .into_iter()
            .filter(|e| e.outcome != "ok")
            .collect();
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert_eq!(
        waits[0].detail.as_deref(),
        Some("another synced item still holds this name")
    );

    w.ctx.sync_mode = ProfileSyncMode::ReadWrite;
    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A2");
    assert_eq!(w.fs.read_file(&rel(&["E", "b.txt"])).unwrap(), b"B");
    let fa =
        w.db.get_synced_node(&w.acct, &FileId("fa".into()))
            .unwrap()
            .unwrap();
    assert_eq!(
        (fa.agreed_parent_file_id, fa.revision_id.map(|r| r.0)),
        (Some(FileId("fe".into())), Some("r2".into()))
    );
}

/// #299: the same moves in Read & Write. The local move into the freed name runs before the
/// Drive rename that frees it; its record waits for that rename instead of failing the cycle.
#[tokio::test]
async fn a_local_move_into_a_name_a_later_drive_rename_frees_is_recorded() {
    let mut w = two_a_files().await;
    w.fs.user_rename(&rel(&["E", "a.txt"]), &rel(&["E", "b.txt"]));
    w.remote
        .put_file("fa", "fe", "a.txt", "r2", b"A2".to_vec(), t0());

    let (p, s) = w.cycle_with_summary().await.unwrap();
    assert_eq!(
        (p.ops.len() as u64, s.completed_ops, s.deferred_ops),
        (3, 3, 0)
    );
    assert!(w.plan().ops.is_empty(), "{:?}", w.plan().ops);
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A2");
    let fb = w
        .remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == "fb")
        .unwrap();
    assert_eq!(fb.name, "b.txt");
}

/// #299 review: in Read Only, `fa` moves into the name this Mac freed and a new `fc` appears at
/// `fa`'s old name. `fa`'s record waits, so its row still holds `D/a.txt`: `fc`'s download waits
/// too instead of failing the cycle, and everything lands once Write Mode pushes the rename.
#[tokio::test]
async fn read_only_new_download_waits_for_a_name_a_held_record_keeps() {
    let mut w = two_a_files().await;
    w.ctx.sync_mode = ProfileSyncMode::ReadOnly;
    w.fs.user_rename(&rel(&["E", "a.txt"]), &rel(&["E", "b.txt"]));
    w.remote
        .put_file("fa", "fe", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fc", "fd", "a.txt", "r1", b"C".to_vec(), t0());

    for i in 0..3 {
        w.cycle()
            .await
            .unwrap_or_else(|e| panic!("cycle {i} failed: {e:?}"));
    }
    assert_eq!(w.paths(), ["D", "E", "E/a.txt", "E/b.txt"]);

    w.ctx.sync_mode = ProfileSyncMode::ReadWrite;
    w.converge().await;
    assert_eq!(w.fs.read_file(&rel(&["D", "a.txt"])).unwrap(), b"C");
    assert_eq!(w.fs.read_file(&rel(&["E", "a.txt"])).unwrap(), b"A");
    assert_eq!(w.fs.read_file(&rel(&["E", "b.txt"])).unwrap(), b"B");
}

/// #449: a file uploaded from this Mac, edited here, then renamed twice on Drive before the next
/// cycle must reach an empty plan. Seed 29 of the randomized test found it.
#[tokio::test]
async fn a_file_edited_here_and_renamed_twice_on_drive_settles() {
    let mut w = World::new();
    w.remote.put_folder("dA", "root", "DirA", t0());
    w.remote.put_folder("dB", "root", "DirB", t0());
    w.converge().await;
    w.fs.seed_file(rel(&["l1.txt"]), b"first".to_vec());
    w.converge().await;
    let item = w
        .remote
        .all_items()
        .into_iter()
        .find(|i| i.name == "l1.txt")
        .expect("the local file reached Drive");
    let id = item.id.0.clone();
    let rev = item.head_revision_id.clone().unwrap().0;

    w.fs.edit_file_in_place(&rel(&["l1.txt"]), b"edited here".to_vec());
    w.remote
        .put_file(&id, "dB", "n17.txt", &rev, b"first".to_vec(), t0());
    w.remote
        .put_file(&id, "dA", "n18.txt", &rev, b"first".to_vec(), t0());
    w.converge().await;

    let synced = w.db.list_synced_nodes(&w.acct).unwrap();
    let row = synced.iter().find(|s| s.file_id.0 == id).unwrap();
    assert_eq!(row.agreed_local_name, "n18.txt");
    assert!(w.fs.read_file(&rel(&["DirA", "n18.txt"])).is_some());
}

/// #283: folder `P` is renamed to `Q`, folder `R` takes the name `P`, and two files swap names
/// inside it. A temp path under the new `P` must not follow the earlier `P -> Q`, or the files
/// keep their temp names for a cycle.
#[tokio::test]
async fn files_swapping_names_into_a_folder_that_takes_the_old_name_land_in_one_cycle() {
    let mut w = World::new();
    w.remote.put_folder("fp", "root", "P", t0());
    w.remote.put_folder("fr", "root", "R", t0());
    w.remote
        .put_file("fa", "fp", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fp", "b.txt", "r1", b"B".to_vec(), t0());
    w.remote
        .put_file("fk", "fp", "keep.txt", "r1", b"K".to_vec(), t0());
    w.converge().await;

    w.remote.put_folder("fp", "root", "Q", t0());
    w.remote.put_folder("fr", "root", "P", t0());
    w.remote
        .put_file("fa", "fr", "b.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("fb", "fr", "a.txt", "r1", b"B".to_vec(), t0());

    w.cycle().await.unwrap();
    assert_eq!(w.paths(), ["P", "P/a.txt", "P/b.txt", "Q", "Q/keep.txt"]);
    assert_eq!(w.fs.read_file(&rel(&["P", "b.txt"])).unwrap(), b"A");
    assert_eq!(w.fs.read_file(&rel(&["P", "a.txt"])).unwrap(), b"B");
}

/// #298: on this Mac folder `E` becomes `F`, then `D` becomes `E`; on Drive only `D` becomes `E`.
/// The folder keeps the name `E` on both sides, with no disambiguation suffix.
#[tokio::test]
async fn folder_half_alike_chain_keeps_its_name() {
    let mut w = World::new();
    w.remote.put_folder("fd", "root", "D", t0());
    w.remote.put_folder("fe", "root", "E", t0());
    w.remote
        .put_file("fx", "fd", "x.txt", "r1", b"X".to_vec(), t0());
    w.remote
        .put_file("fy", "fe", "y.txt", "r1", b"Y".to_vec(), t0());
    w.converge().await;
    w.fs.user_rename_tree(&rel(&["E"]), &rel(&["F"]));
    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["E"]));
    w.remote.put_folder("fd", "root", "E", t0());
    w.converge().await;
    assert_eq!(w.paths(), ["E", "E/x.txt", "F", "F/y.txt"]);
}
