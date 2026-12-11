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

use chrono::{DateTime, Utc};
use gdrox_core::{
    AccountId, ExecError, ExecutionSummary, FeedId, FileId, PlanContext, ProfileSyncMode, RelPath,
    StateDb, SyncController, SyncPlan, TreeState, VolumeRules, execute_plan, plan,
};
use gdrox_sim::{SimFs, SimRemote};

fn t0() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).unwrap()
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
        self.ctx.now += chrono::Duration::seconds(60);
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
        .await
        .map(|summary| (p, summary))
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
