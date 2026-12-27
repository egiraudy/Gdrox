//! #187: the ransomware guard also catches files encrypted in place and files replaced by
//! renamed encrypted copies, not only extension renames.

use gdrox_core::{
    AccountId, Depth, DurableItem, Entry, FeedId, FileId, Fingerprint, FsError, Held, Installed,
    ItemTag, LocalFs, OpId, PlanContext, ProfileSyncMode, PurgePermit, RelPath, Replaced, RootInfo,
    Scan, Snapshot, Staged, StateDb, SyncController, TreeState, VolumeRules, execute_plan, plan,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};
use std::sync::atomic::{AtomicUsize, Ordering};

const N: usize = 20; // the guard's default burst

fn t0() -> Timestamp {
    Timestamp::from_second(1_796_400_000).unwrap()
}

fn rel(p: &str) -> RelPath {
    RelPath::new(p.split('/').map(String::from).collect())
}

/// Deterministic noise standing in for encrypted bytes.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn text(i: usize) -> Vec<u8> {
    format!("Quarterly notes, file {i}. ")
        .repeat(80)
        .into_bytes()
}

struct World {
    acct: AccountId,
    db: StateDb,
    fs: SimFs,
    remote: SimRemote,
    ctrl: std::sync::Arc<SyncController>,
    ctx: PlanContext,
}

impl World {
    async fn with_synced_files() -> Self {
        let w = Self {
            acct: AccountId("acct-ransom".into()),
            db: StateDb::open_in_memory().unwrap(),
            fs: SimFs::new(VolumeRules::macos_apfs_default()),
            remote: SimRemote::new(),
            ctrl: SyncController::new(),
            ctx: PlanContext {
                now: t0(),
                device_name: "MacBook".into(),
                account_email: "user@example.com".into(),
                volume_rules: VolumeRules::macos_apfs_default(),
                sync_mode: ProfileSyncMode::ReadWrite,
                root_folder_id: FileId("root".into()),
            },
        };
        // Files nobody touches, so 20 deletions stay under the gate's percentage limit as they
        // would in a real Drive.
        w.remote.put_folder("d-keep", "root", "Keep", t0());
        for i in 0..300 {
            let (id, name) = (format!("k-{i}"), format!("k{i}.txt"));
            w.remote
                .put_file(&id, "d-keep", &name, "r1", vec![b'k'], t0());
        }
        for i in 0..N {
            w.remote.put_file(
                &format!("f-{i}"),
                "root",
                &format!("doc{i}.txt"),
                "r1",
                text(i),
                t0(),
            );
        }
        w.cycle().await;
        w.cycle().await; // the scan now records the downloaded files, as the agent's next one would
        w
    }

    /// One cycle the way the agent runs it: the scan is saved to `local_node`, with vanished
    /// files stamped `disappeared_at`, before planning.
    async fn cycle(&self) -> gdrox_core::ExecutionSummary {
        self.cycle_on(&self.fs).await
    }

    /// [`Self::cycle`], with the executor working through `fs` (a wrapper around `self.fs`).
    async fn cycle_on(&self, fs: &dyn LocalFs) -> gdrox_core::ExecutionSummary {
        for item in self.remote.all_items() {
            self.db
                .upsert_remote_node(&self.acct, &FeedId::MyDrive, &item, None)
                .unwrap();
        }
        let snap = self.fs.snapshot_local_rows(&self.acct, 1);
        let mut rows = snap.clone();
        for mut prev in self.db.list_local_nodes(&self.acct).unwrap() {
            if prev.disappeared_at.is_none()
                && !snap.iter().any(|r| r.local_file_id == prev.local_file_id)
            {
                prev.disappeared_at = Some(self.ctx.now);
                rows.push(prev);
            }
        }
        self.db.upsert_local_nodes_batch(&rows).unwrap();
        let state = TreeState {
            detached_local_ids: Default::default(),
            shared_drive_items: Default::default(),
            remote: self.db.list_remote_nodes(&self.acct).unwrap(),
            local: self.db.list_local_nodes(&self.acct).unwrap(),
            synced: self.db.list_synced_nodes(&self.acct).unwrap(),
            selection_rules: self.db.list_selection_rules(&self.acct).unwrap(),
        };
        let p = plan(&self.ctx, &state);
        execute_plan(
            &self.ctx,
            &self.acct,
            &p,
            &self.db,
            fs,
            &self.remote,
            &self.ctrl,
            None,
        )
        .await
        .unwrap()
    }

    fn ransomware_holds(&self) -> usize {
        self.db
            .list_safety_holds(&self.acct, Some("pending"))
            .unwrap()
            .iter()
            .filter(|h| h.direction == "upload_ransomware_guard")
            .count()
    }
}

#[tokio::test]
async fn files_encrypted_in_place_wait_in_the_safety_gate() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        w.fs.edit_file_in_place(&rel(&format!("doc{i}.txt")), noise(i as u64, 4096));
    }
    let writes = w.remote.write_calls();
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(
        w.remote.write_calls(),
        writes,
        "nothing uploads before approval"
    );
}

/// #238: more encrypted rewrites than the burst are held too, not only exactly the burst.
#[tokio::test]
async fn more_files_encrypted_than_the_burst_wait_in_the_safety_gate() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        w.fs.edit_file_in_place(&rel(&format!("doc{i}.txt")), noise(i as u64, 4096));
    }
    for i in 0..5 {
        w.fs.edit_file_in_place(&rel(&format!("Keep/k{i}.txt")), noise(100 + i, 4096));
    }
    let writes = w.remote.write_calls();
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(w.remote.write_calls(), writes);
}

#[tokio::test]
async fn ordinary_bulk_edits_upload() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        w.fs.edit_file_in_place(&rel(&format!("doc{i}.txt")), text(i + 100));
    }
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 0);
    assert_eq!(w.remote.read_head_bytes("f-0").unwrap(), text(100));
}

#[tokio::test]
async fn files_replaced_by_renamed_copies_wait_in_the_safety_gate() {
    let mut w = World::with_synced_files().await;
    for i in 0..N {
        w.fs.user_delete(&rel(&format!("doc{i}.txt")));
        w.fs.seed_file(rel(&format!("doc{i}.txt.locked")), noise(i as u64, 4096));
    }
    let writes = w.remote.write_calls();
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(
        w.remote.write_calls(),
        writes,
        "nothing uploads before approval"
    );

    // A minute later the deletions are due on Drive too: while the guard holds, the originals
    // aren't trashed, so the copies keep matching them and stay held.
    w.ctx.now = t0() + SignedDuration::from_secs(60);
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(w.remote.write_calls(), writes, "no trash, no upload");
    assert!(w.remote.all_items().iter().all(|r| !r.trashed));
}

/// #241: half the files renamed to a new extension, half replaced by renamed copies. Neither
/// kind reaches the burst alone, together they do.
#[tokio::test]
async fn renames_and_renamed_copies_add_up_to_a_burst() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        if i % 2 == 0 {
            w.fs.user_rename(
                &rel(&format!("doc{i}.txt")),
                &rel(&format!("doc{i}.locked")),
            );
        } else {
            w.fs.user_delete(&rel(&format!("doc{i}.txt")));
            w.fs.seed_file(rel(&format!("doc{i}.txt.locked")), noise(i as u64, 4096));
        }
    }
    let writes = w.remote.write_calls();
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(
        w.remote.write_calls(),
        writes,
        "nothing changes on Drive before approval"
    );
}

#[tokio::test]
async fn new_files_next_to_files_still_on_disk_upload() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        // An export next to each original, which stays: not a replacement.
        w.fs.seed_file(rel(&format!("doc{i}.pdf")), b"%PDF-1.7 export".to_vec());
    }
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 0);
    assert_eq!(
        w.remote
            .all_items()
            .iter()
            .filter(|r| r.name.ends_with(".pdf"))
            .count(),
        N
    );
}

#[test]
fn scrambled_content_is_told_apart_from_compressed_formats() {
    use gdrox_core::looks_scrambled;
    assert!(looks_scrambled(&noise(1, 4096)));
    assert!(!looks_scrambled(&text(1)), "text");
    assert!(!looks_scrambled(&noise(1, 512)), "too short to judge");
    let mut zip = b"PK\x03\x04".to_vec();
    zip.extend(noise(2, 4096));
    assert!(!looks_scrambled(&zip), "zip-based document");
    let mut mp4 = b"\0\0\0\x18ftypmp42".to_vec();
    mp4.extend(noise(3, 4096));
    assert!(!looks_scrambled(&mp4), "video");
}

/// #362: half the files encrypted in place, half renamed to a new extension. Neither kind
/// reaches the burst alone, together they do, so the rewrites must be read too.
#[tokio::test]
async fn rewrites_and_renames_add_up_to_a_burst() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        if i % 2 == 0 {
            w.fs.edit_file_in_place(&rel(&format!("doc{i}.txt")), noise(i as u64, 4096));
        } else {
            w.fs.user_rename(
                &rel(&format!("doc{i}.txt")),
                &rel(&format!("doc{i}.locked")),
            );
        }
    }
    let writes = w.remote.write_calls();
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(
        w.remote.write_calls(),
        writes,
        "nothing changes on Drive before approval"
    );
}

/// #362: half the files encrypted in place, half replaced by renamed encrypted copies.
#[tokio::test]
async fn rewrites_and_renamed_copies_add_up_to_a_burst() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        if i % 2 == 0 {
            w.fs.edit_file_in_place(&rel(&format!("doc{i}.txt")), noise(i as u64, 4096));
        } else {
            w.fs.user_delete(&rel(&format!("doc{i}.txt")));
            w.fs.seed_file(rel(&format!("doc{i}.txt.locked")), noise(i as u64, 4096));
        }
    }
    let writes = w.remote.write_calls();
    w.cycle().await;
    assert_eq!(w.ransomware_holds(), 1);
    assert_eq!(
        w.remote.write_calls(),
        writes,
        "nothing uploads before approval"
    );
}

/// A [`SimFs`] that counts `read_head` calls: the guard reads the head of every rewritten file
/// once the plan could reach the burst, and only then, since each read opens a file.
struct CountingReads<'a> {
    inner: &'a SimFs,
    reads: AtomicUsize,
}

impl<'a> CountingReads<'a> {
    fn new(inner: &'a SimFs) -> Self {
        Self {
            inner,
            reads: AtomicUsize::new(0),
        }
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl LocalFs for CountingReads<'_> {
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
    fn read_head(&self, path: &RelPath, max_len: usize) -> Result<Vec<u8>, FsError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_head(path, max_len)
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
    fn rename(&self, from: &RelPath, to: &RelPath, expected: &Fingerprint) -> Result<(), FsError> {
        self.inner.rename(from, to, expected)
    }
    fn hold(&self, path: &RelPath, op: OpId) -> Result<Held, FsError> {
        self.inner.hold(path, op)
    }
    fn restore(&self, held: &Held, to: &RelPath) -> Result<(), FsError> {
        self.inner.restore(held, to)
    }
    fn held_at(&self, op: OpId) -> Option<std::path::PathBuf> {
        self.inner.held_at(op)
    }
    fn purge(&self, held: &Held, permit: PurgePermit) -> Result<(), FsError> {
        self.inner.purge(held, permit)
    }
    fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError> {
        self.inner.set_tag(path, tag)
    }
    fn remove_tag(&self, path: &RelPath, key: &str) -> Result<(), FsError> {
        self.inner.remove_tag(path, key)
    }
    fn make_durable(&self, items: &[DurableItem]) -> Result<(), FsError> {
        self.inner.make_durable(items)
    }
}

/// #238: one rewrite is far under the burst, so its head is never read, and it uploads.
#[tokio::test]
async fn a_rewrite_under_the_burst_is_not_read() {
    let w = World::with_synced_files().await;
    w.fs.edit_file_in_place(&rel("doc0.txt"), noise(0, 4096));
    let fs = CountingReads::new(&w.fs);
    w.cycle_on(&fs).await;
    assert_eq!(fs.reads(), 0, "no file is read under the burst");
    assert_eq!(w.ransomware_holds(), 0);
    assert_eq!(w.remote.read_head_bytes("f-0").unwrap(), noise(0, 4096));
}

/// #238: renames that keep the extension don't count toward the burst, so one rewrite plus
/// enough plain renames to fill it still reads nothing.
#[tokio::test]
async fn renames_that_keep_the_extension_do_not_trigger_reads() {
    let w = World::with_synced_files().await;
    w.fs.edit_file_in_place(&rel("doc0.txt"), noise(0, 4096));
    for i in 1..N {
        w.fs.user_rename(&rel(&format!("doc{i}.txt")), &rel(&format!("notes{i}.txt")));
    }
    let fs = CountingReads::new(&w.fs);
    w.cycle_on(&fs).await;
    assert_eq!(fs.reads(), 0, "plain renames add nothing to the burst");
    assert_eq!(w.ransomware_holds(), 0);
}

/// The counter itself: at the burst, every rewrite's head is read once.
#[tokio::test]
async fn rewrites_at_the_burst_are_each_read_once() {
    let w = World::with_synced_files().await;
    for i in 0..N {
        w.fs.edit_file_in_place(&rel(&format!("doc{i}.txt")), text(i + 100));
    }
    let fs = CountingReads::new(&w.fs);
    w.cycle_on(&fs).await;
    assert_eq!(fs.reads(), N);
    assert_eq!(w.ransomware_holds(), 0);
}
