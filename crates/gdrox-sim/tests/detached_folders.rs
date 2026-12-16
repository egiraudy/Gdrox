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

//! #221: Detached folder lifecycle — re-including clears the detached tag, moving a synced item
//! into a detached folder stops tracking it, detached Drive folders never absorb new local
//! uploads, `gdrox:root-files` cannot be detached, and explicitly `Include`d child subtrees stay
//! synced when a parent is detached.

use gdrox_core::db::SelectionMode;
use gdrox_core::{
    AccountId, FeedId, FileId, FolderSelectionChange, FolderSelectionChangeMode, LocalFs,
    PlanContext, ProfileId, ProfileSyncMode, RelPath, StateDb, SyncController, TreeState,
    VolumeRules, apply_folder_selection_batch, detach_folder, execute_plan, plan,
    recheck_folder_preview, root_files_rule_id,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::Timestamp;

fn t0() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
}

fn rel(segs: &[&str]) -> RelPath {
    RelPath::new(segs.iter().map(|s| s.to_string()).collect())
}

struct World {
    profile: ProfileId,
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
            profile: ProfileId::new("personal").unwrap(),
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

    fn index(&self) {
        for item in self.remote.all_items() {
            self.db
                .upsert_remote_node(&self.acct, &FeedId::MyDrive, &item, None)
                .unwrap();
        }
    }

    async fn cycle(&self) -> (gdrox_core::SyncPlan, gdrox_core::ExecutionSummary) {
        self.index();
        let state = TreeState {
            shared_drive_items: Default::default(),
            remote: self.db.list_remote_nodes(&self.acct).unwrap(),
            local: self.fs.snapshot_local_rows(&self.acct, 1),
            synced: self.db.list_synced_nodes(&self.acct).unwrap(),
            selection_rules: self.db.list_selection_rules(&self.acct).unwrap(),
            detached_local_ids: self.db.list_detached_local_ids(&self.acct).unwrap(),
        };
        let p = plan(&self.ctx, &state);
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
        .await
        .unwrap();
        (p, summary)
    }

    fn detach(&self, folder_id: &str, path: &[&str]) {
        detach_folder(
            &self.profile,
            &self.acct,
            &FileId(folder_id.into()),
            &rel(path),
            t0(),
            &self.db,
            &self.fs,
        )
        .unwrap();
    }
}

async fn setup_detached_d() -> World {
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x-v1".to_vec(), t0());
    w.remote
        .put_file("m", "root", "m.txt", "r1", b"m-v1".to_vec(), t0());
    w.cycle().await;
    w.detach("d", &["D"]);
    w
}

/// P1-1: Re-including a detached folder via `apply_folder_selection_batch` clears its detached
/// tag and resumes uploads/edits/moves.
#[tokio::test]
async fn reinclude_detached_folder_clears_tag_and_resumes_sync() {
    let w = setup_detached_d().await;
    assert_eq!(
        w.fs.stat(&rel(&["D"]))
            .unwrap()
            .unwrap()
            .item_tag
            .as_ref()
            .map(|t| t.key.as_str()),
        Some("detached")
    );

    // While detached, local additions are never uploaded.
    w.fs.seed_file(rel(&["D", "new.txt"]), b"new-bytes".to_vec());
    w.cycle().await;
    assert!(!w.remote.all_items().iter().any(|i| i.name == "new.txt"));

    // Re-include via the standard batch path (`gdrox select include --apply` / UI Save).
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();

    // Tag must be cleared on disk.
    assert!(
        w.fs.stat(&rel(&["D"])).unwrap().unwrap().item_tag.is_none(),
        "detached tag must be removed when re-including"
    );

    // Sync resumes: existing file adopted, new file uploaded, edits uploaded.
    w.cycle().await;
    w.cycle().await;
    assert!(
        w.remote.all_items().iter().any(|i| i.name == "new.txt"),
        "new file in re-included folder must upload"
    );

    w.fs.edit_file_in_place(&rel(&["D", "x.txt"]), b"x-v2".to_vec());
    w.cycle().await;
    assert_eq!(w.remote.read_head_bytes("x").unwrap(), b"x-v2");
}

/// P1-1: Even if the `detached=` xattr is still on disk (e.g., during `recheck_folder_preview`
/// or when the rule is set directly), an explicit `Include` rule takes precedence in the planner.
#[tokio::test]
async fn planner_ignores_detached_tag_when_rule_is_include() {
    let w = setup_detached_d().await;
    w.fs.seed_file(rel(&["D", "new.txt"]), b"new".to_vec());

    // Preview with tag still on disk must preview the upload.
    let preview = recheck_folder_preview(
        &w.ctx,
        &w.acct,
        &FileId("d".into()),
        w.fs.snapshot_local_rows(&w.acct, 2),
        &w.db,
    )
    .unwrap();
    assert_eq!(preview.report.upload_count, 1);

    // Setting Include directly (without removing tag) still uploads.
    w.db.set_selection_rule(&w.acct, &FileId("d".into()), SelectionMode::Include, None)
        .unwrap();
    w.cycle().await;
    w.cycle().await;
    assert!(w.remote.all_items().iter().any(|i| i.name == "new.txt"));
}

/// P1-2: Moving a synced file into a detached folder drops its `synced_node`, leaves Drive
/// untouched, records a Journal notice, and prevents later Drive renames/edits from touching it.
#[tokio::test]
async fn moved_in_synced_file_drops_synced_node_and_stays_untouched() {
    let w = setup_detached_d().await;
    w.remote
        .put_file("e", "root", "e.txt", "r1", b"e-v1".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename(&rel(&["m.txt"]), &rel(&["D", "m.txt"]));
    w.fs.user_rename(&rel(&["e.txt"]), &rel(&["D", "e.txt"]));
    let (_, summary) = w.cycle().await;
    assert_eq!(
        summary.completed_ops, 2,
        "both DetachSyncedItem ops must count as completed"
    );

    // Synced tracking dropped; Drive untouched; Journal notice recorded.
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("m".into()))
            .unwrap()
            .is_none(),
        "moved-in file m must no longer be tracked in synced_node"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("e".into()))
            .unwrap()
            .is_none(),
        "moved-in file e must no longer be tracked in synced_node"
    );
    assert_eq!(w.remote.read_head_bytes("m").unwrap(), b"m-v1");
    assert_eq!(w.remote.read_head_bytes("e").unwrap(), b"e-v1");
    let activity = w.db.query_activity(&w.acct, None, None, None, 50).unwrap();
    assert!(
        activity
            .iter()
            .any(|a| a.rel_path.as_ref() == Some(&rel(&["D", "m.txt"]))),
        "Journal must record a notice for the moved-in item: {activity:?}"
    );

    // Later Drive rename on m and Drive edit on e must NOT pull out or overwrite the detached copies.
    w.remote
        .put_file("m", "root", "renamed.txt", "r1", b"m-v1".to_vec(), t0());
    w.remote
        .put_file("e", "root", "e.txt", "r2", b"e-v2".to_vec(), t0());
    w.cycle().await;

    assert_eq!(w.fs.read_file(&rel(&["D", "m.txt"])).unwrap(), b"m-v1");
    assert_eq!(w.fs.read_file(&rel(&["D", "e.txt"])).unwrap(), b"e-v1");
    // Drive copies must NOT re-download at their old paths on follow-up cycles (#221).
    assert!(
        w.fs.stat(&rel(&["m.txt"])).unwrap().is_none(),
        "moved-in file m.txt must not re-download at its old path"
    );
    assert!(
        w.fs.stat(&rel(&["renamed.txt"])).unwrap().is_none(),
        "moved-in file renamed on Drive must not re-download at its new Drive path"
    );
    assert!(
        w.fs.stat(&rel(&["e.txt"])).unwrap().is_none(),
        "moved-in file e.txt must not re-download at its old path"
    );

    // Moving a detached copy back out into a synced folder uploads it as a new file.
    w.fs.user_rename(&rel(&["D", "m.txt"]), &rel(&["m-back.txt"]));
    w.cycle().await;
    assert!(
        w.remote.all_items().iter().any(|i| i.name == "m-back.txt"),
        "moving an item out of a detached folder must upload it as a new file"
    );
}

/// P1-2: Moving a synced folder (including children and explicitly Included subfolders) into a
/// detached folder stops tracking the subtree without re-downloading it, skips concurrent remote
/// additions under it, and allows cleanly re-including the Drive folder later.
#[tokio::test]
async fn moved_in_synced_folder_stays_detached_and_does_not_redownload() {
    let w = setup_detached_d().await;
    w.remote.put_folder("f", "root", "F", t0());
    w.remote
        .put_file("fa", "f", "a.txt", "r1", b"a-v1".to_vec(), t0());
    w.remote.put_folder("fsub", "f", "Sub", t0());
    w.remote
        .put_file("fb", "fsub", "b.txt", "r1", b"b-v1".to_vec(), t0());
    w.cycle().await;

    // Explicitly Include nested subfolder F/Sub to ensure moving F detaches it too.
    w.db.set_selection_rule(
        &w.acct,
        &FileId("fsub".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();

    // Move F into detached D, while Drive concurrently adds a new file under F.
    w.fs.user_rename_tree(&rel(&["F"]), &rel(&["D", "F"]));
    w.remote
        .put_file("fnew", "f", "remote-new.txt", "r1", b"rn".to_vec(), t0());

    w.cycle().await;
    w.cycle().await;

    assert_eq!(w.fs.read_file(&rel(&["D", "F", "a.txt"])).unwrap(), b"a-v1");
    assert_eq!(
        w.fs.read_file(&rel(&["D", "F", "Sub", "b.txt"])).unwrap(),
        b"b-v1"
    );
    assert!(
        w.fs.stat(&rel(&["F"])).unwrap().is_none(),
        "moved-in folder F must not re-download at its old path"
    );
    assert!(
        w.fs.stat(&rel(&["F", "a.txt"])).unwrap().is_none(),
        "moved-in folder child must not re-download"
    );
    assert!(
        w.fs.stat(&rel(&["F", "remote-new.txt"])).unwrap().is_none(),
        "concurrent remote addition under moved-in folder must not download"
    );
    assert!(
        w.fs.stat(&rel(&["F", "Sub", "b.txt"])).unwrap().is_none(),
        "explicitly Included subfolder inside moved-in folder must not re-download"
    );
    // Drive copies remain intact.
    assert_eq!(w.remote.read_head_bytes("fa").unwrap(), b"a-v1");
    assert_eq!(w.remote.read_head_bytes("fb").unwrap(), b"b-v1");

    // Re-including F later must bring back F/a.txt (children did not get redundant Detached rules).
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("f".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    w.cycle().await;
    assert_eq!(w.fs.read_file(&rel(&["F", "a.txt"])).unwrap(), b"a-v1");
}

/// Pass 2 point 2: A local folder sharing a name with a detached Drive folder must neither
/// upload into the detached Drive folder nor create a duplicate Drive folder.
#[tokio::test]
async fn local_folder_colliding_with_detached_drive_folder_is_left_unsynced() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Photos", t0());
    w.remote
        .put_file("img1", "p", "old.jpg", "r1", b"old".to_vec(), t0());
    w.index();

    // Detach while absent locally (no local copy, no xattr on disk).
    w.detach("p", &["Photos"]);

    // User creates a new local folder with the same name.
    w.fs.seed_dir(rel(&["Photos"]));
    w.fs.seed_file(rel(&["Photos", "fresh.jpg"]), b"fresh".to_vec());

    let (p, _) = w.cycle().await;
    assert_eq!(
        p.report.skipped_count, 2,
        "colliding folder and its child must both be counted as skipped"
    );

    // Drive must still have ONLY the original Photos folder and old.jpg — no upload, no duplicate folder.
    let items = w.remote.all_items();
    let photo_folders: Vec<_> = items.iter().filter(|i| i.name == "Photos").collect();
    assert_eq!(
        photo_folders.len(),
        1,
        "must not create a second Drive folder named Photos: {items:?}"
    );
    assert!(
        !items.iter().any(|i| i.name == "fresh.jpg"),
        "must not upload into the detached Drive folder: {items:?}"
    );
    // Local files remain untouched.
    assert_eq!(
        w.fs.read_file(&rel(&["Photos", "fresh.jpg"])).unwrap(),
        b"fresh"
    );
}

/// Pass 2 point 3: `detach_folder` rejects `gdrox:root-files` directly.
#[tokio::test]
async fn detach_folder_rejects_root_files_rule_id() {
    let w = World::new();
    let res = detach_folder(
        &w.profile,
        &w.acct,
        &root_files_rule_id(),
        &RelPath::root(),
        t0(),
        &w.db,
        &w.fs,
    );
    assert!(
        res.is_err(),
        "detach_folder must reject ROOT_FILES_RULE_ID directly"
    );
    assert!(
        !w.db
            .list_selection_rules(&w.acct)
            .unwrap()
            .contains_key(&root_files_rule_id()),
        "must not commit a Detached rule for ROOT_FILES_RULE_ID"
    );
}

/// Pass 2 point 4: Detaching a parent folder preserves `synced_node` rows (and syncing) of
/// explicitly `Include`d child subtrees.
#[tokio::test]
async fn detach_folder_preserves_explicitly_included_child_subtree() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote
        .put_file("a", "p", "a.txt", "r1", b"a-v1".to_vec(), t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("k", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.cycle().await;

    // Explicitly Include child `Keep` before detaching `Parent`.
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();

    w.detach("p", &["Parent"]);

    // Parent and its direct child are detached (dropped from synced_node).
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("p".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("a".into()))
            .unwrap()
            .is_none()
    );
    // Explicitly Included child subtree stays tracked in synced_node.
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("keep".into()))
            .unwrap()
            .is_some(),
        "explicitly Included child folder Keep must stay in synced_node"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("k".into()))
            .unwrap()
            .is_some(),
        "file under explicitly Included child Keep must stay in synced_node"
    );

    // Edits in Parent stay detached, while edits/additions in Parent/Keep continue syncing.
    w.fs.edit_file_in_place(&rel(&["Parent", "a.txt"]), b"a-v2".to_vec());
    w.fs.edit_file_in_place(&rel(&["Parent", "Keep", "keep.txt"]), b"k-v2".to_vec());
    w.fs.seed_file(rel(&["Parent", "Keep", "added.txt"]), b"added".to_vec());
    w.fs.seed_file(rel(&["Parent", "local-only.txt"]), b"nope".to_vec());
    w.cycle().await;

    assert_eq!(w.remote.read_head_bytes("a").unwrap(), b"a-v1");
    assert_eq!(w.remote.read_head_bytes("k").unwrap(), b"k-v2");
    assert!(w.remote.all_items().iter().any(|i| i.name == "added.txt"));
    assert!(
        !w.remote
            .all_items()
            .iter()
            .any(|i| i.name == "local-only.txt")
    );
}

/// P1-1: Switching a detached folder to `Inherit` under an `Include` parent clears its tag and
/// resumes syncing; switching it to `Exclude` keeps its tag so local copies do not merge-upload.
#[tokio::test]
async fn inherit_clears_detached_tag_while_exclude_keeps_it() {
    let w = setup_detached_d().await;
    w.fs.seed_file(rel(&["D", "local.txt"]), b"local".to_vec());

    // Detached -> Exclude must keep the tag so remaining local files never merge-upload.
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Exclude,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert_eq!(
        w.fs.stat(&rel(&["D"]))
            .unwrap()
            .unwrap()
            .item_tag
            .as_ref()
            .map(|t| t.key.as_str()),
        Some("detached")
    );
    w.cycle().await;
    assert!(!w.remote.all_items().iter().any(|i| i.name == "local.txt"));

    // Restore Detached, then Inherit (under Included root) -> clears tag and uploads local.txt.
    w.detach("d", &["D"]);
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Inherit,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(
        w.fs.stat(&rel(&["D"])).unwrap().unwrap().item_tag.is_none(),
        "Inherit under Included parent must clear detached tag"
    );
    w.cycle().await;
    w.cycle().await;
    assert!(w.remote.all_items().iter().any(|i| i.name == "local.txt"));
}

/// P1-1: Re-including a detached folder that was renamed locally clears the tag on its moved path
/// using `detached_local_file_id`.
#[tokio::test]
async fn reinclude_locally_renamed_detached_folder_clears_tag_at_moved_path() {
    let w = setup_detached_d().await;
    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["D-renamed"]));

    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();

    assert!(
        w.fs.stat(&rel(&["D-renamed"]))
            .unwrap()
            .unwrap()
            .item_tag
            .is_none(),
        "detached tag must be cleared even when the folder was renamed locally"
    );
}

/// P1-1 + DB rebuild safety: a `detached=` tag on disk keeps a folder detached even after a DB
/// rebuild (empty `selection_rules`), until the user explicitly re-includes it.
#[tokio::test]
async fn detached_tag_protects_folder_after_db_rebuild_until_explicit_include() {
    let w = setup_detached_d().await;
    w.fs.seed_file(rel(&["D", "offline.txt"]), b"offline".to_vec());
    w.remote
        .put_file("cloud", "d", "cloud.txt", "r1", b"cloud".to_vec(), t0());

    // Simulate DB rebuild: wipe selection rules and synced rows while xattr stays on disk.
    w.db.clear_selection_rules(&w.acct).unwrap();
    for s in w.db.list_synced_nodes(&w.acct).unwrap() {
        w.db.delete_synced_node(&w.acct, &s.file_id).unwrap();
    }

    w.cycle().await;
    assert!(
        !w.remote.all_items().iter().any(|i| i.name == "offline.txt"),
        "detached xattr must protect folder from uploading after DB rebuild"
    );
    assert!(
        w.fs.stat(&rel(&["D", "cloud.txt"])).unwrap().is_none(),
        "detached xattr must prevent downloading into detached folder after DB rebuild"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("d".into()))
            .unwrap()
            .is_none()
    );

    // Explicit re-include clears the tag and resumes union merge.
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(w.fs.stat(&rel(&["D"])).unwrap().unwrap().item_tag.is_none());
    w.cycle().await;
    w.cycle().await;
    assert!(w.remote.all_items().iter().any(|i| i.name == "offline.txt"));
    assert_eq!(w.fs.read_file(&rel(&["D", "cloud.txt"])).unwrap(), b"cloud");
}

/// P1-2: Persisted `detached_local_file_id` follows a detached folder across local renames even
/// when its `detached=` xattr is absent.
#[tokio::test]
async fn detached_local_file_id_tracks_renamed_folder_without_xattr() {
    let w = setup_detached_d().await;
    // Strip xattr AND rename locally.
    w.fs.remove_tag(&rel(&["D"]), "detached").unwrap();
    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["D-moved"]));

    w.fs.seed_file(rel(&["D-moved", "local.txt"]), b"stay".to_vec());
    w.fs.user_rename(&rel(&["m.txt"]), &rel(&["D-moved", "m.txt"]));

    w.cycle().await;

    assert!(
        !w.remote.all_items().iter().any(|i| i.name == "local.txt"),
        "renamed detached folder must stay detached via detached_local_file_id"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("m".into()))
            .unwrap()
            .is_none(),
        "synced file moved into xattr-less renamed detached folder must drop synced_node"
    );

    // Later Drive rename must not touch D-moved/m.txt.
    w.remote
        .put_file("m", "root", "renamed.txt", "r1", b"m-v1".to_vec(), t0());
    w.cycle().await;
    assert_eq!(
        w.fs.read_file(&rel(&["D-moved", "m.txt"])).unwrap(),
        b"m-v1"
    );
}

/// P1-2: Moving a synced item into a detached folder in the SAME cycle as a Drive rename/edit or
/// Drive trash still drops `synced_node`, leaves the detached copy untouched, and records a notice.
#[tokio::test]
async fn moved_in_synced_file_with_concurrent_drive_change_or_trash_stays_untouched() {
    let w = setup_detached_d().await;
    w.remote
        .put_file("t", "root", "trash-me.txt", "r1", b"t-v1".to_vec(), t0());
    w.cycle().await;

    // Move both into D AND mutate them on Drive before the next cycle runs.
    w.fs.user_rename(&rel(&["m.txt"]), &rel(&["D", "m.txt"]));
    w.fs.user_rename(&rel(&["trash-me.txt"]), &rel(&["D", "trash-me.txt"]));
    w.remote
        .put_file("m", "root", "m-renamed.txt", "r2", b"m-v2".to_vec(), t0());
    w.remote.mark_trashed_remotely("t");

    w.cycle().await;

    assert_eq!(w.fs.read_file(&rel(&["D", "m.txt"])).unwrap(), b"m-v1");
    assert_eq!(
        w.fs.read_file(&rel(&["D", "trash-me.txt"])).unwrap(),
        b"t-v1"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("m".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("t".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        w.db.list_held_items(&w.acct).unwrap().is_empty(),
        "moved-in file trashed on Drive must not be swept into Holding"
    );
    let activity =
        w.db.query_activity(&w.acct, None, Some("detach_moved_item"), None, 50)
            .unwrap();
    assert_eq!(activity.len(), 2, "both moved-in items must be journaled");
}

/// Pass 2 point 2: Detached-folder collision is reported once in Journal, and also works when the
/// detached folder was renamed locally (new folder at old name) or nested inside an excluded folder.
#[tokio::test]
async fn detached_collision_reports_once_and_covers_renamed_and_nested_cases() {
    let w = setup_detached_d().await;
    // Rename detached local D to D-old and create a fresh local folder D.
    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["D-old"]));
    w.fs.seed_dir(rel(&["D"]));
    w.fs.seed_file(rel(&["D", "fresh.txt"]), b"fresh".to_vec());

    // Also: Excluded parent `Archive` with Detached child `Archive/Photos`.
    w.remote.put_folder("arch", "root", "Archive", t0());
    w.remote.put_folder("photos", "arch", "Photos", t0());
    w.remote
        .put_file("oldp", "photos", "old.jpg", "r1", b"old".to_vec(), t0());
    w.index();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("arch".into()),
        SelectionMode::Exclude,
        None,
    )
    .unwrap();
    w.detach("photos", &["Archive", "Photos"]);
    w.fs.seed_dir(rel(&["Archive"]));
    w.fs.seed_file(rel(&["Archive", "ok.txt"]), b"ok".to_vec());
    w.fs.seed_dir(rel(&["Archive", "Photos"]));
    w.fs.seed_file(rel(&["Archive", "Photos", "new.jpg"]), b"nope".to_vec());

    // Run two cycles to verify Journal dedup.
    w.cycle().await;
    w.cycle().await;

    let items = w.remote.all_items();
    assert_eq!(
        items.iter().filter(|i| i.name == "D").count(),
        1,
        "must not create duplicate Drive folder D"
    );
    assert!(!items.iter().any(|i| i.name == "fresh.txt"));
    assert!(
        items.iter().any(|i| i.name == "ok.txt"),
        "non-detached excluded parent Archive still merges ok.txt"
    );
    assert!(
        !items.iter().any(|i| i.name == "new.jpg"),
        "nested detached child Archive/Photos must not absorb uploads"
    );

    let activity =
        w.db.query_activity(&w.acct, None, Some("skip_detached_collision"), None, 50)
            .unwrap();
    assert_eq!(
        activity.len(),
        2,
        "each colliding folder is reported once across cycles: {activity:?}"
    );
}

/// Pass 2 point 4: An explicitly `Include`d child under a locally absent `Detached` parent creates
/// missing bridge ancestor directories on disk without triggering `SkipDetachedCollision`, keeps
/// stray files in the detached parent unsynced, and defers cleanly if a regular file occupies an
/// ancestor path.
#[tokio::test]
async fn included_child_under_absent_detached_parent_creates_bridge_and_syncs() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("mid", "p", "Mid", t0());
    w.remote.put_folder("keep", "mid", "Keep", t0());
    w.remote
        .put_file("k", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.index();

    // Detach Parent while absent locally, explicitly Include Parent/Mid/Keep.
    w.detach("p", &["Parent"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();

    // If a regular file sits at Parent, EnsureDetachedBridge defers without overwriting it
    // (cascading deferral to `Mid`, `Keep`, and `keep.txt`).
    w.fs.seed_file(rel(&["Parent"]), b"user-file".to_vec());
    let (_, s_blocked) = w.cycle().await;
    assert_eq!(s_blocked.completed_ops, 0);
    assert_eq!(s_blocked.deferred_ops, 4);
    assert_eq!(w.fs.read_file(&rel(&["Parent"])).unwrap(), b"user-file");

    // When Parent already exists as a directory while Mid is missing, ensure_parent_dirs keeps
    // Parent, creates Parent/Mid, and downloads Keep.
    w.fs.user_delete(&rel(&["Parent"]));
    w.fs.seed_dir(rel(&["Parent"]));
    w.cycle().await;
    assert_eq!(
        w.fs.stat(&rel(&["Parent"])).unwrap().map(|e| e.kind),
        Some(gdrox_core::EntryKind::Directory),
        "bridge directory Parent must exist on disk so MacOsLocalFs::create_dir succeeds"
    );
    assert_eq!(
        w.fs.stat(&rel(&["Parent", "Mid"])).unwrap().map(|e| e.kind),
        Some(gdrox_core::EntryKind::Directory),
        "nested bridge directory Parent/Mid must be created on disk"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Mid", "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("p".into()))
            .unwrap()
            .is_none(),
        "detached bridge Parent must not be adopted into synced_node"
    );

    // Follow-up cycle: no bogus SkipDetachedCollision; stray files in Parent stay unsynced;
    // edits and additions in Keep sync normally.
    w.fs.seed_file(rel(&["Parent", "stray.txt"]), b"stay".to_vec());
    w.fs.edit_file_in_place(
        &rel(&["Parent", "Mid", "Keep", "keep.txt"]),
        b"k-v2".to_vec(),
    );
    w.fs.seed_file(
        rel(&["Parent", "Mid", "Keep", "added.txt"]),
        b"added".to_vec(),
    );
    w.cycle().await;

    let collisions =
        w.db.query_activity(&w.acct, None, Some("skip_detached_collision"), None, 50)
            .unwrap();
    assert!(
        collisions.is_empty(),
        "detached bridge ancestor must not emit SkipDetachedCollision: {collisions:?}"
    );
    assert!(!w.remote.all_items().iter().any(|i| i.name == "stray.txt"));
    assert_eq!(w.remote.read_head_bytes("k").unwrap(), b"k-v2");
    assert!(w.remote.all_items().iter().any(|i| i.name == "added.txt"));
}

/// Pass 2 point 4: Renaming a detached parent locally keeps its explicitly `Include`d child
/// subtree synced at the renamed local path (no spurious DetachSyncedItem or re-download).
#[tokio::test]
async fn renaming_detached_parent_keeps_explicitly_included_child_synced() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote
        .put_file("a", "p", "a.txt", "r1", b"a-v1".to_vec(), t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("k", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.cycle().await;

    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.detach("p", &["Parent"]);

    // Rename detached Parent locally.
    w.fs.user_rename_tree(&rel(&["Parent"]), &rel(&["Parent-renamed"]));
    w.fs.edit_file_in_place(&rel(&["Parent-renamed", "a.txt"]), b"a-v2".to_vec());
    w.fs.edit_file_in_place(
        &rel(&["Parent-renamed", "Keep", "keep.txt"]),
        b"k-v2".to_vec(),
    );
    w.fs.seed_file(
        rel(&["Parent-renamed", "Keep", "added.txt"]),
        b"added".to_vec(),
    );
    w.remote
        .put_file("cloud", "keep", "cloud.txt", "r1", b"cloud".to_vec(), t0());

    w.cycle().await;

    assert!(
        w.db.get_synced_node(&w.acct, &FileId("keep".into()))
            .unwrap()
            .is_some(),
        "explicitly Included child Keep must stay synced when detached parent is renamed"
    );
    assert!(
        w.fs.stat(&rel(&["Parent"])).unwrap().is_none(),
        "old Parent path must not be recreated"
    );
    assert_eq!(w.remote.read_head_bytes("a").unwrap(), b"a-v1");
    assert_eq!(w.remote.read_head_bytes("k").unwrap(), b"k-v2");
    assert!(w.remote.all_items().iter().any(|i| i.name == "added.txt"));
    assert_eq!(
        w.fs.read_file(&rel(&["Parent-renamed", "Keep", "cloud.txt"]))
            .unwrap(),
        b"cloud"
    );
}

/// P1-1: Re-including an ancestor clears `com.gdrox.detached` tags on descendants whose effective
/// rule transitions to `Include` (e.g., `Detached -> Inherit` under an `Exclude` parent, then
/// parent `Exclude -> Include`).
#[tokio::test]
async fn reincluding_ancestor_clears_descendant_detached_tag() {
    let w = World::new();
    w.remote.put_folder("p", "root", "P", t0());
    w.remote.put_folder("d", "p", "D", t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x-v1".to_vec(), t0());
    w.cycle().await;

    // 1. Detach P/D, exclude P (P/D stays detached on disk).
    w.detach("d", &["P", "D"]);
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("p".into()),
            mode: FolderSelectionChangeMode::Exclude,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    // 2. Switch P/D to Inherit (inherits Exclude from P, so detached tag stays on P/D).
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Inherit,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(
        w.fs.stat(&rel(&["P", "D"]))
            .unwrap()
            .unwrap()
            .item_tag
            .is_some(),
        "detached tag must remain while P/D inherits Exclude"
    );

    // 3. Re-include P: P/D now inherits Include and must have its detached tag cleared.
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("p".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(
        w.fs.stat(&rel(&["P", "D"]))
            .unwrap()
            .unwrap()
            .item_tag
            .is_none(),
        "re-including ancestor P must clear leftover detached tag on P/D"
    );

    w.fs.seed_file(rel(&["P", "D", "local.txt"]), b"local".to_vec());
    w.remote
        .put_file("cloud", "d", "cloud.txt", "r1", b"cloud".to_vec(), t0());
    w.cycle().await;
    w.cycle().await;

    assert!(
        w.remote.all_items().iter().any(|i| i.name == "local.txt"),
        "local file in P/D must upload once ancestor P is re-included"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["P", "D", "cloud.txt"])).unwrap(),
        b"cloud"
    );
}

/// Review #1: Explicitly `Include`d subfolders and files inside a `Detached` parent survive Drive
/// renames, local renames, and Drive move-outs without being falsely detached or deferred.
#[tokio::test]
async fn explicitly_included_subfolder_and_file_in_detached_parent_survive_renames_and_moves() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote
        .put_file("a", "p", "a.txt", "r1", b"a-v1".to_vec(), t0());
    w.remote
        .put_file("pinned", "p", "pinned.txt", "r1", b"pin-v1".to_vec(), t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("k", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.cycle().await;

    // Explicitly Include both folder `Keep` and file `pinned.txt`, then detach `Parent`.
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("pinned".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.detach("p", &["Parent"]);

    // 1. Explicitly Included file inside Detached parent stays synced across edits and renames.
    w.fs.edit_file_in_place(&rel(&["Parent", "pinned.txt"]), b"pin-v2".to_vec());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("pinned".into())),
        Some(&SelectionMode::Include),
        "explicitly Included file inside Detached parent must keep Include rule"
    );
    assert_eq!(w.remote.read_head_bytes("pinned").unwrap(), b"pin-v2");

    // Local rename of explicitly Included file inside Detached parent pushes to Drive.
    w.fs.user_rename(
        &rel(&["Parent", "pinned.txt"]),
        &rel(&["Parent", "pinned-local.txt"]),
    );
    let (_, s_pin) = w.cycle().await;
    assert_eq!(s_pin.deferred_ops, 0);
    assert_eq!(
        w.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "pinned")
            .map(|i| i.name),
        Some("pinned-local.txt".into())
    );

    // 2. Drive renames Keep -> Keep-remote: must RenameLocal, not DetachSyncedItem.
    w.remote.put_folder("keep", "p", "Keep-remote", t0());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("keep".into())),
        Some(&SelectionMode::Include)
    );
    assert!(w.fs.stat(&rel(&["Parent", "Keep"])).unwrap().is_none());
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep-remote", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );

    // 3. User renames Keep-remote -> Keep-local locally and adds a file: must MoveOrRenameRemote
    //    without deferring and upload the new file.
    w.fs.user_rename_tree(
        &rel(&["Parent", "Keep-remote"]),
        &rel(&["Parent", "Keep-local"]),
    );
    w.fs.seed_file(
        rel(&["Parent", "Keep-local", "added.txt"]),
        b"added".to_vec(),
    );
    let (_, s_loc) = w.cycle().await;
    assert_eq!(
        s_loc.deferred_ops, 0,
        "local rename inside detached bridge must not defer"
    );
    assert_eq!(
        w.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "keep")
            .map(|i| i.name),
        Some("Keep-local".into())
    );
    assert!(
        w.remote.all_items().iter().any(|i| i.name == "added.txt"),
        "new file added inside locally renamed Included subfolder must upload"
    );

    // 4. Drive moves Keep-local out of detached Parent to root: must RenameLocal to root/Keep-local.
    w.remote.put_folder("keep", "root", "Keep-local", t0());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("keep".into())),
        Some(&SelectionMode::Include)
    );
    assert!(
        w.fs.stat(&rel(&["Parent", "Keep-local"]))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Keep-local", "keep.txt"])).unwrap(),
        b"k-v1"
    );

    // 5. Moving an explicitly Included folder from root into detached Parent MUST detach it
    //    (its agreed parent is now root, not Parent).
    w.fs.user_rename_tree(&rel(&["Keep-local"]), &rel(&["Parent", "Keep-local"]));
    w.cycle().await;
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("keep".into())),
        Some(&SelectionMode::Detached),
        "explicitly Included folder moved from root into detached Parent must become Detached"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("keep".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        w.fs.stat(&rel(&["Keep-local"])).unwrap().is_none(),
        "detached Keep-local must not re-download at root"
    );
}

/// Review #2: Moving an already-synced explicitly `Include`d folder on Drive into a locally absent
/// `Detached` folder creates the missing detached bridge parent before `RenameLocal` (or defers
/// cleanly if a non-directory occupies the ancestor path).
#[tokio::test]
async fn remote_move_of_included_folder_into_absent_detached_parent_creates_bridge() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("keep", "root", "Keep", t0());
    w.remote
        .put_file("k", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.index();

    // Detach Parent while absent locally; sync Keep at root with an explicit Include rule.
    w.detach("p", &["Parent"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.cycle().await;
    assert!(w.fs.stat(&rel(&["Parent"])).unwrap().is_none());
    assert_eq!(
        w.fs.read_file(&rel(&["Keep", "keep.txt"])).unwrap(),
        b"k-v1"
    );

    // Drive moves Keep into locally absent detached Parent.
    w.remote.put_folder("keep", "p", "Keep", t0());

    // If a regular file sits at Parent, EnsureDetachedBridge defers without overwriting it
    // (cascading deferral to `RenameLocal` for `Keep`).
    w.fs.seed_file(rel(&["Parent"]), b"blocker".to_vec());
    let (_, s_blocked) = w.cycle().await;
    assert_eq!(s_blocked.completed_ops, 0);
    assert_eq!(s_blocked.deferred_ops, 2);
    assert_eq!(w.fs.read_file(&rel(&["Parent"])).unwrap(), b"blocker");
    assert_eq!(
        w.fs.read_file(&rel(&["Keep", "keep.txt"])).unwrap(),
        b"k-v1"
    );

    // Once Parent is free, RenameLocal creates the bridge directory Parent and moves Keep in.
    w.fs.user_delete(&rel(&["Parent"]));
    w.cycle().await;
    assert_eq!(
        w.fs.stat(&rel(&["Parent"])).unwrap().map(|e| e.kind),
        Some(gdrox_core::EntryKind::Directory),
        "RenameLocal into absent detached parent must create the bridge directory first"
    );
    assert!(w.fs.stat(&rel(&["Keep"])).unwrap().is_none());
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("p".into()))
            .unwrap()
            .is_none(),
        "detached bridge Parent must not be adopted into synced_node"
    );
}

/// Review #3: A post-commit `remove_tag` error in a mixed selection batch must not abort purging
/// unchecked folders or untagging other re-included folders.
#[tokio::test]
async fn mixed_selection_batch_completes_purge_even_if_remove_tag_fails() {
    use gdrox_core::{
        ApplySelectionBatchOutcome, Depth, DurableItem, Entry, Fingerprint, FsError, Held,
        Installed, ItemTag, OpId, PurgePermit, Replaced, RootInfo, Scan, Snapshot, Staged,
    };

    struct FailRemoveTagOn<'a> {
        inner: &'a SimFs,
        fail_path: RelPath,
    }

    impl LocalFs for FailRemoveTagOn<'_> {
        fn probe(&self, root: &std::path::Path) -> Result<RootInfo, FsError> {
            self.inner.probe(root)
        }
        fn available_bytes(&self) -> Result<u64, FsError> {
            self.inner.available_bytes()
        }
        fn scan(&self, dir: &RelPath, depth: Depth) -> Result<Scan, FsError> {
            self.inner.scan(dir, depth)
        }
        fn stat(&self, path: &RelPath) -> Result<Option<Entry>, FsError> {
            self.inner.stat(path)
        }
        fn open_staging(&self, op: OpId) -> Result<Staged, FsError> {
            self.inner.open_staging(op)
        }
        fn write_staged(&self, staged: &Staged, offset: u64, data: &[u8]) -> Result<(), FsError> {
            self.inner.write_staged(staged, offset, data)
        }
        fn staged_len(&self, staged: &Staged) -> Result<u64, FsError> {
            self.inner.staged_len(staged)
        }
        fn hash_staged(&self, staged: &Staged) -> Result<(u64, String, String), FsError> {
            self.inner.hash_staged(staged)
        }
        fn hash_held(&self, held: &Held) -> Result<(u64, String, String), FsError> {
            self.inner.hash_held(held)
        }
        fn scan_held(&self, held: &Held) -> Result<Scan, FsError> {
            self.inner.scan_held(held)
        }
        fn prepare_staged_metadata(
            &self,
            staged: &Staged,
            copy_from: Option<&RelPath>,
            mtime_nanos: Option<i128>,
        ) -> Result<(), FsError> {
            self.inner
                .prepare_staged_metadata(staged, copy_from, mtime_nanos)
        }
        fn discard_staged(&self, staged: &Staged) -> Result<(), FsError> {
            self.inner.discard_staged(staged)
        }
        fn snapshot(&self, path: &RelPath, op: OpId) -> Result<Snapshot, FsError> {
            self.inner.snapshot(path, op)
        }
        fn hash_snapshot(&self, snapshot: &Snapshot) -> Result<(u64, String, String), FsError> {
            self.inner.hash_snapshot(snapshot)
        }
        fn read_snapshot_range(
            &self,
            snapshot: &Snapshot,
            offset: u64,
            max_len: usize,
        ) -> Result<Vec<u8>, FsError> {
            self.inner.read_snapshot_range(snapshot, offset, max_len)
        }
        fn discard_snapshot(&self, snapshot: &Snapshot) -> Result<(), FsError> {
            self.inner.discard_snapshot(snapshot)
        }
        fn create(&self, staged: &Staged, to: &RelPath) -> Result<Installed, FsError> {
            self.inner.create(staged, to)
        }
        fn create_dir(&self, path: &RelPath) -> Result<Installed, FsError> {
            self.inner.create_dir(path)
        }
        fn remove_empty_dir(&self, path: &RelPath) -> Result<(), FsError> {
            self.inner.remove_empty_dir(path)
        }
        fn replace(
            &self,
            staged: &Staged,
            to: &RelPath,
            expected: &Fingerprint,
        ) -> Result<Replaced, FsError> {
            self.inner.replace(staged, to, expected)
        }
        fn rename(
            &self,
            from: &RelPath,
            to: &RelPath,
            expected: &Fingerprint,
        ) -> Result<(), FsError> {
            self.inner.rename(from, to, expected)
        }
        fn hold(&self, path: &RelPath, op: OpId) -> Result<Held, FsError> {
            self.inner.hold(path, op)
        }
        fn restore(&self, held: &Held, to: &RelPath) -> Result<(), FsError> {
            self.inner.restore(held, to)
        }
        fn purge(&self, held: &Held, permit: PurgePermit) -> Result<(), FsError> {
            self.inner.purge(held, permit)
        }
        fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError> {
            self.inner.set_tag(path, tag)
        }
        fn remove_tag(&self, path: &RelPath, key: &str) -> Result<(), FsError> {
            if path == &self.fail_path {
                return Err(FsError::PermissionDenied);
            }
            self.inner.remove_tag(path, key)
        }
        fn make_durable(&self, items: &[DurableItem]) -> Result<(), FsError> {
            self.inner.make_durable(items)
        }
    }

    let w = World::new();
    w.remote.put_folder("d1", "root", "D1", t0());
    w.remote
        .put_file("x1", "d1", "x1.txt", "r1", b"x1".to_vec(), t0());
    w.remote.put_folder("d2", "root", "D2", t0());
    w.remote
        .put_file("x2", "d2", "x2.txt", "r1", b"x2".to_vec(), t0());
    w.remote.put_folder("other", "root", "Other", t0());
    w.remote
        .put_file("o1", "other", "o1.txt", "r1", b"o1".to_vec(), t0());
    w.cycle().await;

    w.detach("d1", &["D1"]);
    w.detach("d2", &["D2"]);

    let wrapped = FailRemoveTagOn {
        inner: &w.fs,
        fail_path: rel(&["D1"]),
    };
    let outcome = apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[
            FolderSelectionChange {
                folder_id: FileId("d1".into()),
                mode: FolderSelectionChangeMode::Include,
            },
            FolderSelectionChange {
                folder_id: FileId("d2".into()),
                mode: FolderSelectionChangeMode::Include,
            },
            FolderSelectionChange {
                folder_id: FileId("other".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
        ],
        t0(),
        &w.db,
        &wrapped,
    )
    .expect("remove_tag permission error must not abort a committed selection batch");

    assert!(matches!(
        outcome,
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 3,
            purged_items,
            held_items: 0,
        } if purged_items >= 1
    ));
    assert!(
        w.fs.stat(&rel(&["Other"])).unwrap().is_none(),
        "unchecked folder Other must still be purged"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("other".into()))
            .unwrap()
            .is_none(),
        "unchecked folder Other must have its synced_node dropped"
    );
    assert!(
        w.fs.stat(&rel(&["D2"]))
            .unwrap()
            .unwrap()
            .item_tag
            .is_none(),
        "subsequent re-included folder D2 must still have its tag cleared"
    );
}

/// Review #4: `SimFs::remove_tag` matches `MacOsLocalFs::remove_tag` by returning `NotFound` for
/// missing paths while remaining idempotent on existing paths without the attribute.
#[test]
fn sim_fs_remove_tag_returns_not_found_for_missing_path() {
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    assert!(matches!(
        fs.remove_tag(&rel(&["DoesNotExist"]), "detached"),
        Err(gdrox_core::FsError::NotFound)
    ));
    fs.seed_dir(rel(&["Exists"]));
    fs.remove_tag(&rel(&["Exists"]), "detached").unwrap();
}

/// Review #1a: Explicitly `Include`d subfolders under a sanitized detached bridge (both absent
/// locally and nested under a detached parent) survive Drive renames, local renames, and Drive
/// move-outs without being falsely detached.
#[tokio::test]
async fn sanitized_detached_bridge_preserves_included_child_across_renames_and_move_out() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Client:A", t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("k", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.index();

    // Detach `Client:A` while absent locally, explicitly Include `Keep`.
    w.detach("p", &["Client:A"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.cycle().await;

    let sanitized_parent = "Client\u{A789}A";
    assert_eq!(
        w.fs.read_file(&rel(&[sanitized_parent, "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );

    // 1. Drive renames Keep -> Keep-remote inside sanitized absent detached bridge.
    w.remote.put_folder("keep", "p", "Keep-remote", t0());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("keep".into())),
        Some(&SelectionMode::Include),
        "Drive rename inside sanitized detached bridge must keep Include rule"
    );
    assert_eq!(
        w.fs.read_file(&rel(&[sanitized_parent, "Keep-remote", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );

    // 2. Local rename Keep-remote -> Keep-local pushes to Drive cleanly.
    w.fs.user_rename_tree(
        &rel(&[sanitized_parent, "Keep-remote"]),
        &rel(&[sanitized_parent, "Keep-local"]),
    );
    let (_, s_loc) = w.cycle().await;
    assert_eq!(s_loc.deferred_ops, 0);
    assert_eq!(
        w.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "keep")
            .map(|i| i.name),
        Some("Keep-local".into())
    );

    // 3. Present detached parent with a sanitized intermediate folder `Sub:1` inheriting Detached:
    //    moving `Nested` out on Drive (so `Sub:1` is no longer a bridge) must still RenameLocal.
    w.remote.put_folder("par", "root", "Parent", t0());
    w.remote.put_folder("sub", "par", "Sub:1", t0());
    w.remote.put_folder("nested", "sub", "Nested", t0());
    w.remote
        .put_file("nf", "nested", "n.txt", "r1", b"n-v1".to_vec(), t0());
    w.cycle().await;
    w.db.set_selection_rule(
        &w.acct,
        &FileId("nested".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.detach("par", &["Parent"]);

    let sanitized_sub = "Sub\u{A789}1";
    w.remote.put_folder("nested", "root", "Nested", t0());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("nested".into())),
        Some(&SelectionMode::Include),
        "moving Nested out of sanitized detached intermediate folder must not detach it"
    );
    assert!(
        w.fs.stat(&rel(&["Parent", sanitized_sub, "Nested"]))
            .unwrap()
            .is_none()
    );
    assert_eq!(w.fs.read_file(&rel(&["Nested", "n.txt"])).unwrap(), b"n-v1");
}

/// Review #1b: Moving an inherited child to a shallower Drive path in the same cycle its
/// explicitly `Include`d parent (under a `Detached` folder) is renamed locally or moved deeper on
/// Drive must move the child rather than falsely detaching it due to BFS ordering.
#[tokio::test]
async fn shallow_remote_move_of_child_under_renamed_included_parent_in_detached_folder_stays_synced()
 {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("c1", "keep", "child1.txt", "r1", b"c1".to_vec(), t0());
    w.remote.put_folder("keep2", "p", "Keep2", t0());
    w.remote
        .put_file("c2", "keep2", "child2.txt", "r1", b"c2".to_vec(), t0());
    w.remote.put_folder("arch", "root", "Archive", t0());
    w.remote.put_folder("sub", "arch", "Sub", t0());
    w.cycle().await;

    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep2".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.detach("p", &["Parent"]);

    // 1. Local rename of Parent/Keep -> Parent/Keep-local while Drive moves child1.txt to root.
    w.fs.user_rename_tree(&rel(&["Parent", "Keep"]), &rel(&["Parent", "Keep-local"]));
    w.remote
        .put_file("c1", "root", "child1.txt", "r1", b"c1".to_vec(), t0());
    // 2. Drive moves Parent/Keep2 deeper to Archive/Sub/Keep2 while moving child2.txt to root.
    w.remote.put_folder("keep2", "sub", "Keep2", t0());
    w.remote
        .put_file("c2", "root", "child2.txt", "r1", b"c2".to_vec(), t0());

    w.cycle().await;

    let rules = w.db.list_selection_rules(&w.acct).unwrap();
    assert_eq!(
        rules.get(&FileId("c1".into())),
        None,
        "child1.txt must stay synced, not become Detached"
    );
    assert_eq!(
        rules.get(&FileId("c2".into())),
        None,
        "child2.txt must stay synced, not become Detached"
    );
    assert_eq!(w.fs.read_file(&rel(&["child1.txt"])).unwrap(), b"c1");
    assert_eq!(w.fs.read_file(&rel(&["child2.txt"])).unwrap(), b"c2");
    assert!(
        w.fs.stat(&rel(&["Parent", "Keep-local", "child1.txt"]))
            .unwrap()
            .is_none()
    );
    assert!(w.fs.stat(&rel(&["Parent", "Keep2"])).unwrap().is_none());
    assert!(
        w.fs.stat(&rel(&["Archive", "Sub", "Keep2"]))
            .unwrap()
            .is_some()
    );
    assert_eq!(
        w.remote
            .all_items()
            .into_iter()
            .find(|i| i.id.0 == "keep")
            .map(|i| i.name),
        Some("Keep-local".into())
    );
}

/// Review #1: When a locally-absent `Detached` folder is created on disk as a bridge for an
/// explicitly `Include`d child, it must bind `detached_local_file_id` and its `detached=` tag so
/// a subsequent Drive rename of the detached parent neither uploads a duplicate folder nor splits
/// the included child across old and new directories.
#[tokio::test]
async fn drive_rename_of_absent_detached_bridge_parent_does_not_upload_duplicate_or_split_child() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("kf", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.index();

    // Detach Parent while absent locally; explicitly Include Keep.
    w.detach("p", &["Parent"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    let (_, s1) = w.cycle().await;
    assert_eq!(
        s1.completed_ops, 3,
        "Cycle 1 must complete EnsureDetachedBridge(Parent), CreateLocalDir(Keep), and DownloadNew(keep.txt)"
    );

    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );
    assert!(
        w.db.list_detached_local_ids(&w.acct)
            .unwrap()
            .contains_key(&FileId("p".into())),
        "creating the detached bridge directory must bind detached_local_file_id"
    );
    assert!(
        w.fs.stat(&rel(&["Parent"]))
            .unwrap()
            .unwrap()
            .item_tag
            .as_ref()
            .is_some_and(|t| t.key == "detached"),
        "creating the detached bridge directory must write the detached tag"
    );

    // Put a stray local file in Parent, rename Parent -> Parent-drive on Drive, and add Keep/new.txt.
    w.fs.seed_file(rel(&["Parent", "stray.txt"]), b"stay".to_vec());
    w.remote.put_folder("p", "root", "Parent-drive", t0());
    w.remote
        .put_file("nf", "keep", "new.txt", "r1", b"n-v1".to_vec(), t0());
    w.cycle().await;

    assert!(
        !w.remote
            .all_items()
            .iter()
            .any(|i| i.name == "Parent" && i.id.0 != "p"),
        "must not upload a duplicate Parent folder to Drive after Drive renames it"
    );
    assert!(
        !w.remote.all_items().iter().any(|i| i.name == "stray.txt"),
        "stray local file inside detached bridge Parent must stay unsynced"
    );
    assert!(
        w.fs.stat(&rel(&["Parent-drive"])).unwrap().is_none(),
        "Keep must remain anchored under local Parent rather than splitting into Parent-drive"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v1"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep", "new.txt"]))
            .unwrap(),
        b"n-v1"
    );

    // Re-including Parent via apply_folder_selection_batch clears the bridge's detached tag.
    let outcome = apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("p".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(matches!(
        outcome,
        gdrox_core::ApplySelectionBatchOutcome::Applied { .. }
    ));
    assert!(
        w.fs.stat(&rel(&["Parent"]))
            .unwrap()
            .unwrap()
            .item_tag
            .is_none(),
        "re-including Parent must clear the detached tag written on the bridge directory"
    );
}

/// Review #2: Renaming or moving an intermediate `Detached`-inheriting bridge folder on Drive
/// (`Parent/Mid` -> `Parent/Mid-renamed`, or moving `Mid` out to `root/Mid`) must keep its
/// explicitly `Include`d child subtree synced and move it to the new path rather than silently
/// overwriting its `Include` rule with `Detached`. Moving `Keep` locally into `Parent` directly
/// or into an unrelated detached folder must still detach it.
#[tokio::test]
async fn drive_rename_of_intermediate_detached_bridge_keeps_included_child_synced() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("mid", "p", "Mid", t0());
    w.remote.put_file(
        "dn",
        "mid",
        "detached-note.txt",
        "r1",
        b"stay".to_vec(),
        t0(),
    );
    w.remote.put_folder("keep", "mid", "Keep", t0());
    w.remote
        .put_file("kf", "keep", "keep.txt", "r1", b"k-v1".to_vec(), t0());
    w.remote.put_folder("d2", "root", "OtherDetached", t0());
    w.cycle().await;

    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.detach("p", &["Parent"]);
    w.detach("d2", &["OtherDetached"]);

    // 1. Drive renames intermediate detached bridge Mid -> Mid-renamed, adds Keep/new.txt,
    //    and the user edits Keep/keep.txt locally in the same cycle.
    w.remote.put_folder("mid", "p", "Mid-renamed", t0());
    w.remote
        .put_file("nf", "keep", "new.txt", "r1", b"n-v1".to_vec(), t0());
    w.fs.edit_file_in_place(
        &rel(&["Parent", "Mid", "Keep", "keep.txt"]),
        b"k-v2".to_vec(),
    );
    w.cycle().await;

    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("keep".into())),
        Some(&SelectionMode::Include),
        "Keep must remain Included when intermediate detached bridge Mid is renamed on Drive"
    );
    assert!(
        w.fs.stat(&rel(&["Parent", "Mid", "Keep"]))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Mid-renamed", "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v2"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Mid-renamed", "Keep", "new.txt"]))
            .unwrap(),
        b"n-v1"
    );
    assert_eq!(w.remote.read_head_bytes("kf").unwrap(), b"k-v2");
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Mid", "detached-note.txt"]))
            .unwrap(),
        b"stay",
        "detached sibling files inside Parent/Mid must remain untouched"
    );

    // 2. Drive moves Mid out of Parent to root/Mid: Mid becomes Included and Keep moves to Mid-renamed/Keep.
    w.remote.put_folder("mid", "root", "Mid-renamed", t0());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("keep".into())),
        Some(&SelectionMode::Include),
        "Keep must stay Included when Mid is moved out of detached Parent on Drive"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Mid-renamed", "Keep", "keep.txt"]))
            .unwrap(),
        b"k-v2"
    );

    // 3. Negative guards: moving an explicitly Included folder locally directly into Parent,
    //    into a deeper explicitly-detached subfolder Parent/SubDet, into an unrelated detached
    //    folder OtherDetached, or from a normal synced parent Work into OtherDetached all detach it.
    w.remote.put_folder("mid2", "p", "Mid2", t0());
    w.remote.put_folder("subdet", "p", "SubDet", t0());
    w.remote.put_folder("k_up", "mid2", "KeepUp", t0());
    w.remote.put_folder("k_sub", "mid2", "KeepSub", t0());
    w.remote.put_folder("k_other", "mid2", "KeepOther", t0());
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("k_work", "work", "KeepWork", t0());
    w.db.set_selection_rule(
        &w.acct,
        &FileId("k_up".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("k_sub".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("k_other".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("k_work".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.cycle().await;
    w.fs.seed_dir(rel(&["Parent", "SubDet"]));
    w.detach("subdet", &["Parent", "SubDet"]);

    w.fs.user_rename_tree(
        &rel(&["Parent", "Mid2", "KeepUp"]),
        &rel(&["Parent", "KeepUp"]),
    );
    w.fs.user_rename_tree(
        &rel(&["Parent", "Mid2", "KeepSub"]),
        &rel(&["Parent", "SubDet", "KeepSub"]),
    );
    w.fs.user_rename_tree(
        &rel(&["Parent", "Mid2", "KeepOther"]),
        &rel(&["OtherDetached", "KeepOther"]),
    );
    w.fs.user_rename_tree(
        &rel(&["Work", "KeepWork"]),
        &rel(&["OtherDetached", "KeepWork"]),
    );
    w.cycle().await;

    let rules = w.db.list_selection_rules(&w.acct).unwrap();
    assert_eq!(
        rules.get(&FileId("k_up".into())),
        Some(&SelectionMode::Detached),
        "moving KeepUp directly into detached Parent must detach it"
    );
    assert_eq!(
        rules.get(&FileId("k_sub".into())),
        Some(&SelectionMode::Detached),
        "moving KeepSub into deeper explicitly-detached Parent/SubDet must detach it"
    );
    assert_eq!(
        rules.get(&FileId("k_other".into())),
        Some(&SelectionMode::Detached),
        "moving KeepOther into unrelated OtherDetached must detach it"
    );
    assert_eq!(
        rules.get(&FileId("k_work".into())),
        Some(&SelectionMode::Detached),
        "moving explicitly-Included KeepWork from synced Work into OtherDetached must detach it"
    );
}

/// Review #1: When Drive renames a synced folder (`A -> A-old`) and reuses its old name for an
/// absent `Detached` bridge (`D -> A`, both explicit `bind_detached_rule = true` and intermediate
/// `bind_detached_rule = false`), the planner/executor must defer the bridge until `RenameLocal`
/// frees the path instead of detaching `A` or stealing `A`'s `local_file_id`.
#[tokio::test]
async fn detached_bridge_reusing_renamed_synced_folder_name_defers_instead_of_detaching_it() {
    let w = World::new();
    // Case A: top-level synced folder A renamed to A-old while absent explicit detached D -> A.
    w.remote.put_folder("a", "root", "A", t0());
    w.remote
        .put_file("af", "a", "important.txt", "r1", b"imp".to_vec(), t0());
    // Case B: inside detached Parent, synced explicitly-Included Parent/SubA renamed to
    // Parent/SubA-old while absent intermediate detached-inheriting Mid -> SubA.
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("suba", "p", "SubA", t0());
    w.remote.put_file(
        "subaf",
        "suba",
        "sub-imp.txt",
        "r1",
        b"sub-imp".to_vec(),
        t0(),
    );
    w.cycle().await;

    w.db.set_selection_rule(
        &w.acct,
        &FileId("suba".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.detach("p", &["Parent"]);

    // Add absent detached bridge D/Keep and absent intermediate detached bridge Parent/Mid/Keep2.
    w.remote.put_folder("d", "root", "D", t0());
    w.remote.put_folder("keep", "d", "Keep", t0());
    w.remote
        .put_file("kf", "keep", "keep.txt", "r1", b"keep".to_vec(), t0());
    w.remote.put_folder("mid", "p", "Mid", t0());
    w.remote.put_folder("keep2", "mid", "Keep2", t0());
    w.remote
        .put_file("kf2", "keep2", "keep2.txt", "r1", b"keep2".to_vec(), t0());
    w.index();
    w.detach("d", &["D"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep2".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();

    // Drive renames A -> A-old & D -> A, and Parent/SubA -> Parent/SubA-old & Parent/Mid -> Parent/SubA.
    w.remote.put_folder("a", "root", "A-old", t0());
    w.remote.put_folder("d", "root", "A", t0());
    w.remote.put_folder("suba", "p", "SubA-old", t0());
    w.remote.put_folder("mid", "p", "SubA", t0());

    // Cycle 1: EnsureDetachedBridge(A) and EnsureDetachedBridge(Parent/SubA) defer while
    // RenameLocal frees both paths.
    let (_, s1) = w.cycle().await;
    assert!(
        s1.deferred_ops > 0,
        "detached bridges colliding with renaming synced folders must defer on Cycle 1"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["A-old", "important.txt"])).unwrap(),
        b"imp"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "SubA-old", "sub-imp.txt"]))
            .unwrap(),
        b"sub-imp"
    );
    assert!(
        w.fs.stat(&rel(&["A-old"]))
            .unwrap()
            .unwrap()
            .item_tag
            .is_none(),
        "renamed synced folder A-old must not be tagged detached"
    );
    assert!(
        w.fs.stat(&rel(&["A-old", "Keep"])).unwrap().is_none(),
        "Keep must not be created inside renamed synced folder A-old"
    );
    assert!(
        w.fs.stat(&rel(&["Parent", "SubA-old", "Keep2"]))
            .unwrap()
            .is_none(),
        "Keep2 must not be created inside renamed synced folder Parent/SubA-old"
    );

    // Cycle 2: freed paths now receive the detached bridges and their Included children.
    w.cycle().await;
    let rules = w.db.list_selection_rules(&w.acct).unwrap();
    assert_eq!(
        rules.get(&FileId("a".into())),
        None,
        "A must stay synced, not become Detached"
    );
    assert_eq!(
        rules.get(&FileId("suba".into())),
        Some(&SelectionMode::Include),
        "SubA must stay Included, not become Detached"
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("a".into()))
            .unwrap()
            .is_some()
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("suba".into()))
            .unwrap()
            .is_some()
    );
    assert_eq!(
        w.fs.read_file(&rel(&["A", "Keep", "keep.txt"])).unwrap(),
        b"keep"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "SubA", "Keep2", "keep2.txt"]))
            .unwrap(),
        b"keep2"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["A-old", "important.txt"])).unwrap(),
        b"imp"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "SubA-old", "sub-imp.txt"]))
            .unwrap(),
        b"sub-imp"
    );
}

/// Review #2: An explicit `Exclude` bridge folder inside a `Detached` parent (`Parent` Detached ->
/// `Excl` Exclude -> `Keep` Include) must keep its `Exclude` rule and `synced_node` across
/// subsequent cycles and Drive renames instead of emitting `DetachSyncedItem`.
#[tokio::test]
async fn exclude_bridge_inside_detached_parent_stays_excluded_across_cycles_and_renames() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("excl", "p", "Excl", t0());
    w.remote.put_folder("keep", "excl", "Keep", t0());
    w.remote
        .put_file("kf", "keep", "keep.txt", "r1", b"keep".to_vec(), t0());
    w.index();

    w.detach("p", &["Parent"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("excl".into()),
        SelectionMode::Exclude,
        None,
    )
    .unwrap();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();

    // Pre-existing local file inside an unsynced Included subfolder under Detached Parent must
    // still upload on Cycle 1 (exercises initial `included_override_prefixes` before synced rows exist).
    w.fs.seed_dir(rel(&["Parent"]));
    w.fs.seed_dir(rel(&["Parent", "Excl"]));
    w.fs.seed_dir(rel(&["Parent", "Excl", "Keep"]));
    w.fs.seed_file(
        rel(&["Parent", "Excl", "Keep", "local.txt"]),
        b"local".to_vec(),
    );

    w.cycle().await;
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Excl", "Keep", "keep.txt"]))
            .unwrap(),
        b"keep"
    );
    assert!(
        w.remote.all_items().iter().any(|i| i.name == "local.txt"),
        "pre-existing local file inside unsynced Keep under Detached Parent must upload on Cycle 1"
    );

    // Cycle 2 with no changes must be a complete no-op and preserve Excl's Exclude rule.
    let (p2, _) = w.cycle().await;
    assert!(
        p2.ops.is_empty(),
        "Cycle 2 should be a no-op, got: {:?}",
        p2.ops.iter().map(|o| o.describe()).collect::<Vec<_>>()
    );
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("excl".into())),
        Some(&SelectionMode::Exclude)
    );
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("excl".into()))
            .unwrap()
            .is_some()
    );

    // Drive renaming Excl -> Excl-renamed moves the bridge cleanly instead of detaching it.
    w.remote.put_folder("excl", "p", "Excl-renamed", t0());
    w.cycle().await;
    assert_eq!(
        w.db.list_selection_rules(&w.acct)
            .unwrap()
            .get(&FileId("excl".into())),
        Some(&SelectionMode::Exclude)
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Excl-renamed", "Keep", "keep.txt"]))
            .unwrap(),
        b"keep"
    );
    assert!(w.fs.stat(&rel(&["Parent", "Excl"])).unwrap().is_none());
}

/// Review #3: Re-including a `Detached` parent while moving its explicitly `Include`d child into
/// another `Detached` folder (or moving an intermediate detached bridge out on Drive while the
/// child was moved locally into a same-named tracked detached folder) must detach the moved child
/// instead of pulling it back out of the detached folder.
#[tokio::test]
async fn reincluding_detached_parent_while_moving_included_child_into_other_detached_detaches_it() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("kf", "keep", "keep.txt", "r1", b"keep".to_vec(), t0());
    w.remote.put_folder("keep2", "p", "Keep2", t0());
    w.remote
        .put_file("kf2", "keep2", "keep2.txt", "r1", b"keep2".to_vec(), t0());
    w.remote.put_folder("d2", "root", "OtherDet", t0());
    w.remote.put_folder("d2_sub", "d2", "Sub", t0());
    // Also test a tracked detached folder Archive/Mid sharing a name with an intermediate Mid
    // that Drive moves to root/Mid.
    w.remote.put_folder("p2", "root", "Parent2", t0());
    w.remote.put_folder("mid", "p2", "Mid", t0());
    w.remote.put_folder("keep3", "mid", "Keep3", t0());
    w.remote
        .put_file("kf3", "keep3", "keep3.txt", "r1", b"keep3".to_vec(), t0());
    w.remote.put_folder("arch", "root", "Archive", t0());
    w.remote.put_folder("arch_mid", "arch", "Mid", t0());
    w.cycle().await;

    for id in ["keep", "keep2", "keep3"] {
        w.db.set_selection_rule(&w.acct, &FileId(id.into()), SelectionMode::Include, None)
            .unwrap();
    }
    w.detach("p", &["Parent"]);
    w.detach("d2", &["OtherDet"]);
    w.detach("p2", &["Parent2"]);
    w.detach("arch_mid", &["Archive", "Mid"]);

    // 1. Re-include Parent and move Keep into OtherDet/Keep and Keep2 into OtherDet/Sub/Keep2.
    apply_folder_selection_batch(
        &w.acct,
        &w.ctx.root_folder_id,
        &[FolderSelectionChange {
            folder_id: FileId("p".into()),
            mode: FolderSelectionChangeMode::Include,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    w.fs.user_rename_tree(&rel(&["Parent", "Keep"]), &rel(&["OtherDet", "Keep"]));
    w.fs.user_rename_tree(
        &rel(&["Parent", "Keep2"]),
        &rel(&["OtherDet", "Sub", "Keep2"]),
    );

    // 2. Drive moves Parent2/Mid -> root/Mid while user moves Keep3 into tracked Archive/Mid/Keep3.
    w.remote.put_folder("mid", "root", "Mid", t0());
    w.fs.user_rename_tree(
        &rel(&["Parent2", "Mid", "Keep3"]),
        &rel(&["Archive", "Mid", "Keep3"]),
    );

    w.cycle().await;

    let rules = w.db.list_selection_rules(&w.acct).unwrap();
    assert_eq!(
        rules.get(&FileId("keep".into())),
        Some(&SelectionMode::Detached),
        "Keep moved into OtherDet must detach rather than being yanked back to Parent"
    );
    assert_eq!(
        rules.get(&FileId("keep2".into())),
        Some(&SelectionMode::Detached),
        "Keep2 moved into OtherDet/Sub must detach rather than being yanked back to Parent"
    );
    assert_eq!(
        rules.get(&FileId("keep3".into())),
        Some(&SelectionMode::Detached),
        "Keep3 moved into tracked detached Archive/Mid must detach even when Mid moves to root"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["OtherDet", "Keep", "keep.txt"]))
            .unwrap(),
        b"keep"
    );
    assert!(w.fs.stat(&rel(&["Parent", "Keep"])).unwrap().is_none());
    assert_eq!(
        w.fs.read_file(&rel(&["OtherDet", "Sub", "Keep2", "keep2.txt"]))
            .unwrap(),
        b"keep2"
    );
    assert!(w.fs.stat(&rel(&["Parent", "Keep2"])).unwrap().is_none());
    assert_eq!(
        w.fs.read_file(&rel(&["Archive", "Mid", "Keep3", "keep3.txt"]))
            .unwrap(),
        b"keep3"
    );
    assert!(w.fs.stat(&rel(&["Mid", "Keep3"])).unwrap().is_none());
}

/// Review #4: When `EnsureDetachedBridge` defers because a regular file occupies the bridge path,
/// deferring `RenameLocal` for an already-synced `Include`d folder must also defer child
/// `DownloadReplace`, `UploadUpdate`, and `ResolveEditConflict` ops rather than running them
/// against the uncreated destination path.
#[tokio::test]
async fn deferred_rename_into_blocked_detached_bridge_defers_child_updates_and_conflicts() {
    let w = World::new();
    w.remote.put_folder("p", "root", "Parent", t0());
    w.remote.put_folder("keep", "root", "Keep", t0());
    w.remote
        .put_file("k_down", "keep", "down.txt", "r1", b"d-v1".to_vec(), t0());
    w.remote
        .put_file("k_up", "keep", "up.txt", "r1", b"u-v1".to_vec(), t0());
    w.remote
        .put_file("k_conf", "keep", "conf.txt", "r1", b"c-v1".to_vec(), t0());
    w.index();
    w.detach("p", &["Parent"]);
    w.db.set_selection_rule(
        &w.acct,
        &FileId("keep".into()),
        SelectionMode::Include,
        None,
    )
    .unwrap();
    w.cycle().await;

    // A regular file blocks Parent on disk.
    w.fs.seed_file(rel(&["Parent"]), b"blocker".to_vec());
    // Drive moves Keep into Parent/Keep, edits down.txt, edits conf.txt; local edits up.txt & conf.txt.
    w.remote.put_folder("keep", "p", "Keep", t0());
    w.remote
        .put_file("k_down", "keep", "down.txt", "r2", b"d-v2".to_vec(), t0());
    w.remote.put_file(
        "k_conf",
        "keep",
        "conf.txt",
        "r2",
        b"c-remote".to_vec(),
        t0(),
    );
    w.fs.edit_file_in_place(&rel(&["Keep", "up.txt"]), b"u-local".to_vec());
    w.fs.edit_file_in_place(&rel(&["Keep", "conf.txt"]), b"c-local".to_vec());

    let (_, s1) = w.cycle().await;
    assert_eq!(
        s1.completed_ops, 0,
        "all ops under blocked bridge Parent must defer, got summary: {s1:?}"
    );
    assert_eq!(
        s1.deferred_ops, 5,
        "EnsureDetachedBridge + RenameLocal + DownloadReplace + UploadUpdate + ResolveEditConflict must defer"
    );
    assert!(
        w.fs.stat(&rel(&["Parent", "Keep", "down.txt"]))
            .unwrap()
            .is_none(),
        "must not write a phantom DownloadReplace under blocked Parent"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Keep", "down.txt"])).unwrap(),
        b"d-v1"
    );
    assert_eq!(
        w.remote.read_head_bytes("k_up").unwrap(),
        b"u-v1",
        "UploadUpdate must defer while parent RenameLocal is deferred"
    );

    // Once the user removes the blocking file, the next cycle moves Keep and applies all 3 child ops.
    w.fs.user_delete(&rel(&["Parent"]));
    w.cycle().await;
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep", "down.txt"]))
            .unwrap(),
        b"d-v2"
    );
    assert_eq!(w.remote.read_head_bytes("k_up").unwrap(), b"u-local");
    assert_eq!(
        w.fs.read_file(&rel(&["Parent", "Keep", "conf.txt"]))
            .unwrap(),
        b"c-remote"
    );
}
