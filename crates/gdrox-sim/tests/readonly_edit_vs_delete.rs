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

//! #257: in Read Only, a file edited here and deleted on Drive is recorded as one open
//! edit-vs-delete conflict per file, not a new one every cycle.

use gdrox_core::{
    AccountId, FeedId, FileId, PlanContext, ProfileSyncMode, RelPath, StateDb, SyncController,
    TreeState, VolumeRules, execute_plan, plan,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

#[tokio::test]
async fn read_only_edit_vs_delete_is_recorded_once() {
    let acct = AccountId("acct-1".into());
    let mut ctx = PlanContext {
        now: Timestamp::from_second(1_800_000_000).unwrap(),
        device_name: "MacBook".into(),
        account_email: "user@example.com".into(),
        volume_rules: VolumeRules::macos_apfs_default(),
        sync_mode: ProfileSyncMode::ReadWrite,
        root_folder_id: FileId("root".into()),
    };
    let db = StateDb::open_in_memory().unwrap();
    let fs = SimFs::new(VolumeRules::macos_apfs_default());
    let remote = SimRemote::new();
    let ctrl = SyncController::new();
    remote.put_file("f", "root", "a.txt", "r1", b"base".to_vec(), ctx.now);
    remote.put_file("g", "root", "b.txt", "r1", b"base".to_vec(), ctx.now);

    macro_rules! cycle {
        ($ctx:expr) => {{
            let ctx: &mut PlanContext = $ctx;
            ctx.now += SignedDuration::from_secs(60);
            for item in remote.all_items() {
                db.upsert_remote_node(&acct, &FeedId::MyDrive, &item, None)
                    .unwrap();
            }
            let state = TreeState {
                detached_local_ids: Default::default(),
                shared_drive_items: Default::default(),
                remote: db.list_remote_nodes(&acct).unwrap(),
                local: fs.snapshot_local_rows(&acct, 1),
                synced: db.list_synced_nodes(&acct).unwrap(),
                selection_rules: db.list_selection_rules(&acct).unwrap(),
            };
            let p = plan(ctx, &state);
            execute_plan(ctx, &acct, &p, &db, &fs, &remote, &ctrl, None)
                .await
                .unwrap();
        }};
    }

    cycle!(&mut ctx);
    ctx.sync_mode = ProfileSyncMode::ReadOnly;
    fs.edit_file_in_place(&RelPath::new(vec!["a.txt".into()]), b"local edit".to_vec());
    fs.edit_file_in_place(&RelPath::new(vec!["b.txt".into()]), b"local edit".to_vec());
    remote.mark_trashed_remotely("f");
    remote.mark_trashed_remotely("g");
    for _ in 0..3 {
        cycle!(&mut ctx);
    }

    let open = db.list_conflicts(&acct, Some("open")).unwrap();
    // One per file: an open conflict on one file must not hide another file's.
    assert_eq!(open.len(), 2, "{open:?}");
    assert!(open.iter().all(|c| c.kind == "edit_vs_delete"));
    let mut files: Vec<_> = open.iter().map(|c| c.file_id.0.as_str()).collect();
    files.sort();
    assert_eq!(files, ["f", "g"]);
}
