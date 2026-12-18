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

//! #350: Every folder entry change recorded in SQLite must be made durable before the database
//! commit, so a power cut right after the commit can never revert the filesystem behind SQLite
//! and cause the next sync cycle to push stale state back to Drive.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gdrox_core::{
    AccountId, ConflictResolution, CrashPoint, ExecError, ExecOptions, FeedId, FileId,
    FolderSelectionChange, FolderSelectionChangeMode, Held, LocalFs, OpId, PlanContext,
    ProfileSyncMode, RelPath, SafetyPreconditions, StateDb, SyncController, SyncPlan, TreeState,
    VolumeRules, apply_folder_selection_batch, delete_held_item, execute_plan,
    execute_plan_with_options, plan, purge_expired_held_items, recover_on_launch, resolve_conflict,
    restore_held_item, return_edited_held_items, uncheck_folder,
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
    ctrl: Arc<SyncController>,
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
        Ok(self.cycle_with_summary().await?.0)
    }

    async fn cycle_with_summary(
        &mut self,
    ) -> Result<(SyncPlan, gdrox_core::ExecutionSummary), ExecError> {
        self.ctx.now += SignedDuration::from_secs(60);
        let p = self.plan();
        let summary = execute_plan(
            &self.ctx,
            &self.acct,
            &p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            None,
        )
        .await?;
        Ok((p, summary))
    }

    async fn cycle_with_crash(&mut self, crash: CrashPoint) -> Result<SyncPlan, ExecError> {
        self.ctx.now += SignedDuration::from_secs(60);
        let p = self.plan();
        execute_plan_with_options(
            &self.ctx,
            &self.acct,
            &p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            &ExecOptions {
                crash_at: Some(crash),
                ..ExecOptions::default()
            },
        )
        .await?;
        Ok(p)
    }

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
        panic!("no convergence; next plan: {:?}", self.plan().ops);
    }

    fn remote_bytes(&self, id: &str) -> Option<Vec<u8>> {
        self.remote.read_head_bytes(id)
    }

    fn remote_trashed(&self, id: &str) -> bool {
        self.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == id)
            .is_some_and(|i| i.trashed)
    }

    fn held_rows(&self) -> Vec<gdrox_core::HeldItemRow> {
        self.db.list_held_items(&self.acct).unwrap()
    }
}

#[tokio::test]
async fn power_cut_after_create_preserves_files_and_dirs_without_trashing_drive() {
    let mut w = World::new();
    w.remote.put_folder("d1", "root", "Docs", t0());
    w.remote
        .put_file("n1", "root", "new.txt", "r1", b"new".to_vec(), t0());
    w.remote.put_file(
        "n2",
        "d1",
        "nested.txt",
        "r1",
        b"inside docs".to_vec(),
        t0(),
    );

    w.cycle().await.unwrap();
    // Power cut right after the DB commit.
    w.fs.power_cut();

    assert_eq!(w.fs.read_file(&rel(&["new.txt"])), Some(b"new".to_vec()));
    assert_eq!(
        w.fs.read_file(&rel(&["Docs", "nested.txt"])),
        Some(b"inside docs".to_vec())
    );
    assert_eq!(w.fs.staged_count(), 0);

    // Subsequent sync cycles must not mistake the installed files for local deletions.
    for _ in 0..3 {
        w.cycle().await.unwrap();
    }
    assert!(!w.remote_trashed("n1"));
    assert!(!w.remote_trashed("n2"));
    assert!(!w.remote_trashed("d1"));
}

#[tokio::test]
async fn power_cut_after_replace_preserves_new_content_and_holding() {
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"old".to_vec(), t0());
    w.converge().await;

    w.remote.put_file(
        "a",
        "root",
        "a.txt",
        "r2",
        b"newer on drive".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    w.cycle().await.unwrap();
    w.fs.power_cut();

    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"newer on drive".to_vec())
    );
    let held = w.held_rows();
    assert_eq!(held.len(), 1);
    let h = Held {
        op: OpId(held[0].id as u64),
        path: PathBuf::from(&held[0].held_path),
        original_path: held[0].original_rel_path.clone(),
    };
    let (sz, _, _) =
        w.fs.hash_held(&h)
            .expect("displaced old version must survive in Holding after power cut");
    assert_eq!(sz, 3);

    // Next cycles must not push the old content back onto Drive.
    for _ in 0..3 {
        w.cycle().await.unwrap();
    }
    assert_eq!(w.remote_bytes("a"), Some(b"newer on drive".to_vec()));
}

#[tokio::test]
async fn power_cut_after_replace_with_failed_hold_preserves_staged_displaced() {
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"old".to_vec(), t0());
    w.converge().await;

    w.remote.put_file(
        "a",
        "root",
        "a.txt",
        "r2",
        b"new".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    w.fs.inject_hold_failure_after_swap(rel(&["a.txt"]));
    w.cycle().await.unwrap();
    w.fs.power_cut();

    assert_eq!(w.fs.read_file(&rel(&["a.txt"])), Some(b"new".to_vec()));
    let held = w.held_rows();
    assert_eq!(held.len(), 1);
    let h = Held {
        op: OpId(held[0].id as u64),
        path: PathBuf::from(&held[0].held_path),
        original_path: held[0].original_rel_path.clone(),
    };
    assert_eq!(
        w.fs.hash_held(&h)
            .expect("displaced file left at staging path must survive power cut")
            .0,
        3
    );

    // Restoring the displaced file out of staging must make both destination and StagingDir durable.
    let restored_path = restore_held_item(
        &w.acct,
        held[0].id,
        w.ctx.now,
        w.ctx.volume_rules.max_name_bytes,
        &w.db,
        &w.fs,
    )
    .unwrap();
    w.fs.power_cut();
    assert_eq!(w.fs.read_file(&restored_path), Some(b"old".to_vec()));
    assert_eq!(w.fs.staged_count(), 0);
    let restored = journal_messages(&w, "holding_restored");
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].code, "journal_holding_restored");
    assert_eq!(restored[0].args["id"], held[0].id.to_string());
}

#[tokio::test]
async fn power_cut_after_replace_swap_race_preserves_conflict_copy() {
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;

    w.remote.put_file(
        "a",
        "root",
        "a.txt",
        "r2",
        b"remote v2".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    w.fs.inject_app_save_during_replace(rel(&["a.txt"]), b"app race edit".to_vec());
    w.cycle().await.unwrap();
    w.fs.power_cut();

    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"remote v2".to_vec())
    );
    let conflict_paths: Vec<RelPath> =
        w.fs.all_paths()
            .into_iter()
            .filter(|p| p.to_string().contains("conflicted copy"))
            .collect();
    assert_eq!(conflict_paths.len(), 1);
    assert_eq!(
        w.fs.read_file(&conflict_paths[0]),
        Some(b"app race edit".to_vec())
    );
}

#[tokio::test]
async fn power_cut_after_rename_same_folder_and_cross_folder_preserves_both_parents() {
    let mut w = World::new();
    w.remote.put_folder("d1", "root", "From", t0());
    w.remote.put_folder("d2", "root", "To", t0());
    w.remote.put_folder("sub", "d1", "Sub", t0());
    w.remote
        .put_file("f1", "root", "old.txt", "r1", b"same-dir".to_vec(), t0());
    w.remote
        .put_file("f2", "d1", "moved.txt", "r1", b"cross-dir".to_vec(), t0());
    w.remote
        .put_file("f3", "sub", "child.txt", "r1", b"nested".to_vec(), t0());
    w.converge().await;

    // 1. Same-folder rename: old.txt -> renamed.txt
    w.remote.put_file(
        "f1",
        "root",
        "renamed.txt",
        "r1",
        b"same-dir".to_vec(),
        t0(),
    );
    // 2. Cross-folder file move: From/moved.txt -> To/moved.txt
    w.remote
        .put_file("f2", "d2", "moved.txt", "r1", b"cross-dir".to_vec(), t0());
    // 3. Cross-folder folder move: From/Sub -> To/Sub (preserving child.txt)
    w.remote.put_folder("sub", "d2", "Sub", t0());

    w.cycle().await.unwrap();
    w.fs.power_cut();

    // Old locations must stay gone (proves source parents were synced).
    assert_eq!(w.fs.read_file(&rel(&["old.txt"])), None);
    assert_eq!(w.fs.read_file(&rel(&["From", "moved.txt"])), None);
    assert!(w.fs.stat(&rel(&["From", "Sub"])).unwrap().is_none());

    // New locations must survive (proves destination parents were synced).
    assert_eq!(
        w.fs.read_file(&rel(&["renamed.txt"])),
        Some(b"same-dir".to_vec())
    );
    assert_eq!(
        w.fs.read_file(&rel(&["To", "moved.txt"])),
        Some(b"cross-dir".to_vec())
    );
    assert_eq!(
        w.fs.read_file(&rel(&["To", "Sub", "child.txt"])),
        Some(b"nested".to_vec())
    );

    // Next cycles must not undo any rename on Drive.
    for _ in 0..3 {
        w.cycle().await.unwrap();
    }
    let items: HashMap<String, _> = w
        .remote
        .all_items()
        .into_iter()
        .map(|i| (i.id.0.clone(), i))
        .collect();
    assert_eq!(items["f1"].name, "renamed.txt");
    assert_eq!(items["f2"].parent_id, Some(FileId("d2".into())));
    assert_eq!(items["sub"].parent_id, Some(FileId("d2".into())));
}

#[tokio::test]
async fn power_cut_after_hold_preserves_removal_and_holding_copy() {
    let mut w = World::new();
    w.remote.put_folder("d1", "root", "Docs", t0());
    w.remote.put_file(
        "v",
        "d1",
        "victim.txt",
        "r1",
        b"keep me safe".to_vec(),
        t0(),
    );
    w.converge().await;

    w.remote.mark_trashed_remotely("v");
    w.cycle().await.unwrap();
    w.fs.power_cut();

    // Removed from sync root (proves parent folder `Docs` was synced).
    assert_eq!(w.fs.read_file(&rel(&["Docs", "victim.txt"])), None);
    // Present in Holding (proves `HoldingDir` was synced).
    let held = w.held_rows();
    assert_eq!(held.len(), 1);
    assert_eq!(w.fs.held_count(), 1);

    // Next cycles must not re-upload victim.txt to Drive.
    for _ in 0..3 {
        w.cycle().await.unwrap();
    }
    assert!(w.remote_trashed("v"));
    assert_eq!(
        w.remote
            .all_items()
            .into_iter()
            .filter(|i| !i.trashed && i.name == "victim.txt")
            .count(),
        0
    );

    // Restoring from Holding must succeed and survive a power cut too.
    let restored_path = restore_held_item(
        &w.acct,
        held[0].id,
        w.ctx.now,
        w.ctx.volume_rules.max_name_bytes,
        &w.db,
        &w.fs,
    )
    .unwrap();
    w.fs.power_cut();
    assert_eq!(
        w.fs.read_file(&restored_path),
        Some(b"keep me safe".to_vec())
    );
    assert_eq!(w.fs.held_count(), 0);
}

#[tokio::test]
async fn batch_download_and_dir_create_sync_each_folder_once() {
    let mut w = World::new();
    w.remote.put_folder("docs", "root", "Docs", t0());
    for i in 0..20 {
        w.remote
            .put_folder(&format!("dir-{i}"), "root", &format!("Folder{i:02}"), t0());
    }
    for i in 0..20 {
        w.remote.put_file(
            &format!("f-{i}"),
            "docs",
            &format!("file-{i:02}.txt"),
            "r1",
            format!("payload-{i}").into_bytes(),
            t0(),
        );
    }

    w.fs.reset_sync_counts();
    w.cycle().await.unwrap();

    // 21 top-level folders created in one batch -> root synced once.
    assert_eq!(w.fs.dir_sync_count(&RelPath::root()), 1);
    // 20 files downloaded into Docs in one batch -> Docs synced once (not 20 times).
    assert_eq!(w.fs.dir_sync_count(&rel(&["Docs"])), 1);
    // Pure DownloadNew batch touches nothing in Holding, so HoldingDir must not be synced.
    assert_eq!(w.fs.holding_sync_count(), 0);

    // Everything survives a power cut.
    w.fs.power_cut();
    for i in 0..20 {
        assert!(
            w.fs.stat(&rel(&[&format!("Folder{i:02}")]))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            w.fs.read_file(&rel(&["Docs", &format!("file-{i:02}.txt")])),
            Some(format!("payload-{i}").into_bytes())
        );
    }
}

#[tokio::test]
async fn power_cut_after_stub_create_and_replace() {
    let mut w = World::new();
    w.remote.put_stub(
        "g1",
        "root",
        "Notes",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    w.cycle().await.unwrap();
    w.fs.power_cut();

    let stub_path = rel(&["Notes.gdoc"]);
    let orig =
        w.fs.read_file(&stub_path)
            .expect("new stub must survive power cut");
    assert!(!orig.is_empty());

    // Tamper with the stub JSON so Gdrox rewrites it via `replace`.
    w.fs.edit_file_in_place(&stub_path, b"corrupted".to_vec());
    w.cycle().await.unwrap();
    w.fs.power_cut();

    assert_eq!(w.fs.read_file(&stub_path), Some(orig));
    // Displaced stub moved to Holding must survive power cut too.
    assert_eq!(w.fs.held_count(), 1);
}

#[tokio::test]
async fn power_cut_after_holding_delete_purge_and_return_edited() {
    // 1. User delete from Holding survives power cut.
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"A".to_vec(), t0());
    w.remote
        .put_file("b", "root", "b.txt", "r1", b"B".to_vec(), t0());
    w.remote
        .put_file("c", "root", "c.txt", "r1", b"C".to_vec(), t0());
    w.converge().await;

    w.remote.mark_trashed_remotely("a");
    w.remote.mark_trashed_remotely("b");
    w.remote.mark_trashed_remotely("c");
    w.converge().await;
    let held = w.held_rows();
    assert_eq!(held.len(), 3);

    let row_a = held
        .iter()
        .find(|h| h.original_rel_path == rel(&["a.txt"]))
        .unwrap();
    let row_c = held
        .iter()
        .find(|h| h.original_rel_path == rel(&["c.txt"]))
        .unwrap();

    // User deletes a.txt from Holding.
    delete_held_item(&w.acct, row_a.id, w.ctx.now, &w.db, &w.fs).unwrap();
    w.fs.power_cut();
    assert_eq!(w.fs.held_count(), 2);
    let deleted = journal_messages(&w, "holding_delete");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].code, "journal_holding_deleted");
    assert_eq!(deleted[0].args["id"], row_a.id.to_string());

    // App edits c.txt in Holding -> return_edited_held_items restores it.
    w.fs.edit_held_file(
        PathBuf::from(&row_c.held_path).as_path(),
        b"C edited".to_vec(),
    );
    let returned = return_edited_held_items(
        &w.acct,
        false,
        w.ctx.now,
        w.ctx.volume_rules.max_name_bytes,
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert_eq!(returned, 1);
    w.fs.power_cut();
    assert_eq!(w.fs.read_file(&rel(&["c.txt"])), Some(b"C edited".to_vec()));
    assert_eq!(w.fs.held_count(), 1);
    let returned_msgs = journal_messages(&w, "conflict_edit_vs_delete");
    assert_eq!(returned_msgs.len(), 1);
    assert_eq!(returned_msgs[0].code, "journal_holding_returned_edit");

    // b.txt expires after 31 days -> purge_expired_held_items removes it from Holding.
    let later = w.ctx.now + SignedDuration::from_hours(31 * 24);
    let purged = purge_expired_held_items(&w.acct, false, later, &w.db, &w.fs).unwrap();
    assert_eq!(purged, 1);
    w.fs.power_cut();
    assert_eq!(w.fs.held_count(), 0);
}

#[tokio::test]
async fn power_cut_after_conflict_resolutions() {
    let pre = SafetyPreconditions {
        root_verified: true,
        scan_complete: true,
        account_matches: true,
        rebuild_in_progress: false,
    };

    // 1. KeepLocal: replaces original with conflicted copy and holds the copy.
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote.put_file(
        "a",
        "root",
        "a.txt",
        "r2",
        b"remote edit".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    let (_, edit_summary) = w.cycle_with_summary().await.unwrap();
    assert_eq!(edit_summary.completed_ops, 1);
    w.fs.power_cut();
    let copy_path =
        w.fs.all_paths()
            .into_iter()
            .find(|p| p.to_string().contains("conflicted copy"))
            .expect("conflicted copy must survive power cut after ResolveEditConflict");
    assert_eq!(w.fs.read_file(&copy_path), Some(b"local edit".to_vec()));
    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"remote edit".to_vec())
    );

    let conflicts = w.db.list_conflicts(&w.acct, Some("open")).unwrap();
    assert_eq!(conflicts.len(), 1);
    w.fs.reset_sync_counts();
    resolve_conflict(
        &w.acct,
        conflicts[0].id,
        ConflictResolution::KeepLocal,
        ProfileSyncMode::ReadWrite,
        pre,
        w.ctx.now + SignedDuration::from_secs(120),
        &w.db,
        &w.fs,
        &w.remote,
    )
    .await
    .unwrap();
    // Both `replace` (displaced original) and `hold` (conflicted copy) must sync HoldingDir.
    assert_eq!(w.fs.holding_sync_count(), 2);
    w.fs.power_cut();
    assert_eq!(
        w.fs.read_file(&rel(&["a.txt"])),
        Some(b"local edit".to_vec())
    );
    assert_eq!(w.fs.read_file(&copy_path), None);
    assert_eq!(w.fs.held_count(), 2);
    let resolved = journal_messages(&w, "conflict_resolved");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].code, "journal_conflict_resolved_keep_local");

    // 2. KeepRemote: holds conflicted copy and removes it from sync root.
    let mut w2 = World::new();
    w2.remote
        .put_file("b", "root", "b.txt", "r1", b"base".to_vec(), t0());
    w2.converge().await;
    w2.fs
        .edit_file_in_place(&rel(&["b.txt"]), b"local b".to_vec());
    w2.remote.put_file(
        "b",
        "root",
        "b.txt",
        "r2",
        b"remote b".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    w2.cycle().await.unwrap();
    let copy_b = w2
        .fs
        .all_paths()
        .into_iter()
        .find(|p| p.to_string().contains("conflicted copy"))
        .unwrap();
    let cid = w2.db.list_conflicts(&w2.acct, Some("open")).unwrap()[0].id;
    resolve_conflict(
        &w2.acct,
        cid,
        ConflictResolution::KeepRemote,
        ProfileSyncMode::ReadWrite,
        pre,
        w2.ctx.now + SignedDuration::from_secs(120),
        &w2.db,
        &w2.fs,
        &w2.remote,
    )
    .await
    .unwrap();
    w2.fs.power_cut();
    assert_eq!(w2.fs.read_file(&copy_b), None);
    assert_eq!(w2.fs.held_count(), 1);
    let resolved = journal_messages(&w2, "conflict_resolved");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].code, "journal_conflict_resolved_keep_remote");

    // 3. DeleteAgain on edit_vs_delete: holds local file and removes it from sync root.
    let mut w3 = World::new();
    w3.remote
        .put_file("c", "root", "c.txt", "r1", b"base".to_vec(), t0());
    w3.converge().await;
    w3.fs
        .edit_file_in_place(&rel(&["c.txt"]), b"local c".to_vec());
    w3.remote.mark_trashed_remotely("c");
    w3.cycle().await.unwrap();
    let cid3 = w3.db.list_conflicts(&w3.acct, Some("open")).unwrap()[0].id;
    resolve_conflict(
        &w3.acct,
        cid3,
        ConflictResolution::DeleteAgain,
        ProfileSyncMode::ReadWrite,
        pre,
        w3.ctx.now + SignedDuration::from_secs(120),
        &w3.db,
        &w3.fs,
        &w3.remote,
    )
    .await
    .unwrap();
    w3.fs.power_cut();
    assert_eq!(w3.fs.read_file(&rel(&["c.txt"])), None);
    let resolved = journal_messages(&w3, "conflict_resolved");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].code, "journal_conflict_resolved_delete_again");
    assert_eq!(w3.fs.held_count(), 1);
}

#[tokio::test]
async fn power_cut_after_selective_uncheck_and_batch() {
    // 1. uncheck_folder purges folder cleanly and survives power cut.
    let mut w = World::new();
    w.remote.put_folder("d1", "root", "Archive", t0());
    w.remote
        .put_file("f1", "d1", "old.txt", "r1", b"arch".to_vec(), t0());
    w.converge().await;

    uncheck_folder(
        &w.acct,
        &FileId("d1".into()),
        &rel(&["Archive"]),
        w.ctx.now,
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    w.fs.power_cut();
    assert!(w.fs.stat(&rel(&["Archive"])).unwrap().is_none());
    assert_eq!(w.fs.held_count(), 0);

    // 2. apply_selection_batch holds temp file and purges excluded folder; both survive power cut.
    let mut w2 = World::new();
    w2.remote.put_folder("d2", "root", "Work", t0());
    w2.remote
        .put_file("f2", "d2", "doc.txt", "r1", b"doc".to_vec(), t0());
    w2.converge().await;
    w2.fs
        .seed_file(rel(&["Work", "draft.tmp"]), b"temp".to_vec());

    let out = apply_folder_selection_batch(
        &w2.acct,
        &w2.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d2".into()),
            mode: FolderSelectionChangeMode::Exclude,
        }],
        w2.ctx.now,
        &w2.db,
        &w2.fs,
    )
    .unwrap();
    assert!(
        matches!(out, gdrox_core::ApplySelectionBatchOutcome::Applied { .. }),
        "expected Applied, got {out:?}"
    );
    w2.fs.power_cut();
    assert!(w2.fs.stat(&rel(&["Work"])).unwrap().is_none());
    assert_eq!(w2.fs.held_count(), 1);
}

#[tokio::test]
async fn power_cut_after_launch_recovery() {
    // 1. Recovery after AfterSwapBeforeDbCommit (replace).
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"old".to_vec(), t0());
    w.converge().await;
    w.remote.put_file(
        "a",
        "root",
        "a.txt",
        "r2",
        b"new".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    let err = w
        .cycle_with_crash(CrashPoint::AfterSwapBeforeDbCommit)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExecError::InjectedCrash(CrashPoint::AfterSwapBeforeDbCommit)
    ));
    recover_on_launch(&w.ctx, &w.acct, &w.db, &w.fs, &w.remote)
        .await
        .unwrap();
    w.fs.power_cut();
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])), Some(b"new".to_vec()));
    assert_eq!(w.fs.held_count(), 1);

    // 2. Recovery after AfterSwapBeforeDbCommit (create, no displaced file).
    let mut w_new_swap = World::new();
    w_new_swap.remote.put_file(
        "ns",
        "root",
        "swapped_new.txt",
        "r1",
        b"brand new".to_vec(),
        t0(),
    );
    let err_ns = w_new_swap
        .cycle_with_crash(CrashPoint::AfterSwapBeforeDbCommit)
        .await
        .unwrap_err();
    assert!(matches!(
        err_ns,
        ExecError::InjectedCrash(CrashPoint::AfterSwapBeforeDbCommit)
    ));
    recover_on_launch(
        &w_new_swap.ctx,
        &w_new_swap.acct,
        &w_new_swap.db,
        &w_new_swap.fs,
        &w_new_swap.remote,
    )
    .await
    .unwrap();
    w_new_swap.fs.power_cut();
    assert_eq!(
        w_new_swap.fs.read_file(&rel(&["swapped_new.txt"])),
        Some(b"brand new".to_vec())
    );

    // 3. Recovery after AfterVerifiedDurable (create and replace).
    let mut w2 = World::new();
    w2.remote
        .put_file("n", "root", "new.txt", "r1", b"fresh".to_vec(), t0());
    let err2 = w2
        .cycle_with_crash(CrashPoint::AfterVerifiedDurable)
        .await
        .unwrap_err();
    assert!(matches!(
        err2,
        ExecError::InjectedCrash(CrashPoint::AfterVerifiedDurable)
    ));
    recover_on_launch(&w2.ctx, &w2.acct, &w2.db, &w2.fs, &w2.remote)
        .await
        .unwrap();
    w2.fs.power_cut();
    assert_eq!(w2.fs.read_file(&rel(&["new.txt"])), Some(b"fresh".to_vec()));

    let mut w2_rep = World::new();
    w2_rep
        .remote
        .put_file("r", "root", "rep.txt", "r1", b"v1".to_vec(), t0());
    w2_rep.converge().await;
    w2_rep.remote.put_file(
        "r",
        "root",
        "rep.txt",
        "r2",
        b"v2".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    let err2_rep = w2_rep
        .cycle_with_crash(CrashPoint::AfterVerifiedDurable)
        .await
        .unwrap_err();
    assert!(matches!(
        err2_rep,
        ExecError::InjectedCrash(CrashPoint::AfterVerifiedDurable)
    ));
    recover_on_launch(
        &w2_rep.ctx,
        &w2_rep.acct,
        &w2_rep.db,
        &w2_rep.fs,
        &w2_rep.remote,
    )
    .await
    .unwrap();
    w2_rep.fs.power_cut();
    assert_eq!(
        w2_rep.fs.read_file(&rel(&["rep.txt"])),
        Some(b"v2".to_vec())
    );
    assert_eq!(w2_rep.fs.held_count(), 1);

    // 4. Recovery after AfterHoldBeforeDbCommit.
    let mut w3 = World::new();
    w3.remote
        .put_file("h", "root", "held.txt", "r1", b"gone".to_vec(), t0());
    w3.converge().await;
    w3.remote.mark_trashed_remotely("h");
    let err3 = w3
        .cycle_with_crash(CrashPoint::AfterHoldBeforeDbCommit)
        .await
        .unwrap_err();
    assert!(matches!(
        err3,
        ExecError::InjectedCrash(CrashPoint::AfterHoldBeforeDbCommit)
    ));
    recover_on_launch(&w3.ctx, &w3.acct, &w3.db, &w3.fs, &w3.remote)
        .await
        .unwrap();
    w3.fs.power_cut();
    assert_eq!(w3.fs.read_file(&rel(&["held.txt"])), None);
    assert_eq!(w3.fs.held_count(), 1);
}

#[tokio::test]
async fn power_cut_after_initial_merge_conflict() {
    let mut w = World::new();
    w.fs.seed_file(rel(&["same.txt"]), b"local".to_vec());
    w.remote
        .put_file("s", "root", "same.txt", "r1", b"remote".to_vec(), t0());
    let (_, summary) = w.cycle_with_summary().await.unwrap();
    assert_eq!(summary.completed_ops, 1);
    w.fs.power_cut();

    assert_eq!(
        w.fs.read_file(&rel(&["same.txt"])),
        Some(b"remote".to_vec())
    );
    let conflict_paths: Vec<RelPath> =
        w.fs.all_paths()
            .into_iter()
            .filter(|p| p.to_string().contains("conflicted copy"))
            .collect();
    assert_eq!(conflict_paths.len(), 1);
    assert_eq!(w.fs.read_file(&conflict_paths[0]), Some(b"local".to_vec()));
}

#[tokio::test]
async fn create_dir_batch_yields_and_counts_already_existing_adoption() {
    // 1. Yielding mid-batch flushes the already-created dir durably after 1 op.
    let w = World::new();
    w.remote.put_folder("d1", "root", "Alpha", t0());
    w.remote.put_folder("d2", "root", "Beta", t0());
    let p = w.plan();
    let summary = execute_plan_with_options(
        &w.ctx,
        &w.acct,
        &p,
        &w.db,
        &w.fs,
        &w.remote,
        &w.ctrl,
        &ExecOptions {
            yield_after: Some(std::time::Duration::ZERO),
            ..ExecOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(summary.yielded_for_refresh);
    assert_eq!(summary.completed_ops, 1);
    w.fs.power_cut();
    assert!(w.fs.stat(&rel(&["Alpha"])).unwrap().is_some());
    assert!(w.fs.stat(&rel(&["Beta"])).unwrap().is_none());

    // 2. CreateLocalDir hitting an already-existing unowned dir adopts it and counts 1 completed op.
    let w2 = World::new();
    w2.remote.put_folder("d1", "root", "PreExisting", t0());
    let p2 = w2.plan();
    // Dir appears on disk between planning and execution.
    w2.fs.seed_dir(rel(&["PreExisting"]));
    let summary2 = execute_plan(
        &w2.ctx, &w2.acct, &p2, &w2.db, &w2.fs, &w2.remote, &w2.ctrl, None,
    )
    .await
    .unwrap();
    assert_eq!(summary2.completed_ops, 1);
    assert!(
        w2.db
            .get_synced_node(&w2.acct, &FileId("d1".into()))
            .unwrap()
            .is_some()
    );

    // 3. Yielding on a SkipSymlink right after a CreateLocalDir flushes the pending dir batch.
    let w3 = World::new();
    w3.remote.put_folder("d1", "root", "Solo", t0());
    let mut p3 = w3.plan();
    p3.ops.push(gdrox_core::PlannedOp::SkipSymlink {
        rel_path: rel(&["link"]),
    });
    let summary3 = execute_plan_with_options(
        &w3.ctx,
        &w3.acct,
        &p3,
        &w3.db,
        &w3.fs,
        &w3.remote,
        &w3.ctrl,
        &ExecOptions {
            yield_after: Some(std::time::Duration::ZERO),
            ..ExecOptions::default()
        },
    )
    .await
    .unwrap();
    assert!(summary3.yielded_for_refresh);
    assert_eq!(summary3.completed_ops, 1);
    assert!(
        w3.db
            .get_synced_node(&w3.acct, &FileId("d1".into()))
            .unwrap()
            .is_some()
    );
    w3.fs.power_cut();
    assert!(w3.fs.stat(&rel(&["Solo"])).unwrap().is_some());
}

/// #365: a skipped symlink is journaled once per controller, with a code the app can translate.
#[tokio::test]
async fn skipped_symlink_is_journaled_once_with_a_code() {
    let w = World::new();
    let mut p = w.plan();
    for _ in 0..2 {
        p.ops.push(gdrox_core::PlannedOp::SkipSymlink {
            rel_path: rel(&["link"]),
        });
    }
    execute_plan_with_options(
        &w.ctx,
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
    let rows =
        w.db.query_activity(&w.acct, None, Some("skip_symlink"), None, 10)
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].detail.as_deref(),
        Some("symlinks are never followed")
    );
    assert_eq!(
        rows[0].detail_message,
        Some(gdrox_core::types::LocalizedMessage::new(
            "journal_skip_symlink"
        ))
    );
}

/// #366: the code (and args) of every Journal entry for `action`, newest first. Each entry must
/// also keep its English `detail`, which the CLI prints.
fn journal_messages(w: &World, action: &str) -> Vec<gdrox_core::types::LocalizedMessage> {
    w.db.query_activity(&w.acct, None, Some(action), None, 20)
        .unwrap()
        .into_iter()
        .map(|e| {
            assert!(e.detail.is_some(), "{action} lost its English detail");
            e.detail_message
                .unwrap_or_else(|| panic!("{action} entry has no code"))
        })
        .collect()
}

/// #366: keeping both versions of a conflict is journaled with a code the app can translate.
#[tokio::test]
async fn keep_both_resolution_is_journaled_with_a_code() {
    let pre = SafetyPreconditions {
        root_verified: true,
        scan_complete: true,
        account_matches: true,
        rebuild_in_progress: false,
    };
    let mut w = World::new();
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote.put_file(
        "a",
        "root",
        "a.txt",
        "r2",
        b"remote edit".to_vec(),
        t0() + SignedDuration::from_hours(1),
    );
    w.cycle().await.unwrap();
    let cid = w.db.list_conflicts(&w.acct, Some("open")).unwrap()[0].id;
    resolve_conflict(
        &w.acct,
        cid,
        ConflictResolution::KeepBoth,
        ProfileSyncMode::ReadWrite,
        pre,
        w.ctx.now + SignedDuration::from_secs(120),
        &w.db,
        &w.fs,
        &w.remote,
    )
    .await
    .unwrap();
    let resolved = journal_messages(&w, "conflict_resolved");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].code, "journal_conflict_resolved_keep_both");
}
