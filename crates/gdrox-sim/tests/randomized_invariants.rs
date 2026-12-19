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

//! #424: seeded random sequences of local edits, Drive edits, crashes, restarts and sync cycles,
//! checked against the safety invariants. Any failure prints its seed and the command that
//! replays it.
//!
//! - `cargo test -p gdrox-sim --test randomized_invariants` runs the fixed seeds.
//! - `GDROX_SIM_SEED=<n>` replays one seed (and prints its operation trace).
//! - `GDROX_SIM_SEEDS=<count>` runs seeds `0..count`, for a longer local run.
//!
//! Invariants, checked after every cycle and at the end:
//! 1. **No loss:** every file body that was on disk or on Drive at the start of a cycle is still
//!    on disk, in Holding or staging, or among Drive's revisions (Trash included).
//! 2. **No local deletion without the Safety Gate:** a run never asks for a purge, so `purge`
//!    (which needs a `PurgePermit`) must never have run.
//! 3. **Identity:** a Drive file the sequence did not delete or trash is not trashed by a sync
//!    cycle, so renames and moves keep the file ID.
//!
//! The no-loss check compares file bodies, not file identities. That is enough because every body
//! the run writes is unique. A body the user edits over or deletes is dropped from the observed
//! set, since the previous cycle's check already proved the engine kept it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use gdrox_core::{
    AccountId, CrashPoint, ExecOptions, FOLDER_MIME_TYPE, FeedId, FileId, PlanContext,
    ProfileSyncMode, RelPath, StateDb, SyncController, SyncPlan, TreeState, VolumeRules,
    execute_plan, execute_plan_with_options, plan, recover_on_launch,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

const FIXED_SEEDS: u64 = 200;
const OPS_PER_RUN: usize = 24;

/// Seeds that find a real bug already filed: they skip the "sync settles" check until it is
/// fixed. These are all #449 (a no-op rename is planned forever), and the list covers seeds
/// 0..600 (seeds beyond that may hit it too). A listed seed that starts to settle fails the run,
/// so the list cannot go stale: remove the seed, or empty the list with the fix.
const KNOWN_UNSETTLED: &[u64] = &[
    29, 67, 81, 87, 101, 118, 174, 196, 267, 275, 292, 316, 345, 353, 463, 487, 493, 513, 539, 543,
    571,
];

/// splitmix64: small, fast, and the same on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            None
        } else {
            Some(&items[self.below(items.len())])
        }
    }
}

fn rel(segs: &[&str]) -> RelPath {
    RelPath::new(segs.iter().map(|s| s.to_string()).collect())
}

const DIRS: [&str; 3] = ["", "DirA", "DirB"];

fn dir_id(dir: &str) -> &'static str {
    match dir {
        "DirA" => "dA",
        "DirB" => "dB",
        _ => "root",
    }
}

struct Run {
    seed: u64,
    rng: Rng,
    acct: AccountId,
    ctx: PlanContext,
    db: StateDb,
    fs: SimFs,
    remote: SimRemote,
    ctrl: Arc<SyncController>,
    counter: u64,
    trace: String,
    /// Every file body seen on disk or on Drive at the start of a cycle.
    observed: BTreeSet<Vec<u8>>,
    /// Which Drive file ID a body belongs to (set when a body is seen on Drive, and inherited
    /// by local edits of it).
    origin: HashMap<Vec<u8>, String>,
    /// Drive IDs the sequence deleted locally or trashed itself.
    expected_gone: HashSet<String>,
}

impl Run {
    fn new(seed: u64) -> Self {
        let t0 = Timestamp::from_second(1_800_000_000).unwrap();
        let run = Self {
            seed,
            rng: Rng(seed),
            acct: AccountId("acct-1".into()),
            ctx: PlanContext {
                now: t0,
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
            counter: 0,
            trace: String::new(),
            observed: BTreeSet::new(),
            origin: HashMap::new(),
            expected_gone: HashSet::new(),
        };
        run.remote.put_folder("dA", "root", "DirA", t0);
        run.remote.put_folder("dB", "root", "DirB", t0);
        run
    }

    fn log(&mut self, line: String) {
        let _ = writeln!(self.trace, "{line}");
    }

    fn fresh(&mut self) -> u64 {
        self.counter += 1;
        self.counter
    }

    fn token(&mut self) -> Vec<u8> {
        let n = self.fresh();
        format!("body-{}-{n}", self.seed).into_bytes()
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

    /// Untrashed Drive files (not folders), in a stable order.
    fn live_remote_files(&self) -> Vec<gdrox_core::RemoteItem> {
        let mut items: Vec<_> = self
            .remote
            .all_items()
            .into_iter()
            .filter(|i| !i.trashed && i.mime_type != FOLDER_MIME_TYPE)
            .collect();
        items.sort_by(|a, b| a.id.0.cmp(&b.id.0));
        items
    }

    fn live_remote_ids(&self) -> HashSet<String> {
        self.live_remote_files()
            .into_iter()
            .map(|i| i.id.0)
            .collect()
    }

    /// Local files (not folders), in a stable order.
    fn local_files(&self) -> Vec<RelPath> {
        self.fs
            .all_paths()
            .into_iter()
            .filter(|p| {
                self.fs
                    .read_file(p)
                    .is_some_and(|b| b.starts_with(b"body-"))
            })
            .collect()
    }

    fn local_dir_exists(&self, dir: &str) -> bool {
        dir.is_empty() || self.fs.all_paths().contains(&rel(&[dir]))
    }

    fn record_origins(&mut self) {
        for item in self.remote.all_items() {
            if let Some(b) = self.remote.read_head_bytes(&item.id.0) {
                self.origin.insert(b, item.id.0.clone());
            }
        }
    }

    fn observe(&mut self) {
        for p in self.local_files() {
            if let Some(b) = self.fs.read_file(&p) {
                self.observed.insert(b);
            }
        }
        for item in self.remote.all_items() {
            if let Some(b) = self.remote.read_head_bytes(&item.id.0)
                && b.starts_with(b"body-")
            {
                self.observed.insert(b);
            }
        }
        self.record_origins();
    }

    fn step(&mut self) {
        let now = self.ctx.now + SignedDuration::from_secs(self.counter as i64);
        match self.rng.below(12) {
            0 | 1 => {
                let dir = *self.rng.pick(&DIRS).unwrap();
                if self.local_dir_exists(dir) {
                    let n = self.fresh();
                    let name = format!("l{n}.txt");
                    let path = if dir.is_empty() {
                        rel(&[&name])
                    } else {
                        rel(&[dir, &name])
                    };
                    let body = self.token();
                    self.log(format!("local create {path} = {}", show(&body)));
                    self.fs.seed_file(path, body);
                }
            }
            2 => {
                let files = self.local_files();
                if let Some(p) = self.rng.pick(&files).cloned() {
                    let old = self.fs.read_file(&p).unwrap();
                    // The user chose to overwrite it; the check after the last cycle already
                    // proved the engine kept it.
                    self.observed.remove(&old);
                    let body = self.token();
                    if let Some(id) = self.origin.get(&old).cloned() {
                        self.origin.insert(body.clone(), id);
                    }
                    self.log(format!("local edit {p} = {}", show(&body)));
                    self.fs.edit_file_in_place(&p, body);
                }
            }
            3 => {
                let files = self.local_files();
                let dir = *self.rng.pick(&DIRS).unwrap();
                if let Some(p) = self.rng.pick(&files).cloned()
                    && self.local_dir_exists(dir)
                {
                    let n = self.fresh();
                    let name = format!("m{n}.txt");
                    let to = if dir.is_empty() {
                        rel(&[&name])
                    } else {
                        rel(&[dir, &name])
                    };
                    self.log(format!("local rename {p} -> {to}"));
                    self.fs.user_rename(&p, &to);
                }
            }
            4 => {
                let files = self.local_files();
                if let Some(p) = self.rng.pick(&files).cloned() {
                    let body = self.fs.read_file(&p).unwrap();
                    self.observed.remove(&body);
                    if let Some(id) = self.origin.get(&body) {
                        self.expected_gone.insert(id.clone());
                    }
                    self.log(format!("local delete {p}"));
                    self.fs.user_delete(&p);
                }
            }
            5 | 6 => {
                let dir = *self.rng.pick(&DIRS).unwrap();
                let n = self.fresh();
                let (id, name, rev) = (format!("r{n}"), format!("d{n}.txt"), format!("rev{n}"));
                let body = self.token();
                self.log(format!(
                    "drive create {id} in {} = {}",
                    dir_id(dir),
                    show(&body)
                ));
                self.remote
                    .put_file(&id, dir_id(dir), &name, &rev, body, now);
            }
            7 => {
                let files = self.live_remote_files();
                if let Some(item) = self.rng.pick(&files).cloned() {
                    let n = self.fresh();
                    let body = self.token();
                    self.log(format!("drive edit {} = {}", item.id.0, show(&body)));
                    self.remote.put_file(
                        &item.id.0,
                        &item.parent_id.as_ref().unwrap().0,
                        &item.name,
                        &format!("rev{n}"),
                        body,
                        now,
                    );
                }
            }
            8 => {
                let files = self.live_remote_files();
                let dir = *self.rng.pick(&DIRS).unwrap();
                if let Some(item) = self.rng.pick(&files).cloned() {
                    let n = self.fresh();
                    let body = self.remote.read_head_bytes(&item.id.0).unwrap();
                    let rev = item.head_revision_id.as_ref().unwrap().0.clone();
                    self.log(format!(
                        "drive rename {} -> {} in {}",
                        item.id.0,
                        n,
                        dir_id(dir)
                    ));
                    self.remote.put_file(
                        &item.id.0,
                        dir_id(dir),
                        &format!("n{n}.txt"),
                        &rev,
                        body,
                        item.created_time.unwrap_or(now),
                    );
                }
            }
            9 => {
                let files = self.live_remote_files();
                if let Some(item) = self.rng.pick(&files).cloned() {
                    self.log(format!("drive trash {}", item.id.0));
                    self.expected_gone.insert(item.id.0.clone());
                    self.remote.mark_trashed_remotely(&item.id.0);
                }
            }
            10 => {
                self.log("sync cycle".into());
                self.cycle(None);
            }
            _ => {
                let points = [
                    CrashPoint::AfterJournalPlanned,
                    CrashPoint::AfterDownloadStaged,
                    CrashPoint::AfterVerifiedDurable,
                    CrashPoint::AfterSwapBeforeDbCommit,
                    CrashPoint::AfterReserveIdBeforeUpload,
                    CrashPoint::AfterUploadReplyLost,
                    CrashPoint::AfterHoldBeforeDbCommit,
                ];
                let point = *self.rng.pick(&points).unwrap();
                let power_cut = self.rng.below(3) == 0;
                self.log(format!(
                    "crash at {point:?}, power cut: {power_cut}, restart"
                ));
                self.cycle(Some(point));
                if power_cut {
                    self.fs.power_cut();
                }
                self.restart();
            }
        }
    }

    fn cycle(&mut self, crash: Option<CrashPoint>) {
        self.ctx.now += SignedDuration::from_secs(60);
        self.observe();
        let live_before = self.live_remote_ids();
        let p = self.plan();
        let result = match crash {
            None => execute_plan(
                &self.ctx,
                &self.acct,
                &p,
                &self.db,
                &self.fs,
                &self.remote,
                &self.ctrl,
                None,
            )
            .await_now()
            .map(|_| ()),
            Some(point) => execute_plan_with_options(
                &self.ctx,
                &self.acct,
                &p,
                &self.db,
                &self.fs,
                &self.remote,
                &self.ctrl,
                &ExecOptions {
                    crash_at: Some(point),
                    ..ExecOptions::default()
                },
            )
            .await_now()
            .map(|_| ()),
        };
        if let Err(e) = &result
            && crash.is_none()
        {
            self.fail(&format!("sync cycle failed: {e:?}"));
        }
        self.record_origins();
        self.check(&live_before);
    }

    fn restart(&mut self) {
        let r =
            recover_on_launch(&self.ctx, &self.acct, &self.db, &self.fs, &self.remote).await_now();
        if let Err(e) = r {
            self.fail(&format!("recovery after restart failed: {e:?}"));
        }
        self.record_origins();
        let live: HashSet<String> = self.live_remote_ids();
        self.check(&live);
    }

    fn check(&mut self, live_before: &HashSet<String>) {
        let mut have: BTreeSet<Vec<u8>> = self.fs.all_recoverable_contents().into_iter().collect();
        have.extend(self.remote.all_revision_contents());
        if let Err(msg) = check_no_loss(&self.observed, &have) {
            self.fail(&msg);
        }
        if let Err(msg) = check_gate(self.fs.purge_count()) {
            self.fail(&msg);
        }
        let live_now = self.live_remote_ids();
        let trashed: Vec<_> = live_before
            .iter()
            .filter(|id| !live_now.contains(*id) && !self.expected_gone.contains(*id))
            .cloned()
            .collect();
        if !trashed.is_empty() {
            self.fail(&format!(
                "Drive file(s) {trashed:?} were trashed or removed without the sequence deleting them (a rename or move lost its file ID?)"
            ));
        }
    }

    fn fail(&self, what: &str) -> ! {
        panic!(
            "invariant violated: {what}\n\nseed: {seed}\nreplay: GDROX_SIM_SEED={seed} cargo test -p gdrox-sim --test randomized_invariants -- --nocapture\n\ntrace:\n{trace}",
            seed = self.seed,
            trace = self.trace
        );
    }

    fn finish(&mut self) {
        // Let everything settle, then check once more with no faults.
        for _ in 0..6 {
            self.cycle(None);
            if self.plan().ops.is_empty() {
                break;
            }
        }
        let next = self.plan().ops;
        let known = KNOWN_UNSETTLED.contains(&self.seed);
        if !next.is_empty() && !known {
            self.fail(&format!(
                "the run did not settle: sync keeps planning work with nothing changing: {next:?}"
            ));
        }
        if next.is_empty() && known {
            self.fail("this seed settles now: remove it from KNOWN_UNSETTLED (was #449 fixed?)");
        }
    }
}

fn show(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Invariant 1: nothing observed has vanished.
fn check_no_loss(observed: &BTreeSet<Vec<u8>>, have: &BTreeSet<Vec<u8>>) -> Result<(), String> {
    match observed.iter().find(|b| !have.contains(*b)) {
        Some(lost) => Err(format!(
            "file body {:?} is gone: not on disk, not in Holding, and not on Drive or its Trash",
            show(lost)
        )),
        None => Ok(()),
    }
}

/// Invariant 2: no purge happened, so no local deletion went around the Safety Gate.
fn check_gate(purges: usize) -> Result<(), String> {
    if purges == 0 {
        Ok(())
    } else {
        Err(format!(
            "{purges} purge(s) ran, but this run never asks for one"
        ))
    }
}

trait AwaitNow: std::future::Future + Sized {
    fn await_now(self) -> Self::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(self)
    }
}
impl<F: std::future::Future> AwaitNow for F {}

fn run_seed(seed: u64) -> String {
    let mut run = Run::new(seed);
    // Start from a synced state with the two folders present locally.
    run.cycle(None);
    for _ in 0..OPS_PER_RUN {
        run.step();
    }
    run.finish();
    run.trace
}

fn seeds() -> Vec<u64> {
    if let Ok(s) = std::env::var("GDROX_SIM_SEED") {
        return vec![s.parse().expect("GDROX_SIM_SEED must be a number")];
    }
    let count = std::env::var("GDROX_SIM_SEEDS")
        .ok()
        .map(|s| s.parse().expect("GDROX_SIM_SEEDS must be a number"))
        .unwrap_or(FIXED_SEEDS);
    (0..count).collect()
}

#[test]
fn random_sequences_keep_the_invariants() {
    let single = std::env::var("GDROX_SIM_SEED").is_ok();
    for seed in seeds() {
        let trace = run_seed(seed);
        if single {
            println!("seed {seed} passed. Trace:\n{trace}");
        }
    }
}

#[test]
fn a_seed_replays_the_same_sequence() {
    assert_eq!(run_seed(7), run_seed(7));
    assert_ne!(run_seed(7), run_seed(8));
}

#[test]
fn the_checks_catch_a_broken_invariant() {
    let observed: BTreeSet<Vec<u8>> = [b"body-1".to_vec(), b"body-2".to_vec()].into();
    let mut have = observed.clone();
    assert!(check_no_loss(&observed, &have).is_ok());
    have.remove(b"body-2".as_slice());
    assert!(
        check_no_loss(&observed, &have)
            .unwrap_err()
            .contains("body-2")
    );

    assert!(check_gate(0).is_ok());
    assert!(check_gate(1).is_err());
}
