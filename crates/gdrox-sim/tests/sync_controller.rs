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
//! #238: the `SyncController` flags and per-folder counters the app reads to show pause state,
//! the worker limits and each folder's pending and active badges. Each test fails under at least
//! one `cargo mutants` mutant of `SyncController` in `executor.rs`.

use std::collections::HashMap;

use gdrox_core::{
    DEFAULT_CONCURRENT_DOWNLOADS, DEFAULT_CONCURRENT_UPLOADS, FileId, FolderPendingSnapshot,
    SyncController,
};

fn id(s: &str) -> FileId {
    FileId(s.into())
}

fn pending(pairs: &[(&str, u64)]) -> HashMap<FileId, u64> {
    pairs.iter().map(|(k, v)| (id(k), *v)).collect()
}

fn folders(ctrl: &SyncController) -> FolderPendingSnapshot {
    ctrl.pending_folders_snapshot()
}

#[test]
fn pause_and_resume_flip_the_flag_and_the_snapshot() {
    let ctrl = SyncController::new();
    assert!(!ctrl.is_paused());
    assert!(!ctrl.should_stop());
    assert!(!ctrl.snapshot().paused);

    ctrl.pause();
    assert!(ctrl.is_paused());
    assert!(ctrl.should_stop());
    assert!(ctrl.snapshot().paused);

    ctrl.resume();
    assert!(!ctrl.is_paused());
    assert!(!ctrl.should_stop());
    assert!(!ctrl.snapshot().paused);
}

#[test]
fn shutdown_alone_stops_the_loop() {
    let ctrl = SyncController::new();
    assert!(!ctrl.is_shutting_down());
    ctrl.request_shutdown();
    assert!(ctrl.is_shutting_down());
    assert!(!ctrl.is_paused());
    assert!(!ctrl.is_preempted());
    assert!(ctrl.should_stop());
}

#[test]
fn preemption_counts_nested_commands() {
    let ctrl = SyncController::new();
    assert!(!ctrl.is_preempted());
    ctrl.begin_preempt();
    ctrl.begin_preempt();
    assert!(ctrl.is_preempted());
    assert!(ctrl.should_stop());
    ctrl.end_preempt();
    assert!(
        ctrl.is_preempted(),
        "one command still holds the preemption"
    );
    ctrl.end_preempt();
    assert!(!ctrl.is_preempted());
    assert!(!ctrl.should_stop());
}

#[test]
fn snapshot_reports_the_default_worker_limits_before_any_run() {
    let snap = SyncController::new().snapshot();
    assert_eq!(snap.max_download_workers, DEFAULT_CONCURRENT_DOWNLOADS);
    assert_eq!(snap.max_upload_workers, DEFAULT_CONCURRENT_UPLOADS);
}

#[test]
fn decrementing_a_folder_counts_down_then_drops_it_and_clears_the_active_folder() {
    let ctrl = SyncController::new();
    ctrl.set_pending_folders(pending(&[("a", 3), ("b", 1)]), Some(id("a")));
    assert_eq!(
        folders(&ctrl).pending_by_folder,
        pending(&[("a", 3), ("b", 1)])
    );
    assert_eq!(folders(&ctrl).active_folder_id, Some(id("a")));

    ctrl.decrement_pending_folder(Some(&id("a")));
    assert_eq!(
        folders(&ctrl).pending_by_folder,
        pending(&[("a", 2), ("b", 1)])
    );
    assert_eq!(folders(&ctrl).active_folder_id, None);

    ctrl.decrement_pending_folder(Some(&id("b")));
    assert_eq!(folders(&ctrl).pending_by_folder, pending(&[("a", 2)]));

    // An unknown folder changes no count; any decrement ends the active folder.
    ctrl.set_active_folder(Some(id("a")));
    assert_eq!(folders(&ctrl).active_folder_id, Some(id("a")));
    ctrl.decrement_pending_folder(Some(&id("zzz")));
    assert_eq!(folders(&ctrl).pending_by_folder, pending(&[("a", 2)]));
    assert_eq!(folders(&ctrl).active_folder_id, None);
}

#[test]
fn a_folder_stays_active_until_its_last_op_finishes() {
    let ctrl = SyncController::new();
    ctrl.set_pending_folders(pending(&[("a", 3)]), None);

    ctrl.begin_folder_op(Some(&id("a")));
    ctrl.begin_folder_op(Some(&id("a")));
    assert_eq!(folders(&ctrl).active_folder_id, Some(id("a")));

    ctrl.finish_folder_op(Some(&id("a")), false);
    assert_eq!(folders(&ctrl).active_folder_id, Some(id("a")));
    assert_eq!(folders(&ctrl).pending_by_folder, pending(&[("a", 3)]));

    ctrl.finish_folder_op(Some(&id("a")), true);
    assert_eq!(folders(&ctrl).active_folder_id, None);
    assert_eq!(folders(&ctrl).pending_by_folder, pending(&[("a", 2)]));

    // No folder: nothing becomes active or is counted.
    ctrl.begin_folder_op(None);
    assert_eq!(folders(&ctrl).active_folder_id, None);
    ctrl.finish_folder_op(None, true);
    assert_eq!(folders(&ctrl).pending_by_folder, pending(&[("a", 2)]));
}

#[test]
fn finishing_one_folder_hands_active_to_another_still_running() {
    let ctrl = SyncController::new();
    ctrl.set_pending_folders(pending(&[("a", 1), ("b", 2)]), None);
    ctrl.begin_folder_op(Some(&id("a")));
    ctrl.begin_folder_op(Some(&id("b")));
    assert_eq!(folders(&ctrl).active_folder_id, Some(id("b")));

    ctrl.finish_folder_op(Some(&id("b")), true);
    assert_eq!(folders(&ctrl).active_folder_id, Some(id("a")));
    assert_eq!(
        folders(&ctrl).pending_by_folder,
        pending(&[("a", 1), ("b", 1)])
    );

    ctrl.finish_folder_op(Some(&id("a")), true);
    assert_eq!(folders(&ctrl).active_folder_id, None);
    assert_eq!(folders(&ctrl).pending_by_folder, pending(&[("b", 1)]));
}

#[test]
fn clearing_drops_every_count_and_every_running_folder() {
    let ctrl = SyncController::new();
    ctrl.set_pending_folders(pending(&[("a", 2), ("b", 1)]), None);
    ctrl.begin_folder_op(Some(&id("a")));
    ctrl.clear_pending_folders();
    assert!(folders(&ctrl).pending_by_folder.is_empty());
    assert_eq!(folders(&ctrl).active_folder_id, None);

    // `a` no longer counts as running, so finishing `b` leaves nothing active.
    ctrl.begin_folder_op(Some(&id("b")));
    ctrl.finish_folder_op(Some(&id("b")), false);
    assert_eq!(folders(&ctrl).active_folder_id, None);
}
