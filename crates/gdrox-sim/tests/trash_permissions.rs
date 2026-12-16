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

//! #246: who may trash a Drive item. In My Drive only its owner; in a Shared Drive, canTrash.
//! A local delete that may not go to Drive restores the file instead of retrying forever.

use gdrox_core::db::SelectionMode;
use gdrox_core::{
    AccountId, ExecError, ExecutionSummary, FileId, PlanContext, PlannedOp, ProfileSyncMode,
    RelPath, StateDb, SyncController, SyncPlan, TreeState, VolumeRules, execute_plan, plan,
    sync_shared_drives_discovery,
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
        // Index each item under its feed: a Shared Drive's items follow its root (discovery).
        for item in self.remote.all_items() {
            let feed = self
                .db
                .resolve_remote_feed_id(&self.acct, Some(&item.id), item.parent_id.as_ref())
                .unwrap();
            self.db
                .upsert_remote_node(&self.acct, &feed, &item, None)
                .unwrap();
        }
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: self.db.list_shared_drive_item_ids(&self.acct).unwrap(),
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

    fn denials(&self) -> usize {
        self.db
            .query_activity(&self.acct, None, Some("trash_remote_denied"), None, 50)
            .unwrap()
            .len()
    }

    fn trashed_on_drive(&self, id: &str) -> bool {
        self.remote
            .all_items()
            .iter()
            .any(|i| i.id.0 == id && i.trashed)
    }

    fn trash_ops(p: &SyncPlan) -> usize {
        p.ops
            .iter()
            .filter(|o| matches!(o, PlannedOp::TrashRemote { .. }))
            .count()
    }
}

#[tokio::test]
async fn my_drive_file_owned_by_someone_else_is_restored_not_trashed() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"x".to_vec(), t0());
    w.remote.set_ownership("f", false, true);
    w.cycle().await.unwrap();
    w.fs.user_delete(&rel(&["a.txt"]));

    for _ in 0..3 {
        w.ctx.now += SignedDuration::from_secs(120);
        let p = w.cycle().await.unwrap();
        assert_eq!(
            World::trash_ops(&p),
            0,
            "only the owner may trash a My Drive file"
        );
    }
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).as_deref(), Some(&b"x"[..]));
    assert_eq!(w.denials(), 0);
    assert!(!w.trashed_on_drive("f"));
}

#[tokio::test]
async fn a_refused_trash_restores_the_file_once() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"x".to_vec(), t0());
    w.cycle().await.unwrap();
    w.fs.user_delete(&rel(&["a.txt"]));

    // Gdrox indexed the file as ours; ownership moves on Drive before the trash runs.
    w.ctx.now += SignedDuration::from_secs(120);
    let p = w.plan();
    assert_eq!(World::trash_ops(&p), 1);
    w.remote.set_ownership("f", false, false);
    w.execute(&p).await.unwrap();
    assert_eq!(w.denials(), 1);

    for _ in 0..3 {
        w.ctx.now += SignedDuration::from_secs(120);
        w.cycle().await.unwrap();
    }
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).as_deref(), Some(&b"x"[..]));
    assert_eq!(w.denials(), 1, "refused once, then restored");
    assert!(!w.trashed_on_drive("f"));
}

#[tokio::test]
async fn shared_drive_file_with_can_trash_goes_to_drive_trash() {
    let mut w = World::new();
    w.remote.put_shared_drive("0ATeam", "TeamDrive", t0());
    w.remote
        .put_file("t", "0ATeam", "plan.txt", "r1", b"x".to_vec(), t0());
    // Nobody owns a Shared Drive item; canTrash decides.
    w.remote.set_ownership("t", false, true);
    sync_shared_drives_discovery(&w.acct, &w.ctx.root_folder_id, t0(), &w.db, &w.remote)
        .await
        .unwrap();
    let drive = FileId("0ATeam".into());
    w.db.set_shared_drive_enabled(&w.acct, &drive, true)
        .unwrap();
    w.db.set_selection_rule(&w.acct, &drive, SelectionMode::Include, None)
        .unwrap();
    w.cycle().await.unwrap();
    let path = rel(&["TeamDrive", "plan.txt"]);
    assert!(w.fs.read_file(&path).is_some());

    w.fs.user_delete(&path);
    let mut trash_ops = 0;
    for _ in 0..3 {
        w.ctx.now += SignedDuration::from_secs(120);
        trash_ops += World::trash_ops(&w.cycle().await.unwrap());
    }
    assert_eq!(trash_ops, 1);
    assert!(w.trashed_on_drive("t"));
    assert_eq!(w.denials(), 0);
}
