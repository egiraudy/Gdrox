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

//! #245: when a local edit is moved aside to a conflicted copy, the original Drive file's
//! `synced_node` row must not keep pointing at the moved file, or the next plan renames the
//! original Drive file to the conflicted-copy name.

use gdrox_core::{
    AccountId, ExecError, ExecutionSummary, FeedId, FileId, PlanContext, ProfileSyncMode, RelPath,
    StateDb, SyncController, SyncPlan, TreeState, VolumeRules, execute_plan, plan,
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
}

/// Drive name and trashed flag of every Drive file, sorted.
fn drive_names(w: &World) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = w
        .remote
        .all_items()
        .into_iter()
        .map(|i| (i.name, i.trashed))
        .collect();
    v.sort();
    v
}

fn drive_name_of(w: &World, id: &str) -> String {
    w.remote
        .all_items()
        .into_iter()
        .find(|i| i.id.0 == id)
        .map(|i| i.name)
        .unwrap()
}

fn conflict_copy(w: &World) -> String {
    w.paths()
        .into_iter()
        .find(|p| p.contains("conflicted copy"))
        .expect("a conflicted copy on disk")
}

#[tokio::test]
async fn drive_change_before_upload_keeps_the_original_drive_name() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;

    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.ctx.now += SignedDuration::from_secs(60);
    let p = w.plan();
    // Drive changes the file after the plan, before the upload reads its metadata.
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.execute(&p).await.unwrap();
    w.converge().await;

    let copy = conflict_copy(&w);
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"drive edit");
    assert_eq!(w.fs.read_file(&rel(&[&copy])).unwrap(), b"local edit");
    assert_eq!(
        drive_names(&w),
        [(copy.clone(), false), ("a.txt".to_string(), false)],
        "two Drive files: the original and the copy"
    );
    assert_eq!(
        drive_name_of(&w, "f"),
        "a.txt",
        "the original Drive file keeps its name"
    );
    assert_eq!(w.remote.read_head_bytes("f").unwrap(), b"drive edit");
}

#[tokio::test]
async fn edit_conflict_whose_download_fails_keeps_the_original_drive_name() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;

    // Both sides edit: the plan resolves an edit conflict (local moved aside, Drive downloaded).
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.remote.set_disconnect_after_bytes(Some(2));
    assert!(w.cycle().await.is_err(), "the download is cut off");
    w.converge().await;

    let copy = conflict_copy(&w);
    assert_eq!(
        drive_names(&w),
        [(copy.clone(), false), ("a.txt".to_string(), false)],
        "two Drive files: the original and the copy"
    );
    assert_eq!(
        drive_name_of(&w, "f"),
        "a.txt",
        "the original Drive file keeps its name"
    );
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"drive edit");
    assert_eq!(w.fs.read_file(&rel(&[&copy])).unwrap(), b"local edit");
}

/// Both sides edited `a.txt`; the next upload (the conflicted copy) is made to fail.
async fn conflict_with_failing_copy_upload(
    err: gdrox_sim::RemoteErrorKind,
) -> (World, Result<(SyncPlan, ExecutionSummary), ExecError>) {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.remote.inject_next_upload_error(err);
    let r = w.cycle_with_summary().await;
    (w, r)
}

fn open_edit_conflicts(w: &World) -> usize {
    w.db.list_conflicts(&w.acct, Some("open"))
        .unwrap()
        .iter()
        .filter(|c| c.kind == "edit_edit_conflict")
        .count()
}

#[tokio::test]
async fn paused_during_conflicted_copy_upload_stops_and_keeps_the_conflict() {
    let (mut w, r) =
        conflict_with_failing_copy_upload(gdrox_sim::RemoteErrorKind::Interrupted).await;
    let (_, summary) = r.expect("a pause is not an error");
    assert!(
        summary.stopped_because_paused,
        "the cycle stops for the pause"
    );
    assert_eq!(open_edit_conflicts(&w), 1, "the conflict is still shown");
    // The next cycle uploads the copy.
    w.converge().await;
    let copy = conflict_copy(&w);
    assert!(
        drive_names(&w).contains(&(copy, false)),
        "the copy reaches Drive"
    );
}

#[tokio::test]
async fn revoked_sign_in_during_conflicted_copy_upload_fails_the_cycle() {
    let (w, r) = conflict_with_failing_copy_upload(gdrox_sim::RemoteErrorKind::AuthRevoked).await;
    assert!(
        matches!(
            r,
            Err(ExecError::Remote(gdrox_core::RemoteError::AuthRevoked))
        ),
        "got {r:?}"
    );
    assert_eq!(open_edit_conflicts(&w), 1, "the conflict is still shown");
}

#[tokio::test]
async fn full_disk_during_conflicted_copy_upload_fails_the_cycle() {
    let (w, r) = conflict_with_failing_copy_upload(gdrox_sim::RemoteErrorKind::DiskFull).await;
    assert!(
        matches!(r, Err(ExecError::Remote(gdrox_core::RemoteError::DiskFull))),
        "got {r:?}"
    );
    assert_eq!(open_edit_conflicts(&w), 1, "the conflict is still shown");
}

/// #278: the open conflicts of `kind` recorded for Drive file `f`.
fn open_conflicts_for_f(w: &World, kind: &str) -> Vec<gdrox_core::ConflictRow> {
    w.db.list_conflicts(&w.acct, Some("open"))
        .unwrap()
        .into_iter()
        .filter(|c| c.file_id.0 == "f" && c.kind == kind)
        .collect()
}

/// #278: exactly one open conflict of `kind` exists for `f`, its copy id points at the
/// conflicted copy on disk, and **Open both** finds the copy and Drive's `a.txt`.
fn assert_one_conflict_pointing_at_the_copy(w: &World, kind: &str) {
    let conflicts = open_conflicts_for_f(w, kind);
    assert_eq!(conflicts.len(), 1, "one open {kind} for f: {conflicts:?}");
    let copy = conflict_copy(w);
    let copy_id = gdrox_core::LocalFs::stat(&w.fs, &rel(&[&copy]))
        .unwrap()
        .expect("the copy is on disk")
        .fingerprint
        .local_file_id;
    assert_eq!(
        conflicts[0].conflicted_copy_local_id.as_ref(),
        Some(&copy_id),
        "the conflict points at the copy"
    );
    let paths = gdrox_core::resolve_conflict_paths(&w.acct, &conflicts[0], &w.db, &w.fs).unwrap();
    assert_eq!(paths.conflicted_copy_path, Some(rel(&[&copy])));
    assert_eq!(paths.original_path, Some(rel(&["a.txt"])));
}

#[tokio::test]
async fn edit_conflict_whose_download_fails_is_still_recorded() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.remote.set_disconnect_after_bytes(Some(2));
    assert!(w.cycle().await.is_err(), "the download is cut off");
    w.converge().await;

    assert_one_conflict_pointing_at_the_copy(&w, "edit_edit_conflict");
}

#[tokio::test]
async fn edit_conflict_happy_path_records_one_conflict() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.converge().await;

    assert_one_conflict_pointing_at_the_copy(&w, "edit_edit_conflict");
}

#[tokio::test]
async fn drive_change_before_upload_whose_copy_upload_fails_is_still_recorded() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;

    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.ctx.now += SignedDuration::from_secs(60);
    let p = w.plan();
    // Drive changes the file after the plan; then the conflicted copy's upload fails.
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.remote
        .inject_next_upload_error(gdrox_sim::RemoteErrorKind::Transport("reset".into()));
    assert!(w.execute(&p).await.is_err(), "the copy's upload fails");
    w.converge().await;

    assert_one_conflict_pointing_at_the_copy(&w, "pre_upload_edit_conflict");
    assert_eq!(w.fs.read_file(&rel(&["a.txt"])).unwrap(), b"drive edit");
}

#[tokio::test]
async fn drive_change_before_upload_records_one_conflict() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;

    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.ctx.now += SignedDuration::from_secs(60);
    let p = w.plan();
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.execute(&p).await.unwrap();
    w.converge().await;

    assert_one_conflict_pointing_at_the_copy(&w, "pre_upload_edit_conflict");
}

#[tokio::test]
async fn paused_during_edit_conflict_download_stops_and_records_the_conflict() {
    let mut w = World::new();
    w.remote
        .put_file("f", "root", "a.txt", "r1", b"base".to_vec(), t0());
    w.converge().await;
    w.fs.edit_file_in_place(&rel(&["a.txt"]), b"local edit".to_vec());
    w.remote
        .put_file("f", "root", "a.txt", "r2", b"drive edit".to_vec(), t0());
    w.ctx.now += SignedDuration::from_secs(60);
    let p = w.plan();
    // The next Drive call is the conflict's download.
    w.remote
        .inject_next_error(gdrox_sim::RemoteErrorKind::Interrupted);
    let summary = w.execute(&p).await.expect("a pause is not an error");
    assert!(
        summary.stopped_because_paused,
        "the cycle stops for the pause"
    );
    assert_eq!(summary.conflicts_recorded, 1);
    w.converge().await;

    assert_one_conflict_pointing_at_the_copy(&w, "edit_edit_conflict");
}
