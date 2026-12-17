//! #187: the ransomware guard also catches files encrypted in place and files replaced by
//! renamed encrypted copies, not only extension renames.

use gdrox_core::{
    AccountId, FeedId, FileId, PlanContext, ProfileSyncMode, RelPath, StateDb, SyncController,
    TreeState, VolumeRules, execute_plan, plan,
};
use gdrox_sim::{SimFs, SimRemote};
use jiff::{SignedDuration, Timestamp};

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
            &self.fs,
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
