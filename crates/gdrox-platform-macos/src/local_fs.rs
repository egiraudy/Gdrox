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

//! Real macOS APFS implementation of [`gdrox_core::LocalFs`].
//!
//! Enforces same-volume staging and holding, `renameatx_np` (`RENAME_EXCL` & `RENAME_SWAP`),
//! APFS `clonefile` snapshots, `F_FULLFSYNC` durability, `lstat`-only symlink safety,
//! xattr/Finder-tag preservation, and inode-preserving case-only renames.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gdrox_core::{
    Depth, DualHasher, DurableItem, Entry, EntryKind, Fingerprint, FsError, Held, Installed,
    ItemTag, LocalFileId, LocalFs, OpId, PurgePermit, RelPath, Replaced, RootInfo, Scan, Snapshot,
    Staged, VolumeId, VolumeRules,
};

#[cfg(target_os = "macos")]
const RENAME_SWAP: libc::c_uint = 0x0000_0002;
#[cfg(target_os = "macos")]
const RENAME_EXCL: libc::c_uint = 0x0000_0004;
#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW: u32 = 0x0001;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn renameatx_np(
        fromfd: libc::c_int,
        from: *const libc::c_char,
        tofd: libc::c_int,
        to: *const libc::c_char,
        flags: libc::c_uint,
    ) -> libc::c_int;

    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
}

#[derive(Debug, Clone)]
pub struct CachedFileHash {
    pub size: u64,
    pub mtime_nanos: i128,
    pub sha256: Option<String>,
    pub md5: Option<String>,
}

/// How much of the sync root [`scan_local_cached_into_db`] walks.
#[derive(Debug, Clone, Copy)]
pub enum ScanMode<'a> {
    /// Walk the whole tree.
    Full,
    /// Reuse `baseline` (the previous scan's rows) and rescan only `paths` and everything under
    /// them. Callers must fall back to `Full` whenever watcher events may have been lost.
    Dirty {
        baseline: &'a [gdrox_core::db::LocalNodeRow],
        paths: &'a [RelPath],
    },
}

/// Output of [`scan_local_cached_into_db`]: scanned rows (including any disappeared synced rows
/// tracked with `disappeared_at`), plus hash-cache stats for logging.
#[derive(Debug, Clone)]
pub struct LocalScanOutput {
    pub rows: Vec<gdrox_core::db::LocalNodeRow>,
    pub hashed: usize,
    pub cached: usize,
}

/// Scans the local sync root reusing cached hashes from `synced_node` and `local_node`, persists
/// only new/changed rows in a single batched SQLite transaction, and stamps `disappeared_at` on
/// any synced node missing from disk so the planner's 30 s deletion hold window is enforced
/// consistently by both `gdrox-agent` and `gdrox` CLI.
pub fn scan_local_cached_into_db(
    acct: &gdrox_core::AccountId,
    db: &gdrox_core::StateDb,
    fs: &MacOsLocalFs,
    info: &RootInfo,
    now: jiff::Timestamp,
    mode: ScanMode<'_>,
) -> Result<LocalScanOutput, gdrox_core::ExecError> {
    let synced_nodes = db.list_synced_nodes(acct)?;
    let prev_local_rows = db.list_local_nodes(acct)?;

    let mut cache: HashMap<LocalFileId, CachedFileHash> = HashMap::new();
    for s in &synced_nodes {
        cache.insert(
            s.local_file_id.clone(),
            CachedFileHash {
                size: s.size,
                mtime_nanos: s.mtime_nanos,
                sha256: s.content_sha256.clone(),
                md5: s.content_md5.clone(),
            },
        );
    }
    let mut prev_local_by_id: HashMap<LocalFileId, gdrox_core::db::LocalNodeRow> = HashMap::new();
    for l in prev_local_rows {
        if l.sha256.is_some() || l.md5.is_some() {
            cache.insert(
                l.local_file_id.clone(),
                CachedFileHash {
                    size: l.size,
                    mtime_nanos: l.mtime_nanos,
                    sha256: l.sha256.clone(),
                    md5: l.md5.clone(),
                },
            );
        }
        prev_local_by_id.insert(l.local_file_id.clone(), l);
    }

    let remote_sizes = db.remote_file_sizes(acct)?;
    let (rows, complete, hashed, cached) = match mode {
        ScanMode::Full => fs.scan_local_rows_cached(
            acct,
            &info.volume_id,
            &info.volume_rules,
            now.as_second(),
            &cache,
            Some(&remote_sizes),
        )?,
        ScanMode::Dirty { baseline, paths } => fs.rescan_dirty_rows(
            acct,
            &info.volume_id,
            &info.volume_rules,
            now.as_second(),
            &cache,
            Some(&remote_sizes),
            baseline,
            paths,
        )?,
    };
    // A synced item missing from a dirty-path scan is only trusted as gone if its last known
    // path was actually re-checked; otherwise (e.g. a fresh download whose FSEvents hasn't
    // arrived) fall back to a full walk rather than risk starting a deletion countdown.
    let (mut rows, complete, hashed, cached) = match mode {
        ScanMode::Dirty { baseline, paths } if complete => {
            let present: std::collections::HashSet<&LocalFileId> =
                rows.iter().map(|r| &r.local_file_id).collect();
            let roots: std::collections::HashSet<&[String]> =
                paths.iter().map(|p| p.segments()).collect();
            let last_path: HashMap<&LocalFileId, &RelPath> = baseline
                .iter()
                .map(|b| (&b.local_file_id, &b.rel_path))
                .collect();
            let rechecked = |id: &LocalFileId| {
                last_path.get(id).is_some_and(|p| {
                    let segs = p.segments();
                    (1..=segs.len()).any(|n| roots.contains(&segs[..n]))
                })
            };
            let unexplained = synced_nodes
                .iter()
                .any(|s| !present.contains(&s.local_file_id) && !rechecked(&s.local_file_id));
            if unexplained {
                fs.scan_local_rows_cached(
                    acct,
                    &info.volume_id,
                    &info.volume_rules,
                    now.as_second(),
                    &cache,
                    Some(&remote_sizes),
                )?
            } else {
                (rows, complete, hashed, cached)
            }
        }
        _ => (rows, complete, hashed, cached),
    };
    if !complete {
        return Err(FsError::Io(
            "local directory scan was incomplete due to permission/I/O errors; pausing safely"
                .into(),
        )
        .into());
    }

    let present_ids: std::collections::HashSet<LocalFileId> =
        rows.iter().map(|r| r.local_file_id.clone()).collect();

    let mut to_upsert: Vec<gdrox_core::db::LocalNodeRow> = Vec::new();
    for r in &rows {
        if gdrox_core::db::local_node_needs_upsert(prev_local_by_id.get(&r.local_file_id), r) {
            to_upsert.push(r.clone());
        }
    }

    // Track local disappearances with a persisted `disappeared_at` timestamp so the planner
    // enforces the 30s hold window before propagating a local deletion to Drive Trash.
    let mut seen_missing: std::collections::HashSet<LocalFileId> = std::collections::HashSet::new();
    for s in &synced_nodes {
        if present_ids.contains(&s.local_file_id) || !seen_missing.insert(s.local_file_id.clone()) {
            continue;
        }
        let missing_row = if let Some(mut prev) = prev_local_by_id.remove(&s.local_file_id) {
            if prev.disappeared_at.is_none() {
                prev.disappeared_at = Some(now);
                to_upsert.push(prev.clone());
            }
            prev
        } else {
            let synthetic = gdrox_core::db::LocalNodeRow {
                account_id: acct.clone(),
                local_file_id: s.local_file_id.clone(),
                volume_id: info.volume_id.clone(),
                parent_local_id: None,
                rel_path: RelPath::new(vec![s.agreed_local_name.clone()]),
                disk_name: s.agreed_local_name.clone(),
                name_key: s.name_key.clone(),
                kind: EntryKind::File,
                size: s.size,
                mtime_nanos: s.mtime_nanos,
                sha256: s.content_sha256.clone(),
                md5: s.content_md5.clone(),
                item_tag: None,
                last_scan_gen: now.as_second(),
                disappeared_at: Some(now),
            };
            to_upsert.push(synthetic.clone());
            synthetic
        };
        rows.push(missing_row);
    }

    if !to_upsert.is_empty() {
        db.upsert_local_nodes_batch(&to_upsert)?;
    }

    Ok(LocalScanOutput {
        rows,
        hashed,
        cached,
    })
}

pub struct MacOsLocalFs {
    root: PathBuf,
    staging_dir: PathBuf,
    holding_dir: PathBuf,
    /// Open staged file handles keyed by `OpId` so chunked `write_staged` uses positional
    /// `pwrite` (`FileExt::write_all_at`) without reopening/closing on every HTTP chunk.
    staged_files: Mutex<HashMap<OpId, Arc<File>>>,
}

impl MacOsLocalFs {
    /// Moves the old version a `replace` swap left at `staged.path` into the holding area, under a
    /// name no other held item uses, and returns where it went.
    fn move_displaced_to_holding(&self, staged: &Staged) -> Result<PathBuf, FsError> {
        fs::create_dir_all(&self.holding_dir).map_err(map_io_err)?;
        let mut held_path = self
            .holding_dir
            .join(format!("displaced-op-{}", staged.op.0));
        let mut suffix = 1u32;
        while held_path.exists() {
            held_path = self
                .holding_dir
                .join(format!("displaced-op-{}-{suffix}", staged.op.0));
            suffix += 1;
        }
        rename_excl(&staged.path, &held_path)?;
        Ok(held_path)
    }

    /// Creates a `MacOsLocalFs` rooted at `root`, verifying that `staging_dir` and `holding_dir`
    /// reside on the exact same volume (`st_dev`) so swaps and holds are always atomic.
    pub fn new(root: PathBuf, staging_dir: PathBuf, holding_dir: PathBuf) -> Result<Self, FsError> {
        fs::create_dir_all(&root).map_err(map_io_err)?;
        fs::create_dir_all(&staging_dir).map_err(map_io_err)?;
        fs::create_dir_all(&holding_dir).map_err(map_io_err)?;

        let root_dev = fs::symlink_metadata(&root).map_err(map_io_err)?.dev();
        let staging_dev = fs::symlink_metadata(&staging_dir)
            .map_err(map_io_err)?
            .dev();
        let holding_dev = fs::symlink_metadata(&holding_dir)
            .map_err(map_io_err)?
            .dev();

        if root_dev != staging_dev || root_dev != holding_dev {
            return Err(FsError::Unsupported(
                "staging and holding directories must live on the same volume as the sync root"
                    .into(),
            ));
        }

        Ok(Self {
            root,
            staging_dir,
            holding_dir,
            staged_files: Mutex::new(HashMap::new()),
        })
    }

    /// Moves a finished export to `<root>/<file_name>`, never replacing a file already there
    /// (`AlreadyExists`); the staged file is discarded on failure (#197).
    pub fn install_export(&self, staged: &Staged, file_name: &str) -> Result<(), FsError> {
        let res = self.create(staged, &RelPath::new(vec![file_name.to_string()]));
        if res.is_err() {
            let _ = self.discard_staged(staged);
        }
        res.map(|_| ())
    }

    /// Convenience constructor placing staging & holding inside `<root>/.gdrox-internal/`.
    pub fn with_internal_dirs(root: PathBuf) -> Result<Self, FsError> {
        let internal = root.join(".gdrox-internal");
        Self::new(root, internal.join("staging"), internal.join("holding"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Writes or validates `.gdrox-marker` inside the sync root and checks ancestor directories
    /// so two profiles can never share or nest sync roots.
    pub fn claim_or_verify_marker(
        &self,
        profile_id: &gdrox_core::ProfileId,
        account_id: &gdrox_core::AccountId,
    ) -> Result<(), FsError> {
        let expected = format!(
            "profile={}\naccount={}\n",
            profile_id.as_str(),
            account_id.0
        );

        // Refuse if any ancestor directory already contains a Gdrox marker (nested roots). A root
        // that can't be resolved can't be checked, so it is refused (#145).
        let canon = fs::canonicalize(&self.root).map_err(map_io_err)?;
        let mut cur = canon.parent();
        while let Some(dir) = cur {
            if dir.join(".gdrox-marker").exists() {
                return Err(FsError::Unsupported(format!(
                    "sync root cannot be nested inside another Gdrox root ({})",
                    dir.display()
                )));
            }
            cur = dir.parent();
        }

        let marker = self.root.join(".gdrox-marker");
        if marker.exists() {
            let existing = fs::read_to_string(&marker).map_err(map_io_err)?;
            if existing != expected {
                return Err(FsError::Unsupported(
                    "sync root already belongs to a different Gdrox profile or account".into(),
                ));
            }
        } else {
            fs::write(&marker, &expected).map_err(map_io_err)?;
        }
        Ok(())
    }

    /// Scans the sync root and produces [`gdrox_core::db::LocalNodeRow`] entries, reusing cached
    /// hashes whenever `(local_file_id, size, mtime_nanos)` matches (hashing ONLY new or changed
    /// files, per the architecture spec). Returns `(rows, complete, hashed_count, cached_count)`.
    pub fn scan_local_rows_cached(
        &self,
        account_id: &gdrox_core::AccountId,
        volume_id: &VolumeId,
        rules: &VolumeRules,
        scan_gen: i64,
        cached_hashes: &std::collections::HashMap<LocalFileId, CachedFileHash>,
        remote_sizes: Option<&std::collections::HashSet<u64>>,
    ) -> Result<(Vec<gdrox_core::db::LocalNodeRow>, bool, usize, usize), FsError> {
        let scan = self.scan(&RelPath::root(), Depth::Infinite)?;
        let (rows, hashed, cached) = self.entries_to_rows(
            &scan.entries,
            account_id,
            volume_id,
            rules,
            scan_gen,
            cached_hashes,
            remote_sizes,
        )?;
        Ok((rows, scan.complete, hashed, cached))
    }

    /// Like [`Self::scan_local_rows_cached`], but starts from `baseline` and rescans only the
    /// `dirty` paths (and everything under them); paths that no longer exist drop out.
    #[allow(clippy::too_many_arguments)]
    pub fn rescan_dirty_rows(
        &self,
        account_id: &gdrox_core::AccountId,
        volume_id: &VolumeId,
        rules: &VolumeRules,
        scan_gen: i64,
        cached_hashes: &std::collections::HashMap<LocalFileId, CachedFileHash>,
        remote_sizes: Option<&std::collections::HashSet<u64>>,
        baseline: &[gdrox_core::db::LocalNodeRow],
        dirty: &[RelPath],
    ) -> Result<(Vec<gdrox_core::db::LocalNodeRow>, bool, usize, usize), FsError> {
        // Same exclusions as the full scan, which skips these names at any depth.
        let dirty: Vec<&RelPath> = dirty
            .iter()
            .filter(|p| {
                !p.segments()
                    .iter()
                    .any(|s| s == ".gdrox-internal" || s == ".gdrox-marker")
            })
            .collect();
        let roots: std::collections::HashSet<Vec<String>> =
            dirty.iter().map(|p| p.segments().to_vec()).collect();
        let under_root = |segs: &[String]| (1..=segs.len()).any(|n| roots.contains(&segs[..n]));

        let mut entries = Vec::new();
        let mut complete = true;
        for path in dirty {
            // A dirty path under another dirty folder is covered by that folder's rescan.
            let segs = path.segments();
            if (1..segs.len()).any(|n| roots.contains(&segs[..n])) {
                continue;
            }
            let Some(entry) = self.stat(path)? else {
                continue;
            };
            let is_dir = matches!(entry.kind, EntryKind::Directory | EntryKind::Package);
            entries.push(entry);
            if is_dir {
                let sub = self.scan(path, Depth::Infinite)?;
                complete &= sub.complete;
                entries.extend(sub.entries);
            }
        }
        let (fresh, hashed, cached) = self.entries_to_rows(
            &entries,
            account_id,
            volume_id,
            rules,
            scan_gen,
            cached_hashes,
            remote_sizes,
        )?;

        // Fresh rows win over baseline rows for the same item (e.g. a path reported with a
        // different case than the baseline holds).
        let fresh_ids: std::collections::HashSet<&LocalFileId> =
            fresh.iter().map(|r| &r.local_file_id).collect();
        let mut rows: Vec<_> = baseline
            .iter()
            .filter(|r| {
                r.disappeared_at.is_none()
                    && !under_root(r.rel_path.segments())
                    && !fresh_ids.contains(&r.local_file_id)
            })
            .cloned()
            .collect();
        rows.extend(fresh);
        Ok((rows, complete, hashed, cached))
    }

    /// Converts scanned entries to rows, hashing new or changed files on several threads: a
    /// large new folder is otherwise read and hashed one file at a time before anything syncs.
    /// Returns `(rows in entry order, hashed_count, cached_count)`.
    #[allow(clippy::too_many_arguments)]
    fn entries_to_rows(
        &self,
        entries: &[Entry],
        account_id: &gdrox_core::AccountId,
        volume_id: &VolumeId,
        rules: &VolumeRules,
        scan_gen: i64,
        cached_hashes: &std::collections::HashMap<LocalFileId, CachedFileHash>,
        remote_sizes: Option<&std::collections::HashSet<u64>>,
    ) -> Result<(Vec<gdrox_core::db::LocalNodeRow>, usize, usize), FsError> {
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8);
        let next = AtomicUsize::new(0);
        let results: Vec<OnceLock<Result<(gdrox_core::db::LocalNodeRow, bool), FsError>>> =
            entries.iter().map(|_| OnceLock::new()).collect();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(entry) = entries.get(i) else { break };
                        let _ = results[i].set(self.entry_to_row(
                            entry,
                            account_id,
                            volume_id,
                            rules,
                            scan_gen,
                            cached_hashes,
                            remote_sizes,
                        ));
                    }
                });
            }
        });

        let (mut hashed, mut cached) = (0usize, 0usize);
        let mut rows = Vec::with_capacity(entries.len());
        for (slot, entry) in results.into_iter().zip(entries) {
            let (row, was_hashed) = slot
                .into_inner()
                .ok_or_else(|| FsError::Io("scan worker stopped early".into()))??;
            if was_hashed {
                hashed += 1;
            } else if entry.kind == EntryKind::File {
                cached += 1;
            }
            rows.push(row);
        }
        Ok((rows, hashed, cached))
    }

    /// Builds one row; the `bool` says whether the file had to be hashed (no cached hash).
    #[allow(clippy::too_many_arguments)]
    fn entry_to_row(
        &self,
        entry: &Entry,
        account_id: &gdrox_core::AccountId,
        volume_id: &VolumeId,
        rules: &VolumeRules,
        scan_gen: i64,
        cached_hashes: &std::collections::HashMap<LocalFileId, CachedFileHash>,
        remote_sizes: Option<&std::collections::HashSet<u64>>,
    ) -> Result<(gdrox_core::db::LocalNodeRow, bool), FsError> {
        let disk_name = entry
            .rel_path
            .segments()
            .last()
            .cloned()
            .unwrap_or_default();
        let key = gdrox_core::name_key(&disk_name, rules);
        let mut was_hashed = false;
        let (sha256, md5) = if entry.kind == EntryKind::File {
            if let Some(c) = cached_hashes.get(&entry.fingerprint.local_file_id)
                && c.size == entry.fingerprint.size
                && c.mtime_nanos == entry.fingerprint.mtime_nanos
                && (c.sha256.is_some() || c.md5.is_some())
            {
                (c.sha256.clone(), c.md5.clone())
            } else if !cached_hashes.contains_key(&entry.fingerprint.local_file_id)
                && remote_sizes.is_some_and(|s| !s.contains(&entry.fingerprint.size))
            {
                // A new file no Drive file could equal (no Drive file has its size): the planner
                // only compares a new file's hash against Drive, and the upload hashes it anyway.
                (None, None)
            } else {
                was_hashed = true;
                let abs = self.resolve(&entry.rel_path)?;
                match hash_file_dual(&abs) {
                    Ok((_, s, m)) => (Some(s), Some(m)),
                    Err(_) => (None, None),
                }
            }
        } else {
            (None, None)
        };
        let row = gdrox_core::db::LocalNodeRow {
            account_id: account_id.clone(),
            local_file_id: entry.fingerprint.local_file_id.clone(),
            volume_id: volume_id.clone(),
            parent_local_id: None,
            rel_path: entry.rel_path.clone(),
            disk_name,
            name_key: key,
            kind: entry.kind,
            size: entry.fingerprint.size,
            mtime_nanos: entry.fingerprint.mtime_nanos,
            sha256,
            md5,
            item_tag: entry
                .item_tag
                .as_ref()
                .map(|t| format!("{}={}", t.key, String::from_utf8_lossy(&t.value))),
            last_scan_gen: scan_gen,
            disappeared_at: None,
        };
        Ok((row, was_hashed))
    }

    fn resolve(&self, rel: &RelPath) -> Result<PathBuf, FsError> {
        let mut p = self.root.clone();
        for seg in rel.segments() {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains('/') {
                return Err(FsError::Io(format!("invalid path segment '{seg}'")));
            }
            p.push(seg);
        }
        Ok(p)
    }

    fn scan_recursive(
        &self,
        abs_dir: &Path,
        rel_dir: &RelPath,
        depth: Depth,
        entries: &mut Vec<Entry>,
        complete: &mut bool,
    ) {
        let read_dir = match fs::read_dir(abs_dir) {
            Ok(rd) => rd,
            Err(_) => {
                *complete = false;
                return;
            }
        };

        for item in read_dir {
            let entry = match item {
                Ok(e) => e,
                Err(_) => {
                    *complete = false;
                    continue;
                }
            };
            let name_os = entry.file_name();
            let Some(name_str) = name_os.to_str() else {
                *complete = false;
                continue;
            };
            // Always skip Gdrox internal state directory & root marker.
            if name_str == ".gdrox-internal" || name_str == ".gdrox-marker" {
                continue;
            }

            let abs_path = entry.path();
            let rel_path = rel_dir.join(name_str);
            let meta = match fs::symlink_metadata(&abs_path) {
                Ok(m) => m,
                Err(_) => {
                    *complete = false;
                    continue;
                }
            };
            // Named pipes, sockets and devices aren't synced: reading a pipe blocks forever (#146).
            let ft = meta.file_type();
            if !(ft.is_file() || ft.is_dir() || ft.is_symlink()) {
                continue;
            }

            let kind = classify_metadata(&abs_path, &meta);
            let fp = metadata_to_fingerprint(&meta);
            entries.push(Entry {
                rel_path: rel_path.clone(),
                kind,
                fingerprint: fp,
                item_tag: dir_detached_tag(kind, &abs_path),
            });

            if depth == Depth::Infinite && matches!(kind, EntryKind::Directory | EntryKind::Package)
            {
                self.scan_recursive(&abs_path, &rel_path, depth, entries, complete);
            }
        }
    }
}

impl LocalFs for MacOsLocalFs {
    fn available_bytes(&self) -> Result<u64, FsError> {
        let c_path = path_to_cstring(&self.root)?;
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c_path.as_ptr(), &mut stat) } != 0 {
            return Err(map_io_err(std::io::Error::last_os_error()));
        }
        // shortcut: f_bavail excludes APFS purgeable space, so this can under-report what Finder shows.
        Ok(stat.f_bavail.saturating_mul(u64::from(stat.f_bsize)))
    }

    fn probe(&self, root: &Path) -> Result<RootInfo, FsError> {
        let meta = fs::symlink_metadata(root).map_err(map_io_err)?;
        if !meta.is_dir() {
            return Err(FsError::Unsupported("sync root is not a directory".into()));
        }

        let (fs_type, volume_id, is_local) = probe_volume_statfs(root)?;
        if !is_local {
            return Err(FsError::Unsupported(format!(
                "sync root must be on local storage (detected non-local filesystem '{fs_type}')"
            )));
        }
        if fs_type != "apfs" {
            return Err(FsError::Unsupported(format!(
                "macOS v1 requires APFS; detected '{fs_type}'"
            )));
        }

        // Empirically verify RENAME_EXCL and RENAME_SWAP on this volume (protects against FSKit bugs).
        let (supports_excl, supports_swap) = verify_rename_capabilities(&self.staging_dir)?;
        if !supports_excl || !supports_swap {
            return Err(FsError::Unsupported(format!(
                "volume lacks required atomic rename guarantees (excl={supports_excl}, swap={supports_swap})"
            )));
        }

        Ok(RootInfo {
            volume_id,
            root_file_id: LocalFileId(meta.ino().to_le_bytes().to_vec()),
            volume_rules: volume_rules_for(root)?,
            supports_atomic_swap: supports_swap,
            supports_exclusive_create: supports_excl,
            supports_cow_clone: true,
            fs_type,
        })
    }

    fn scan(&self, dir: &RelPath, depth: Depth) -> Result<Scan, FsError> {
        let abs = self.resolve(dir)?;
        let mut entries = Vec::new();
        let mut complete = true;
        self.scan_recursive(&abs, dir, depth, &mut entries, &mut complete);
        Ok(Scan { entries, complete })
    }

    fn stat(&self, path: &RelPath) -> Result<Option<Entry>, FsError> {
        let abs = self.resolve(path)?;
        match fs::symlink_metadata(&abs) {
            // Like the scan, treat named pipes, sockets and devices as absent: Gdrox never syncs
            // them, and the partial rescan builds rows from `stat` (#146).
            Ok(meta) if !(meta.is_file() || meta.is_dir() || meta.file_type().is_symlink()) => {
                Ok(None)
            }
            Ok(meta) => {
                let kind = classify_metadata(&abs, &meta);
                Ok(Some(Entry {
                    rel_path: path.clone(),
                    kind,
                    fingerprint: metadata_to_fingerprint(&meta),
                    item_tag: dir_detached_tag(kind, &abs),
                }))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(map_io_err(e)),
        }
    }

    fn open_staging(&self, op: OpId) -> Result<Staged, FsError> {
        fs::create_dir_all(&self.staging_dir).map_err(map_io_err)?;
        let path = self.staging_dir.join(format!("op-{}.stage", op.0));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(map_io_err)?;
        let mut map = self.staged_files.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(op, Arc::new(file));
        Ok(Staged { op, path })
    }

    fn write_staged(&self, staged: &Staged, offset: u64, data: &[u8]) -> Result<(), FsError> {
        let file = {
            let mut map = self.staged_files.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&staged.op) {
                existing.clone()
            } else {
                let opened = Arc::new(
                    OpenOptions::new()
                        .write(true)
                        .open(&staged.path)
                        .map_err(map_io_err)?,
                );
                if map.len() >= 64 {
                    map.clear();
                }
                map.insert(staged.op, opened.clone());
                opened
            }
        };
        file.write_all_at(data, offset).map_err(map_io_err)?;
        Ok(())
    }

    fn staged_len(&self, staged: &Staged) -> Result<u64, FsError> {
        let meta = fs::symlink_metadata(&staged.path).map_err(map_io_err)?;
        Ok(meta.len())
    }

    fn hash_staged(&self, staged: &Staged) -> Result<(u64, String, String), FsError> {
        hash_file_dual(&staged.path)
    }

    fn scan_held(&self, held: &Held) -> Result<Scan, FsError> {
        let meta = fs::symlink_metadata(&held.path).map_err(map_io_err)?;
        let kind = classify_metadata(&held.path, &meta);
        let mut entries = Vec::new();
        let mut complete = true;
        if matches!(kind, EntryKind::Directory | EntryKind::Package) {
            let rel = &held.original_path;
            self.scan_recursive(
                &held.path,
                rel,
                Depth::Infinite,
                &mut entries,
                &mut complete,
            );
        } else {
            entries.push(Entry {
                rel_path: held.original_path.clone(),
                kind,
                fingerprint: metadata_to_fingerprint(&meta),
                item_tag: None,
            });
        }
        Ok(Scan { entries, complete })
    }

    fn hash_held(&self, held: &Held) -> Result<(u64, String, String), FsError> {
        hash_file_dual(&held.path)
    }

    fn prepare_staged_metadata(
        &self,
        staged: &Staged,
        copy_from: Option<&RelPath>,
        mtime_nanos: Option<i128>,
    ) -> Result<(), FsError> {
        if let Some(src_rel) = copy_from {
            let src_abs = self.resolve(src_rel)?;
            if src_abs.exists() {
                let _ = copy_xattrs(&src_abs, &staged.path);
            }
        }
        if let Some(nanos) = mtime_nanos {
            let _ = set_file_mtime(&staged.path, nanos);
        }
        Ok(())
    }

    fn discard_staged(&self, staged: &Staged) -> Result<(), FsError> {
        if let Ok(mut map) = self.staged_files.lock() {
            map.remove(&staged.op);
        }
        match fs::remove_file(&staged.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(map_io_err(e)),
        }
    }

    fn snapshot(&self, path: &RelPath, op: OpId) -> Result<Snapshot, FsError> {
        let src_abs = self.resolve(path)?;
        let snap_path = self.staging_dir.join(format!("op-{}.snap", op.0));
        let _ = fs::remove_file(&snap_path);

        // Take upload snapshot inside an NSFileCoordinator coordinated read using
        // `.withoutChanges` (never forces apps to save; bounded by cancellation timeout).
        let before = crate::bridge::coordinate_read_without_changes(
            &src_abs,
            crate::bridge::DEFAULT_COORDINATION_TIMEOUT_MS,
            |coord_src| {
                let before = fs::symlink_metadata(coord_src).map_err(map_io_err)?;
                if !before.file_type().is_file() {
                    return Err(FsError::Unsupported(
                        "snapshot only supports regular files".into(),
                    ));
                }
                #[cfg(target_os = "macos")]
                {
                    let c_src = path_to_cstring(coord_src)?;
                    let c_dst = path_to_cstring(&snap_path)?;
                    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), CLONE_NOFOLLOW) };
                    if rc == 0 {
                        let snap_meta = fs::symlink_metadata(&snap_path).map_err(map_io_err)?;
                        if !snap_meta.file_type().is_file() {
                            let _ = fs::remove_file(&snap_path);
                            return Err(FsError::Unsupported(
                                "snapshot only supports regular files".into(),
                            ));
                        }
                    } else {
                        // Fallback to regular copy without following symlinks if clonefile is unavailable.
                        copy_regular_file_nofollow(coord_src, &snap_path)?;
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    copy_regular_file_nofollow(coord_src, &snap_path)?;
                }

                let after = fs::symlink_metadata(coord_src).map_err(map_io_err)?;
                if !after.file_type().is_file()
                    || metadata_to_fingerprint(&before) != metadata_to_fingerprint(&after)
                {
                    let _ = fs::remove_file(&snap_path);
                    return Err(FsError::Io("source file changed during snapshot".into()));
                }
                Ok(before)
            },
        )?;

        Ok(Snapshot {
            op,
            path: snap_path,
            fingerprint: metadata_to_fingerprint(&before),
        })
    }

    fn hash_snapshot(&self, snapshot: &Snapshot) -> Result<(u64, String, String), FsError> {
        hash_file_dual(&snapshot.path)
    }

    fn read_head(&self, path: &RelPath, max_len: usize) -> Result<Vec<u8>, FsError> {
        let abs = self.resolve(path)?;
        if !fs::symlink_metadata(&abs).map_err(map_io_err)?.is_file() {
            return Err(FsError::NotFound);
        }
        let mut buf = Vec::with_capacity(max_len);
        File::open(&abs)
            .map_err(map_io_err)?
            .take(max_len as u64)
            .read_to_end(&mut buf)
            .map_err(map_io_err)?;
        Ok(buf)
    }

    fn read_snapshot_range(
        &self,
        snapshot: &Snapshot,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, FsError> {
        let mut f = File::open(&snapshot.path).map_err(map_io_err)?;
        f.seek(SeekFrom::Start(offset)).map_err(map_io_err)?;
        let mut buf = vec![0u8; max_len];
        let mut filled = 0usize;
        while filled < max_len {
            let n = f.read(&mut buf[filled..]).map_err(map_io_err)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
        Ok(buf)
    }

    fn discard_snapshot(&self, snapshot: &Snapshot) -> Result<(), FsError> {
        match fs::symlink_metadata(&snapshot.path) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&snapshot.path).map_err(map_io_err),
            Ok(_) => fs::remove_file(&snapshot.path).map_err(map_io_err),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(map_io_err(e)),
        }
    }

    fn create(&self, staged: &Staged, to: &RelPath) -> Result<Installed, FsError> {
        if let Ok(mut map) = self.staged_files.lock() {
            map.remove(&staged.op);
        }
        let dst = self.resolve(to)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(map_io_err)?;
        }
        rename_excl(&staged.path, &dst)?;
        let meta = fs::symlink_metadata(&dst).map_err(map_io_err)?;
        Ok(Installed {
            fingerprint: metadata_to_fingerprint(&meta),
        })
    }

    fn create_dir(&self, path: &RelPath) -> Result<Installed, FsError> {
        let dst = self.resolve(path)?;
        fs::create_dir(&dst).map_err(map_io_err)?;
        let meta = fs::symlink_metadata(&dst).map_err(map_io_err)?;
        Ok(Installed {
            fingerprint: metadata_to_fingerprint(&meta),
        })
    }

    fn remove_empty_dir(&self, path: &RelPath) -> Result<(), FsError> {
        let dst = self.resolve(path)?;
        fs::remove_dir(&dst).map_err(map_io_err)
    }

    fn replace(
        &self,
        staged: &Staged,
        to: &RelPath,
        expected: &Fingerprint,
    ) -> Result<Replaced, FsError> {
        if let Ok(mut map) = self.staged_files.lock() {
            map.remove(&staged.op);
        }
        let dst = self.resolve(to)?;
        // Perform replacement inside an NSFileCoordinator coordinated write with cancellation timeout.
        match crate::bridge::coordinate_write_for_replacing(
            &dst,
            crate::bridge::DEFAULT_COORDINATION_TIMEOUT_MS,
            |coord_dst| {
                let current_meta = match fs::symlink_metadata(coord_dst) {
                    Ok(m) => m,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Replaced::Stale);
                    }
                    Err(e) => return Err(map_io_err(e)),
                };
                if &metadata_to_fingerprint(&current_meta) != expected {
                    return Ok(Replaced::Stale);
                }

                // The new file keeps its inode and mtime through the swap: a fallback fingerprint
                // if the destination can't be read once swapped.
                let staged_fp = metadata_to_fingerprint(
                    &fs::symlink_metadata(&staged.path).map_err(map_io_err)?,
                );

                // Atomically swap staged <-> dst on APFS: dst gets the new content and `staged.path`
                // now holds the exact displaced old file (zero unlinks!).
                rename_swap(&staged.path, coord_dst)?;

                // From here on the swap has happened, so never return `Err`: a caller would take
                // the staging path for the unused download and discard it, deleting the old
                // version (#311). If the move into Holding fails, the old version stays where the
                // swap left it, and the caller holds it there or restores it as a conflicted copy.
                let held_path = self
                    .move_displaced_to_holding(staged)
                    .unwrap_or_else(|_| staged.path.clone());
                let new = fs::symlink_metadata(coord_dst)
                    .map(|m| metadata_to_fingerprint(&m))
                    .unwrap_or(staged_fp);
                Ok(Replaced::Done {
                    new,
                    displaced: Held {
                        op: staged.op,
                        path: held_path,
                        original_path: to.clone(),
                    },
                })
            },
        ) {
            Ok(r) => Ok(r),
            Err(FsError::Busy) => Ok(Replaced::Busy),
            Err(e) => Err(e),
        }
    }

    fn rename(&self, from: &RelPath, to: &RelPath, expected: &Fingerprint) -> Result<(), FsError> {
        let src = self.resolve(from)?;
        let dst = self.resolve(to)?;
        let src_meta = fs::symlink_metadata(&src).map_err(map_io_err)?;
        // Checked again inside the coordinated block, so a write that lands while we wait for
        // the coordinator is not renamed blind (#195).
        let unchanged = |p: &Path| -> Result<(), FsError> {
            let meta = fs::symlink_metadata(p).map_err(map_io_err)?;
            if &metadata_to_fingerprint(&meta) != expected {
                return Err(FsError::Io(
                    "source fingerprint changed before rename".into(),
                ));
            }
            Ok(())
        };
        unchanged(&src)?;

        // Case-only rename on case-insensitive APFS: `src` and `dst` resolve to the SAME inode!
        if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
            if src_meta.dev() == dst_meta.dev() && src_meta.ino() == dst_meta.ino() {
                return crate::bridge::coordinate_write_for_replacing(
                    &src,
                    crate::bridge::DEFAULT_COORDINATION_TIMEOUT_MS,
                    |coord_src| {
                        unchanged(coord_src)?;
                        rename_same_inode(coord_src, &dst)
                    },
                );
            }
            return Err(FsError::AlreadyExists);
        }

        crate::bridge::coordinate_write_for_moving(
            &src,
            &dst,
            crate::bridge::DEFAULT_COORDINATION_TIMEOUT_MS,
            |coord_src, coord_dst| {
                unchanged(coord_src)?;
                rename_excl(coord_src, coord_dst)
            },
        )
    }

    fn hold(&self, path: &RelPath, op: OpId) -> Result<Held, FsError> {
        let src = self.resolve(path)?;
        fs::create_dir_all(&self.holding_dir).map_err(map_io_err)?;
        // Op IDs are never reused, so the name is unique; coordinated like any other move (#195).
        let held_path = self.holding_dir.join(format!("hold-op-{}", op.0));
        crate::bridge::coordinate_write_for_moving(
            &src,
            &held_path,
            crate::bridge::DEFAULT_COORDINATION_TIMEOUT_MS,
            rename_excl,
        )?;
        Ok(Held {
            op,
            path: held_path,
            original_path: path.clone(),
        })
    }

    fn held_at(&self, op: OpId) -> Option<PathBuf> {
        let path = self.holding_dir.join(format!("hold-op-{}", op.0));
        fs::symlink_metadata(&path).is_ok().then_some(path)
    }

    fn restore(&self, held: &Held, to: &RelPath) -> Result<(), FsError> {
        let dst = self.resolve(to)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(map_io_err)?;
        }
        rename_excl(&held.path, &dst)
    }

    fn purge(&self, held: &Held, _permit: PurgePermit) -> Result<(), FsError> {
        // Only ever delete inside Holding or staging, whatever path a held row carries (#195).
        // Staging counts because a failed move into Holding leaves the old version there (#317).
        let inside = held.path != self.holding_dir
            && held.path != self.staging_dir
            && (held.path.starts_with(&self.holding_dir)
                || held.path.starts_with(&self.staging_dir))
            && !held
                .path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir));
        if !inside {
            return Err(FsError::PermissionDenied);
        }
        let meta = match fs::symlink_metadata(&held.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(map_io_err(e)),
        };
        if meta.is_dir() {
            fs::remove_dir_all(&held.path).map_err(map_io_err)
        } else {
            fs::remove_file(&held.path).map_err(map_io_err)
        }
    }

    fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError> {
        let abs = self.resolve(path)?;
        let xattr_name = format!("com.gdrox.{}", tag.key);
        set_xattr(&abs, &xattr_name, &tag.value)
    }

    fn remove_tag(&self, path: &RelPath, key: &str) -> Result<(), FsError> {
        let abs = self.resolve(path)?;
        let xattr_name = format!("com.gdrox.{key}");
        remove_xattr(&abs, &xattr_name)
    }

    fn make_durable(&self, items: &[DurableItem]) -> Result<(), FsError> {
        let mut seen = std::collections::HashSet::with_capacity(items.len());
        for item in items {
            let path = match item {
                DurableItem::Staged(p) => p.clone(),
                DurableItem::Dir(rel) => self.resolve(rel)?,
                DurableItem::StagingDir => self.staging_dir.clone(),
                DurableItem::HoldingDir => self.holding_dir.clone(),
            };
            if !seen.insert(path.clone()) {
                continue;
            }
            let file = File::open(&path).map_err(map_io_err)?;
            full_fsync(&file)?;
        }
        Ok(())
    }
}

fn metadata_to_fingerprint(meta: &fs::Metadata) -> Fingerprint {
    let mtime_nanos = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    Fingerprint {
        local_file_id: LocalFileId(meta.ino().to_le_bytes().to_vec()),
        size: meta.len(),
        mtime_nanos,
    }
}

fn classify_metadata(path: &Path, meta: &fs::Metadata) -> EntryKind {
    if meta.file_type().is_symlink() {
        EntryKind::Symlink
    } else if meta.is_dir() {
        let is_pkg = path
            .extension()
            .and_then(OsStr::to_str)
            .map(|e| {
                ["pages", "key", "numbers", "app", "rtfd", "bundle"]
                    .iter()
                    .any(|p| e.eq_ignore_ascii_case(p))
            })
            .unwrap_or(false);
        if is_pkg {
            EntryKind::Package
        } else {
            EntryKind::Directory
        }
    } else {
        EntryKind::File
    }
}

fn hash_file_dual(path: &Path) -> Result<(u64, String, String), FsError> {
    // O_NONBLOCK so opening a named pipe returns at once; then refuse anything not regular (#146).
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(map_io_err)?;
    if !file.metadata().map_err(map_io_err)?.is_file() {
        return Err(FsError::Unsupported(
            "only regular files can be hashed".into(),
        ));
    }
    let mut hasher = DualHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(map_io_err)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn path_to_cstring(p: &Path) -> Result<CString, FsError> {
    CString::new(p.as_os_str().as_bytes())
        .map_err(|_| FsError::Io("path contains interior NUL byte".into()))
}

#[cfg(target_os = "macos")]
fn rename_excl(from: &Path, to: &Path) -> Result<(), FsError> {
    let c_from = path_to_cstring(from)?;
    let c_to = path_to_cstring(to)?;
    let rc = unsafe {
        renameatx_np(
            libc::AT_FDCWD,
            c_from.as_ptr(),
            libc::AT_FDCWD,
            c_to.as_ptr(),
            RENAME_EXCL,
        )
    };
    if rc != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn rename_swap(a: &Path, b: &Path) -> Result<(), FsError> {
    let c_a = path_to_cstring(a)?;
    let c_b = path_to_cstring(b)?;
    let rc = unsafe {
        renameatx_np(
            libc::AT_FDCWD,
            c_a.as_ptr(),
            libc::AT_FDCWD,
            c_b.as_ptr(),
            RENAME_SWAP,
        )
    };
    if rc != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn rename_same_inode(from: &Path, to: &Path) -> Result<(), FsError> {
    let c_from = path_to_cstring(from)?;
    let c_to = path_to_cstring(to)?;
    let rc = unsafe {
        renameatx_np(
            libc::AT_FDCWD,
            c_from.as_ptr(),
            libc::AT_FDCWD,
            c_to.as_ptr(),
            0,
        )
    };
    if rc != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn full_fsync(file: &File) -> Result<(), FsError> {
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
    if rc == -1 {
        // Fallback to standard fsync if F_FULLFSYNC is not supported on a test volume.
        file.sync_all().map_err(map_io_err)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
/// Naming rules for the volume holding `root`: APFS defaults, with case sensitivity asked of the
/// volume itself (#195).
fn volume_rules_for(root: &Path) -> Result<VolumeRules, FsError> {
    let c_path = path_to_cstring(root)?;
    let rc = unsafe { libc::pathconf(c_path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
    if rc < 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    let mut rules = VolumeRules::macos_apfs_default();
    if rc == 1 {
        rules.case_sensitivity = gdrox_core::CaseSensitivity::Sensitive;
    }
    Ok(rules)
}

fn probe_volume_statfs(root: &Path) -> Result<(String, VolumeId, bool), FsError> {
    let c_path = path_to_cstring(root)?;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    let fs_type = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    let is_local = (stat.f_flags & (libc::MNT_LOCAL as u32)) != 0;
    let vol_bytes = unsafe {
        std::slice::from_raw_parts(
            (&stat.f_fsid as *const libc::fsid_t).cast::<u8>(),
            std::mem::size_of::<libc::fsid_t>(),
        )
        .to_vec()
    };
    Ok((fs_type, VolumeId(vol_bytes), is_local))
}

#[cfg(target_os = "macos")]
fn verify_rename_capabilities(staging_dir: &Path) -> Result<(bool, bool), FsError> {
    fs::create_dir_all(staging_dir).map_err(map_io_err)?;
    let a = staging_dir.join(".gdrox-probe-a");
    let b = staging_dir.join(".gdrox-probe-b");
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);

    fs::write(&a, b"probe-a").map_err(map_io_err)?;
    fs::write(&b, b"probe-b").map_err(map_io_err)?;

    // RENAME_EXCL must fail with AlreadyExists when destination exists.
    let excl_ok = matches!(rename_excl(&a, &b), Err(FsError::AlreadyExists));

    // RENAME_SWAP must exchange contents cleanly.
    let swap_ok = if rename_swap(&a, &b).is_ok() {
        let a_now = fs::read(&a).unwrap_or_default();
        let b_now = fs::read(&b).unwrap_or_default();
        a_now == b"probe-b" && b_now == b"probe-a"
    } else {
        false
    };

    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    Ok((excl_ok, swap_ok))
}

#[cfg(target_os = "macos")]
fn set_xattr(path: &Path, name: &str, value: &[u8]) -> Result<(), FsError> {
    let c_path = path_to_cstring(path)?;
    let c_name =
        CString::new(name).map_err(|_| FsError::Io("xattr name contains interior NUL".into()))?;
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn remove_xattr(path: &Path, name: &str) -> Result<(), FsError> {
    let c_path = path_to_cstring(path)?;
    let c_name =
        CString::new(name).map_err(|_| FsError::Io("xattr name contains interior NUL".into()))?;
    let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_name.as_ptr(), libc::XATTR_NOFOLLOW) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOATTR) {
            return Ok(());
        }
        return Err(map_io_err(err));
    }
    Ok(())
}

/// The detached tag is only ever written on folders, so skip the xattr syscall for files
/// (it dominated full-tree scans on large roots).
fn dir_detached_tag(kind: EntryKind, path: &Path) -> Option<ItemTag> {
    matches!(kind, EntryKind::Directory | EntryKind::Package)
        .then(|| read_detached_tag(path))
        .flatten()
}

#[cfg(target_os = "macos")]
fn read_detached_tag(path: &Path) -> Option<ItemTag> {
    let c_path = path_to_cstring(path).ok()?;
    let c_name = CString::new("com.gdrox.detached").ok()?;
    let size = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if size <= 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let read = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if read <= 0 {
        return None;
    }
    buf.truncate(read as usize);
    Some(ItemTag {
        key: "detached".into(),
        value: buf,
    })
}

#[cfg(target_os = "macos")]
fn copy_xattrs(from: &Path, to: &Path) -> Result<(), FsError> {
    let c_from = path_to_cstring(from)?;
    let list_len = unsafe {
        libc::listxattr(
            c_from.as_ptr(),
            std::ptr::null_mut(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if list_len <= 0 {
        return Ok(());
    }
    let mut list_buf = vec![0u8; list_len as usize];
    let actual = unsafe {
        libc::listxattr(
            c_from.as_ptr(),
            list_buf.as_mut_ptr().cast(),
            list_buf.len(),
            libc::XATTR_NOFOLLOW,
        )
    };
    if actual <= 0 {
        return Ok(());
    }
    for name_bytes in list_buf[..actual as usize].split(|&b| b == 0) {
        if name_bytes.is_empty() {
            continue;
        }
        let Ok(name_str) = std::str::from_utf8(name_bytes) else {
            continue;
        };
        let Ok(c_name) = CString::new(name_str) else {
            continue;
        };
        let vlen = unsafe {
            libc::getxattr(
                c_from.as_ptr(),
                c_name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if vlen < 0 {
            continue;
        }
        let mut vbuf = vec![0u8; vlen as usize];
        let vread = unsafe {
            libc::getxattr(
                c_from.as_ptr(),
                c_name.as_ptr(),
                vbuf.as_mut_ptr().cast(),
                vbuf.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if vread >= 0 {
            let _ = set_xattr(to, name_str, &vbuf[..vread as usize]);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn set_file_mtime(path: &Path, mtime_nanos: i128) -> Result<(), FsError> {
    let c_path = path_to_cstring(path)?;
    // Euclidean split keeps tv_nsec in 0..1e9 for times before 1970 (#195).
    let secs = mtime_nanos.div_euclid(1_000_000_000) as libc::time_t;
    let nsecs = mtime_nanos.rem_euclid(1_000_000_000) as libc::c_long;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: nsecs,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
    if rc != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    Ok(())
}

fn map_io_err(err: std::io::Error) -> FsError {
    match err.kind() {
        std::io::ErrorKind::AlreadyExists => FsError::AlreadyExists,
        std::io::ErrorKind::NotFound => FsError::NotFound,
        std::io::ErrorKind::PermissionDenied => FsError::PermissionDenied,
        _ => {
            if err.raw_os_error() == Some(libc::ENOSPC) {
                FsError::DiskFull
            } else {
                FsError::Io(err.to_string())
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Gives Drive files of these sizes, so local files of the same sizes get hashed.
    fn seed_remote_sizes(db: &gdrox_core::StateDb, acct: &gdrox_core::AccountId, sizes: &[u64]) {
        for (i, size) in sizes.iter().enumerate() {
            let item = gdrox_core::RemoteItem {
                id: gdrox_core::FileId(format!("remote-{i}")),
                parent_id: Some(gdrox_core::FileId("root".into())),
                name: format!("remote-{i}.bin"),
                mime_type: "application/octet-stream".into(),
                size: Some(*size),
                sha256: None,
                md5: None,
                head_revision_id: None,
                version: Some(1),
                trashed: false,
                created_time: None,
                modified_time: None,
                can_trash: true,
                can_edit: true,
                owned_by_me: true,
                resource_key: None,
                shortcut_target_id: None,
            };
            db.upsert_remote_node(acct, &gdrox_core::FeedId::MyDrive, &item, None)
                .unwrap();
        }
    }

    /// #197: an export never replaces a file already at its destination.
    #[test]
    fn export_install_never_replaces_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_dir = tmp.path().join(".gdrox-export-tmp");
        let fs = MacOsLocalFs::new(tmp.path().to_path_buf(), tmp_dir.clone(), tmp_dir).unwrap();
        std::fs::write(tmp.path().join("Report.pdf"), b"mine").unwrap();
        let staged = fs.open_staging(OpId(1)).unwrap();
        fs.write_staged(&staged, 0, b"export").unwrap();
        assert!(matches!(
            fs.install_export(&staged, "Report.pdf"),
            Err(FsError::AlreadyExists)
        ));
        assert_eq!(
            std::fs::read(tmp.path().join("Report.pdf")).unwrap(),
            b"mine"
        );
        assert!(!staged.path.exists(), "the refused export is discarded");

        let staged = fs.open_staging(OpId(2)).unwrap();
        fs.write_staged(&staged, 0, b"export").unwrap();
        fs.install_export(&staged, "Report 2.pdf").unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("Report 2.pdf")).unwrap(),
            b"export"
        );
    }

    /// #195: purge deletes inside Holding only; a held row pointing elsewhere is refused.
    #[test]
    fn purge_refuses_paths_outside_holding() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let db = gdrox_core::StateDb::open_in_memory().unwrap();
        let acct = gdrox_core::AccountId("a".into());
        let now = jiff::Timestamp::now();
        let row = |held_path: String| gdrox_core::db::HeldItemRow {
            id: 0,
            account_id: acct.clone(),
            file_id: None,
            original_rel_path: RelPath::new(vec!["x.txt".into()]),
            held_path,
            reason: "test".into(),
            reason_message: None,
            size_bytes: 1,
            held_at: now,
            expires_at: now,
            content_stamp: None,
        };

        // A row whose held path is a live file in the sync folder.
        let victim = tmp.path().join("keep.txt");
        std::fs::write(&victim, b"keep").unwrap();
        db.record_held_item(&row(victim.display().to_string()))
            .unwrap();
        // A row escaping Holding with `..`.
        let escape = fs.holding_dir.join("..").join("keep.txt");
        db.record_held_item(&row(escape.display().to_string()))
            .unwrap();
        for item in db.list_held_items(&acct).unwrap() {
            let res = gdrox_core::delete_held_item(&acct, item.id, now, &db, &fs);
            assert!(res.is_err(), "{} was purged", item.held_path);
        }
        assert!(victim.exists());

        // A real held item still purges.
        std::fs::write(tmp.path().join("gone.txt"), b"g").unwrap();
        let held = fs
            .hold(&RelPath::new(vec!["gone.txt".into()]), OpId(7))
            .unwrap();
        db.record_held_item(&row(held.path.display().to_string()))
            .unwrap();
        let id = db.list_held_items(&acct).unwrap()[0].id;
        gdrox_core::delete_held_item(&acct, id, now, &db, &fs).unwrap();
        assert!(!held.path.exists());
    }

    /// #317: an old version left at the staging path is a held item that can be deleted.
    #[test]
    fn purge_accepts_staging_paths_but_not_the_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let db = gdrox_core::StateDb::open_in_memory().unwrap();
        let acct = gdrox_core::AccountId("a".into());
        let now = jiff::Timestamp::now();
        let row = |held_path: String| gdrox_core::db::HeldItemRow {
            id: 0,
            account_id: acct.clone(),
            file_id: None,
            original_rel_path: RelPath::new(vec!["x.txt".into()]),
            held_path,
            reason: "test".into(),
            reason_message: None,
            size_bytes: 1,
            held_at: now,
            expires_at: now,
            content_stamp: None,
        };
        let stale = fs.staging_dir.join("op-9.stage");
        std::fs::write(&stale, b"old").unwrap();
        db.record_held_item(&row(stale.display().to_string()))
            .unwrap();
        let id = db.list_held_items(&acct).unwrap()[0].id;
        gdrox_core::delete_held_item(&acct, id, now, &db, &fs).unwrap();
        assert!(!stale.exists());

        // The folders themselves and `..` escapes out of staging stay refused.
        let victim = tmp.path().join("keep.txt");
        std::fs::write(&victim, b"keep").unwrap();
        for p in [
            fs.staging_dir.clone(),
            fs.holding_dir.clone(),
            fs.staging_dir.join("..").join("keep.txt"),
        ] {
            db.record_held_item(&row(p.display().to_string())).unwrap();
        }
        for item in db.list_held_items(&acct).unwrap() {
            let res = gdrox_core::delete_held_item(&acct, item.id, now, &db, &fs);
            assert!(res.is_err(), "{} was purged", item.held_path);
        }
        assert!(victim.exists());
        assert!(fs.staging_dir.exists() && fs.holding_dir.exists());
    }

    /// #195: a modification time before 1970 is written and read back exactly.
    #[test]
    fn pre_1970_mtime_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("old.txt");
        std::fs::write(&path, b"old").unwrap();
        // 1969-12-31T23:59:58.5Z, one nanosecond before the epoch, and 1950.
        for mtime in [-1_500_000_000i128, -1, -631_152_000_250_000_000] {
            set_file_mtime(&path, mtime).unwrap();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(metadata_to_fingerprint(&meta).mtime_nanos, mtime, "{mtime}");
        }
    }

    /// #195: a sync folder on a case-sensitive APFS volume gets case-sensitive naming rules;
    /// the boot volume (case-insensitive) keeps the default.
    #[test]
    fn probe_reads_case_sensitivity_from_the_volume() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let info = fs.probe(tmp.path()).unwrap();
        assert_eq!(
            info.volume_rules.case_sensitivity,
            gdrox_core::CaseSensitivity::Insensitive
        );

        let img = tmp.path().join("cs.dmg");
        let created = std::process::Command::new("hdiutil")
            .args([
                "create",
                "-quiet",
                "-size",
                "20m",
                "-fs",
                "Case-sensitive APFS",
            ])
            .args(["-volname", "GdroxCS"])
            .arg(&img)
            .status();
        assert!(created.is_ok_and(|s| s.success()), "hdiutil create failed");
        let mnt = tmp.path().join("mnt");
        std::fs::create_dir(&mnt).unwrap();
        let attached = std::process::Command::new("hdiutil")
            .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
            .arg(&mnt)
            .arg(&img)
            .status();
        assert!(attached.is_ok_and(|s| s.success()), "hdiutil attach failed");
        let root = mnt.join("root");
        std::fs::create_dir(&root).unwrap();
        let probed = MacOsLocalFs::with_internal_dirs(root.clone()).and_then(|fs| fs.probe(&root));
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&mnt)
            .status();
        assert_eq!(
            probed.unwrap().volume_rules.case_sensitivity,
            gdrox_core::CaseSensitivity::Sensitive
        );
    }

    /// #120: a held folder lists its contents under the original path, keeping each inode.
    #[test]
    fn scan_held_lists_folder_contents_under_the_original_path() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        std::fs::create_dir_all(tmp.path().join("Docs/Sub")).unwrap();
        std::fs::write(tmp.path().join("Docs/Sub/a.txt"), b"a").unwrap();
        std::fs::write(tmp.path().join("top.txt"), b"top").unwrap();
        let file = RelPath::new(vec!["Docs".into(), "Sub".into(), "a.txt".into()]);
        let before = fs.stat(&file).unwrap().unwrap().fingerprint;

        let held = fs
            .hold(&RelPath::new(vec!["Docs".into()]), OpId(1))
            .unwrap();
        let scan = fs.scan_held(&held).unwrap();
        assert!(scan.complete);
        let mut paths: Vec<_> = scan
            .entries
            .iter()
            .map(|e| e.rel_path.to_string())
            .collect();
        paths.sort();
        assert_eq!(paths, ["Docs/Sub", "Docs/Sub/a.txt"]);
        let a = scan.entries.iter().find(|e| e.rel_path == file).unwrap();
        assert_eq!(a.fingerprint, before);

        let top = RelPath::new(vec!["top.txt".into()]);
        let held_file = fs.hold(&top, OpId(2)).unwrap();
        let scan = fs.scan_held(&held_file).unwrap();
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].rel_path, top);
    }

    #[test]
    fn new_files_no_drive_file_could_match_are_not_hashed() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let info = fs.probe(tmp.path()).unwrap();
        let db = gdrox_core::StateDb::open_in_memory().unwrap();
        let acct = gdrox_core::AccountId("acct-skip".into());
        seed_remote_sizes(&db, &acct, &[5]);
        std::fs::write(tmp.path().join("same.txt"), b"12345").unwrap(); // a Drive file has size 5
        std::fs::write(tmp.path().join("unique.txt"), b"123456").unwrap();

        let out = scan_local_cached_into_db(
            &acct,
            &db,
            &fs,
            &info,
            jiff::Timestamp::now(),
            ScanMode::Full,
        )
        .unwrap();
        let row = |n: &str| out.rows.iter().find(|r| r.disk_name == n).unwrap();
        assert!(row("same.txt").sha256.is_some() && row("same.txt").md5.is_some());
        assert!(row("unique.txt").sha256.is_none() && row("unique.txt").md5.is_none());
        assert_eq!(out.hashed, 1);
    }

    /// #188: recovery finds a held item by the op that held it.
    #[test]
    fn held_at_finds_the_item_a_hold_moved() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"A").unwrap();
        let held = fs
            .hold(&RelPath::new(vec!["a.txt".into()]), OpId(41))
            .unwrap();
        assert_eq!(fs.held_at(OpId(41)), Some(held.path));
        assert_eq!(fs.held_at(OpId(42)), None);
    }

    /// #187: the ransomware guard reads the start of regular files only.
    #[test]
    fn read_head_reads_the_start_of_a_file_only() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        std::fs::write(tmp.path().join("a.bin"), [7u8; 10_000]).unwrap();
        std::fs::create_dir(tmp.path().join("Dir")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("a.bin"), tmp.path().join("link")).unwrap();
        let head = fs
            .read_head(&RelPath::new(vec!["a.bin".into()]), 4096)
            .unwrap();
        assert_eq!(head.len(), 4096);
        assert!(fs.read_head(&RelPath::new(vec!["Dir".into()]), 16).is_err());
        assert!(
            fs.read_head(&RelPath::new(vec!["link".into()]), 16)
                .is_err(),
            "no symlinks"
        );
    }

    #[test]
    fn available_bytes_reports_the_volumes_free_space() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let free = fs.available_bytes().unwrap();
        assert!(free > 0 && free < u64::MAX, "{free}");
    }

    #[test]
    fn hold_and_restore_move_a_symlink_itself_not_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        std::fs::write(tmp.path().join("target.txt"), b"keep").unwrap();
        std::os::unix::fs::symlink("target.txt", tmp.path().join("link")).unwrap();
        let rel = RelPath::new(vec!["link".into()]);
        assert_eq!(fs.stat(&rel).unwrap().unwrap().kind, EntryKind::Symlink);

        let held = fs.hold(&rel, OpId(7)).unwrap();
        assert!(fs.stat(&rel).unwrap().is_none());
        assert!(
            std::fs::symlink_metadata(&held.path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(tmp.path().join("target.txt")).unwrap(),
            b"keep"
        );

        fs.restore(&held, &rel).unwrap();
        assert_eq!(
            std::fs::read_link(tmp.path().join("link")).unwrap(),
            PathBuf::from("target.txt")
        );
    }

    #[test]
    fn real_apfs_probe_create_swap_xattr_case_rename_and_cow_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();

        // 1. Probe verifies APFS + RENAME_EXCL + RENAME_SWAP on live macOS volume.
        let info = fs.probe(tmp.path()).unwrap();
        assert_eq!(info.fs_type, "apfs");
        assert!(info.supports_atomic_swap);
        assert!(info.supports_exclusive_create);

        // 2. Exclusive create never clobbers.
        let rel = RelPath::new(vec!["report.txt".into()]);
        let st1 = fs.open_staging(OpId(1)).unwrap();
        fs.write_staged(&st1, 0, b"v1-bytes").unwrap();
        fs.make_durable(&[DurableItem::Staged(st1.path.clone())])
            .unwrap();
        let installed1 = fs.create(&st1, &rel).unwrap();

        let st_clobber = fs.open_staging(OpId(2)).unwrap();
        fs.write_staged(&st_clobber, 0, b"should-not-overwrite")
            .unwrap();
        assert!(matches!(
            fs.create(&st_clobber, &rel),
            Err(FsError::AlreadyExists)
        ));
        fs.discard_staged(&st_clobber).unwrap();

        // Attach an extended attribute before replace and ensure it carries over.
        fs.set_tag(
            &rel,
            &ItemTag {
                key: "detached".into(),
                value: b"tag-v1".to_vec(),
            },
        )
        .unwrap();

        // 3. Atomic RENAME_SWAP replace preserves displaced file AND carries over xattrs.
        let st2 = fs.open_staging(OpId(3)).unwrap();
        fs.write_staged(&st2, 0, b"v2-bytes-updated").unwrap();
        fs.prepare_staged_metadata(&st2, Some(&rel), None).unwrap();
        let replaced = fs.replace(&st2, &rel, &installed1.fingerprint).unwrap();
        let (new_fp, displaced) = match replaced {
            Replaced::Done { new, displaced } => (new, displaced),
            other => panic!("expected Replaced::Done, got {other:?}"),
        };
        assert_eq!(
            std::fs::read(tmp.path().join("report.txt")).unwrap(),
            b"v2-bytes-updated"
        );
        let (disp_len, _, _) = fs.hash_held(&displaced).unwrap();
        assert_eq!(disp_len, 8); // "v1-bytes"
        // Replace carries xattrs over (read directly: `stat` only reads the tag on folders).
        assert_eq!(
            read_detached_tag(&tmp.path().join("report.txt"))
                .unwrap()
                .value,
            b"tag-v1"
        );

        // 4. Case-only rename on APFS preserves exact inode!
        let upper_rel = RelPath::new(vec!["Report.txt".into()]);
        fs.rename(&rel, &upper_rel, &new_fp).unwrap();
        let after_rename = fs.stat(&upper_rel).unwrap().unwrap();
        assert_eq!(after_rename.fingerprint.local_file_id, new_fp.local_file_id);

        // 5. APFS COW snapshot is isolated from subsequent edits to the source file.
        let snap = fs.snapshot(&upper_rel, OpId(4)).unwrap();
        std::fs::write(tmp.path().join("Report.txt"), b"edited-after-snapshot").unwrap();
        assert_eq!(std::fs::read(&snap.path).unwrap(), b"v2-bytes-updated");

        // 6. Cached local scan skips hashing when (inode, size, mtime) is unchanged.
        let acct = gdrox_core::AccountId("acct-test".into());
        let empty_cache = std::collections::HashMap::new();
        let (rows1, complete1, hashed1, cached1) = fs
            .scan_local_rows_cached(
                &acct,
                &info.volume_id,
                &info.volume_rules,
                1,
                &empty_cache,
                None,
            )
            .unwrap();
        assert!(complete1);
        assert_eq!(hashed1, 1);
        assert_eq!(cached1, 0);

        let cache: std::collections::HashMap<_, _> = rows1
            .iter()
            .map(|r| {
                (
                    r.local_file_id.clone(),
                    CachedFileHash {
                        size: r.size,
                        mtime_nanos: r.mtime_nanos,
                        sha256: r.sha256.clone(),
                        md5: r.md5.clone(),
                    },
                )
            })
            .collect();
        let (_rows2, complete2, hashed2, cached2) = fs
            .scan_local_rows_cached(&acct, &info.volume_id, &info.volume_rules, 2, &cache, None)
            .unwrap();
        assert!(complete2);
        assert_eq!(hashed2, 0);
        assert_eq!(cached2, 1);
    }

    /// #146: a named pipe in the sync folder is skipped by the scan and refused by hashing,
    /// instead of blocking forever.
    #[test]
    fn named_pipe_is_skipped_and_never_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("note.txt"), b"hi").unwrap();
        let fifo = tmp.path().join("pipe");
        let c = path_to_cstring(&fifo).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let root = tmp.path().to_path_buf();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let fs = MacOsLocalFs::with_internal_dirs(root.clone()).unwrap();
            let scan = fs.scan(&RelPath::root(), Depth::Infinite).unwrap();
            let hashed = hash_file_dual(&root.join("pipe"));
            let stat = fs.stat(&RelPath::new(vec!["pipe".into()])).unwrap();
            let _ = tx.send((scan, hashed.is_err() && stat.is_none()));
        });
        let (scan, hash_refused) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("scanning or hashing a named pipe must not block");
        let names: Vec<String> = scan
            .entries
            .iter()
            .map(|e| e.rel_path.to_string())
            .collect();
        assert!(names.contains(&"note.txt".to_string()));
        assert!(!names.iter().any(|n| n == "pipe"), "{names:?}");
        assert!(scan.complete);
        assert!(hash_refused);
    }

    /// #146: package extensions match regardless of case.
    #[test]
    fn package_extension_is_case_insensitive() {
        let tmp = tempfile::tempdir().unwrap();
        let deck = tmp.path().join("Deck.KEY");
        std::fs::create_dir(&deck).unwrap();
        let meta = std::fs::symlink_metadata(&deck).unwrap();
        assert_eq!(classify_metadata(&deck, &meta), EntryKind::Package);
    }

    #[test]
    fn snapshot_rejects_symlinks_without_following_external_target() {
        let sync_tmp = tempfile::tempdir().unwrap();
        let outside_tmp = tempfile::tempdir().unwrap();
        let secret_path = outside_tmp.path().join("outside-secret.txt");
        std::fs::write(&secret_path, b"TOP_SECRET_OUTSIDE_SYNC_ROOT").unwrap();

        let fs = MacOsLocalFs::with_internal_dirs(sync_tmp.path().to_path_buf()).unwrap();
        let link_path = sync_tmp.path().join("leak-link.txt");
        std::os::unix::fs::symlink(&secret_path, &link_path).unwrap();

        let rel = RelPath::new(vec!["leak-link.txt".into()]);
        let err = fs
            .snapshot(&rel, OpId(99))
            .expect_err("snapshot must refuse symlinks and never copy their target");
        assert!(
            matches!(err, FsError::Unsupported(_)),
            "expected FsError::Unsupported for symlink snapshot, got {err:?}"
        );
        // Ensure no snapshot file containing external bytes was left in staging.
        assert!(
            !sync_tmp
                .path()
                .join(".gdrox-internal/staging/op-99.snap")
                .exists(),
            "staging snapshot file must not exist after rejected symlink"
        );
        // Also exercise the O_NOFOLLOW fallback helper directly on a symlink.
        let fallback_dst = sync_tmp
            .path()
            .join(".gdrox-internal/staging/fallback.snap");
        let fb_err = copy_regular_file_nofollow(&link_path, &fallback_dst)
            .expect_err("O_NOFOLLOW fallback copy must refuse symlinks");
        assert!(
            matches!(fb_err, FsError::Unsupported(_)),
            "expected FsError::Unsupported from O_NOFOLLOW copy on symlink, got {fb_err:?}"
        );
        assert!(!fallback_dst.exists());
    }

    #[test]
    fn staging_reset_truncates_stale_bytes_and_replace_avoids_displaced_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();

        // 1. Discard + reopen staging clears stale trailing bytes (200 OK fallback after Range).
        let st = fs.open_staging(OpId(50)).unwrap();
        fs.write_staged(&st, 0, &[b'A'; 128]).unwrap();
        assert_eq!(fs.staged_len(&st).unwrap(), 128);
        fs.discard_staged(&st).unwrap();
        let st_fresh = fs.open_staging(OpId(50)).unwrap();
        fs.write_staged(&st_fresh, 0, b"short").unwrap();
        assert_eq!(fs.staged_len(&st_fresh).unwrap(), 5);
        assert_eq!(std::fs::read(&st_fresh.path).unwrap(), b"short");

        // 2. Replacing twice with the same OpId never fails with AlreadyExists on displaced holding path.
        let rel = RelPath::new(vec!["doc.txt".into()]);
        let fp1 = fs.create(&st_fresh, &rel).unwrap().fingerprint;
        let st_r1 = fs.open_staging(OpId(51)).unwrap();
        fs.write_staged(&st_r1, 0, b"v2").unwrap();
        let Replaced::Done {
            new: fp2,
            displaced: d1,
        } = fs.replace(&st_r1, &rel, &fp1).unwrap()
        else {
            panic!("expected Replaced::Done on first replace");
        };
        let st_r2 = fs.open_staging(OpId(51)).unwrap();
        fs.write_staged(&st_r2, 0, b"v3").unwrap();
        let Replaced::Done { displaced: d2, .. } = fs.replace(&st_r2, &rel, &fp2).unwrap() else {
            panic!("expected Replaced::Done on second replace with reused OpId");
        };
        assert_ne!(d1.path, d2.path);
        assert_eq!(std::fs::read(&d1.path).unwrap(), b"short");
        assert_eq!(std::fs::read(&d2.path).unwrap(), b"v2");
    }

    #[test]
    fn replace_keeps_the_old_version_at_the_staged_path_when_holding_fails() {
        // #311: once the swap has happened, a failed move into Holding must not surface as an
        // error, or launch recovery discards the staging path, which now holds the old version.
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let rel = RelPath::new(vec!["doc.txt".into()]);
        let st_old = fs.open_staging(OpId(60)).unwrap();
        fs.write_staged(&st_old, 0, b"old-local").unwrap();
        let fp_old = fs.create(&st_old, &rel).unwrap().fingerprint;

        // Holding can't be written: its path is taken by a plain file.
        let holding = tmp.path().join(".gdrox-internal").join("holding");
        std::fs::remove_dir_all(&holding).unwrap();
        std::fs::write(&holding, b"not a folder").unwrap();

        let st_new = fs.open_staging(OpId(61)).unwrap();
        fs.write_staged(&st_new, 0, b"new-remote").unwrap();
        let Replaced::Done { new, displaced } = fs.replace(&st_new, &rel, &fp_old).unwrap() else {
            panic!("expected Replaced::Done once the swap happened");
        };
        assert_eq!(
            std::fs::read(tmp.path().join("doc.txt")).unwrap(),
            b"new-remote"
        );
        assert_eq!(displaced.path, st_new.path);
        assert_eq!(std::fs::read(&displaced.path).unwrap(), b"old-local");
        assert_eq!(
            fs.hash_held(&displaced).unwrap().0,
            b"old-local".len() as u64
        );
        assert_eq!(new.size, b"new-remote".len() as u64);
    }

    #[test]
    fn dirty_scan_matches_full_scan_for_changed_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fs = MacOsLocalFs::with_internal_dirs(root.to_path_buf()).unwrap();
        let info = fs.probe(root).unwrap();
        let db = gdrox_core::StateDb::open_in_memory().unwrap();
        let acct = gdrox_core::AccountId("acct-dirty".into());
        seed_remote_sizes(&db, &acct, &[1, 2, 3, 9]);
        let rp = |p: &str| RelPath::new(p.split('/').map(str::to_string).collect());

        std::fs::create_dir_all(root.join("keep/deep")).unwrap();
        std::fs::create_dir_all(root.join("old_dir/sub")).unwrap();
        std::fs::write(root.join("keep/deep/a.txt"), b"a").unwrap();
        std::fs::write(root.join("edit.txt"), b"v1").unwrap();
        std::fs::write(root.join("gone.txt"), b"bye").unwrap();
        std::fs::write(root.join("old_dir/sub/b.txt"), b"b").unwrap();
        let t0 = jiff::Timestamp::now();
        let base = scan_local_cached_into_db(&acct, &db, &fs, &info, t0, ScanMode::Full).unwrap();

        // Edit, delete, folder rename, and a new nested folder: the paths FSEvents would report.
        std::fs::write(root.join("edit.txt"), b"version-2").unwrap();
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        std::fs::rename(root.join("old_dir"), root.join("new_dir")).unwrap();
        std::fs::create_dir_all(root.join("fresh/x")).unwrap();
        std::fs::write(root.join("fresh/x/c.txt"), b"c").unwrap();
        let dirty = [
            rp("edit.txt"),
            rp("gone.txt"),
            rp("old_dir"),
            rp("new_dir"),
            rp("fresh"),
            rp("fresh/x/c.txt"), // nested under another dirty path: covered once
        ];

        let t1 = t0 + jiff::SignedDuration::from_secs(1);
        let inc = scan_local_cached_into_db(
            &acct,
            &db,
            &fs,
            &info,
            t1,
            ScanMode::Dirty {
                baseline: &base.rows,
                paths: &dirty,
            },
        )
        .unwrap();
        let full = scan_local_cached_into_db(&acct, &db, &fs, &info, t1, ScanMode::Full).unwrap();

        let key = |rows: &[gdrox_core::db::LocalNodeRow]| {
            let mut v: Vec<_> = rows
                .iter()
                .map(|r| {
                    (
                        r.rel_path.clone(),
                        r.local_file_id.0.clone(),
                        r.size,
                        r.sha256.clone(),
                    )
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(key(&inc.rows), key(&full.rows));
        assert!(
            inc.rows
                .iter()
                .any(|r| r.rel_path == rp("new_dir/sub/b.txt"))
        );
        assert!(!inc.rows.iter().any(|r| r.rel_path == rp("gone.txt")));
        assert_eq!(inc.hashed, 2); // only edit.txt and fresh/x/c.txt (b.txt keeps its inode)
    }

    #[test]
    fn dirty_scan_falls_back_to_full_when_a_synced_item_was_not_rechecked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fs = MacOsLocalFs::with_internal_dirs(root.to_path_buf()).unwrap();
        let info = fs.probe(root).unwrap();
        let db = gdrox_core::StateDb::open_in_memory().unwrap();
        let acct = gdrox_core::AccountId("acct-guard".into());
        let t0 = jiff::Timestamp::now();
        let base = scan_local_cached_into_db(&acct, &db, &fs, &info, t0, ScanMode::Full).unwrap();

        // A file we "downloaded" whose FSEvents never reached the dirty set.
        std::fs::write(root.join("downloaded.txt"), b"bytes").unwrap();
        let rel = RelPath::new(vec!["downloaded.txt".into()]);
        let entry = fs.stat(&rel).unwrap().unwrap();
        db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
            account_id: acct.clone(),
            file_id: gdrox_core::FileId("f-dl".into()),
            local_file_id: entry.fingerprint.local_file_id.clone(),
            agreed_parent_file_id: Some(gdrox_core::FileId("root".into())),
            agreed_drive_name: "downloaded.txt".into(),
            agreed_local_name: "downloaded.txt".into(),
            name_key: gdrox_core::name_key("downloaded.txt", &info.volume_rules),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: entry.fingerprint.size,
            mtime_nanos: entry.fingerprint.mtime_nanos,
        })
        .unwrap();

        let out = scan_local_cached_into_db(
            &acct,
            &db,
            &fs,
            &info,
            t0 + jiff::SignedDuration::from_secs(1),
            ScanMode::Dirty {
                baseline: &base.rows,
                paths: &[],
            },
        )
        .unwrap();
        let row = out
            .rows
            .iter()
            .find(|r| r.local_file_id == entry.fingerprint.local_file_id)
            .expect("fallback full scan must find the file");
        assert_eq!(row.disappeared_at, None);
        assert_eq!(row.rel_path, rel);
    }

    #[test]
    fn scan_local_cached_into_db_tracks_disappeared_at_and_clears_on_reappear() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let info = fs.probe(tmp.path()).unwrap();
        let db = gdrox_core::StateDb::open_in_memory().unwrap();
        let acct = gdrox_core::AccountId("acct-scan".into());
        seed_remote_sizes(&db, &acct, &[11]);

        let file_path = tmp.path().join("notes.txt");
        std::fs::write(&file_path, b"hello world").unwrap();
        let entry = fs
            .stat(&RelPath::new(vec!["notes.txt".into()]))
            .unwrap()
            .unwrap();

        let t0 = jiff::Timestamp::now();
        let out0 = scan_local_cached_into_db(&acct, &db, &fs, &info, t0, ScanMode::Full).unwrap();
        assert_eq!(out0.hashed, 1);
        assert_eq!(out0.cached, 0);

        // Register the file as synced so local disappearance triggers persisted disappeared_at.
        db.upsert_synced_node(&gdrox_core::db::SyncedNodeRow {
            account_id: acct.clone(),
            file_id: gdrox_core::FileId("f-notes".into()),
            local_file_id: entry.fingerprint.local_file_id.clone(),
            agreed_parent_file_id: Some(gdrox_core::FileId("root".into())),
            agreed_drive_name: "notes.txt".into(),
            agreed_local_name: "notes.txt".into(),
            name_key: gdrox_core::name_key("notes.txt", &info.volume_rules),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: out0.rows[0].sha256.clone(),
            content_md5: out0.rows[0].md5.clone(),
            revision_id: Some(gdrox_core::RevisionId("rev-1".into())),
            size: entry.fingerprint.size,
            mtime_nanos: entry.fingerprint.mtime_nanos,
        })
        .unwrap();

        // Unchanged second scan hits the hash cache.
        let out1 = scan_local_cached_into_db(&acct, &db, &fs, &info, t0, ScanMode::Full).unwrap();
        assert_eq!(out1.hashed, 0);
        assert_eq!(out1.cached, 1);

        // Move the file outside the sync root (simulating Trash/unmount) -> stamps disappeared_at=t1.
        let backup = tempfile::tempdir().unwrap();
        let moved_out = backup.path().join("notes.txt");
        std::fs::rename(&file_path, &moved_out).unwrap();
        let t1 = t0 + jiff::SignedDuration::from_secs(5);
        let out2 = scan_local_cached_into_db(&acct, &db, &fs, &info, t1, ScanMode::Full).unwrap();
        let missing = out2
            .rows
            .iter()
            .find(|r| r.local_file_id == entry.fingerprint.local_file_id)
            .expect("disappeared synced row must be returned for planner");
        assert_eq!(missing.disappeared_at, Some(t1));

        // A subsequent scan at t2 MUST preserve t1 so the 30s hold window advances instead of resetting.
        let t2 = t1 + jiff::SignedDuration::from_secs(15);
        let out3 = scan_local_cached_into_db(&acct, &db, &fs, &info, t2, ScanMode::Full).unwrap();
        let still_missing = out3
            .rows
            .iter()
            .find(|r| r.local_file_id == entry.fingerprint.local_file_id)
            .expect("still-disappeared row must remain tracked");
        assert_eq!(still_missing.disappeared_at, Some(t1));

        // Moving the same file back clears disappeared_at back to None in SQLite.
        std::fs::rename(&moved_out, &file_path).unwrap();
        let t3 = t2 + jiff::SignedDuration::from_secs(5);
        let out4 = scan_local_cached_into_db(&acct, &db, &fs, &info, t3, ScanMode::Full).unwrap();
        let restored = out4
            .rows
            .iter()
            .find(|r| r.local_file_id == entry.fingerprint.local_file_id)
            .expect("restored file must be present");
        assert_eq!(restored.disappeared_at, None);
        let stored = db
            .get_local_node_by_id(&acct, &entry.fingerprint.local_file_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.disappeared_at, None);
    }
}

fn copy_regular_file_nofollow(src: &Path, dst: &Path) -> Result<(), FsError> {
    let mut src_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(src)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                FsError::Unsupported("snapshot refuses to follow symlinks".into())
            } else {
                map_io_err(e)
            }
        })?;
    if !src_file
        .metadata()
        .map_err(map_io_err)?
        .file_type()
        .is_file()
    {
        return Err(FsError::Unsupported(
            "snapshot only supports regular files".into(),
        ));
    }
    let mut dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(map_io_err)?;
    if let Err(e) = std::io::copy(&mut src_file, &mut dst_file) {
        let _ = fs::remove_file(dst);
        return Err(map_io_err(e));
    }
    Ok(())
}

/// #276 on the real disk: a held package or folder is watched as a whole, and only real edits
/// bring it back.
#[cfg(test)]
mod held_edit_tests {
    use super::*;
    use gdrox_core::db::HeldItemRow;
    use gdrox_core::holding::held_stamp;
    use gdrox_core::{AccountId, FileId, LocalFs, StateDb, return_edited_held_items};

    struct Setup {
        tmp: tempfile::TempDir,
        fs: MacOsLocalFs,
        db: StateDb,
        acct: AccountId,
    }

    impl Setup {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
            Self {
                tmp,
                fs,
                db: StateDb::open_in_memory().unwrap(),
                acct: AccountId("a".into()),
            }
        }

        /// Holds `name` as the executor does for an item deleted on Drive.
        fn hold(&self, name: &str) -> Held {
            let rel = RelPath::new(vec![name.into()]);
            let held = self.fs.hold(&rel, OpId(7)).unwrap();
            let now = jiff::Timestamp::now();
            self.db
                .record_held_item(&HeldItemRow {
                    id: 0,
                    account_id: self.acct.clone(),
                    file_id: Some(FileId("f".into())),
                    original_rel_path: rel,
                    held_path: held.path.display().to_string(),
                    reason: "remote_deleted_or_excluded".into(),
                    reason_message: None,
                    size_bytes: 1,
                    held_at: now,
                    expires_at: now,
                    content_stamp: held_stamp(&self.fs, &held).unwrap(),
                })
                .unwrap();
            held
        }

        fn return_edited(&self) -> u64 {
            return_edited_held_items(
                &self.acct,
                false,
                jiff::Timestamp::now(),
                255,
                &self.db,
                &self.fs,
            )
            .unwrap()
        }
    }

    #[test]
    fn a_package_edited_in_holding_comes_back_whole() {
        let s = Setup::new();
        let pkg = s.tmp.path().join("Doc.pages");
        std::fs::create_dir_all(pkg.join("Data")).unwrap();
        std::fs::write(pkg.join("Index.zip"), b"v1").unwrap();
        std::fs::write(pkg.join("Data/img.png"), b"img").unwrap();
        let held = s.hold("Doc.pages");
        assert_eq!(s.return_edited(), 0, "unchanged stays held");

        std::fs::write(held.path.join("Index.zip"), b"v2 longer").unwrap();
        assert_eq!(s.return_edited(), 1);
        assert_eq!(std::fs::read(pkg.join("Index.zip")).unwrap(), b"v2 longer");
        assert_eq!(std::fs::read(pkg.join("Data/img.png")).unwrap(), b"img");
        assert!(s.db.list_held_items(&s.acct).unwrap().is_empty());
        assert_eq!(s.db.list_conflicts(&s.acct, Some("open")).unwrap().len(), 1);
    }

    #[test]
    fn finder_and_lock_files_in_a_held_folder_are_not_edits() {
        let s = Setup::new();
        let dir = s.tmp.path().join("Folder");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.docx"), b"A").unwrap();
        std::fs::write(dir.join("~$a.docx"), b"lock").unwrap();
        let held = s.hold("Folder");

        std::fs::write(held.path.join(".DS_Store"), b"finder").unwrap();
        std::fs::remove_file(held.path.join("~$a.docx")).unwrap();
        assert_eq!(s.return_edited(), 0);
        assert_eq!(s.db.list_held_items(&s.acct).unwrap().len(), 1);
        assert!(!dir.exists());
    }

    #[test]
    fn set_and_remove_detached_tag_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let dir = RelPath::new(vec!["Photos".into()]);
        fs.create_dir(&dir).unwrap();

        fs.set_tag(
            &dir,
            &ItemTag {
                key: "detached".into(),
                value: b"personal:d1:0102".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(
            fs.stat(&dir)
                .unwrap()
                .unwrap()
                .item_tag
                .as_ref()
                .map(|t| (t.key.as_str(), t.value.as_slice())),
            Some(("detached", b"personal:d1:0102".as_slice()))
        );

        fs.remove_tag(&dir, "detached").unwrap();
        assert!(fs.stat(&dir).unwrap().unwrap().item_tag.is_none());

        // Removing a missing attribute is idempotent (ENOATTR -> Ok).
        fs.remove_tag(&dir, "detached").unwrap();

        // Removing on a missing path returns NotFound.
        assert!(matches!(
            fs.remove_tag(&RelPath::new(vec!["DoesNotExist".into()]), "detached"),
            Err(FsError::NotFound)
        ));
    }

    #[test]
    fn make_durable_syncs_root_subdirs_staging_and_holding() {
        let tmp = tempfile::tempdir().unwrap();
        let fs = MacOsLocalFs::with_internal_dirs(tmp.path().to_path_buf()).unwrap();
        let sub = RelPath::new(vec!["Docs".into()]);
        fs.create_dir(&sub).unwrap();

        let staged = fs.open_staging(OpId(1)).unwrap();
        fs.write_staged(&staged, 0, b"payload").unwrap();
        fs.make_durable(&[DurableItem::Staged(staged.path.clone())])
            .unwrap();
        let file_rel = sub.join("note.txt");
        fs.create(&staged, &file_rel).unwrap();

        // Duplicate items in one call are deduplicated; root, subdir, staging and holding all sync.
        fs.make_durable(&[
            DurableItem::Dir(RelPath::root()),
            DurableItem::Dir(sub.clone()),
            DurableItem::Dir(sub),
            DurableItem::StagingDir,
            DurableItem::HoldingDir,
        ])
        .unwrap();

        assert_eq!(
            std::fs::read(tmp.path().join("Docs/note.txt")).unwrap(),
            b"payload"
        );
    }
}
