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

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::safety::PurgePermit;
use crate::types::*;

#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("authentication revoked or expired (invalid_grant)")]
    AuthRevoked,
    #[error("rate limited (retry after {retry_after_secs:?}s): {message}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },
    #[error("change token invalid or expired")]
    InvalidChangeToken,
    #[error("resource already exists (409 conflict): {0}")]
    Conflict(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("storage quota exceeded")]
    StorageQuotaExceeded,
    #[error("transient error ({status}): {message}")]
    Transient { status: u16, message: String },
    /// A 4xx answer that will fail the same way however often it is retried (#176).
    #[error("request rejected ({status}): {message}")]
    Rejected { status: u16, message: String },
    /// The document is over Drive's `files.export` size limit; it can only be opened in the
    /// browser (#194).
    #[error("too large to export (exportSizeLimitExceeded): {0}")]
    ExportTooLarge(String),
    #[error("network or I/O error: {0}")]
    Transport(String),
    #[error("operation interrupted")]
    Interrupted,
    #[error("local disk full")]
    DiskFull,
}

impl RemoteError {
    /// Maps a failed write of downloaded bytes to disk, keeping a full disk recognisable so the
    /// agent pauses with `disk_full_paused` instead of retrying (#122).
    pub fn from_local_write(e: FsError) -> Self {
        match e {
            FsError::DiskFull => Self::DiskFull,
            other => Self::Transport(other.to_string()),
        }
    }
}

#[derive(Debug, Error)]
pub enum FsError {
    #[error("already exists")]
    AlreadyExists,
    #[error("not found")]
    NotFound,
    #[error("disk full")]
    DiskFull,
    #[error("permission denied")]
    PermissionDenied,
    #[error("file busy or file coordination timed out")]
    Busy,
    #[error("unsupported filesystem: {0}")]
    Unsupported(String),
    #[error("I/O error: {0}")]
    Io(String),
}

#[derive(Debug, Error)]
pub enum HostError {
    #[error("secret not found")]
    SecretNotFound,
    #[error("disallowed URL: {0}")]
    DisallowedUrl(String),
    #[error("socket path exceeds platform limit ({len} > {max}): {path}")]
    SocketPathTooLong {
        path: String,
        len: usize,
        max: usize,
    },
    #[error("host error: {0}")]
    Other(String),
}

/// Callback allowing [`RemoteProvider::upload`] to persist a resumable upload session
/// before sending bytes.
pub trait SessionJournal: Send + Sync {
    fn save_session(&self, session: &UploadSession) -> Result<(), RemoteError>;
}

/// The parent folder of `path` inside the sync root (`RelPath::root()` for top-level items).
pub(crate) fn parent_dir_item(path: &RelPath) -> DurableItem {
    DurableItem::Dir(path.parent().unwrap_or_else(RelPath::root))
}

/// Every ancestor folder of `path` inside the sync root, from root down to `path.parent()`.
/// Used after `restore`, which may create missing intermediate directories.
pub(crate) fn ancestor_dir_items(path: &RelPath) -> Vec<DurableItem> {
    let segs = path.segments();
    let parent_len = segs.len().saturating_sub(1);
    (0..=parent_len)
        .map(|len| DurableItem::Dir(RelPath::new(segs[..len].to_vec())))
        .collect()
}

/// Storage-provider test seam wrapping the Google Drive API v3 client + quota governor.
///
/// Intentionally exposes NO permanent delete (`files.delete` or `emptyTrash`).
#[allow(async_fn_in_trait)]
pub trait RemoteProvider: Send + Sync {
    async fn list_shared_drives(&self) -> Result<Vec<SharedDriveInfo>, RemoteError> {
        Ok(Vec::new())
    }
    async fn start_token(&self, feed: &FeedId) -> Result<PageToken, RemoteError>;
    async fn changes(&self, feed: &FeedId, after: &PageToken) -> Result<ChangePage, RemoteError>;
    async fn list(&self, feed: &FeedId, page: Option<&PageToken>) -> Result<ItemPage, RemoteError>;
    async fn metadata(&self, id: &FileId) -> Result<RemoteItem, RemoteError>;
    async fn revisions(&self, id: &FileId) -> Result<Vec<Revision>, RemoteError>;
    async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, RemoteError>;
    async fn create_folder(
        &self,
        reserved_id: &FileId,
        parent_id: &FileId,
        name: &str,
    ) -> Result<RemoteItem, RemoteError>;
    async fn download(
        &self,
        id: &FileId,
        rev: &RevisionId,
        offset: u64,
        fs: &dyn LocalFs,
        to: &Staged,
    ) -> Result<u64, RemoteError>;
    async fn upload(
        &self,
        req: &UploadRequest,
        fs: &dyn LocalFs,
        resume: Option<&UploadSession>,
        journal: &dyn SessionJournal,
    ) -> Result<RemoteItem, RemoteError>;
    async fn update_metadata(
        &self,
        id: &FileId,
        change: &MetadataChange,
    ) -> Result<RemoteItem, RemoteError>;
    async fn export(
        &self,
        id: &FileId,
        kind: ExportType,
        fs: &dyn LocalFs,
        to: &Staged,
    ) -> Result<u64, RemoteError>;
    async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), RemoteError>;
}

/// Platform filesystem abstraction written in terms of durability and atomicity guarantees.
pub trait LocalFs: Send + Sync {
    fn probe(&self, root: &Path) -> Result<RootInfo, FsError>;
    /// Bytes free for new files on the sync root's volume (unlimited unless the platform says).
    fn available_bytes(&self) -> Result<u64, FsError> {
        Ok(u64::MAX)
    }
    fn scan(&self, dir: &RelPath, depth: Depth) -> Result<Scan, FsError>;
    fn stat(&self, path: &RelPath) -> Result<Option<Entry>, FsError>;
    fn open_staging(&self, op: OpId) -> Result<Staged, FsError>;
    fn write_staged(&self, staged: &Staged, offset: u64, data: &[u8]) -> Result<(), FsError>;
    fn staged_len(&self, staged: &Staged) -> Result<u64, FsError>;
    /// Computes `(size, sha256_hex, md5_hex)` of a staged file in a single streaming pass.
    fn hash_staged(&self, staged: &Staged) -> Result<(u64, String, String), FsError>;
    /// Computes `(size, sha256_hex, md5_hex)` of a held file (used to detect swap races).
    fn hash_held(&self, held: &Held) -> Result<(u64, String, String), FsError>;
    /// Lists what a held item contains, with paths under its original location: a held folder's
    /// descendants, or the held file itself. `complete` is false if anything could not be read.
    fn scan_held(&self, held: &Held) -> Result<Scan, FsError>;
    /// Carries over platform metadata (e.g. xattrs/Finder tags) from `copy_from` and sets mtime.
    fn prepare_staged_metadata(
        &self,
        staged: &Staged,
        copy_from: Option<&RelPath>,
        mtime_nanos: Option<i128>,
    ) -> Result<(), FsError>;
    /// Discards an incomplete/unused temporary staging file (never touches user data).
    fn discard_staged(&self, staged: &Staged) -> Result<(), FsError>;
    fn snapshot(&self, path: &RelPath, op: OpId) -> Result<Snapshot, FsError>;
    /// Computes `(size, sha256_hex, md5_hex)` of a snapshot file in a single streaming pass.
    fn hash_snapshot(&self, snapshot: &Snapshot) -> Result<(u64, String, String), FsError>;
    /// Reads up to `max_len` bytes starting at `offset` from a snapshot (used for 256 KiB chunked uploads).
    fn read_snapshot_range(
        &self,
        snapshot: &Snapshot,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, FsError>;
    /// Reads up to `max_len` bytes from the start of a regular file in the sync root, for the
    /// ransomware guard's look at content about to be re-uploaded (#187).
    fn read_head(&self, path: &RelPath, max_len: usize) -> Result<Vec<u8>, FsError> {
        let _ = (path, max_len);
        Err(FsError::Unsupported("read_head".into()))
    }
    /// Removes a temporary upload snapshot once upload completes or is aborted.
    fn discard_snapshot(&self, snapshot: &Snapshot) -> Result<(), FsError>;
    fn create(&self, staged: &Staged, to: &RelPath) -> Result<Installed, FsError>;
    fn create_dir(&self, path: &RelPath) -> Result<Installed, FsError>;
    fn remove_empty_dir(&self, path: &RelPath) -> Result<(), FsError>;
    /// Swaps `staged` onto `to` if `to` still matches `expected`, keeping the old version. Once
    /// the swap has happened this returns `Done`, never `Err`: if the old version can't be moved
    /// into the holding area, `displaced.path` is the staged path, where the swap left it (#311).
    fn replace(
        &self,
        staged: &Staged,
        to: &RelPath,
        expected: &Fingerprint,
    ) -> Result<Replaced, FsError>;
    fn rename(&self, from: &RelPath, to: &RelPath, expected: &Fingerprint) -> Result<(), FsError>;
    fn hold(&self, path: &RelPath, op: OpId) -> Result<Held, FsError>;
    fn restore(&self, held: &Held, to: &RelPath) -> Result<(), FsError>;
    /// Where `hold(_, op)` put its item, if it is still there: crash recovery records a hold
    /// whose database write was lost (#188).
    fn held_at(&self, op: OpId) -> Option<std::path::PathBuf> {
        let _ = op;
        None
    }
    fn purge(&self, held: &Held, permit: PurgePermit) -> Result<(), FsError>;
    fn set_tag(&self, path: &RelPath, tag: &ItemTag) -> Result<(), FsError>;
    fn remove_tag(&self, path: &RelPath, key: &str) -> Result<(), FsError>;
    fn make_durable(&self, items: &[DurableItem]) -> Result<(), FsError>;
}

pub trait Watcher: Send + Sync {
    fn next_event(&mut self) -> Option<WatchEvent>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostConditions {
    pub network_online: bool,
    pub network_metered: bool,
    pub on_battery: bool,
}

/// Platform host integration: secret storage, directories, URL opening, and power/network state.
pub trait Host: Send + Sync {
    fn get_secret(&self, profile: &ProfileId, key: &str) -> Result<Option<String>, HostError>;
    fn set_secret(&self, profile: &ProfileId, key: &str, value: &str) -> Result<(), HostError>;
    fn delete_secret(&self, profile: &ProfileId, key: &str) -> Result<(), HostError>;
    /// Names of the profile's stored secrets (no values, so the OS never prompts for access).
    fn list_secret_keys(&self, _profile: &ProfileId) -> Result<Vec<String>, HostError> {
        Ok(Vec::new())
    }
    fn data_dir(&self) -> Result<PathBuf, HostError>;
    fn socket_path(&self, profile: &ProfileId) -> Result<PathBuf, HostError>;
    fn open_google_url(&self, url: &str) -> Result<(), HostError>;
    fn conditions(&self) -> HostConditions;
}
