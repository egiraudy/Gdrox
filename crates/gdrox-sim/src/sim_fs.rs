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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use gdrox_core::{
    Depth, DurableItem, Entry, EntryKind, Fingerprint, FsError, Held, Installed, ItemTag,
    LocalFileId, LocalFs, OpId, PurgePermit, RelPath, Replaced, RootInfo, Scan, Snapshot, Staged,
    VolumeId, VolumeRules, hash_bytes, name_key,
};

#[derive(Debug, Clone)]
struct SimEntry {
    rel_path: RelPath,
    kind: EntryKind,
    local_file_id: LocalFileId,
    bytes: Vec<u8>,
    mtime_nanos: i128,
    item_tag: Option<ItemTag>,
    /// True once the file's data blocks have been made durable (via `DurableItem::Staged` or
    /// fixture setup). Installing an un-synced staged file leaves its content empty after a power
    /// cut even if the parent folder is synced.
    data_durable: bool,
}

#[derive(Debug)]
struct Inner {
    volume_id: VolumeId,
    root_file_id: LocalFileId,
    rules: VolumeRules,
    mounted: bool,
    next_inode: u64,
    next_mtime: i128,
    max_disk_bytes: Option<u64>,
    /// Keyed by normalized path segments so case-insensitive APFS collisions are faithfully simulated.
    entries: HashMap<Vec<String>, SimEntry>,
    staged: HashMap<PathBuf, Vec<u8>>,
    held: HashMap<PathBuf, (RelPath, Vec<u8>)>,
    /// Entries moved by each `hold()`, the held item first, so `scan_held` can list them.
    held_entries: HashMap<PathBuf, Vec<SimEntry>>,
    /// Durable on-disk state surviving a sudden power cut: updated only by test fixtures
    /// (`seed_*`, `user_*`, `edit_*`) and `LocalFs::make_durable`.
    durable_entries: HashMap<Vec<String>, SimEntry>,
    durable_staged: HashMap<PathBuf, Vec<u8>>,
    durable_held: HashMap<PathBuf, (RelPath, Vec<u8>)>,
    durable_held_entries: HashMap<PathBuf, Vec<SimEntry>>,
    /// Staged files whose bytes were flushed via `DurableItem::Staged`.
    durable_staged_files: HashSet<PathBuf>,
    /// Newly created directories whose own parent folder has not yet been made durable.
    unflushed_created_dirs: HashSet<Vec<String>>,
    /// Previously-durable subtrees of directories removed from their old parent by
    /// `make_durable(old_parent)` before `make_durable(new_parent)` runs on a move.
    durable_moved_subtrees: HashMap<LocalFileId, Vec<(Vec<String>, SimEntry)>>,
    /// Counts how many `make_durable` calls synced each normalized sync-root directory.
    dir_sync_counts: HashMap<Vec<String>, usize>,
    holding_sync_count: usize,
    staging_sync_count: usize,
    /// Optional fault: right before the next `hold()`, overwrite this file's bytes, as if the
    /// user saved it between a safety scan and the move to Holding.
    edit_before_hold: Option<(RelPath, Vec<u8>)>,
    /// Optional fault: right before `replace` swaps `rel_path`, overwrite its bytes to simulate
    /// an app saving to the file during the swap race!
    race_overwrite_on_replace: Option<(RelPath, Vec<u8>)>,
    partial_next_replace: bool,
    last_prepared_mtime: Option<Option<i128>>,
    /// Optional fault: `replace` on this path swaps, then fails before the displaced file reaches
    /// the holding area, leaving it at the staged path (a crash between the two renames).
    crash_after_swap_on_replace: Option<RelPath>,
    /// Optional fault: `replace` on this path swaps, then moving the displaced file into the
    /// holding area fails (a full disk, or Holding not writable), so it stays at the staged path
    /// (#311).
    fail_hold_after_swap_on_replace: Option<RelPath>,
    /// Optional fault: the next `hash_held` fails once with an I/O error.
    fail_next_hash_held: bool,
    /// Optional fault: `purge` of this held path fails with `PermissionDenied`.
    fail_purge: Option<PathBuf>,
    /// Optional fault: `stat` of this path fails with an I/O error once a file exists there.
    fail_stat_when_present: Option<RelPath>,
    /// Optional fault: `scan` returns `complete: false` (e.g. an unreadable directory).
    incomplete_scans: bool,
    /// How many `purge` calls removed something from Holding or staging.
    purge_count: usize,
}

pub struct SimFs {
    inner: Mutex<Inner>,
}

impl SimFs {
    pub fn new(rules: VolumeRules) -> Self {
        Self {
            inner: Mutex::new(Inner {
                volume_id: VolumeId(b"sim-apfs-vol-1".to_vec()),
                root_file_id: LocalFileId(1u64.to_le_bytes().to_vec()),
                rules,
                mounted: true,
                next_inode: 100,
                next_mtime: 1_000_000,
                max_disk_bytes: None,
                entries: HashMap::new(),
                staged: HashMap::new(),
                held: HashMap::new(),
                held_entries: HashMap::new(),
                durable_entries: HashMap::new(),
                durable_staged: HashMap::new(),
                durable_held: HashMap::new(),
                durable_held_entries: HashMap::new(),
                durable_staged_files: HashSet::new(),
                unflushed_created_dirs: HashSet::new(),
                durable_moved_subtrees: HashMap::new(),
                dir_sync_counts: HashMap::new(),
                holding_sync_count: 0,
                staging_sync_count: 0,
                edit_before_hold: None,
                race_overwrite_on_replace: None,
                partial_next_replace: false,
                last_prepared_mtime: None,
                crash_after_swap_on_replace: None,
                fail_hold_after_swap_on_replace: None,
                fail_next_hash_held: false,
                fail_purge: None,
                fail_stat_when_present: None,
                incomplete_scans: false,
                purge_count: 0,
            }),
        }
    }

    pub fn set_mounted(&self, mounted: bool) {
        self.inner.lock().unwrap().mounted = mounted;
    }

    pub fn set_max_disk_bytes(&self, limit: Option<u64>) {
        self.inner.lock().unwrap().max_disk_bytes = limit;
    }

    /// Arms a one-shot swap race: when `replace` executes on `path`, the file's bytes are
    /// replaced with `concurrent_app_bytes` just before the swap so the displaced file holds
    /// the app's concurrent save.
    pub fn inject_app_save_during_replace(&self, path: RelPath, concurrent_app_bytes: Vec<u8>) {
        self.inner.lock().unwrap().race_overwrite_on_replace = Some((path, concurrent_app_bytes));
    }

    /// Arms a one-shot crash: the next `replace` on `path` swaps the new content in, leaves the
    /// displaced version at the staged path, and returns an error instead of holding it.
    /// The next `replace` stops midway, like an interrupted Windows `ReplaceFileW`, and changes
    /// nothing.
    pub fn inject_partial_on_next_replace(&self) {
        self.inner.lock().unwrap().partial_next_replace = true;
    }

    /// The mtime the last `prepare_staged_metadata` call was asked to set: `None` if never called.
    pub fn last_prepared_mtime(&self) -> Option<Option<i128>> {
        self.inner.lock().unwrap().last_prepared_mtime
    }

    pub fn inject_edit_before_next_hold(&self, path: RelPath, bytes: Vec<u8>) {
        self.inner.lock().unwrap().edit_before_hold = Some((path, bytes));
    }

    /// Simulates a sudden power cut: every folder entry change (in the sync root, Holding or
    /// staging) not yet made durable via [`LocalFs::make_durable`] is lost, reverting the
    /// filesystem to its last durable state.
    pub fn power_cut(&self) {
        let mut g = self.inner.lock().unwrap();
        let mut entries = g.durable_entries.clone();
        let dropped_dirs = g.unflushed_created_dirs.clone();
        if !dropped_dirs.is_empty() {
            entries.retain(|k, _| !dropped_dirs.iter().any(|d| k.starts_with(d)));
        }
        g.entries = entries;
        g.staged = g.durable_staged.clone();
        g.held = g.durable_held.clone();
        g.held_entries = g.durable_held_entries.clone();
        g.durable_staged_files.clear();
        g.unflushed_created_dirs.clear();
        g.durable_moved_subtrees.clear();
    }

    /// How many `make_durable` calls synced `dir` (counts unique calls per batch).
    pub fn dir_sync_count(&self, dir: &RelPath) -> usize {
        let g = self.inner.lock().unwrap();
        let key = norm_key(dir, &g.rules);
        g.dir_sync_counts.get(&key).copied().unwrap_or(0)
    }

    /// How many `make_durable` calls synced the holding directory.
    pub fn holding_sync_count(&self) -> usize {
        self.inner.lock().unwrap().holding_sync_count
    }

    /// How many `make_durable` calls synced the staging directory.
    pub fn staging_sync_count(&self) -> usize {
        self.inner.lock().unwrap().staging_sync_count
    }

    /// Resets the `make_durable` directory sync counters.
    pub fn reset_sync_counts(&self) {
        let mut g = self.inner.lock().unwrap();
        g.dir_sync_counts.clear();
        g.holding_sync_count = 0;
        g.staging_sync_count = 0;
    }

    /// An app that followed a held file into Holding saves new bytes there (#276).
    pub fn edit_held_file(&self, held_path: &std::path::Path, bytes: Vec<u8>) {
        let mut g = self.inner.lock().unwrap();
        let mtime = g.alloc_mtime();
        let entry = &mut g.held_entries.get_mut(held_path).expect("held item")[0];
        entry.bytes = bytes.clone();
        entry.mtime_nanos = mtime;
        g.held.get_mut(held_path).expect("held item").1 = bytes.clone();
        if let Some(d_entries) = g.durable_held_entries.get_mut(held_path)
            && let Some(first) = d_entries.first_mut()
        {
            first.bytes = bytes.clone();
            first.mtime_nanos = mtime;
        }
        if let Some(d_held) = g.durable_held.get_mut(held_path) {
            d_held.1 = bytes;
        }
    }

    /// `stat` of `path` fails with an I/O error whenever something exists there (a read that
    /// fails right after a restore); while the path is free it still answers `None`.
    pub fn inject_stat_failure_when_present(&self, path: RelPath) {
        self.inner.lock().unwrap().fail_stat_when_present = Some(path);
    }

    pub fn inject_purge_failure(&self, held_path: PathBuf) {
        self.inner.lock().unwrap().fail_purge = Some(held_path);
    }

    pub fn set_incomplete_scans(&self, incomplete: bool) {
        self.inner.lock().unwrap().incomplete_scans = incomplete;
    }

    pub fn inject_crash_after_swap(&self, path: RelPath) {
        self.inner.lock().unwrap().crash_after_swap_on_replace = Some(path);
    }

    /// The next `replace` of `path` swaps, then fails to move the displaced file into Holding.
    pub fn inject_hold_failure_after_swap(&self, path: RelPath) {
        self.inner.lock().unwrap().fail_hold_after_swap_on_replace = Some(path);
    }

    /// The next `hash_held` fails once with an I/O error, as a disk fault right after a swap would.
    pub fn inject_hash_held_failure(&self) {
        self.inner.lock().unwrap().fail_next_hash_held = true;
    }

    /// Pre-populates an existing file on disk (e.g., testing non-empty local directory).
    pub fn seed_file(&self, rel_path: RelPath, bytes: Vec<u8>) -> Fingerprint {
        let mut g = self.inner.lock().unwrap();
        let inode = g.alloc_inode();
        let mtime = g.alloc_mtime();
        let key = norm_key(&rel_path, &g.rules);
        let size = bytes.len() as u64;
        let entry = SimEntry {
            rel_path,
            kind: EntryKind::File,
            local_file_id: inode.clone(),
            bytes,
            mtime_nanos: mtime,
            item_tag: None,
            data_durable: true,
        };
        g.entries.insert(key.clone(), entry.clone());
        g.durable_entries.insert(key, entry);
        Fingerprint {
            local_file_id: inode,
            size,
            mtime_nanos: mtime,
        }
    }

    pub fn seed_dir(&self, rel_path: RelPath) -> Fingerprint {
        self.seed_dir_kind(rel_path, EntryKind::Directory)
    }

    pub fn seed_package(&self, rel_path: RelPath) -> Fingerprint {
        self.seed_dir_kind(rel_path, EntryKind::Package)
    }

    fn seed_dir_kind(&self, rel_path: RelPath, kind: EntryKind) -> Fingerprint {
        let mut g = self.inner.lock().unwrap();
        let inode = g.alloc_inode();
        let mtime = g.alloc_mtime();
        let key = norm_key(&rel_path, &g.rules);
        let entry = SimEntry {
            rel_path,
            kind,
            local_file_id: inode.clone(),
            bytes: Vec::new(),
            mtime_nanos: mtime,
            item_tag: None,
            data_durable: true,
        };
        g.entries.insert(key.clone(), entry.clone());
        g.durable_entries.insert(key.clone(), entry);
        g.unflushed_created_dirs.remove(&key);
        Fingerprint {
            local_file_id: inode,
            size: 0,
            mtime_nanos: mtime,
        }
    }

    pub fn read_file(&self, rel_path: &RelPath) -> Option<Vec<u8>> {
        let g = self.inner.lock().unwrap();
        let key = norm_key(rel_path, &g.rules);
        g.entries.get(&key).map(|e| e.bytes.clone())
    }

    /// Mutates an existing file's bytes in place while keeping the same inode (typical in-place save).
    pub fn edit_file_in_place(&self, rel_path: &RelPath, bytes: Vec<u8>) -> Fingerprint {
        let mut g = self.inner.lock().unwrap();
        let mtime = g.alloc_mtime();
        let key = norm_key(rel_path, &g.rules);
        let entry = g.entries.get_mut(&key).expect("file must exist to edit");
        entry.bytes = bytes;
        entry.mtime_nanos = mtime;
        entry.data_durable = true;
        let updated = entry.clone();
        g.durable_entries.insert(key, updated.clone());
        Fingerprint {
            local_file_id: updated.local_file_id,
            size: updated.bytes.len() as u64,
            mtime_nanos: mtime,
        }
    }

    /// Simulates a user renaming a local file (preserving its inode, including case-only renames on APFS).
    pub fn user_rename(&self, from: &RelPath, to: &RelPath) {
        let mut g = self.inner.lock().unwrap();
        let old_key = norm_key(from, &g.rules);
        let new_key = norm_key(to, &g.rules);
        let mut entry = g.entries.remove(&old_key).expect("source must exist");
        entry.rel_path = to.clone();
        g.entries.insert(new_key.clone(), entry.clone());
        g.durable_entries.remove(&old_key);
        g.durable_entries.insert(new_key, entry);
    }

    /// Renames a folder and everything under it, as Finder does (`user_rename` moves one entry).
    pub fn user_rename_tree(&self, from: &RelPath, to: &RelPath) {
        let mut g = self.inner.lock().unwrap();
        let from_key = norm_key(from, &g.rules);
        let moved: Vec<_> = g
            .entries
            .keys()
            .filter(|k| k.starts_with(&from_key))
            .cloned()
            .collect();
        assert!(!moved.is_empty(), "source must exist");
        for key in moved {
            let mut entry = g.entries.remove(&key).unwrap();
            let mut segs = to.segments().to_vec();
            segs.extend_from_slice(&entry.rel_path.segments()[from.segments().len()..]);
            entry.rel_path = RelPath::new(segs);
            let new_key = norm_key(&entry.rel_path, &g.rules);
            g.entries.insert(new_key.clone(), entry.clone());
            g.durable_entries.remove(&key);
            g.durable_entries.insert(new_key, entry);
        }
    }

    pub fn user_delete(&self, path: &RelPath) {
        let mut g = self.inner.lock().unwrap();
        let key = norm_key(path, &g.rules);
        g.entries.remove(&key);
        g.durable_entries.remove(&key);
    }

    pub fn all_paths(&self) -> Vec<RelPath> {
        let g = self.inner.lock().unwrap();
        let mut out: Vec<RelPath> = g.entries.values().map(|e| e.rel_path.clone()).collect();
        out.sort();
        out
    }

    /// Every file body still on this disk in a place the user can get it back from: the sync
    /// root, Holding (including files inside held folders) and staging.
    pub fn all_recoverable_contents(&self) -> Vec<Vec<u8>> {
        let g = self.inner.lock().unwrap();
        let live = g.entries.values().map(|e| e.bytes.clone());
        let held = g.held.values().map(|(_, b)| b.clone());
        let held_inside = g
            .held_entries
            .values()
            .flatten()
            .filter(|e| e.kind == EntryKind::File)
            .map(|e| e.bytes.clone());
        let staged = g.staged.values().cloned();
        live.chain(held).chain(held_inside).chain(staged).collect()
    }

    /// How many times `purge` removed a held or staged item. Only a `PurgePermit` from the
    /// Safety Gate allows it, so a run that never asks for a purge must see zero.
    pub fn purge_count(&self) -> usize {
        self.inner.lock().unwrap().purge_count
    }

    pub fn held_count(&self) -> usize {
        self.inner.lock().unwrap().held.len()
    }

    pub fn staged_count(&self) -> usize {
        self.inner.lock().unwrap().staged.len()
    }

    /// Exports local entries into [`gdrox_core::db::LocalNodeRow`] format for planner input.
    pub fn snapshot_local_rows(
        &self,
        account_id: &gdrox_core::AccountId,
        scan_gen: i64,
    ) -> Vec<gdrox_core::db::LocalNodeRow> {
        let g = self.inner.lock().unwrap();
        g.entries
            .values()
            .map(|e| {
                let disk_name = e.rel_path.segments().last().cloned().unwrap_or_default();
                let key = name_key(&disk_name, &g.rules);
                let (sha, md5) = if e.kind == EntryKind::File {
                    let (_, s, m) = hash_bytes(&e.bytes);
                    (Some(s), Some(m))
                } else {
                    (None, None)
                };
                gdrox_core::db::LocalNodeRow {
                    account_id: account_id.clone(),
                    local_file_id: e.local_file_id.clone(),
                    volume_id: g.volume_id.clone(),
                    parent_local_id: None,
                    rel_path: e.rel_path.clone(),
                    disk_name,
                    name_key: key,
                    kind: e.kind,
                    size: e.bytes.len() as u64,
                    mtime_nanos: e.mtime_nanos,
                    sha256: sha,
                    md5,
                    item_tag: e
                        .item_tag
                        .as_ref()
                        .map(|t| format!("{}={}", t.key, String::from_utf8_lossy(&t.value))),
                    last_scan_gen: scan_gen,
                    disappeared_at: None,
                }
            })
            .collect()
    }
}

impl Inner {
    fn alloc_inode(&mut self) -> LocalFileId {
        let id = self.next_inode;
        self.next_inode += 1;
        LocalFileId(id.to_le_bytes().to_vec())
    }

    fn alloc_mtime(&mut self) -> i128 {
        self.next_mtime += 1000;
        self.next_mtime
    }

    fn total_bytes(&self) -> u64 {
        let e: u64 = self.entries.values().map(|x| x.bytes.len() as u64).sum();
        let s: u64 = self.staged.values().map(|x| x.len() as u64).sum();
        let h: u64 = self.held.values().map(|(_, x)| x.len() as u64).sum();
        e + s + h
    }

    fn ensure_mounted(&self) -> Result<(), FsError> {
        if !self.mounted {
            return Err(FsError::NotFound);
        }
        Ok(())
    }
}

impl LocalFs for SimFs {
    fn available_bytes(&self) -> Result<u64, FsError> {
        let g = self.inner.lock().unwrap();
        Ok(g.max_disk_bytes
            .map_or(u64::MAX, |limit| limit.saturating_sub(g.total_bytes())))
    }

    fn probe(&self, _root: &Path) -> Result<RootInfo, FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        Ok(RootInfo {
            volume_id: g.volume_id.clone(),
            root_file_id: g.root_file_id.clone(),
            volume_rules: g.rules.clone(),
            supports_atomic_swap: true,
            supports_exclusive_create: true,
            supports_cow_clone: true,
            fs_type: "sim-apfs".into(),
        })
    }

    fn scan(&self, dir: &RelPath, depth: Depth) -> Result<Scan, FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let prefix = norm_key(dir, &g.rules);
        let mut entries = Vec::new();
        for e in g.entries.values() {
            let key = norm_key(&e.rel_path, &g.rules);
            let matches_depth = match depth {
                Depth::One => key.len() == prefix.len() + 1,
                Depth::Infinite => key.len() > prefix.len(),
            };
            if key.starts_with(&prefix) && matches_depth {
                entries.push(Entry {
                    rel_path: e.rel_path.clone(),
                    kind: e.kind,
                    fingerprint: Fingerprint {
                        local_file_id: e.local_file_id.clone(),
                        size: e.bytes.len() as u64,
                        mtime_nanos: e.mtime_nanos,
                    },
                    item_tag: e.item_tag.clone(),
                });
            }
        }
        Ok(Scan {
            entries,
            complete: !g.incomplete_scans,
        })
    }

    fn stat(&self, path: &RelPath) -> Result<Option<Entry>, FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(path, &g.rules);
        if let Some(p) = &g.fail_stat_when_present
            && norm_key(p, &g.rules) == key
            && g.entries.contains_key(&key)
        {
            return Err(FsError::Io("injected stat failure".into()));
        }
        Ok(g.entries.get(&key).map(|e| Entry {
            rel_path: e.rel_path.clone(),
            kind: e.kind,
            fingerprint: Fingerprint {
                local_file_id: e.local_file_id.clone(),
                size: e.bytes.len() as u64,
                mtime_nanos: e.mtime_nanos,
            },
            item_tag: e.item_tag.clone(),
        }))
    }

    fn open_staging(&self, op: OpId) -> Result<Staged, FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let path = PathBuf::from(format!("/sim/staging/op-{}", op.0));
        g.staged.entry(path.clone()).or_default();
        Ok(Staged { op, path })
    }

    fn write_staged(&self, staged: &Staged, offset: u64, data: &[u8]) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let current_total = g.total_bytes();
        if let Some(limit) = g.max_disk_bytes
            && current_total + data.len() as u64 > limit
        {
            return Err(FsError::DiskFull);
        }
        let buf = g.staged.get_mut(&staged.path).ok_or(FsError::NotFound)?;
        let off = offset as usize;
        if off > buf.len() {
            buf.resize(off, 0);
        }
        if off + data.len() > buf.len() {
            buf.resize(off + data.len(), 0);
        }
        buf[off..off + data.len()].copy_from_slice(data);
        g.durable_staged_files.remove(&staged.path);
        Ok(())
    }

    fn staged_len(&self, staged: &Staged) -> Result<u64, FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        // Like the real filesystem, a staging file that doesn't exist is an error, not 0 bytes.
        g.staged
            .get(&staged.path)
            .map(|v| v.len() as u64)
            .ok_or(FsError::NotFound)
    }

    fn hash_staged(&self, staged: &Staged) -> Result<(u64, String, String), FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let buf = g.staged.get(&staged.path).ok_or(FsError::NotFound)?;
        Ok(hash_bytes(buf))
    }

    fn hash_held(&self, held: &Held) -> Result<(u64, String, String), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        if std::mem::take(&mut g.fail_next_hash_held) {
            return Err(FsError::Io("simulated hash_held failure".into()));
        }
        // Like the real filesystem, a held file may still sit at its staged path.
        let buf = match g.held.get(&held.path) {
            Some((_, buf)) => buf,
            None => g.staged.get(&held.path).ok_or(FsError::NotFound)?,
        };
        Ok(hash_bytes(buf))
    }

    fn prepare_staged_metadata(
        &self,
        _staged: &Staged,
        _copy_from: Option<&RelPath>,
        mtime_nanos: Option<i128>,
    ) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        g.last_prepared_mtime = Some(mtime_nanos);
        Ok(())
    }

    fn discard_staged(&self, staged: &Staged) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.staged.remove(&staged.path);
        g.durable_staged_files.remove(&staged.path);
        Ok(())
    }

    fn snapshot(&self, path: &RelPath, op: OpId) -> Result<Snapshot, FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(path, &g.rules);
        let entry = g.entries.get(&key).ok_or(FsError::NotFound)?.clone();
        let snap_path = PathBuf::from(format!("/sim/snap/op-{}", op.0));
        g.staged.insert(snap_path.clone(), entry.bytes.clone());
        Ok(Snapshot {
            op,
            path: snap_path,
            fingerprint: Fingerprint {
                local_file_id: entry.local_file_id,
                size: entry.bytes.len() as u64,
                mtime_nanos: entry.mtime_nanos,
            },
        })
    }

    fn hash_snapshot(&self, snapshot: &Snapshot) -> Result<(u64, String, String), FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let buf = g.staged.get(&snapshot.path).ok_or(FsError::NotFound)?;
        Ok(hash_bytes(buf))
    }

    fn read_head(&self, path: &RelPath, max_len: usize) -> Result<Vec<u8>, FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let e = g
            .entries
            .get(&norm_key(path, &g.rules))
            .ok_or(FsError::NotFound)?;
        Ok(e.bytes[..e.bytes.len().min(max_len)].to_vec())
    }

    fn read_snapshot_range(
        &self,
        snapshot: &Snapshot,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, FsError> {
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let buf = g.staged.get(&snapshot.path).ok_or(FsError::NotFound)?;
        let start = (offset as usize).min(buf.len());
        let end = start.saturating_add(max_len).min(buf.len());
        Ok(buf[start..end].to_vec())
    }

    fn discard_snapshot(&self, snapshot: &Snapshot) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.staged.remove(&snapshot.path);
        Ok(())
    }

    fn create(&self, staged: &Staged, to: &RelPath) -> Result<Installed, FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(to, &g.rules);
        if g.entries.contains_key(&key) {
            return Err(FsError::AlreadyExists);
        }
        let bytes = g.staged.remove(&staged.path).ok_or(FsError::NotFound)?;
        let data_durable = g.durable_staged_files.remove(&staged.path);
        let size = bytes.len() as u64;
        let inode = g.alloc_inode();
        let mtime = g.alloc_mtime();
        g.entries.insert(
            key,
            SimEntry {
                rel_path: to.clone(),
                kind: EntryKind::File,
                local_file_id: inode.clone(),
                bytes,
                mtime_nanos: mtime,
                item_tag: None,
                data_durable,
            },
        );
        Ok(Installed {
            fingerprint: Fingerprint {
                local_file_id: inode,
                size,
                mtime_nanos: mtime,
            },
        })
    }

    fn create_dir(&self, path: &RelPath) -> Result<Installed, FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(path, &g.rules);
        if g.entries.contains_key(&key) {
            return Err(FsError::AlreadyExists);
        }
        let inode = g.alloc_inode();
        let mtime = g.alloc_mtime();
        g.unflushed_created_dirs.insert(key.clone());
        g.entries.insert(
            key,
            SimEntry {
                rel_path: path.clone(),
                kind: EntryKind::Directory,
                local_file_id: inode.clone(),
                bytes: Vec::new(),
                mtime_nanos: mtime,
                item_tag: None,
                data_durable: true,
            },
        );
        Ok(Installed {
            fingerprint: Fingerprint {
                local_file_id: inode,
                size: 0,
                mtime_nanos: mtime,
            },
        })
    }

    fn remove_empty_dir(&self, path: &RelPath) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(path, &g.rules);
        g.entries.remove(&key).ok_or(FsError::NotFound)?;
        Ok(())
    }

    fn replace(
        &self,
        staged: &Staged,
        to: &RelPath,
        expected: &Fingerprint,
    ) -> Result<Replaced, FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;

        if std::mem::take(&mut g.partial_next_replace) {
            return Ok(Replaced::Partial {
                leftovers: vec![to.clone()],
            });
        }
        let key = norm_key(to, &g.rules);
        let Some(existing) = g.entries.get(&key).cloned() else {
            return Ok(Replaced::Stale);
        };
        if existing.local_file_id != expected.local_file_id
            || existing.mtime_nanos != expected.mtime_nanos
        {
            return Ok(Replaced::Stale);
        }

        // Simulate an app writing to the open file right during the swap!
        let displaced_bytes = if let Some((race_path, race_bytes)) =
            g.race_overwrite_on_replace.take()
            && norm_key(&race_path, &g.rules) == key
        {
            race_bytes
        } else {
            existing.bytes
        };

        let new_bytes = g.staged.remove(&staged.path).ok_or(FsError::NotFound)?;
        let data_durable = g.durable_staged_files.remove(&staged.path);
        let new_size = new_bytes.len() as u64;
        let new_inode = g.alloc_inode();
        let new_mtime = g.alloc_mtime();

        if let Some(crash_path) = g.crash_after_swap_on_replace.take()
            && norm_key(&crash_path, &g.rules) == key
        {
            g.staged.insert(staged.path.clone(), displaced_bytes);
            g.entries.insert(
                key,
                SimEntry {
                    rel_path: to.clone(),
                    kind: EntryKind::File,
                    local_file_id: new_inode,
                    bytes: new_bytes,
                    mtime_nanos: new_mtime,
                    item_tag: existing.item_tag,
                    data_durable,
                },
            );
            return Err(FsError::Io("simulated crash between swap and hold".into()));
        }

        // Like `MacOsLocalFs::replace`: once swapped, a failed move into Holding leaves the old
        // version at the staged path and still reports `Done` (#311).
        let held_path = if let Some(fail_path) = g.fail_hold_after_swap_on_replace.take()
            && norm_key(&fail_path, &g.rules) == key
        {
            g.staged.insert(staged.path.clone(), displaced_bytes);
            staged.path.clone()
        } else {
            let held_path = PathBuf::from(format!("/sim/holding/displaced-op-{}", staged.op.0));
            g.held
                .insert(held_path.clone(), (to.clone(), displaced_bytes));
            held_path
        };

        g.entries.insert(
            key,
            SimEntry {
                rel_path: to.clone(),
                kind: EntryKind::File,
                local_file_id: new_inode.clone(),
                bytes: new_bytes,
                mtime_nanos: new_mtime,
                item_tag: existing.item_tag,
                data_durable,
            },
        );

        Ok(Replaced::Done {
            new: Fingerprint {
                local_file_id: new_inode,
                size: new_size,
                mtime_nanos: new_mtime,
            },
            displaced: Held {
                op: staged.op,
                path: held_path,
                original_path: to.clone(),
            },
        })
    }

    fn rename(&self, from: &RelPath, to: &RelPath, expected: &Fingerprint) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let from_key = norm_key(from, &g.rules);
        let to_key = norm_key(to, &g.rules);
        let Some(existing) = g.entries.get(&from_key) else {
            return Err(FsError::NotFound);
        };
        if existing.local_file_id != expected.local_file_id {
            return Err(FsError::Io("fingerprint mismatch".into()));
        }
        // Allow case-only rename when `from_key == to_key` (same inode!); refuse clobbering distinct file.
        if from_key != to_key && g.entries.contains_key(&to_key) {
            return Err(FsError::AlreadyExists);
        }
        let mut entry = g.entries.remove(&from_key).unwrap();
        let is_dir = matches!(entry.kind, EntryKind::Directory | EntryKind::Package);
        entry.rel_path = to.clone();
        g.entries.insert(to_key, entry);

        if is_dir {
            let desc_keys: Vec<Vec<String>> = g
                .entries
                .keys()
                .filter(|k| k.len() > from_key.len() && k.starts_with(&from_key))
                .cloned()
                .collect();
            let from_len = from.segments().len();
            let rules = g.rules.clone();
            for dk in desc_keys {
                if let Some(mut child) = g.entries.remove(&dk) {
                    let mut new_segs = to.segments().to_vec();
                    new_segs.extend_from_slice(&child.rel_path.segments()[from_len..]);
                    let new_rel = RelPath::new(new_segs);
                    let new_key = norm_key(&new_rel, &rules);
                    child.rel_path = new_rel;
                    g.entries.insert(new_key, child);
                }
            }
        }
        Ok(())
    }

    fn hold(&self, path: &RelPath, op: OpId) -> Result<Held, FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        if let Some((edit_path, bytes)) = g.edit_before_hold.take() {
            let mtime = g.alloc_mtime();
            let edit_key = norm_key(&edit_path, &g.rules);
            let e = g
                .entries
                .get_mut(&edit_key)
                .expect("file to edit before hold");
            e.bytes = bytes;
            e.mtime_nanos = mtime;
        }
        let key = norm_key(path, &g.rules);
        let entry = g.entries.remove(&key).ok_or(FsError::NotFound)?;
        let mut moved = Vec::new();
        if matches!(entry.kind, EntryKind::Directory | EntryKind::Package) {
            let desc_keys: Vec<Vec<String>> = g
                .entries
                .keys()
                .filter(|k| k.len() > key.len() && k.starts_with(&key))
                .cloned()
                .collect();
            for dk in desc_keys {
                moved.extend(g.entries.remove(&dk));
            }
        }
        let held_path = PathBuf::from(format!("/sim/holding/hold-op-{}", op.0));
        moved.insert(0, entry.clone());
        g.held_entries.insert(held_path.clone(), moved);
        g.held
            .insert(held_path.clone(), (path.clone(), entry.bytes));
        Ok(Held {
            op,
            path: held_path,
            original_path: path.clone(),
        })
    }

    fn held_at(&self, op: OpId) -> Option<PathBuf> {
        let path = PathBuf::from(format!("/sim/holding/hold-op-{}", op.0));
        self.inner
            .lock()
            .unwrap()
            .held
            .contains_key(&path)
            .then_some(path)
    }

    fn restore(&self, held: &Held, to: &RelPath) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(to, &g.rules);
        if g.entries.contains_key(&key) {
            return Err(FsError::AlreadyExists);
        }
        g.held_entries.remove(&held.path);
        let bytes = match g.held.remove(&held.path) {
            Some((_, bytes)) => bytes,
            None => g.staged.remove(&held.path).ok_or(FsError::NotFound)?,
        };
        let inode = g.alloc_inode();
        let mtime = g.alloc_mtime();
        g.entries.insert(
            key,
            SimEntry {
                rel_path: to.clone(),
                kind: EntryKind::File,
                local_file_id: inode,
                bytes,
                mtime_nanos: mtime,
                item_tag: None,
                data_durable: true,
            },
        );
        Ok(())
    }

    fn scan_held(&self, held: &Held) -> Result<Scan, FsError> {
        let g = self.inner.lock().unwrap();
        let moved = g.held_entries.get(&held.path).ok_or(FsError::NotFound)?;
        let is_dir = matches!(moved[0].kind, EntryKind::Directory | EntryKind::Package);
        let entries = moved
            .iter()
            .skip(usize::from(is_dir))
            .map(|e| Entry {
                rel_path: e.rel_path.clone(),
                kind: e.kind,
                fingerprint: Fingerprint {
                    local_file_id: e.local_file_id.clone(),
                    size: e.bytes.len() as u64,
                    mtime_nanos: e.mtime_nanos,
                },
                item_tag: e.item_tag.clone(),
            })
            .collect();
        Ok(Scan {
            entries,
            complete: true,
        })
    }

    fn purge(&self, held: &Held, _permit: PurgePermit) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        if g.fail_purge.as_ref() == Some(&held.path) {
            return Err(FsError::PermissionDenied);
        }
        g.purge_count += 1;
        g.held.remove(&held.path);
        g.held_entries.remove(&held.path);
        g.staged.remove(&held.path);
        Ok(())
    }

    fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(path, &g.rules);
        let live_id = if let Some(e) = g.entries.get_mut(&key) {
            e.item_tag = Some(tag.clone());
            Some(e.local_file_id.clone())
        } else {
            None
        };
        if let Some(id) = live_id
            && let Some(de) = g.durable_entries.get_mut(&key)
            && de.local_file_id == id
        {
            de.item_tag = Some(tag.clone());
        }
        Ok(())
    }

    fn remove_tag(&self, path: &RelPath, key: &str) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let norm = norm_key(path, &g.rules);
        let Some(e) = g.entries.get_mut(&norm) else {
            return Err(FsError::NotFound);
        };
        let live_id = e.local_file_id.clone();
        if e.item_tag.as_ref().is_some_and(|t| t.key == key) {
            e.item_tag = None;
        }
        if let Some(de) = g.durable_entries.get_mut(&norm)
            && de.local_file_id == live_id
            && de.item_tag.as_ref().is_some_and(|t| t.key == key)
        {
            de.item_tag = None;
        }
        Ok(())
    }

    fn make_durable(&self, items: &[DurableItem]) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let mut seen = HashSet::with_capacity(items.len());
        for item in items {
            if !seen.insert(item.clone()) {
                continue;
            }
            match item {
                DurableItem::Staged(path) => {
                    if g.staged.contains_key(path) {
                        g.durable_staged_files.insert(path.clone());
                    }
                }
                DurableItem::StagingDir => {
                    g.staging_sync_count += 1;
                    g.durable_staged = g.staged.clone();
                }
                DurableItem::HoldingDir => {
                    g.holding_sync_count += 1;
                    g.durable_held = g.held.clone();
                    g.durable_held_entries = g.held_entries.clone();
                }
                DurableItem::Dir(rel) => {
                    let dir_key = norm_key(rel, &g.rules);
                    *g.dir_sync_counts.entry(dir_key.clone()).or_insert(0) += 1;
                    let rules = g.rules.clone();

                    // 1. Remove durable direct children of `dir_key` that were deleted, moved out,
                    //    or replaced by a different inode. If a durable directory moved away, stash
                    //    its already-durable descendants by inode so syncing its new parent keeps them.
                    let old_direct: Vec<(Vec<String>, LocalFileId, EntryKind)> = g
                        .durable_entries
                        .iter()
                        .filter(|(k, _)| k.len() == dir_key.len() + 1 && k.starts_with(&dir_key))
                        .map(|(k, e)| (k.clone(), e.local_file_id.clone(), e.kind))
                        .collect();
                    for (old_key, old_id, old_kind) in old_direct {
                        let same_inode_present = g
                            .entries
                            .get(&old_key)
                            .is_some_and(|e| e.local_file_id == old_id);
                        if same_inode_present {
                            continue;
                        }
                        let is_dir = matches!(old_kind, EntryKind::Directory | EntryKind::Package);
                        let desc_keys: Vec<Vec<String>> = if is_dir {
                            g.durable_entries
                                .keys()
                                .filter(|k| k.len() > old_key.len() && k.starts_with(&old_key))
                                .cloned()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        if is_dir && !desc_keys.is_empty() {
                            let mut subtree = Vec::with_capacity(desc_keys.len());
                            for dk in &desc_keys {
                                if let Some(de) = g.durable_entries.remove(dk) {
                                    let suffix = de.rel_path.segments()[old_key.len()..].to_vec();
                                    subtree.push((suffix, de));
                                }
                            }
                            g.durable_moved_subtrees.insert(old_id, subtree);
                        }
                        g.durable_entries.remove(&old_key);
                    }

                    // 2. Persist live direct children of `dir_key`.
                    let live_direct: Vec<(Vec<String>, SimEntry)> = g
                        .entries
                        .iter()
                        .filter(|(k, _)| k.len() == dir_key.len() + 1 && k.starts_with(&dir_key))
                        .map(|(k, e)| (k.clone(), e.clone()))
                        .collect();
                    for (child_key, mut live_entry) in live_direct {
                        g.unflushed_created_dirs.remove(&child_key);
                        if !live_entry.data_durable && live_entry.kind == EntryKind::File {
                            // Un-flushed file content does not survive a power cut even when its
                            // parent directory entry is synced.
                            live_entry.bytes.clear();
                        }
                        let is_dir =
                            matches!(live_entry.kind, EntryKind::Directory | EntryKind::Package);
                        let already_here = g
                            .durable_entries
                            .get(&child_key)
                            .is_some_and(|e| e.local_file_id == live_entry.local_file_id);
                        g.durable_entries
                            .insert(child_key.clone(), live_entry.clone());
                        if is_dir && !already_here {
                            // Restore any previously-durable subtree belonging to this moved dir
                            // inode (either stashed when its old parent synced first, or still
                            // present at its old path in `durable_entries`).
                            let moved_subtree = g
                                .durable_moved_subtrees
                                .remove(&live_entry.local_file_id)
                                .or_else(|| {
                                    let other_key = g
                                        .durable_entries
                                        .iter()
                                        .find(|(k, e)| {
                                            *k != &child_key
                                                && e.local_file_id == live_entry.local_file_id
                                        })
                                        .map(|(k, _)| k.clone())?;
                                    let subtree: Vec<(Vec<String>, SimEntry)> = g
                                        .durable_entries
                                        .iter()
                                        .filter(|(k, _)| {
                                            k.len() > other_key.len() && k.starts_with(&other_key)
                                        })
                                        .map(|(_, e)| {
                                            let suffix =
                                                e.rel_path.segments()[other_key.len()..].to_vec();
                                            (suffix, e.clone())
                                        })
                                        .collect();
                                    Some(subtree)
                                });
                            if let Some(subtree) = moved_subtree {
                                for (suffix, mut desc) in subtree {
                                    let mut new_segs = live_entry.rel_path.segments().to_vec();
                                    new_segs.extend(suffix);
                                    let new_rel = RelPath::new(new_segs);
                                    let new_key = norm_key(&new_rel, &rules);
                                    desc.rel_path = new_rel;
                                    g.durable_entries.insert(new_key, desc);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn norm_key(path: &RelPath, rules: &VolumeRules) -> Vec<String> {
    path.segments().iter().map(|s| name_key(s, rules)).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hash_bytes(bytes).1
}
