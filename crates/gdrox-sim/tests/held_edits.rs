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

//! #276: a document deleted on Drive while open on this Mac is held, and the app keeps saving
//! into Holding. An edit made after the hold wins: the item comes back, is uploaded as a new
//! file and recorded as an edit-vs-delete conflict, and expiry never purges it.

use std::path::PathBuf;

use gdrox_core::{
    AccountId, ExecError, FeedId, FileId, PlanContext, ProfileSyncMode, RelPath, StateDb,
    SyncController, SyncPlan, TreeState, VolumeRules, execute_plan, plan, purge_expired_held_items,
    return_edited_held_items,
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
    /// `a.txt` (`fa`) synced, then trashed on Drive and held on this Mac.
    async fn held_a(mode: ProfileSyncMode) -> Self {
        let mut w = Self {
            acct: AccountId("acct-1".into()),
            ctx: PlanContext {
                now: t0(),
                device_name: "MacBook".into(),
                account_email: "user@example.com".into(),
                volume_rules: VolumeRules::macos_apfs_default(),
                sync_mode: mode,
                root_folder_id: FileId("root".into()),
            },
            db: StateDb::open_in_memory().unwrap(),
            fs: SimFs::new(VolumeRules::macos_apfs_default()),
            remote: SimRemote::new(),
            ctrl: SyncController::new(),
        };
        w.remote
            .put_file("fa", "root", "a.txt", "r1", b"A".to_vec(), t0());
        w.converge().await;
        w.remote.mark_trashed_remotely("fa");
        w.converge().await;
        assert_eq!(w.held_paths().len(), 1);
        w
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
        self.ctx.now += SignedDuration::from_secs(60);
        let p = self.plan();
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

    fn held_paths(&self) -> Vec<PathBuf> {
        self.db
            .list_held_items(&self.acct)
            .unwrap()
            .into_iter()
            .map(|h| PathBuf::from(h.held_path))
            .collect()
    }

    fn return_edited(&self) -> u64 {
        return_edited_held_items(&self.acct, false, self.ctx.now, 255, &self.db, &self.fs).unwrap()
    }

    fn purge_after_expiry(&self) -> u64 {
        let later = self.ctx.now + SignedDuration::from_hours(31 * 24);
        purge_expired_held_items(&self.acct, false, later, &self.db, &self.fs).unwrap()
    }

    fn open_conflict_kinds(&self) -> Vec<String> {
        self.db
            .list_conflicts(&self.acct, Some("open"))
            .unwrap()
            .into_iter()
            .map(|c| c.kind)
            .collect()
    }

    /// Live Drive files other than `fa`, as (name, bytes).
    fn new_drive_files(&self) -> Vec<(String, Vec<u8>)> {
        self.remote
            .all_items()
            .into_iter()
            .filter(|i| {
                !i.trashed && i.mime_type != "application/vnd.google-apps.folder" && i.id.0 != "fa"
            })
            .map(|i| {
                (
                    i.name.clone(),
                    self.remote.read_head_bytes(&i.id.0).unwrap(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn a_held_file_edited_after_its_hold_comes_back_and_is_uploaded() {
    let mut w = World::held_a(ProfileSyncMode::ReadWrite).await;
    w.fs.edit_held_file(&w.held_paths()[0], b"A edited".to_vec());

    assert_eq!(w.return_edited(), 1);
    assert!(w.held_paths().is_empty());
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"A edited");
    assert_eq!(w.open_conflict_kinds(), ["edit_vs_delete"]);

    w.converge().await;
    assert_eq!(
        w.new_drive_files(),
        [("a.txt".to_string(), b"A edited".to_vec())]
    );
    assert_eq!(w.purge_after_expiry(), 0);
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"A edited");
}

#[tokio::test]
async fn in_read_only_an_edited_held_file_comes_back_but_is_not_uploaded() {
    let mut w = World::held_a(ProfileSyncMode::ReadOnly).await;
    w.fs.edit_held_file(&w.held_paths()[0], b"A edited".to_vec());

    assert_eq!(w.return_edited(), 1);
    w.cycle().await.unwrap();
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"A edited");
    assert_eq!(w.open_conflict_kinds(), ["edit_vs_delete"]);
    assert!(w.new_drive_files().is_empty());
}

#[tokio::test]
async fn the_original_name_taken_returns_the_edit_beside_it() {
    let w = World::held_a(ProfileSyncMode::ReadWrite).await;
    w.fs.seed_file(rel(&["a.txt"]), b"other".to_vec());
    w.fs.edit_held_file(&w.held_paths()[0], b"A edited".to_vec());

    assert_eq!(w.return_edited(), 1);
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"other");
    let back: Vec<_> =
        w.fs.all_paths()
            .into_iter()
            .filter(|p| w.fs.read_file(p).as_deref() == Some(b"A edited".as_slice()))
            .collect();
    assert_eq!(back.len(), 1, "{back:?}");
}

#[tokio::test]
async fn expiry_never_purges_an_edited_held_file() {
    let w = World::held_a(ProfileSyncMode::ReadWrite).await;
    w.fs.edit_held_file(&w.held_paths()[0], b"A edited".to_vec());

    assert_eq!(w.purge_after_expiry(), 0);
    assert_eq!(w.held_paths().len(), 1);
}

#[tokio::test]
async fn an_unchanged_held_file_stays_held_and_expires() {
    let w = World::held_a(ProfileSyncMode::ReadWrite).await;

    assert_eq!(w.return_edited(), 0);
    assert_eq!(w.held_paths().len(), 1);
    assert_eq!(w.purge_after_expiry(), 1);
    assert!(w.held_paths().is_empty());
    assert!(w.open_conflict_kinds().is_empty());
}

/// #310: reading the restored item for its local id fails. The item is back, so the conflict and
/// the entries are recorded anyway (with no local id), and the error is still returned.
#[tokio::test]
async fn a_failed_read_after_the_restore_still_records_the_conflict() {
    let w = World::held_a(ProfileSyncMode::ReadWrite).await;
    w.fs.edit_held_file(&w.held_paths()[0], b"A edited".to_vec());
    w.fs.inject_stat_failure_when_present(rel(&["a.txt"]));

    let r = return_edited_held_items(&w.acct, false, w.ctx.now, 255, &w.db, &w.fs);
    assert!(r.is_err(), "the failed read is still reported");
    assert!(w.held_paths().is_empty());
    assert_eq!(w.open_conflict_kinds(), ["edit_vs_delete"]);
    let latest =
        w.db.latest_activity_for_file(&w.acct, &FileId("fa".into()))
            .unwrap()
            .expect("an activity entry");
    assert_eq!(latest.0, "conflict_edit_vs_delete");
}
