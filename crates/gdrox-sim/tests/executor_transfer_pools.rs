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

//! #238: the concurrent download and upload pools (`flush_downloads_concurrent` and
//! `flush_uploads_concurrent`). Each test here fails under at least one `cargo mutants` mutant
//! of those functions: when a pool stops launching, when it yields for a refresh, how it counts
//! deferred uploads, and what the app sees while a transfer runs.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use gdrox_core::{
    AccountId, ExecError, ExecOptions, ExecutionSummary, FeedId, FileId, PlanContext, PlannedOp,
    ProfileSyncMode, QueueSnapshot, RelPath, StateDb, SyncController, SyncPlan, TreeState,
    VolumeRules, WorkerDirection, execute_plan_with_options, plan,
};
use gdrox_sim::{RemoteErrorKind, SimFs, SimRemote};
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

    async fn exec(
        &self,
        p: &SyncPlan,
        opts: &ExecOptions<'_>,
    ) -> Result<ExecutionSummary, ExecError> {
        execute_plan_with_options(
            &self.ctx,
            &self.acct,
            p,
            &self.db,
            &self.fs,
            &self.remote,
            &self.ctrl,
            opts,
        )
        .await
    }

    async fn run(&self, opts: &ExecOptions<'_>) -> Result<ExecutionSummary, ExecError> {
        self.exec(&self.plan(), opts).await
    }

    async fn sync(&self) -> ExecutionSummary {
        self.run(&ExecOptions::default()).await.unwrap()
    }

    /// Names of the live files on Drive (folders left out).
    fn drive_files(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .remote
            .all_items()
            .into_iter()
            .filter(|i| !i.trashed && i.size.is_some())
            .map(|i| i.name)
            .collect();
        names.sort();
        names
    }

    fn put_remote_files(&self, names: &[&str]) {
        for (i, name) in names.iter().enumerate() {
            self.remote.put_file(
                &format!("f-{i}"),
                "root",
                name,
                "r1",
                format!("drive {name}").into_bytes(),
                t0(),
            );
        }
    }

    fn seed_local_files(&self, names: &[&str]) {
        for name in names {
            self.fs
                .seed_file(rel(&[name]), format!("local {name}").into_bytes());
        }
    }
}

/// Moves the `Aaa.app` transfers to the front of the plan, keeping the order otherwise. The planner
/// puts package transfers last; a plan that lists the package first shows the pool waiting for
/// the package to finish before it yields.
fn package_first(p: &mut SyncPlan) {
    p.ops.sort_by_key(|op| match op {
        PlannedOp::DownloadNew { rel_path, .. } | PlannedOp::UploadNew { rel_path, .. } => {
            rel_path.segments().first().map(String::as_str) != Some("Aaa.app")
        }
        _ => true,
    });
}

/// One transfer at a time, so the order of launches is the test's to see.
fn serial() -> ExecOptions<'static> {
    ExecOptions {
        max_concurrent_downloads: 1,
        max_concurrent_uploads: 1,
        ..ExecOptions::default()
    }
}

// ---- flush_downloads_concurrent ------------------------------------------------------------

/// A download that fails for good stops the pool: the next one is not started.
#[tokio::test]
async fn failed_download_stops_the_pool_launching_more() {
    let w = World::new();
    w.put_remote_files(&["a.txt", "b.txt"]);
    w.remote.inject_next_error(RemoteErrorKind::AuthRevoked);
    let err = w.run(&serial()).await.unwrap_err();
    assert!(matches!(err, ExecError::Remote(_)), "{err:?}");
    assert_eq!(
        w.remote.download_calls(),
        0,
        "the second download never starts"
    );
    assert!(w.fs.read_file(&rel(&["a.txt"])).is_none());
    assert!(w.fs.read_file(&rel(&["b.txt"])).is_none());
}

/// A raised yield signal lets the first download finish, then yields before the next.
#[tokio::test]
async fn download_pool_yields_after_the_first_transfer_when_signalled() {
    let w = World::new();
    w.put_remote_files(&["a.txt", "b.txt", "c.txt"]);
    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..serial()
    };
    let s = w.run(&opts).await.unwrap();
    assert!(s.yielded_for_refresh, "{s:?}");
    assert_eq!(w.remote.download_calls(), 1, "{s:?}");
    assert_eq!(s.completed_ops, 1, "{s:?}");
}

/// With nothing left to launch, a raised signal is no reason to report a yield.
#[tokio::test]
async fn download_pool_does_not_yield_when_nothing_is_left() {
    let w = World::new();
    w.put_remote_files(&["a.txt"]);
    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..serial()
    };
    let s = w.run(&opts).await.unwrap();
    assert!(!s.yielded_for_refresh, "{s:?}");
    assert_eq!(s.completed_ops, 1, "{s:?}");
    assert!(w.fs.read_file(&rel(&["a.txt"])).is_some());
}

/// A package downloads whole before the pool yields: files after it wait for the next slice.
/// The package's `queue` count must drop as each file starts, or the package never closes.
#[tokio::test]
async fn download_pool_finishes_a_package_before_yielding() {
    let w = World::new();
    w.remote.put_folder("dir-app", "root", "Aaa.app", t0());
    w.sync().await;
    for (id, parent, name) in [
        ("f-p1", "dir-app", "one"),
        ("f-p2", "dir-app", "two"),
        ("f-m", "root", "m.txt"),
        ("f-n", "root", "n.txt"),
    ] {
        w.remote
            .put_file(id, parent, name, "r1", name.as_bytes().to_vec(), t0());
    }
    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..serial()
    };
    let mut p = w.plan();
    package_first(&mut p);
    let s = w.exec(&p, &opts).await.unwrap();
    assert!(s.yielded_for_refresh, "{s:?}");
    assert_eq!(w.remote.download_calls(), 2, "{s:?}");
    assert!(w.fs.read_file(&rel(&["Aaa.app", "one"])).is_some());
    assert!(w.fs.read_file(&rel(&["Aaa.app", "two"])).is_some());
    assert!(w.fs.read_file(&rel(&["m.txt"])).is_none());
    assert!(w.fs.read_file(&rel(&["n.txt"])).is_none());
}

// ---- flush_uploads_concurrent --------------------------------------------------------------

/// An upload that fails for good stops the pool: the next one is not started.
#[tokio::test]
async fn failed_upload_stops_the_pool_launching_more() {
    let w = World::new();
    w.seed_local_files(&["a.txt", "b.txt"]);
    w.remote
        .inject_next_upload_error(RemoteErrorKind::AuthRevoked);
    let err = w.run(&serial()).await.unwrap_err();
    assert!(matches!(err, ExecError::Remote(_)), "{err:?}");
    assert!(w.drive_files().is_empty(), "{:?}", w.drive_files());
}

/// A raised yield signal lets the first upload finish, then yields before the next.
#[tokio::test]
async fn upload_pool_yields_after_the_first_transfer_when_signalled() {
    let w = World::new();
    w.seed_local_files(&["a.txt", "b.txt", "c.txt"]);
    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..serial()
    };
    let s = w.run(&opts).await.unwrap();
    assert!(s.yielded_for_refresh, "{s:?}");
    assert_eq!(s.completed_ops, 1, "{s:?}");
    assert_eq!(w.drive_files().len(), 1, "{:?}", w.drive_files());
}

/// A spent slice budget lets the first upload finish, then yields before the next.
#[tokio::test]
async fn upload_pool_yields_once_the_slice_budget_is_spent() {
    let w = World::new();
    w.seed_local_files(&["a.txt", "b.txt", "c.txt"]);
    let opts = ExecOptions {
        yield_after: Some(Duration::ZERO),
        ..serial()
    };
    let s = w.run(&opts).await.unwrap();
    assert!(s.yielded_for_refresh, "{s:?}");
    assert_eq!(s.completed_ops, 1, "{s:?}");
    assert_eq!(w.drive_files().len(), 1, "{:?}", w.drive_files());
}

/// With nothing left to launch, a raised signal is no reason to report a yield.
#[tokio::test]
async fn upload_pool_does_not_yield_when_nothing_is_left() {
    let w = World::new();
    w.seed_local_files(&["a.txt"]);
    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..serial()
    };
    let s = w.run(&opts).await.unwrap();
    assert!(!s.yielded_for_refresh, "{s:?}");
    assert_eq!(w.drive_files(), ["a.txt"]);
}

/// A package uploads whole before the pool yields, even with uploads to other folders
/// interleaved between its files (`one`, `m`, `two`, `n`): the last root file waits for the
/// next slice.
#[tokio::test]
async fn upload_pool_finishes_a_package_before_yielding() {
    let w = World::new();
    w.remote.put_folder("dir-app", "root", "Aaa.app", t0());
    w.sync().await;
    w.fs.seed_file(rel(&["Aaa.app", "one"]), b"one".to_vec());
    w.fs.seed_file(rel(&["Aaa.app", "two"]), b"two".to_vec());
    w.seed_local_files(&["m.txt", "n.txt"]);
    let raised = AtomicBool::new(true);
    let opts = ExecOptions {
        yield_signal: Some(&raised),
        ..serial()
    };
    let mut p = w.plan();
    package_first(&mut p);
    let s = w.exec(&p, &opts).await.unwrap();
    assert!(s.yielded_for_refresh, "{s:?}");
    let files = w.drive_files();
    assert!(
        files.contains(&"one".to_string()) && files.contains(&"two".to_string()),
        "{files:?}"
    );
    assert_eq!(files.len(), 3, "one root file waits: {files:?}");
}

/// The app sees the running upload: one active transfer, on upload worker 1, for that file.
#[tokio::test]
async fn running_upload_shows_as_an_active_upload_worker() {
    let w = World::new();
    w.seed_local_files(&["a.txt"]);
    let seen: Arc<Mutex<Option<QueueSnapshot>>> = Arc::default();
    let (ctrl, sink) = (w.ctrl.clone(), seen.clone());
    w.remote.set_next_upload_hook(move || {
        *sink.lock().unwrap() = Some(ctrl.snapshot());
    });
    w.run(&serial()).await.unwrap();
    let snap = seen.lock().unwrap().take().expect("the upload ran");
    assert_eq!(snap.active_transfers, 1, "{snap:?}");
    assert_eq!(snap.active_workers.len(), 1, "{snap:?}");
    let worker = &snap.active_workers[0];
    assert_eq!(worker.worker_id, 1);
    assert_eq!(worker.direction, WorkerDirection::Upload);
    assert_eq!(worker.rel_path, "a.txt");
    let after = w.ctrl.snapshot();
    assert_eq!(after.active_transfers, 0, "{after:?}");
    assert!(after.active_workers.is_empty(), "{after:?}");
}

/// A file deleted between planning and its upload is deferred, not an error.
#[tokio::test]
async fn upload_of_a_file_deleted_after_planning_is_deferred() {
    let w = World::new();
    w.seed_local_files(&["a.txt", "b.txt"]);
    let p = w.plan();
    w.fs.user_delete(&rel(&["a.txt"]));
    let s = w.exec(&p, &serial()).await.unwrap();
    assert_eq!(s.deferred_ops, 1, "{s:?}");
    assert_eq!(s.completed_ops, 1, "{s:?}");
    assert_eq!(w.drive_files(), ["b.txt"]);
}

/// An edit upload after a deferred upload in the same pool keeps the deferred count.
#[tokio::test]
async fn edit_upload_keeps_the_deferred_count_of_earlier_uploads() {
    let w = World::new();
    w.put_remote_files(&["b.txt"]);
    w.sync().await;
    w.seed_local_files(&["a.txt"]);
    w.fs.seed_file(rel(&["b.txt"]), b"local edit".to_vec());
    let p = w.plan();
    w.fs.user_delete(&rel(&["a.txt"]));
    let s = w.exec(&p, &serial()).await.unwrap();
    assert_eq!((s.deferred_ops, s.completed_ops), (1, 1), "{s:?}");
    assert_eq!(
        w.remote.read_head_bytes("f-0"),
        Some(b"local edit".to_vec())
    );
}

/// A local copy of a Google Workspace stub is left local and counted as deferred.
#[tokio::test]
async fn duplicated_workspace_stub_counts_as_deferred() {
    let w = World::new();
    w.remote.put_stub(
        "gdoc-1",
        "root",
        "Spec",
        "application/vnd.google-apps.document",
        None,
        t0(),
    );
    w.sync().await;
    let stub = w.fs.read_file(&rel(&["Spec.gdoc"])).expect("stub written");
    w.fs.seed_file(rel(&["Spec copy.gdoc"]), stub);
    let s = w.sync().await;
    assert_eq!(s.deferred_ops, 1, "{s:?}");
    assert!(
        w.remote
            .all_items()
            .iter()
            .all(|i| !i.name.contains("copy"))
    );
}
