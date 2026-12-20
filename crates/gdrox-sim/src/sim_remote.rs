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
use std::sync::Mutex;

use gdrox_core::{
    ChangeEntry, ChangePage, ExportType, FOLDER_MIME_TYPE, FeedId, FileId, ItemPage, LocalFs,
    MetadataChange, PageToken, RemoteError, RemoteItem, RemoteProvider, Revision, RevisionId,
    SessionJournal, SharedDriveInfo, Staged, UploadRequest, UploadTarget, hash_bytes,
};
use jiff::Timestamp;

use crate::sim_fs::sha256_hex;

type UploadHook = Box<dyn FnOnce() + Send>;

#[derive(Debug, Clone)]
struct SimFileRecord {
    item: RemoteItem,
    revisions: HashMap<RevisionId, Vec<u8>>,
    revision_order: Vec<RevisionId>,
}

struct Inner {
    files: HashMap<FileId, SimFileRecord>,
    shared_drives: HashMap<FileId, SharedDriveInfo>,
    token_seq: u64,
    rev_seq: u64,
    next_error: Option<RemoteErrorKind>,
    /// Error returned by the next `changes()` call only, whatever calls come before it.
    next_changes_error: Option<RemoteErrorKind>,
    next_upload_error: Option<RemoteErrorKind>,
    /// Error returned by the next `revisions()` call only, whatever calls come before it.
    next_revisions_error: Option<RemoteErrorKind>,
    /// Error returned by the next `download()` call only, whatever calls come before it.
    next_download_error: Option<RemoteErrorKind>,
    /// Optional partial download limit (bytes per download call before returning a transient error).
    max_chunk_before_disconnect: Option<usize>,
    download_calls: u64,
    write_calls: u64,
    /// Optional hook fired right inside `upload()` before returning (to simulate mid-upload
    /// local edits or concurrent remote revisions!).
    next_upload_hook: Option<UploadHook>,
    /// Optional concurrent remote revision injected right BEFORE the next `UploadTarget::Update` commits.
    next_upload_race_rev: Option<(FileId, RevisionId, Vec<u8>)>,
    /// Queued changes per feed (`"mydrive"` or `"sd-<id>"`) served by `changes()`.
    queued_changes: HashMap<String, Vec<ChangeEntry>>,
    /// When set, `list()` reports `incompleteSearch = true` (Drive could not search everything).
    incomplete_listing: bool,
    /// MIME type sent with the last `UploadTarget::Update` (`None` = no update yet).
    last_update_mime: Option<Option<String>>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
            shared_drives: HashMap::new(),
            token_seq: 0,
            rev_seq: 100,
            next_error: None,
            next_changes_error: None,
            next_upload_error: None,
            next_revisions_error: None,
            next_download_error: None,
            max_chunk_before_disconnect: None,
            download_calls: 0,
            write_calls: 0,
            next_upload_hook: None,
            next_upload_race_rev: None,
            queued_changes: HashMap::new(),
            incomplete_listing: false,
            last_update_mime: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum RemoteErrorKind {
    AuthRevoked,
    RateLimited(Option<u64>),
    InvalidChangeToken,
    Transport(String),
    NotFound,
    /// Drive reports the account's storage is full.
    DiskFull,
    /// The call was cut short by a pause or preemption.
    Interrupted,
}

pub struct SimRemote {
    inner: Mutex<Inner>,
}

impl SimRemote {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn inject_next_error(&self, err: RemoteErrorKind) {
        self.inner.lock().unwrap().next_error = Some(err);
    }

    pub fn inject_next_changes_error(&self, err: RemoteErrorKind) {
        self.inner.lock().unwrap().next_changes_error = Some(err);
    }

    pub fn inject_next_upload_error(&self, err: RemoteErrorKind) {
        self.inner.lock().unwrap().next_upload_error = Some(err);
    }

    pub fn inject_next_revisions_error(&self, err: RemoteErrorKind) {
        self.inner.lock().unwrap().next_revisions_error = Some(err);
    }

    pub fn inject_next_download_error(&self, err: RemoteErrorKind) {
        self.inner.lock().unwrap().next_download_error = Some(err);
    }

    pub fn set_disconnect_after_bytes(&self, limit: Option<usize>) {
        self.inner.lock().unwrap().max_chunk_before_disconnect = limit;
    }

    pub fn set_next_upload_hook(&self, hook: impl FnOnce() + Send + 'static) {
        self.inner.lock().unwrap().next_upload_hook = Some(Box::new(hook));
    }

    pub fn inject_concurrent_revision_on_next_upload(
        &self,
        file_id: &str,
        rev_id: &str,
        bytes: Vec<u8>,
    ) {
        self.inner.lock().unwrap().next_upload_race_rev =
            Some((FileId(file_id.into()), RevisionId(rev_id.into()), bytes));
    }

    pub fn download_calls(&self) -> u64 {
        self.inner.lock().unwrap().download_calls
    }

    /// The MIME type the last update upload sent: `Some(None)` means it sent none.
    pub fn last_update_mime_type(&self) -> Option<Option<String>> {
        self.inner.lock().unwrap().last_update_mime.clone()
    }

    pub fn write_calls(&self) -> u64 {
        self.inner.lock().unwrap().write_calls
    }

    pub fn read_head_bytes(&self, id: &str) -> Option<Vec<u8>> {
        let g = self.inner.lock().unwrap();
        let rec = g.files.get(&FileId(id.into()))?;
        let rev = rec.item.head_revision_id.as_ref()?;
        rec.revisions.get(rev).cloned()
    }

    pub fn put_folder(
        &self,
        id: &str,
        parent: &str,
        name: &str,
        created_at: Timestamp,
    ) -> RemoteItem {
        let item = RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent.into())),
            name: name.into(),
            mime_type: FOLDER_MIME_TYPE.into(),
            size: None,
            sha256: None,
            md5: None,
            head_revision_id: None,
            version: Some(1),
            trashed: false,
            created_time: Some(created_at),
            modified_time: Some(created_at),
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        };
        self.inner.lock().unwrap().files.insert(
            item.id.clone(),
            SimFileRecord {
                item: item.clone(),
                revisions: HashMap::new(),
                revision_order: Vec::new(),
            },
        );
        item
    }

    /// Queues a change event on `feed` to be returned by the next `changes(feed, ...)` call.
    pub fn push_change(&self, feed: &FeedId, item: RemoteItem) {
        let key = match feed {
            FeedId::MyDrive => "mydrive".to_string(),
            FeedId::SharedDrive(id) => format!("sd-{id}"),
        };
        self.inner
            .lock()
            .unwrap()
            .queued_changes
            .entry(key)
            .or_default()
            .push(ChangeEntry {
                file_id: item.id.clone(),
                removed: item.trashed,
                item: Some(item),
            });
    }

    pub fn put_file(
        &self,
        id: &str,
        parent: &str,
        name: &str,
        rev_id: &str,
        bytes: Vec<u8>,
        created_at: Timestamp,
    ) -> RemoteItem {
        let sha = sha256_hex(&bytes);
        let size = bytes.len() as u64;
        let rev = RevisionId(rev_id.into());
        let item = RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent.into())),
            name: name.into(),
            mime_type: "application/octet-stream".into(),
            size: Some(size),
            sha256: Some(sha),
            md5: None,
            head_revision_id: Some(rev.clone()),
            version: Some(1),
            trashed: false,
            created_time: Some(created_at),
            modified_time: Some(created_at),
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        };
        let mut g = self.inner.lock().unwrap();
        let entry = g
            .files
            .entry(item.id.clone())
            .or_insert_with(|| SimFileRecord {
                item: item.clone(),
                revisions: HashMap::new(),
                revision_order: Vec::new(),
            });
        entry.item = item.clone();
        if !entry.revisions.contains_key(&rev) {
            entry.revision_order.push(rev.clone());
        }
        entry.revisions.insert(rev, bytes);
        item
    }

    /// Simulates an older Google Drive file that only exposes `md5Checksum` (no `sha256Checksum`).
    pub fn put_md5_only_file(
        &self,
        id: &str,
        parent: &str,
        name: &str,
        rev_id: &str,
        bytes: Vec<u8>,
        created_at: Timestamp,
    ) -> RemoteItem {
        let (size, _, md5) = gdrox_core::hash_bytes(&bytes);
        let rev = RevisionId(rev_id.into());
        let item = RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent.into())),
            name: name.into(),
            mime_type: "application/octet-stream".into(),
            size: Some(size),
            sha256: None,
            md5: Some(md5),
            head_revision_id: Some(rev.clone()),
            version: Some(1),
            trashed: false,
            created_time: Some(created_at),
            modified_time: Some(created_at),
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        };
        let mut g = self.inner.lock().unwrap();
        let entry = g
            .files
            .entry(item.id.clone())
            .or_insert_with(|| SimFileRecord {
                item: item.clone(),
                revisions: HashMap::new(),
                revision_order: Vec::new(),
            });
        entry.item = item.clone();
        if !entry.revisions.contains_key(&rev) {
            entry.revision_order.push(rev.clone());
        }
        entry.revisions.insert(rev, bytes);
        item
    }

    /// Simulates a Drive file that exposes no checksum at all, only its size.
    pub fn put_unhashed_file(
        &self,
        id: &str,
        parent: &str,
        name: &str,
        rev_id: &str,
        bytes: Vec<u8>,
        created_at: Timestamp,
    ) -> RemoteItem {
        self.put_md5_only_file(id, parent, name, rev_id, bytes, created_at);
        let mut g = self.inner.lock().unwrap();
        let rec = g.files.get_mut(&FileId(id.into())).unwrap();
        rec.item.md5 = None;
        rec.item.clone()
    }

    pub fn put_stub(
        &self,
        id: &str,
        parent_id: &str,
        name: &str,
        mime_type: &str,
        resource_key: Option<&str>,
        created_time: Timestamp,
    ) -> RemoteItem {
        let item = RemoteItem {
            id: FileId(id.into()),
            parent_id: Some(FileId(parent_id.into())),
            name: name.into(),
            mime_type: mime_type.into(),
            size: None,
            sha256: None,
            md5: None,
            head_revision_id: None,
            version: Some(1),
            trashed: false,
            created_time: Some(created_time),
            modified_time: Some(created_time),
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: resource_key.map(str::to_string),
            shortcut_target_id: None,
        };
        let mut g = self.inner.lock().unwrap();
        g.files.insert(
            item.id.clone(),
            SimFileRecord {
                item: item.clone(),
                revisions: HashMap::new(),
                revision_order: Vec::new(),
            },
        );
        item
    }

    /// Every stored revision body of every file, trashed files and superseded revisions
    /// included (what Drive's Trash and version history still hold).
    pub fn all_revision_contents(&self) -> Vec<Vec<u8>> {
        let g = self.inner.lock().unwrap();
        g.files
            .values()
            .flat_map(|r| r.revisions.values().cloned())
            .collect()
    }

    pub fn all_items(&self) -> Vec<RemoteItem> {
        self.inner
            .lock()
            .unwrap()
            .files
            .values()
            .map(|r| r.item.clone())
            .collect()
    }

    /// Registers a simulated Google Shared Drive returned by `list_shared_drives`.
    pub fn put_shared_drive(&self, id: &str, name: &str, created_time: Timestamp) {
        self.inner.lock().unwrap().shared_drives.insert(
            FileId(id.into()),
            SharedDriveInfo {
                id: FileId(id.into()),
                name: name.into(),
                created_time: Some(created_time),
                hidden: false,
            },
        );
    }

    /// Simulates account losing access to a Shared Drive.
    pub fn revoke_shared_drive(&self, id: &str) {
        self.inner
            .lock()
            .unwrap()
            .shared_drives
            .remove(&FileId(id.into()));
    }

    /// Makes `list()` report `incompleteSearch = true` until cleared.
    pub fn set_incomplete_listing(&self, incomplete: bool) {
        self.inner.lock().unwrap().incomplete_listing = incomplete;
    }

    /// Simulates an item being trashed remotely on Google Drive.
    pub fn mark_trashed_remotely(&self, id: &str) {
        if let Some(rec) = self.inner.lock().unwrap().files.get_mut(&FileId(id.into())) {
            rec.item.trashed = true;
        }
    }

    /// Simulates an item shared with the user by someone else: not owned, `canTrash = false`.
    pub fn mark_not_owned(&self, id: &str) {
        self.set_ownership(id, false, false);
    }

    /// Sets an item's `ownedByMe` and `capabilities.canTrash` as Drive reports them.
    pub fn set_ownership(&self, id: &str, owned_by_me: bool, can_trash: bool) {
        if let Some(rec) = self.inner.lock().unwrap().files.get_mut(&FileId(id.into())) {
            rec.item.owned_by_me = owned_by_me;
            rec.item.can_trash = can_trash;
        }
    }

    /// Enqueues a raw Drive `ChangeEntry` to be returned on the next `changes()` poll for `feed`.
    pub fn push_change_entry(&self, feed: &FeedId, entry: ChangeEntry) {
        let key = match feed {
            FeedId::MyDrive => "mydrive".to_string(),
            FeedId::SharedDrive(id) => format!("sd-{id}"),
        };
        self.inner
            .lock()
            .unwrap()
            .queued_changes
            .entry(key)
            .or_default()
            .push(entry);
    }

    fn take_injected_error(g: &mut Inner) -> Result<(), RemoteError> {
        match g.next_error.take() {
            Some(kind) => Err(Self::injected(kind)),
            None => Ok(()),
        }
    }

    fn injected(kind: RemoteErrorKind) -> RemoteError {
        match kind {
            RemoteErrorKind::AuthRevoked => RemoteError::AuthRevoked,
            RemoteErrorKind::RateLimited(retry_after_secs) => RemoteError::RateLimited {
                retry_after_secs,
                message: "injected rate limit".into(),
            },
            RemoteErrorKind::InvalidChangeToken => RemoteError::InvalidChangeToken,
            RemoteErrorKind::Transport(msg) => RemoteError::Transport(msg),
            RemoteErrorKind::NotFound => RemoteError::NotFound("injected".into()),
            RemoteErrorKind::DiskFull => RemoteError::DiskFull,
            RemoteErrorKind::Interrupted => RemoteError::Interrupted,
        }
    }
}

impl Default for SimRemote {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteProvider for SimRemote {
    async fn list_shared_drives(&self) -> Result<Vec<SharedDriveInfo>, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        let mut drives: Vec<SharedDriveInfo> = g.shared_drives.values().cloned().collect();
        drives.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(drives)
    }

    async fn start_token(&self, feed: &FeedId) -> Result<PageToken, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        g.token_seq += 1;
        let prefix = match feed {
            FeedId::MyDrive => "mydrive".to_string(),
            FeedId::SharedDrive(id) => format!("sd-{id}"),
        };
        Ok(PageToken(format!("{prefix}-tok-{}", g.token_seq)))
    }

    async fn changes(&self, feed: &FeedId, after: &PageToken) -> Result<ChangePage, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        if let Some(kind) = g.next_changes_error.take() {
            return Err(Self::injected(kind));
        }
        let key = match feed {
            FeedId::MyDrive => "mydrive".to_string(),
            FeedId::SharedDrive(id) => format!("sd-{id}"),
        };
        let changes = g.queued_changes.remove(&key).unwrap_or_default();
        Ok(ChangePage {
            changes,
            next_page_token: None,
            new_start_page_token: Some(after.clone()),
        })
    }

    async fn list(
        &self,
        feed: &FeedId,
        _page: Option<&PageToken>,
    ) -> Result<ItemPage, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        let items: Vec<RemoteItem> = match feed {
            FeedId::MyDrive => g
                .files
                .values()
                .filter(|r| !belongs_to_any_shared_drive(&g, &r.item))
                .map(|r| r.item.clone())
                .collect(),
            FeedId::SharedDrive(did) => {
                let target = FileId(did.clone());
                g.files
                    .values()
                    .filter(|r| belongs_to_shared_drive(&g, &r.item, &target))
                    .map(|r| r.item.clone())
                    .collect()
            }
        };
        Ok(ItemPage {
            items,
            next_page_token: None,
            incomplete_search: g.incomplete_listing,
        })
    }

    async fn metadata(&self, id: &FileId) -> Result<RemoteItem, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        g.files
            .get(id)
            .map(|r| r.item.clone())
            .ok_or_else(|| RemoteError::NotFound(id.0.clone()))
    }

    async fn revisions(&self, id: &FileId) -> Result<Vec<Revision>, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        if let Some(kind) = g.next_revisions_error.take() {
            return Err(Self::injected(kind));
        }
        let rec = g
            .files
            .get(id)
            .ok_or_else(|| RemoteError::NotFound(id.0.clone()))?;
        Ok(rec
            .revision_order
            .iter()
            .filter_map(|rev_id| {
                let bytes = rec.revisions.get(rev_id)?;
                Some(Revision {
                    id: rev_id.clone(),
                    modified_time: rec.item.modified_time,
                    size: Some(bytes.len() as u64),
                    md5: None,
                    keep_forever: false,
                })
            })
            .collect())
    }

    async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        Ok((0..count)
            .map(|i| {
                g.token_seq += 1;
                FileId(format!("sim-id-{}-{i}", g.token_seq))
            })
            .collect())
    }

    async fn create_folder(
        &self,
        reserved_id: &FileId,
        parent_id: &FileId,
        name: &str,
    ) -> Result<RemoteItem, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        g.write_calls += 1;
        if g.files.contains_key(reserved_id) {
            return Err(RemoteError::Conflict(format!(
                "folder '{}' already exists",
                reserved_id.0
            )));
        }
        let now = Timestamp::now();
        let item = RemoteItem {
            id: reserved_id.clone(),
            parent_id: Some(parent_id.clone()),
            name: name.to_string(),
            mime_type: FOLDER_MIME_TYPE.into(),
            size: None,
            sha256: None,
            md5: None,
            head_revision_id: None,
            version: Some(1),
            trashed: false,
            created_time: Some(now),
            modified_time: Some(now),
            can_trash: true,
            can_edit: true,
            owned_by_me: true,
            resource_key: None,
            shortcut_target_id: None,
        };
        g.files.insert(
            reserved_id.clone(),
            SimFileRecord {
                item: item.clone(),
                revisions: HashMap::new(),
                revision_order: Vec::new(),
            },
        );
        Ok(item)
    }

    async fn download(
        &self,
        id: &FileId,
        rev: &RevisionId,
        offset: u64,
        fs: &dyn LocalFs,
        to: &Staged,
    ) -> Result<u64, RemoteError> {
        let (slice, disconnect_after) = {
            let mut g = self.inner.lock().unwrap();
            Self::take_injected_error(&mut g)?;
            if let Some(kind) = g.next_download_error.take() {
                return Err(Self::injected(kind));
            }
            g.download_calls += 1;
            let rec = g
                .files
                .get(id)
                .ok_or_else(|| RemoteError::NotFound(id.0.clone()))?;
            let bytes = rec
                .revisions
                .get(rev)
                .ok_or_else(|| RemoteError::NotFound(format!("{}/{}", id.0, rev.0)))?;
            let start = (offset as usize).min(bytes.len());
            (
                bytes[start..].to_vec(),
                g.max_chunk_before_disconnect.take(),
            )
        };

        if let Some(limit) = disconnect_after
            && limit < slice.len()
        {
            fs.write_staged(to, offset, &slice[..limit])
                .map_err(|e| RemoteError::Transport(e.to_string()))?;
            return Err(RemoteError::Transient {
                status: 503,
                message: "injected mid-stream disconnect".into(),
            });
        }

        fs.write_staged(to, offset, &slice)
            .map_err(RemoteError::from_local_write)?;
        Ok(slice.len() as u64)
    }

    async fn upload(
        &self,
        req: &UploadRequest,
        fs: &dyn LocalFs,
        resume: Option<&gdrox_core::UploadSession>,
        journal: &dyn SessionJournal,
    ) -> Result<RemoteItem, RemoteError> {
        if resume.is_none() {
            let _ = journal.save_session(&gdrox_core::UploadSession {
                session_uri: "https://sim.upload.example/resumable?upload_id=sim-session".into(),
                uploaded_bytes: 0,
            });
        }
        if let Some(kind) = self.inner.lock().unwrap().next_upload_error.take() {
            return Err(Self::injected(kind));
        }
        // Read snapshot bytes via LocalFs (mirrors chunked streaming on real DriveProvider).
        let mut bytes = Vec::with_capacity(req.size as usize);
        let mut offset = 0u64;
        while offset < req.size {
            let chunk = fs
                .read_snapshot_range(&req.snapshot, offset, 262_144)
                .map_err(|e| RemoteError::Transport(e.to_string()))?;
            if chunk.is_empty() {
                break;
            }
            offset += chunk.len() as u64;
            bytes.extend_from_slice(&chunk);
        }

        // Fire optional mid-upload hook (e.g., edit local file on disk while upload is in flight).
        let hook = self.inner.lock().unwrap().next_upload_hook.take();
        if let Some(h) = hook {
            h();
        }

        let (size, sha256, md5) = hash_bytes(&bytes);
        let now = Timestamp::now();
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        g.write_calls += 1;

        match &req.target {
            UploadTarget::Create {
                reserved_id,
                parent_id,
                name,
                mime_type,
            } => {
                if g.files.contains_key(reserved_id) {
                    return Err(RemoteError::Conflict(format!(
                        "file '{}' already exists (409)",
                        reserved_id.0
                    )));
                }
                g.rev_seq += 1;
                let rev = RevisionId(format!("rev-{}", g.rev_seq));
                let item = RemoteItem {
                    id: reserved_id.clone(),
                    parent_id: Some(parent_id.clone()),
                    name: name.clone(),
                    mime_type: mime_type
                        .clone()
                        .unwrap_or_else(|| "application/octet-stream".into()),
                    size: Some(size),
                    sha256: Some(sha256),
                    md5: Some(md5),
                    head_revision_id: Some(rev.clone()),
                    version: Some(1),
                    trashed: false,
                    created_time: Some(now),
                    modified_time: Some(now),
                    can_trash: true,
                    can_edit: true,
                    owned_by_me: true,
                    resource_key: None,
                    shortcut_target_id: None,
                };
                g.files.insert(
                    reserved_id.clone(),
                    SimFileRecord {
                        item: item.clone(),
                        revisions: HashMap::from([(rev.clone(), bytes)]),
                        revision_order: vec![rev],
                    },
                );
                Ok(item)
            }
            UploadTarget::Update {
                file_id, mime_type, ..
            } => {
                g.last_update_mime = Some(mime_type.clone());
                // Optional race injection: insert an intermediate concurrent revision right before our upload lands!
                let race_rev = g.next_upload_race_rev.take();
                g.rev_seq += 1;
                let rev = RevisionId(format!("rev-{}", g.rev_seq));

                let rec = g
                    .files
                    .get_mut(file_id)
                    .ok_or_else(|| RemoteError::NotFound(file_id.0.clone()))?;
                if let Some((rfid, rrev, rbytes)) = race_rev
                    && rfid == *file_id
                {
                    rec.revision_order.push(rrev.clone());
                    rec.revisions.insert(rrev, rbytes);
                }

                rec.item.size = Some(size);
                rec.item.sha256 = Some(sha256);
                rec.item.md5 = Some(md5);
                rec.item.head_revision_id = Some(rev.clone());
                rec.item.version = Some(rec.item.version.unwrap_or(1) + 1);
                rec.item.modified_time = Some(now);
                rec.revision_order.push(rev.clone());
                rec.revisions.insert(rev, bytes);
                Ok(rec.item.clone())
            }
        }
    }

    async fn update_metadata(
        &self,
        id: &FileId,
        change: &MetadataChange,
    ) -> Result<RemoteItem, RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        g.write_calls += 1;
        let rec = g
            .files
            .get_mut(id)
            .ok_or_else(|| RemoteError::NotFound(id.0.clone()))?;
        if let Some(ref n) = change.name {
            rec.item.name = n.clone();
        }
        if let Some(ref add) = change.add_parent {
            rec.item.parent_id = Some(add.clone());
        }
        rec.item.version = Some(rec.item.version.unwrap_or(1) + 1);
        Ok(rec.item.clone())
    }

    async fn export(
        &self,
        _id: &FileId,
        _kind: ExportType,
        _fs: &dyn LocalFs,
        _to: &Staged,
    ) -> Result<u64, RemoteError> {
        Err(RemoteError::PermissionDenied(
            "not implemented in sim".into(),
        ))
    }

    async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), RemoteError> {
        let mut g = self.inner.lock().unwrap();
        Self::take_injected_error(&mut g)?;
        let Some(rec) = g.files.get_mut(id) else {
            return Err(RemoteError::NotFound(id.0.clone()));
        };
        if !rec.item.owned_by_me && !rec.item.can_trash {
            return Err(RemoteError::PermissionDenied(format!(
                "cannot trash non-owned item {}",
                id.0
            )));
        }
        rec.item.trashed = trashed;
        g.write_calls += 1;
        Ok(())
    }
}

fn belongs_to_shared_drive(g: &Inner, item: &RemoteItem, target: &FileId) -> bool {
    let mut cur = item.parent_id.as_ref();
    let mut guard = 0usize;
    while let Some(pid) = cur {
        if pid == target {
            return true;
        }
        if guard > 128 {
            break;
        }
        cur = g.files.get(pid).and_then(|r| r.item.parent_id.as_ref());
        guard += 1;
    }
    false
}

fn belongs_to_any_shared_drive(g: &Inner, item: &RemoteItem) -> bool {
    if g.shared_drives.is_empty() {
        return false;
    }
    let mut cur = item.parent_id.as_ref();
    let mut guard = 0usize;
    while let Some(pid) = cur {
        if g.shared_drives.contains_key(pid) {
            return true;
        }
        if guard > 128 {
            break;
        }
        cur = g.files.get(pid).and_then(|r| r.item.parent_id.as_ref());
        guard += 1;
    }
    false
}
