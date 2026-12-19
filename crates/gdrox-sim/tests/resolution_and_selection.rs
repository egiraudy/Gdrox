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

//! #236: conflict resolution, restoring from Holding, and selective sync checks that the first
//! mutation run found untested.

use gdrox_core::db::SelectionMode;
use gdrox_core::{
    AccountId, ApplySelectionBatchOutcome, ConflictError, ConflictResolution, FeedId, FileId,
    FolderSelectionChange, FolderSelectionChangeMode, LocalFs, OpId, PlanContext, ProfileSyncMode,
    ROOT_FILES_ROW_NAME, RelPath, SafetyPreconditions, StateDb, SyncController, TreeState,
    VolumeRules, apply_folder_selection_batch, execute_plan, plan, resolve_conflict,
    resolve_conflict_paths, restore_held_item, root_files_rule_id, selection_download_bytes,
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

    fn index(&self) {
        for item in self.remote.all_items() {
            self.db
                .upsert_remote_node(&self.acct, &FeedId::MyDrive, &item, None)
                .unwrap();
        }
    }

    async fn cycle(&self) {
        self.index();
        let state = TreeState {
            detached_local_ids: self.db.list_detached_local_ids(&self.acct).unwrap(),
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
        .unwrap();
    }

    async fn resolve(&self, id: i64, r: ConflictResolution) -> Result<String, ConflictError> {
        resolve_conflict(
            &self.acct,
            id,
            r,
            ProfileSyncMode::ReadWrite,
            SafetyPreconditions::default(),
            t0(),
            &self.db,
            &self.fs,
            &self.remote,
        )
        .await
    }

    fn held_expire_after_30_days(&self) {
        let held = self.db.list_held_items(&self.acct).unwrap();
        assert!(!held.is_empty());
        for h in held {
            assert_eq!(
                h.expires_at,
                h.held_at + SignedDuration::from_hours(30 * 24),
                "{h:?}"
            );
        }
    }

    fn exclude_change(
        &self,
        id: &str,
        mode: FolderSelectionChangeMode,
    ) -> ApplySelectionBatchOutcome {
        apply_folder_selection_batch(
            &self.acct,
            &FileId("root".into()),
            &[FolderSelectionChange {
                folder_id: FileId(id.into()),
                mode,
            }],
            t0(),
            &self.db,
            &self.fs,
        )
        .unwrap()
    }
}

// ---- conflicts ---------------------------------------------------------------------------

/// Notes/c.txt edited on both sides: an open conflict with a local conflicted copy.
async fn edit_edit_conflict() -> (World, i64) {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Notes", t0());
    w.remote
        .put_file("f-c", "dir", "c.txt", "r1", b"base".to_vec(), t0());
    w.cycle().await;
    w.fs.edit_file_in_place(&rel(&["Notes", "c.txt"]), b"local-v2".to_vec());
    w.remote
        .put_file("f-c", "dir", "c.txt", "r2", b"remote-v2".to_vec(), t0());
    w.cycle().await;
    let open = w.db.list_conflicts(&w.acct, Some("open")).unwrap();
    assert_eq!(open.len(), 1);
    (w, open[0].id)
}

#[tokio::test]
async fn keep_remote_holds_the_copy_for_30_days() {
    let (w, id) = edit_edit_conflict().await;
    w.resolve(id, ConflictResolution::KeepRemote).await.unwrap();
    w.held_expire_after_30_days();
}

#[tokio::test]
async fn keep_local_holds_both_displaced_files_for_30_days() {
    let (w, id) = edit_edit_conflict().await;
    w.resolve(id, ConflictResolution::KeepLocal).await.unwrap();
    assert_eq!(w.db.list_held_items(&w.acct).unwrap().len(), 2);
    w.held_expire_after_30_days();
}

#[tokio::test]
async fn delete_again_holds_the_edit_for_30_days() {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Notes", t0());
    w.remote
        .put_file("f-n", "dir", "draft.txt", "r1", b"v1".to_vec(), t0());
    w.cycle().await;
    w.fs.edit_file_in_place(&rel(&["Notes", "draft.txt"]), b"local edit".to_vec());
    w.remote.mark_trashed_remotely("f-n");
    w.cycle().await;
    let id = w.db.list_conflicts(&w.acct, Some("open")).unwrap()[0].id;
    w.resolve(id, ConflictResolution::DeleteAgain)
        .await
        .unwrap();
    w.held_expire_after_30_days();
}

/// Rewriting the conflicted copy with the same number of bytes still counts as a change.
#[tokio::test]
async fn copy_rewritten_with_the_same_size_is_refused() {
    let (w, id) = edit_edit_conflict().await;
    let conflict =
        w.db.list_conflicts(&w.acct, Some("open"))
            .unwrap()
            .remove(0);
    let copy = resolve_conflict_paths(&w.acct, &conflict, &w.db, &w.fs)
        .unwrap()
        .conflicted_copy_path
        .unwrap();
    let before = w.fs.stat(&copy).unwrap().unwrap().fingerprint;
    w.fs.edit_file_in_place(&copy, b"LOCAL-V2".to_vec());
    let after = w.fs.stat(&copy).unwrap().unwrap().fingerprint;
    assert_eq!(before.size, after.size);
    let err = w
        .resolve(id, ConflictResolution::KeepRemote)
        .await
        .unwrap_err();
    assert!(matches!(err, ConflictError::ModifiedSinceShown), "{err:?}");
}

// ---- restoring from Holding --------------------------------------------------------------

/// A restore never overwrites: the first free name is "(restored <date>)", then numbered.
#[tokio::test]
async fn restore_over_an_existing_file_picks_a_dated_name() {
    let w = World::new();
    let mut restored = Vec::new();
    for op in 1..=2u64 {
        w.fs.seed_file(rel(&["a.txt"]), format!("old {op}").into_bytes());
        let held = w.fs.hold(&rel(&["a.txt"]), OpId(op)).unwrap();
        w.db.record_held_item(&gdrox_core::HeldItemRow {
            id: 0,
            account_id: w.acct.clone(),
            file_id: None,
            original_rel_path: rel(&["a.txt"]),
            held_path: held.path.display().to_string(),
            reason: "test".into(),
            reason_message: None,
            size_bytes: 5,
            held_at: t0(),
            expires_at: t0() + SignedDuration::from_hours(30 * 24),
            content_stamp: None,
        })
        .unwrap();
    }
    w.fs.seed_file(rel(&["a.txt"]), b"current".to_vec());
    for h in w.db.list_held_items(&w.acct).unwrap() {
        restored.push(restore_held_item(&w.acct, h.id, t0(), 255, &w.db, &w.fs).unwrap());
    }
    let names: Vec<String> = restored.iter().map(|p| p.to_string()).collect();
    assert!(
        names.contains(&"a (restored 2027-01-15).txt".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"a (restored 2027-01-15 1).txt".to_string()),
        "{names:?}"
    );
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"current");
}

// ---- selective sync ----------------------------------------------------------------------

/// What checking a folder back will download: its files that aren't synced, trashed, Google
/// files, or already on disk at the same size.
#[tokio::test]
async fn download_estimate_counts_only_what_must_be_fetched() {
    let w = World::new();
    w.remote.put_folder("big", "root", "Big", t0());
    w.remote.put_folder("other", "root", "Other", t0());
    w.remote
        .put_file("a", "big", "a.bin", "r1", vec![0; 100], t0());
    w.remote
        .put_file("b", "big", "b.bin", "r1", vec![0; 200], t0());
    w.remote.mark_trashed_remotely("b");
    w.remote.put_stub(
        "doc",
        "big",
        "Doc",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    w.remote
        .put_file("c", "big", "c.bin", "r1", vec![0; 400], t0());
    w.remote
        .put_file("d", "big", "d.bin", "r1", vec![0; 500], t0());
    w.remote
        .put_file("e", "other", "e.bin", "r1", vec![0; 50], t0());
    w.index();
    for f in ["big", "other"] {
        w.db.set_selection_rule(&w.acct, &FileId(f.into()), SelectionMode::Exclude, None)
            .unwrap();
    }
    // An already selected folder's files aren't part of what this change downloads.
    w.remote.put_folder("inc", "root", "Included", t0());
    w.remote
        .put_file("n", "inc", "n.bin", "r1", vec![0; 30], t0());
    w.index();
    w.db.set_selection_rule(&w.acct, &FileId("inc".into()), SelectionMode::Include, None)
        .unwrap();
    w.fs.seed_file(rel(&["Big", "c.bin"]), vec![1; 400]);
    w.fs.seed_file(rel(&["Big", "d.bin"]), vec![1; 7]);

    let bytes = |changes: &[(&str, FolderSelectionChangeMode)]| {
        let changes: Vec<_> = changes
            .iter()
            .map(|(id, mode)| FolderSelectionChange {
                folder_id: FileId((*id).into()),
                mode: *mode,
            })
            .collect();
        selection_download_bytes(&w.acct, &FileId("root".into()), &changes, &w.db, &w.fs).unwrap()
    };
    use FolderSelectionChangeMode::*;
    assert_eq!(bytes(&[("big", Include)]), 100 + 500);
    assert_eq!(bytes(&[("big", Inherit)]), 100 + 500);
    assert_eq!(
        bytes(&[("big", Include), ("other", Include)]),
        100 + 500 + 50
    );
    assert_eq!(bytes(&[("big", Exclude)]), 0);
}

/// Checking "files at the root" back counts the loose root files, not the folders' contents.
#[tokio::test]
async fn download_estimate_for_root_files() {
    let w = World::new();
    w.remote.put_folder("big", "root", "Big", t0());
    w.remote
        .put_file("r", "root", "r.bin", "r1", vec![0; 7], t0());
    w.remote
        .put_file("a", "big", "a.bin", "r1", vec![0; 100], t0());
    w.index();
    w.db.set_selection_rule(
        &w.acct,
        &FileId("root".into()),
        SelectionMode::Exclude,
        None,
    )
    .unwrap();
    let change = [FolderSelectionChange {
        folder_id: root_files_rule_id(),
        mode: FolderSelectionChangeMode::Include,
    }];
    assert_eq!(
        selection_download_bytes(&w.acct, &FileId("root".into()), &change, &w.db, &w.fs).unwrap(),
        7
    );
}

/// A synced folder holding only one of these blocks unchecking it.
async fn blocks_uncheck(name: &str, bytes: &[u8]) -> bool {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Work", t0());
    w.remote
        .put_file("f", "dir", "a.txt", "r1", b"synced".to_vec(), t0());
    w.cycle().await;
    if name == "a.txt" {
        w.fs.edit_file_in_place(&rel(&["Work", "a.txt"]), bytes.to_vec());
    } else {
        w.fs.seed_file(rel(&["Work", name]), bytes.to_vec());
    }
    matches!(
        w.exclude_change("dir", FolderSelectionChangeMode::Exclude),
        ApplySelectionBatchOutcome::BlockedDirty { .. }
    )
}

#[tokio::test]
async fn lock_files_and_same_size_edits_block_an_uncheck() {
    assert!(blocks_uncheck("~$report.docx", b"x").await, "Office lock");
    assert!(
        blocks_uncheck(".~lock.sheet.ods#", b"x").await,
        "LibreOffice lock"
    );
    assert!(blocks_uncheck(".#notes.txt", b"x").await, "Emacs lock");
    assert!(
        blocks_uncheck(".gdrox-internal", b"x").await,
        "Gdrox internal"
    );
    assert!(
        blocks_uncheck("a.txt", b"SYNCED").await,
        "edited, same size"
    );
    assert!(
        !blocks_uncheck("upload.tmp", b"x").await,
        "temp file: held, not blocking"
    );
}

/// Unchecking counts the folder and its synced file as purged; the temp file goes to Holding
/// for 30 days instead.
#[tokio::test]
async fn uncheck_purges_synced_items_and_holds_temp_files() {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Work", t0());
    w.remote
        .put_file("f", "dir", "a.txt", "r1", b"synced".to_vec(), t0());
    w.cycle().await;
    w.fs.seed_file(rel(&["Work", "upload.tmp"]), b"x".to_vec());
    assert_eq!(
        w.exclude_change("dir", FolderSelectionChangeMode::Exclude),
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 1,
            purged_items: 2,
            held_items: 1,
        }
    );
    w.held_expire_after_30_days();
}

/// The single-folder uncheck reports the folder plus its contents as purged.
#[tokio::test]
async fn single_folder_uncheck_counts_the_folder_too() {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Work", t0());
    w.remote
        .put_file("f", "dir", "a.txt", "r1", b"synced".to_vec(), t0());
    w.remote
        .put_file("g", "dir", "b.txt", "r1", b"synced".to_vec(), t0());
    w.cycle().await;
    let out = gdrox_core::uncheck_folder(
        &w.acct,
        &FileId("dir".into()),
        &rel(&["Work"]),
        t0(),
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    assert!(
        matches!(
            out,
            gdrox_core::UncheckOutcome::ExcludedAndPurged { purged_items: 3 }
        ),
        "{out:?}"
    );
}

/// A synced file deleted on disk, then its folder unchecked and checked back: the file comes
/// back from Drive. A synced row left behind would read as a local delete and trash it.
#[tokio::test]
async fn recheck_after_uncheck_downloads_instead_of_trashing() {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Work", t0());
    w.remote
        .put_file("f", "dir", "a.txt", "r1", b"synced".to_vec(), t0());
    w.remote
        .put_file("g", "dir", "gone.txt", "r1", b"keep me".to_vec(), t0());
    w.cycle().await;
    // A download into the folder was planned, then the app quit.
    w.remote
        .put_file("h", "dir", "new.txt", "r1", b"new".to_vec(), t0());
    w.index();
    let state = TreeState {
        detached_local_ids: w.db.list_detached_local_ids(&w.acct).unwrap(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 2),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    let opts = gdrox_core::ExecOptions {
        crash_at: Some(gdrox_core::CrashPoint::AfterJournalPlanned),
        ..Default::default()
    };
    let _ = gdrox_core::execute_plan_with_options(
        &w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, &opts,
    )
    .await;
    // Deleted while the app was closed, then the folder is unchecked before any sync.
    w.fs.user_delete(&rel(&["Work", "gone.txt"]));

    pending_elsewhere(&w);
    assert!(matches!(
        w.exclude_change("dir", FolderSelectionChangeMode::Exclude),
        ApplySelectionBatchOutcome::Applied { .. }
    ));
    assert!(
        w.db.get_synced_node(&w.acct, &FileId("g".into()))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        pending_ids(&w),
        ["elsewhere"],
        "only downloads into the folder are dropped"
    );

    w.exclude_change("dir", FolderSelectionChangeMode::Include);
    w.cycle().await;
    assert_eq!(
        w.fs.read_file(&rel(&["Work", "gone.txt"])).unwrap(),
        b"keep me"
    );
    assert!(w.remote.all_items().iter().all(|i| !i.trashed));
}

/// The single-folder uncheck drops a pending download into the folder too.
#[tokio::test]
async fn single_folder_uncheck_drops_pending_downloads() {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Work", t0());
    w.remote
        .put_file("f", "dir", "a.txt", "r1", b"synced".to_vec(), t0());
    w.cycle().await;
    w.remote
        .put_file("h", "dir", "new.txt", "r1", b"new".to_vec(), t0());
    w.index();
    let state = TreeState {
        detached_local_ids: w.db.list_detached_local_ids(&w.acct).unwrap(),
        shared_drive_items: Default::default(),
        remote: w.db.list_remote_nodes(&w.acct).unwrap(),
        local: w.fs.snapshot_local_rows(&w.acct, 2),
        synced: w.db.list_synced_nodes(&w.acct).unwrap(),
        selection_rules: w.db.list_selection_rules(&w.acct).unwrap(),
    };
    let p = plan(&w.ctx, &state);
    let opts = gdrox_core::ExecOptions {
        crash_at: Some(gdrox_core::CrashPoint::AfterJournalPlanned),
        ..Default::default()
    };
    let _ = gdrox_core::execute_plan_with_options(
        &w.ctx, &w.acct, &p, &w.db, &w.fs, &w.remote, &w.ctrl, &opts,
    )
    .await;
    assert_eq!(w.db.list_pending_journal_ops(&w.acct).unwrap().len(), 1);
    pending_elsewhere(&w);
    gdrox_core::uncheck_folder(
        &w.acct,
        &FileId("dir".into()),
        &rel(&["Work"]),
        t0(),
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    assert_eq!(pending_ids(&w), ["elsewhere"]);
}

/// A planned download outside the folder being unchecked.
fn pending_elsewhere(w: &World) {
    w.db.insert_journal_op(&gdrox_core::db::OpJournalRow {
        op_id: w.db.next_op_id().unwrap(),
        account_id: w.acct.clone(),
        op_type: "download_new".into(),
        file_id: Some(FileId("elsewhere".into())),
        state: "planned".into(),
        preconditions_json: "{}".into(),
        reserved_file_id: None,
        upload_session_uri: None,
        staging_path: None,
        updated_at: t0(),
    })
    .unwrap();
}

fn pending_ids(w: &World) -> Vec<String> {
    w.db.list_pending_journal_ops(&w.acct)
        .unwrap()
        .into_iter()
        .filter_map(|r| r.file_id.map(|f| f.0))
        .collect()
}

// ---- partial uncheck around a kept subfolder ----------------------------------------------

/// Work is unchecked while Work/Mid/Keep stays checked. The walk down to Keep purges what sits
/// beside it (a.txt, Mid/b.txt, the whole Other folder), leaves Keep, the bridge folders above
/// it and Finder's .DS_Store alone, and doesn't let the .DS_Store block the uncheck.
#[tokio::test]
async fn partial_uncheck_purges_around_a_kept_subfolder() {
    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("mid", "work", "Mid", t0());
    w.remote.put_folder("keep", "mid", "Keep", t0());
    w.remote.put_folder("other", "work", "Other", t0());
    w.remote
        .put_file("a", "work", "a.txt", "r1", b"a".to_vec(), t0());
    w.remote
        .put_file("b", "mid", "b.txt", "r1", b"b".to_vec(), t0());
    w.remote
        .put_file("c", "keep", "c.txt", "r1", b"c".to_vec(), t0());
    w.remote
        .put_file("x", "other", "x.txt", "r1", b"x".to_vec(), t0());
    w.cycle().await;
    w.fs.seed_file(rel(&["Work", ".DS_Store"]), b"finder".to_vec());
    w.fs.seed_file(rel(&["Work", "Mid", ".DS_Store"]), b"finder".to_vec());

    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("work".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("keep".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    // a.txt, Mid/b.txt, and Other with x.txt inside.
    assert_eq!(
        out,
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 2,
            purged_items: 4,
            held_items: 0,
        }
    );
    for gone in [
        &["Work", "a.txt"][..],
        &["Work", "Mid", "b.txt"],
        &["Work", "Other"],
        &["Work", "Other", "x.txt"],
    ] {
        assert!(w.fs.read_file(&rel(gone)).is_none(), "{gone:?} purged");
    }
    assert_eq!(
        w.fs.read_file(&rel(&["Work", "Mid", "Keep", "c.txt"]))
            .unwrap(),
        b"c"
    );
    let paths = w.fs.all_paths();
    for kept in [
        &["Work"][..],
        &["Work", "Mid"],
        &["Work", "Mid", "Keep"],
        &["Work", ".DS_Store"],
        &["Work", "Mid", ".DS_Store"],
    ] {
        assert!(paths.contains(&rel(kept)), "{kept:?} kept: {paths:?}");
    }
    assert_eq!(w.fs.held_count(), 0, "nothing left in Holding");
    for id in ["a", "b", "x", "other"] {
        assert!(
            w.db.get_synced_node(&w.acct, &FileId(id.into()))
                .unwrap()
                .is_none(),
            "{id} row dropped"
        );
    }
    for id in ["work", "mid", "keep", "c"] {
        assert!(
            w.db.get_synced_node(&w.acct, &FileId(id.into()))
                .unwrap()
                .is_some(),
            "{id} row kept"
        );
    }
}

/// An unsynced file beside the kept subfolder still blocks the uncheck, and nothing moves.
#[tokio::test]
async fn partial_uncheck_is_blocked_by_a_new_file_beside_a_kept_subfolder() {
    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("mid", "work", "Mid", t0());
    w.remote.put_folder("keep", "mid", "Keep", t0());
    w.remote
        .put_file("c", "keep", "c.txt", "r1", b"c".to_vec(), t0());
    w.cycle().await;
    w.fs.seed_file(rel(&["Work", "Mid", "new.txt"]), b"mine".to_vec());

    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("work".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("keep".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected a block, got {out:?}");
    };
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].dirty_paths, [rel(&["Work", "Mid", "new.txt"])]);
    assert_eq!(
        w.fs.read_file(&rel(&["Work", "Mid", "new.txt"])).unwrap(),
        b"mine"
    );
    assert!(w.db.list_selection_rules(&w.acct).unwrap().is_empty());
}

/// #120 in the batch Save: a file saved between the check and the move to Holding keeps the
/// folder in Holding, restorable for the usual 30 days.
#[tokio::test]
async fn batch_uncheck_racing_a_save_holds_for_30_days() {
    let w = World::new();
    w.remote.put_folder("dir", "root", "Work", t0());
    w.remote
        .put_file("f", "dir", "a.txt", "r1", b"synced".to_vec(), t0());
    w.cycle().await;
    w.fs.inject_edit_before_next_hold(rel(&["Work", "a.txt"]), b"new work".to_vec());
    assert_eq!(
        w.exclude_change("dir", FolderSelectionChangeMode::Exclude),
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 1,
            purged_items: 0,
            held_items: 1,
        }
    );
    w.held_expire_after_30_days();
}

// ---- #256: unchecking a folder renamed locally before sync --------------------------------

/// #256: rename a synced folder `D` -> `D2` locally, then uncheck `D` before the rename syncs.
/// Must locate `D2` via its `local_file_id`, purge it cleanly, and never re-upload `D2` as a
/// duplicate on Drive.
#[tokio::test]
async fn uncheck_locally_renamed_folder_purges_it_without_duplicating_on_drive() {
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["D2"]));
    let out = w.exclude_change("d", FolderSelectionChangeMode::Exclude);
    assert_eq!(
        out,
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 1,
            purged_items: 2,
            held_items: 0,
        }
    );
    assert!(w.fs.all_paths().is_empty(), "D2 must be purged locally");
    assert!(w.db.list_synced_nodes(&w.acct).unwrap().is_empty());

    // Subsequent sync cycles must not upload a duplicate D2 or touch Drive's D.
    for _ in 0..2 {
        w.cycle().await;
    }
    assert!(w.fs.all_paths().is_empty());
    let mut drive: Vec<_> = w
        .remote
        .all_items()
        .into_iter()
        .map(|i| (i.name, i.trashed))
        .collect();
    drive.sort();
    assert_eq!(drive, vec![("D".into(), false), ("x.txt".into(), false)]);
}

/// #256: when `D` is renamed to `D2` AND a new local folder takes the old name `D`, unchecking
/// Drive's `D` must inspect `D2` (by `local_file_id`) rather than the unrelated new `D`:
/// - if `D2/x.txt` has an unsynced edit, it blocks reporting `D2/x.txt`;
/// - if `D2` is clean, it purges `D2` and leaves the brand-new local `D` untouched.
#[tokio::test]
async fn uncheck_locally_renamed_folder_checks_dirty_and_spares_reused_old_name() {
    // Subcase 1: dirty edit inside D2 blocks uncheck, even with a new folder at D.
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["D2"]));
    w.fs.seed_dir(rel(&["D"]));
    w.fs.seed_file(rel(&["D", "brand_new.txt"]), b"fresh".to_vec());
    w.fs.edit_file_in_place(&rel(&["D2", "x.txt"]), b"edited".to_vec());

    let out = w.exclude_change("d", FolderSelectionChangeMode::Exclude);
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].dirty_paths, vec![rel(&["D2", "x.txt"])]);
    assert!(w.db.list_selection_rules(&w.acct).unwrap().is_empty());

    // Subcase 2: clean D2 is purged while the brand-new local D at the old name stays intact.
    let w2 = World::new();
    w2.remote.put_folder("d", "root", "D", t0());
    w2.remote
        .put_file("x", "d", "x.txt", "r1", b"x".to_vec(), t0());
    w2.cycle().await;

    w2.fs.user_rename_tree(&rel(&["D"]), &rel(&["D2"]));
    w2.fs.seed_dir(rel(&["D"]));
    w2.fs
        .seed_file(rel(&["D", "brand_new.txt"]), b"fresh".to_vec());

    let out = w2.exclude_change("d", FolderSelectionChangeMode::Exclude);
    assert_eq!(
        out,
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 1,
            purged_items: 2,
            held_items: 0,
        }
    );
    assert!(w2.fs.stat(&rel(&["D2"])).unwrap().is_none());
    assert_eq!(
        w2.fs.read_file(&rel(&["D", "brand_new.txt"])).unwrap(),
        b"fresh"
    );
}

/// #256: partial uncheck on a locally renamed parent (`Work` -> `Work2`) still finds the kept
/// subfolder (`Work2/Mid/Keep`) by its `local_file_id`, purges only the siblings, and keeps the
/// bridge folders and `Keep` intact.
#[tokio::test]
async fn partial_uncheck_of_locally_renamed_folder_preserves_kept_subfolder() {
    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("mid", "work", "Mid", t0());
    w.remote.put_folder("keep", "mid", "Keep", t0());
    w.remote.put_folder("other", "work", "Other", t0());
    w.remote
        .put_file("a", "work", "a.txt", "r1", b"a".to_vec(), t0());
    w.remote
        .put_file("c", "keep", "c.txt", "r1", b"c".to_vec(), t0());
    w.remote
        .put_file("x", "other", "x.txt", "r1", b"x".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename_tree(&rel(&["Work"]), &rel(&["Work2"]));
    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("work".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("keep".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert_eq!(
        out,
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 2,
            purged_items: 3, // a.txt, Other, Other/x.txt
            held_items: 0,
        }
    );
    assert!(w.fs.stat(&rel(&["Work2", "a.txt"])).unwrap().is_none());
    assert!(w.fs.stat(&rel(&["Work2", "Other"])).unwrap().is_none());
    assert_eq!(
        w.fs.read_file(&rel(&["Work2", "Mid", "Keep", "c.txt"]))
            .unwrap(),
        b"c"
    );
    for id in ["work", "mid", "keep", "c"] {
        assert!(
            w.db.get_synced_node(&w.acct, &FileId(id.into()))
                .unwrap()
                .is_some(),
            "{id} row kept"
        );
    }
    for id in ["a", "other", "x"] {
        assert!(
            w.db.get_synced_node(&w.acct, &FileId(id.into()))
                .unwrap()
                .is_none(),
            "{id} row dropped"
        );
    }
}

/// #256: unchecking "Files at the top of My Drive" follows a locally renamed top-level file
/// (`a.txt` -> `a2.txt`) without duplicating it. A file moved into a kept folder before the move
/// syncs blocks the Save instead (#339, tested below).
#[tokio::test]
async fn uncheck_locally_renamed_root_file_purges_it() {
    let w = World::new();
    w.remote.put_folder("keep", "root", "Keep", t0());
    w.remote
        .put_file("a", "root", "a.txt", "r1", b"a".to_vec(), t0());
    w.remote
        .put_file("b", "root", "b.txt", "r1", b"b".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename(&rel(&["a.txt"]), &rel(&["a2.txt"]));

    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[FolderSelectionChange {
            folder_id: root_files_rule_id(),
            mode: FolderSelectionChangeMode::Exclude,
        }],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert_eq!(
        out,
        ApplySelectionBatchOutcome::Applied {
            changes_applied: 1,
            purged_items: 2,
            held_items: 0,
        }
    );
    assert!(w.fs.stat(&rel(&["a2.txt"])).unwrap().is_none());
    assert!(w.fs.stat(&rel(&["b.txt"])).unwrap().is_none());
    assert!(w.fs.stat(&rel(&["Keep"])).unwrap().is_some());
}

/// #256: `uncheck_folder` and `detach_folder` also locate locally renamed folders by
/// `local_file_id` instead of treating them as absent.
#[tokio::test]
async fn uncheck_folder_and_detach_folder_follow_locally_renamed_folder() {
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x".to_vec(), t0());
    w.remote.put_folder("p", "root", "Photos", t0());
    w.remote
        .put_file("img", "p", "a.jpg", "r1", b"jpg".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename_tree(&rel(&["D"]), &rel(&["D2"]));
    w.fs.user_rename_tree(&rel(&["Photos"]), &rel(&["Photos2"]));

    let out = gdrox_core::uncheck_folder(
        &w.acct,
        &FileId("d".into()),
        &rel(&["D"]),
        t0(),
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    assert_eq!(
        out,
        gdrox_core::UncheckOutcome::ExcludedAndPurged { purged_items: 2 }
    );
    assert!(w.fs.stat(&rel(&["D2"])).unwrap().is_none());

    let profile = gdrox_core::ProfileId::new("personal").unwrap();
    let detached = gdrox_core::detach_folder(
        &profile,
        &w.acct,
        &FileId("p".into()),
        &rel(&["Photos"]),
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(detached.local_copy_present);
    assert_eq!(detached.rel_path, rel(&["Photos2"]));
    assert!(detached.tag_value.is_some());
    assert_eq!(
        w.fs.stat(&rel(&["Photos2"]))
            .unwrap()
            .unwrap()
            .item_tag
            .as_ref()
            .map(|t| t.key.as_str()),
        Some("detached")
    );
}

/// #256: if a synced folder or file is missing at its agreed path and the fallback root scan is
/// incomplete, unchecking or detaching refuses rather than treating the item as absent and
/// dropping its synced rows.
#[tokio::test]
async fn incomplete_fallback_scan_blocks_uncheck_and_detach_when_item_not_found() {
    // 1. Batch uncheck of a missing folder with incomplete root scan -> BlockedDirty.
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x".to_vec(), t0());
    w.cycle().await;
    w.fs.hold(&rel(&["D"]), OpId(900)).unwrap();
    w.fs.set_incomplete_scans(true);

    let out = w.exclude_change("d", FolderSelectionChangeMode::Exclude);
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = &out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    assert_eq!(blocked[0].reason, gdrox_core::BlockReason::Unreadable);
    assert!(
        out.summary()
            .contains("could not read the whole sync folder")
    );
    assert!(w.db.list_selection_rules(&w.acct).unwrap().is_empty());

    // 2. Single-folder `uncheck_folder` -> BlockedDirty.
    let out = gdrox_core::uncheck_folder(
        &w.acct,
        &FileId("d".into()),
        &rel(&["D"]),
        t0(),
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    assert!(matches!(
        out,
        gdrox_core::UncheckOutcome::BlockedUnreadable { .. }
    ));

    // 3. `detach_folder` -> FsError instead of silently detaching without tagging.
    let profile = gdrox_core::ProfileId::new("personal").unwrap();
    let err = gdrox_core::detach_folder(
        &profile,
        &w.acct,
        &FileId("d".into()),
        &rel(&["D"]),
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap_err();
    assert!(matches!(err, gdrox_core::SelectiveError::Fs(_)));

    // 4. Batch uncheck of root files with a missing root file and incomplete scan -> BlockedDirty.
    let w2 = World::new();
    w2.remote
        .put_file("a", "root", "a.txt", "r1", b"a".to_vec(), t0());
    w2.cycle().await;
    w2.fs.hold(&rel(&["a.txt"]), OpId(901)).unwrap();
    w2.fs.set_incomplete_scans(true);
    let out = apply_folder_selection_batch(
        &w2.acct,
        &FileId("root".into()),
        &[FolderSelectionChange {
            folder_id: root_files_rule_id(),
            mode: FolderSelectionChangeMode::Exclude,
        }],
        t0(),
        &w2.db,
        &w2.fs,
    )
    .unwrap();
    assert!(matches!(
        out,
        ApplySelectionBatchOutcome::BlockedDirty { .. }
    ));

    // 5. Partial uncheck when kept subfolder is missing at agreed path and root scan is incomplete -> BlockedDirty.
    let w3 = World::new();
    w3.remote.put_folder("work", "root", "Work", t0());
    w3.remote.put_folder("keep", "work", "Keep", t0());
    w3.remote
        .put_file("c", "keep", "c.txt", "r1", b"c".to_vec(), t0());
    w3.cycle().await;
    w3.fs.hold(&rel(&["Work", "Keep"]), OpId(902)).unwrap();
    w3.fs.set_incomplete_scans(true);
    let out = apply_folder_selection_batch(
        &w3.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("work".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("keep".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w3.db,
        &w3.fs,
    )
    .unwrap();
    assert!(matches!(
        out,
        ApplySelectionBatchOutcome::BlockedDirty { .. }
    ));
}

/// #256 review: a synced folder `D` moved locally into another folder (Detached `P`, or plain
/// Included `E`) and then unchecked before the move syncs must not be purged from inside that
/// folder. The uncheck is blocked at the moved path until the move syncs.
#[tokio::test]
async fn uncheck_of_folder_moved_into_another_folder_blocks_instead_of_purging() {
    let profile = gdrox_core::ProfileId::new("personal").unwrap();
    for into in ["P", "E"] {
        let w = World::new();
        w.remote.put_folder("d", "root", "D", t0());
        w.remote
            .put_file("y", "d", "y.txt", "r1", b"y".to_vec(), t0());
        w.remote.put_folder("p", "root", "P", t0());
        w.remote.put_folder("e", "root", "E", t0());
        w.cycle().await;
        gdrox_core::detach_folder(
            &profile,
            &w.acct,
            &FileId("p".into()),
            &rel(&["P"]),
            t0(),
            &w.db,
            &w.fs,
        )
        .unwrap();
        let rules_before = w.db.list_selection_rules(&w.acct).unwrap();

        w.fs.user_rename_tree(&rel(&["D"]), &rel(&[into, "D"]));
        let out = w.exclude_change("d", FolderSelectionChangeMode::Exclude);
        let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
            panic!("moved into {into}: expected BlockedDirty, got {out:?}");
        };
        assert_eq!(blocked[0].dirty_paths, vec![rel(&[into, "D"])]);
        assert_eq!(blocked[0].reason, gdrox_core::BlockReason::Moved);
        assert!(
            out_summary_says_moved(&blocked),
            "moved into {into}: {blocked:?}"
        );
        assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);

        let out = gdrox_core::uncheck_folder(
            &w.acct,
            &FileId("d".into()),
            &rel(&["D"]),
            t0(),
            &w.db,
            &w.fs,
            None,
        )
        .unwrap();
        assert_eq!(
            out,
            gdrox_core::UncheckOutcome::BlockedMoved {
                moved_to: rel(&[into, "D"])
            },
            "moved into {into}"
        );
        assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);
        assert_eq!(w.fs.read_file(&rel(&[into, "D", "y.txt"])).unwrap(), b"y");
    }
}

/// The batch summary tells the user to sync the move, not to close apps (#341).
fn out_summary_says_moved(blocked: &[gdrox_core::BlockedFolder]) -> bool {
    let msg = ApplySelectionBatchOutcome::BlockedDirty {
        blocked: blocked.to_vec(),
    }
    .summary();
    msg.contains("moved on this Mac") && !msg.contains("open documents")
}

/// Drive items that aren't trashed, as `(parent id, name)` pairs.
fn live_on_drive(w: &World) -> Vec<(String, String)> {
    let mut items: Vec<_> = w
        .remote
        .all_items()
        .into_iter()
        .filter(|r| !r.trashed)
        .map(|r| (r.parent_id.map(|p| p.0).unwrap_or_default(), r.name))
        .collect();
    items.sort();
    items
}

/// #339: a synced file moved locally out of a folder being unchecked into a folder that stays
/// synced (`D/y.txt` to `Keep/y.txt`, or top-level `b.txt` to `Keep/b.txt`) must block the Save
/// at its new path until the move syncs. Dropping its row would upload it again as a new file.
#[tokio::test]
async fn uncheck_after_moving_items_out_into_kept_folder_blocks_until_the_move_syncs() {
    let w = World::new();
    w.remote.put_folder("keep", "root", "Keep", t0());
    w.remote
        .put_file("b", "root", "b.txt", "r1", b"b".to_vec(), t0());
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("y", "d", "y.txt", "r1", b"y".to_vec(), t0());
    w.cycle().await;
    w.fs.user_rename(&rel(&["b.txt"]), &rel(&["Keep", "b.txt"]));
    w.fs.user_rename(&rel(&["D", "y.txt"]), &rel(&["Keep", "y.txt"]));

    let changes = [
        FolderSelectionChange {
            folder_id: root_files_rule_id(),
            mode: FolderSelectionChangeMode::Exclude,
        },
        FolderSelectionChange {
            folder_id: FileId("d".into()),
            mode: FolderSelectionChangeMode::Exclude,
        },
    ];
    let rules_before = w.db.list_selection_rules(&w.acct).unwrap();
    let synced_before = w.db.list_synced_nodes(&w.acct).unwrap();
    let paths_before = w.fs.all_paths();
    let save = || {
        apply_folder_selection_batch(
            &w.acct,
            &FileId("root".into()),
            &changes,
            t0(),
            &w.db,
            &w.fs,
        )
        .unwrap()
    };

    let out = save();
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    let blocked_at: Vec<(&str, Vec<RelPath>)> = blocked
        .iter()
        .map(|b| (b.folder_name.as_str(), b.dirty_paths.clone()))
        .collect();
    assert_eq!(
        blocked_at,
        vec![
            (ROOT_FILES_ROW_NAME, vec![rel(&["Keep", "b.txt"])]),
            ("D", vec![rel(&["Keep", "y.txt"])]),
        ]
    );
    assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);
    assert_eq!(w.db.list_synced_nodes(&w.acct).unwrap(), synced_before);
    assert_eq!(w.fs.all_paths(), paths_before);

    // The single-folder uncheck blocks at the moved file too.
    let out = gdrox_core::uncheck_folder(
        &w.acct,
        &FileId("d".into()),
        &rel(&["D"]),
        t0(),
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    assert_eq!(
        out,
        gdrox_core::UncheckOutcome::BlockedDirty {
            dirty_paths: vec![rel(&["Keep", "y.txt"])]
        }
    );
    assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);
    assert_eq!(w.db.list_synced_nodes(&w.acct).unwrap(), synced_before);

    // Once a cycle syncs the moves, the same Save goes through with one copy of each file.
    w.cycle().await;
    assert!(matches!(save(), ApplySelectionBatchOutcome::Applied { .. }));
    w.cycle().await;
    w.cycle().await;
    assert_eq!(
        live_on_drive(&w),
        vec![
            ("keep".to_string(), "b.txt".to_string()),
            ("keep".to_string(), "y.txt".to_string()),
            ("root".to_string(), "D".to_string()),
            ("root".to_string(), "Keep".to_string()),
        ]
    );
    assert_eq!(w.fs.read_file(&rel(&["Keep", "y.txt"])).unwrap(), b"y");
    assert_eq!(w.fs.read_file(&rel(&["Keep", "b.txt"])).unwrap(), b"b");
}

/// #339: the same holds for files moved into a subfolder kept by the same Save (`D/y.txt` and
/// `D/x.txt` to `D/K/`, while `D` is unchecked and `K` stays checked) or to the top level when
/// top-level files stay checked (`D/w.txt` to `w.txt`), and for a single-folder uncheck of a
/// folder whose local copy is already gone.
#[tokio::test]
async fn uncheck_blocks_on_items_moved_into_a_kept_subfolder_or_out_of_an_absent_folder() {
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote.put_folder("k", "d", "K", t0());
    w.remote
        .put_file("y", "d", "y.txt", "r1", b"y".to_vec(), t0());
    w.remote
        .put_file("x", "d", "x.txt", "r1", b"x".to_vec(), t0());
    w.remote
        .put_file("w", "d", "w.txt", "r1", b"w".to_vec(), t0());
    w.remote.put_folder("e", "root", "E", t0());
    w.remote
        .put_file("z", "e", "z.txt", "r1", b"z".to_vec(), t0());
    w.cycle().await;
    w.fs.user_rename(&rel(&["D", "y.txt"]), &rel(&["D", "K", "y.txt"]));
    w.fs.user_rename(&rel(&["D", "x.txt"]), &rel(&["D", "K", "x.txt"]));
    w.fs.user_rename(&rel(&["D", "w.txt"]), &rel(&["w.txt"]));
    let rules_before = w.db.list_selection_rules(&w.acct).unwrap();
    let synced_before = w.db.list_synced_nodes(&w.acct).unwrap();

    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("d".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("k".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].folder_name, "D");
    assert_eq!(
        blocked[0].dirty_paths,
        vec![
            rel(&["w.txt"]),
            rel(&["D", "K", "x.txt"]),
            rel(&["D", "K", "y.txt"]),
        ]
    );
    assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);
    assert_eq!(w.db.list_synced_nodes(&w.acct).unwrap(), synced_before);

    // `E/z.txt` moved to the top level, then `E` itself removed locally.
    w.fs.user_rename(&rel(&["E", "z.txt"]), &rel(&["z.txt"]));
    w.fs.user_delete(&rel(&["E"]));
    let out = gdrox_core::uncheck_folder(
        &w.acct,
        &FileId("e".into()),
        &rel(&["E"]),
        t0(),
        &w.db,
        &w.fs,
        None,
    )
    .unwrap();
    assert_eq!(
        out,
        gdrox_core::UncheckOutcome::BlockedDirty {
            dirty_paths: vec![rel(&["z.txt"])]
        }
    );
    assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);
    assert_eq!(w.db.list_synced_nodes(&w.acct).unwrap(), synced_before);
}

/// #355 review: the moved-out check only blocks on items outside every path this Save checks.
/// Unchecking `Work/Archive` under a kept `Work` isn't blocked by a synced file renamed to a
/// backup name (it goes to Holding), and a dirty file there is reported once, under `Archive`.
#[tokio::test]
async fn nested_uncheck_under_a_kept_parent_reports_only_real_blockers() {
    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("arch", "work", "Archive", t0());
    w.remote
        .put_file("a", "arch", "a.txt", "r1", b"a".to_vec(), t0());
    w.remote
        .put_file("c", "arch", "clean.txt", "r1", b"c".to_vec(), t0());
    w.cycle().await;

    w.fs.user_rename(
        &rel(&["Work", "Archive", "a.txt"]),
        &rel(&["Work", "Archive", "a.txt~"]),
    );
    let out = w.exclude_change("arch", FolderSelectionChangeMode::Exclude);
    assert!(
        matches!(
            out,
            ApplySelectionBatchOutcome::Applied { held_items: 1, .. }
        ),
        "{out:?}"
    );

    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("arch", "work", "Archive", t0());
    w.remote
        .put_file("d", "arch", "dirty.txt", "r1", b"d".to_vec(), t0());
    w.remote
        .put_file("c", "arch", "clean.txt", "r1", b"c".to_vec(), t0());
    w.cycle().await;
    w.fs.edit_file_in_place(&rel(&["Work", "Archive", "dirty.txt"]), b"edited".to_vec());
    let out = w.exclude_change("arch", FolderSelectionChangeMode::Exclude);
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    let blocked: Vec<(&str, Vec<RelPath>)> = blocked
        .iter()
        .map(|b| (b.folder_name.as_str(), b.dirty_paths.clone()))
        .collect();
    assert_eq!(
        blocked,
        vec![("Archive", vec![rel(&["Work", "Archive", "dirty.txt"])])]
    );
}

/// #355 review: items moved from `D` to the top level block the Save even when top-level files
/// are unchecked in the same Save, and so does a synced file kept in a new folder created at an
/// unchecked folder's path after the synced folder was deleted.
#[tokio::test]
async fn uncheck_blocks_on_items_moved_to_the_top_or_into_a_recreated_folder() {
    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote.put_folder("sub", "d", "Sub", t0());
    w.remote
        .put_file("y", "d", "y.txt", "r1", b"y".to_vec(), t0());
    w.cycle().await;
    w.fs.user_rename(&rel(&["D", "y.txt"]), &rel(&["y.txt"]));
    w.fs.user_rename_tree(&rel(&["D", "Sub"]), &rel(&["Sub"]));
    let rules_before = w.db.list_selection_rules(&w.acct).unwrap();
    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: root_files_rule_id(),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("d".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].folder_name, "D");
    assert_eq!(blocked[0].dirty_paths, vec![rel(&["Sub"]), rel(&["y.txt"])]);
    assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);

    let w = World::new();
    w.remote.put_folder("d", "root", "D", t0());
    w.remote
        .put_file("y", "d", "y.txt", "r1", b"y".to_vec(), t0());
    w.cycle().await;
    w.fs.user_rename(&rel(&["D", "y.txt"]), &rel(&["y.txt"]));
    w.fs.user_delete(&rel(&["D"]));
    w.fs.seed_dir(rel(&["D"]));
    w.fs.user_rename(&rel(&["y.txt"]), &rel(&["D", "y.txt"]));
    let out = w.exclude_change("d", FolderSelectionChangeMode::Exclude);
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    assert_eq!(blocked[0].folder_name, "D");
    assert_eq!(blocked[0].dirty_paths, vec![rel(&["D", "y.txt"])]);
}

/// #249: unchecking `Work` while `Work/Active` stays selected checks a package directly under
/// `Work` like a folder. An unsynced edit inside `Work/Doc.pages` blocks the Save, and nothing
/// moves, instead of the package going to Holding after the fact.
#[tokio::test]
async fn partial_uncheck_blocks_on_an_unsynced_edit_inside_a_package() {
    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("active", "work", "Active", t0());
    w.remote
        .put_file("k", "active", "k.txt", "r1", b"k".to_vec(), t0());
    w.cycle().await;
    w.fs.seed_package(rel(&["Work", "Doc.pages"]));
    w.fs.seed_file(rel(&["Work", "Doc.pages", "index.zip"]), b"v1".to_vec());
    w.cycle().await;
    w.fs.edit_file_in_place(
        &rel(&["Work", "Doc.pages", "index.zip"]),
        b"v2 unsynced edit".to_vec(),
    );
    let rules_before = w.db.list_selection_rules(&w.acct).unwrap();

    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("work".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("active".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    let ApplySelectionBatchOutcome::BlockedDirty { blocked } = out else {
        panic!("expected BlockedDirty, got {out:?}");
    };
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].folder_name, "Work");
    assert_eq!(
        blocked[0].dirty_paths,
        vec![rel(&["Work", "Doc.pages", "index.zip"])]
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Work", "Doc.pages", "index.zip"])),
        Some(b"v2 unsynced edit".to_vec())
    );
    assert!(w.db.list_held_items(&w.acct).unwrap().is_empty());
    assert_eq!(w.db.list_selection_rules(&w.acct).unwrap(), rules_before);
}

/// #249: with no edit inside it, the same package is purged with the rest of `Work`, and its
/// contents count toward the purged items.
#[tokio::test]
async fn partial_uncheck_purges_a_clean_package_with_its_contents() {
    let w = World::new();
    w.remote.put_folder("work", "root", "Work", t0());
    w.remote.put_folder("active", "work", "Active", t0());
    w.remote
        .put_file("k", "active", "k.txt", "r1", b"k".to_vec(), t0());
    w.cycle().await;
    w.fs.seed_package(rel(&["Work", "Doc.pages"]));
    w.fs.seed_file(rel(&["Work", "Doc.pages", "index.zip"]), b"v1".to_vec());
    w.cycle().await;

    let out = apply_folder_selection_batch(
        &w.acct,
        &FileId("root".into()),
        &[
            FolderSelectionChange {
                folder_id: FileId("work".into()),
                mode: FolderSelectionChangeMode::Exclude,
            },
            FolderSelectionChange {
                folder_id: FileId("active".into()),
                mode: FolderSelectionChangeMode::Include,
            },
        ],
        t0(),
        &w.db,
        &w.fs,
    )
    .unwrap();
    assert!(
        matches!(
            out,
            ApplySelectionBatchOutcome::Applied {
                purged_items: 2,
                held_items: 0,
                ..
            }
        ),
        "{out:?}"
    );
    assert_eq!(
        w.fs.read_file(&rel(&["Work", "Doc.pages", "index.zip"])),
        None
    );
    assert!(w.fs.read_file(&rel(&["Work", "Active", "k.txt"])).is_some());
}
