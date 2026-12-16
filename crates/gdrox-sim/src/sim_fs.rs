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

use std::collections::HashMap;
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
    /// Optional fault: `purge` of this held path fails with `PermissionDenied`.
    fail_purge: Option<PathBuf>,
    /// Optional fault: `scan` returns `complete: false` (e.g. an unreadable directory).
    incomplete_scans: bool,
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
                edit_before_hold: None,
                race_overwrite_on_replace: None,
                partial_next_replace: false,
                last_prepared_mtime: None,
                crash_after_swap_on_replace: None,
                fail_hold_after_swap_on_replace: None,
                fail_purge: None,
                incomplete_scans: false,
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

    /// An app that followed a held file into Holding saves new bytes there (#276).
    pub fn edit_held_file(&self, held_path: &std::path::Path, bytes: Vec<u8>) {
        let mut g = self.inner.lock().unwrap();
        let mtime = g.alloc_mtime();
        let entry = &mut g.held_entries.get_mut(held_path).expect("held item")[0];
        entry.bytes = bytes.clone();
        entry.mtime_nanos = mtime;
        g.held.get_mut(held_path).expect("held item").1 = bytes;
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

    /// Pre-populates an existing file on disk (e.g., testing non-empty local directory).
    pub fn seed_file(&self, rel_path: RelPath, bytes: Vec<u8>) -> Fingerprint {
        let mut g = self.inner.lock().unwrap();
        let inode = g.alloc_inode();
        let mtime = g.alloc_mtime();
        let key = norm_key(&rel_path, &g.rules);
        let size = bytes.len() as u64;
        g.entries.insert(
            key,
            SimEntry {
                rel_path,
                kind: EntryKind::File,
                local_file_id: inode.clone(),
                bytes,
                mtime_nanos: mtime,
                item_tag: None,
            },
        );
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
        g.entries.insert(
            key,
            SimEntry {
                rel_path,
                kind,
                local_file_id: inode.clone(),
                bytes: Vec::new(),
                mtime_nanos: mtime,
                item_tag: None,
            },
        );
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
        Fingerprint {
            local_file_id: entry.local_file_id.clone(),
            size: entry.bytes.len() as u64,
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
        g.entries.insert(new_key, entry);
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
            g.entries.insert(new_key, entry);
        }
    }

    pub fn user_delete(&self, path: &RelPath) {
        let mut g = self.inner.lock().unwrap();
        let key = norm_key(path, &g.rules);
        g.entries.remove(&key);
    }

    pub fn all_paths(&self) -> Vec<RelPath> {
        let g = self.inner.lock().unwrap();
        let mut out: Vec<RelPath> = g.entries.values().map(|e| e.rel_path.clone()).collect();
        out.sort();
        out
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
        let g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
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
        g.entries.insert(
            key,
            SimEntry {
                rel_path: path.clone(),
                kind: EntryKind::Directory,
                local_file_id: inode.clone(),
                bytes: Vec::new(),
                mtime_nanos: mtime,
                item_tag: None,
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
        g.held.remove(&held.path);
        g.held_entries.remove(&held.path);
        g.staged.remove(&held.path);
        Ok(())
    }

    fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError> {
        let mut g = self.inner.lock().unwrap();
        g.ensure_mounted()?;
        let key = norm_key(path, &g.rules);
        if let Some(e) = g.entries.get_mut(&key) {
            e.item_tag = Some(tag.clone());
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
        if e.item_tag.as_ref().is_some_and(|t| t.key == key) {
            e.item_tag = None;
        }
        Ok(())
    }

    fn make_durable(&self, _items: &[DurableItem]) -> Result<(), FsError> {
        self.inner.lock().unwrap().ensure_mounted()
    }
}

fn norm_key(path: &RelPath, rules: &VolumeRules) -> Vec<String> {
    path.segments().iter().map(|s| name_key(s, rules)).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hash_bytes(bytes).1
}
