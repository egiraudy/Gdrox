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

//! Production [`RemoteProvider`] implementation wrapping [`DriveClient`] + [`QuotaGovernor`].
//!
//! Exposes full read and write operations (`start_token`, `changes`, flat `list`, `metadata`,
//! `revisions`, revision-pinned resumable `download`, `export`, resumable `upload`, folder
//! creation, metadata updates, `copy`, and `set_trashed`). Never exposes permanent deletion
//! (`files.delete` / `emptyTrash`).

use std::sync::Arc;

use gdrox_core::{
    ChangeEntry, ChangePage, ExportType, FOLDER_MIME_TYPE, FeedId, FileId, ItemPage, LocalFs,
    MetadataChange, PageToken, RemoteError, RemoteItem, RemoteProvider, Revision, RevisionId,
    SessionJournal, SharedDriveInfo, Staged, UploadRequest, UploadSession,
};
use jiff::Timestamp;
use serde::Deserialize;

use crate::client::{DriveClient, FILE_FIELDS, RawFile, ResumableChunkOutcome};
use crate::quota::{PriorityLane, QuotaGovernor};

/// Resumable upload chunk granularity (8 * 256 KiB = 2 MiB; Google Drive requires multiples of 256 KiB).
const RESUMABLE_CHUNK_BYTES: usize = 8 * 256 * 1024;

/// Resumable chunk size: about one second of the upload cap, in 256 KiB steps (Drive's unit),
/// between 256 KiB and 2 MiB. A full 2 MiB chunk at a 64 KiB/s cap waited 32 s before sending
/// anything and looked stalled (#197).
/// Drive-level changes carry no file, so they used to be dropped unseen.
fn raw_changes_include_drive(changes: &[crate::client::RawChange]) -> bool {
    changes
        .iter()
        .any(|c| c.change_type.as_deref() == Some("drive"))
}

fn resumable_chunk_bytes(upload_cap: Option<u64>) -> usize {
    const STEP: usize = 256 * 1024;
    match upload_cap {
        None => RESUMABLE_CHUNK_BYTES,
        Some(cap) => ((cap as usize / STEP) * STEP).clamp(STEP, RESUMABLE_CHUNK_BYTES),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFileListResponse {
    next_page_token: Option<String>,
    incomplete_search: Option<bool>,
    #[serde(default)]
    files: Vec<RawFile>,
}

fn raw_file_to_remote_item(f: RawFile) -> RemoteItem {
    RemoteItem {
        id: FileId(f.id),
        parent_id: f.parents.and_then(|mut p| {
            if p.is_empty() {
                None
            } else {
                Some(FileId(p.remove(0)))
            }
        }),
        name: f.name.unwrap_or_default(),
        mime_type: f.mime_type.unwrap_or_default(),
        size: f.size.and_then(|s| s.parse::<u64>().ok()),
        sha256: f.sha256_checksum,
        md5: f.md5_checksum,
        head_revision_id: f.head_revision_id.map(RevisionId),
        version: f.version.and_then(|v| v.parse::<i64>().ok()),
        trashed: f.trashed.unwrap_or(false),
        created_time: f
            .created_time
            .as_deref()
            .and_then(|s| s.parse::<Timestamp>().ok()),
        modified_time: f
            .modified_time
            .as_deref()
            .and_then(|s| s.parse::<Timestamp>().ok()),
        can_trash: f
            .capabilities
            .as_ref()
            .and_then(|c| c.can_trash)
            .unwrap_or(false),
        can_edit: f
            .capabilities
            .as_ref()
            .and_then(|c| c.can_edit)
            .unwrap_or(false),
        owned_by_me: f.owned_by_me.unwrap_or(false),
        resource_key: f.resource_key,
        shortcut_target_id: f.shortcut_details.and_then(|s| s.target_id).map(FileId),
    }
}

pub struct DriveProvider {
    client: Arc<DriveClient>,
    governor: Arc<QuotaGovernor>,
    /// Set when a change page reports `changeType == "drive"` (a Shared Drive added, renamed
    /// or removed for this account); see [`Self::take_drives_changed`] (#197).
    drives_changed: std::sync::atomic::AtomicBool,
}

impl DriveProvider {
    pub fn new(client: Arc<DriveClient>, governor: Arc<QuotaGovernor>) -> Self {
        Self {
            client,
            governor,
            drives_changed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether a Shared Drive changed since the last call, so discovery can run now instead of
    /// at its 15-minute mark. Clears the flag.
    pub fn take_drives_changed(&self) -> bool {
        self.drives_changed
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Sends one resumable chunk. Throttling and transient failures are retried after a back-off
    /// and an offset query; every request takes quota units first, a 429 holds every lane, and
    /// a fatal offset-query error (session gone, auth revoked) ends the upload (#150).
    async fn send_chunk(
        &self,
        session_uri: &str,
        offset: u64,
        total: u64,
        chunk: &[u8],
        lane: PriorityLane,
    ) -> Result<ResumableChunkOutcome, RemoteError> {
        let cost = self.governor.config.cost_write;
        let mut attempt = 0u32;
        loop {
            self.governor.acquire_units(cost, lane).await;
            match self
                .client
                .upload_resumable_chunk(session_uri, offset, total, chunk.to_vec())
                .await
            {
                Ok(ResumableChunkOutcome::Complete(raw)) => {
                    self.governor.on_success();
                    return Ok(ResumableChunkOutcome::Complete(raw));
                }
                Ok(ResumableChunkOutcome::Incomplete { next_offset }) => {
                    if let Some(advanced) = advance_resumable_offset(offset, next_offset) {
                        self.governor.on_success();
                        return Ok(ResumableChunkOutcome::Incomplete {
                            next_offset: advanced,
                        });
                    }
                    // Drive returned 308 without a Range header (or no forward progress):
                    // NEVER skip uncommitted bytes — retry the chunk after backoff.
                    if attempt >= 4 {
                        return Err(RemoteError::Transient {
                            status: 308,
                            message: format!(
                                "resumable upload made no forward progress at offset {offset} (server reported {next_offset})"
                            ),
                        });
                    }
                    tokio::time::sleep(QuotaGovernor::retry_backoff(attempt, None)).await;
                    attempt += 1;
                }
                Err(err) if is_retryable(&err) => {
                    let retry_after = match &err {
                        RemoteError::RateLimited {
                            retry_after_secs, ..
                        } => {
                            self.governor.on_throttled();
                            *retry_after_secs
                        }
                        _ => None,
                    };
                    if attempt >= 4 {
                        return Err(err);
                    }
                    let delay = QuotaGovernor::retry_backoff(attempt, retry_after);
                    if matches!(err, RemoteError::RateLimited { .. }) {
                        self.governor.note_rate_limited(delay);
                    }
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    self.governor.acquire_units(cost, lane).await;
                    match self
                        .client
                        .query_resumable_upload_offset(session_uri, total)
                        .await
                    {
                        Ok(ResumableChunkOutcome::Complete(raw)) => {
                            return Ok(ResumableChunkOutcome::Complete(raw));
                        }
                        Ok(ResumableChunkOutcome::Incomplete { next_offset })
                            if next_offset > offset =>
                        {
                            return Ok(ResumableChunkOutcome::Incomplete { next_offset });
                        }
                        Ok(_) => {}
                        Err(e) if is_retryable(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// See [`DriveClient::replace_credentials`].
    pub async fn replace_credentials(&self, credentials: crate::oauth::DriveCredentials) {
        self.client.replace_credentials(credentials).await;
    }

    pub fn governor(&self) -> &QuotaGovernor {
        &self.governor
    }

    /// Resolves the canonical Drive file ID of the user's `My Drive` root folder (`root`).
    pub async fn resolve_my_drive_root_id(&self) -> Result<FileId, RemoteError> {
        let meta = self
            .governor
            .run_with_retry(
                self.governor.config.cost_metadata,
                PriorityLane::UserInitiated,
                5,
                || self.client.get_metadata("root"),
            )
            .await?;
        Ok(FileId(meta.id))
    }

    /// Lists non-trashed top-level folders directly inside `My Drive` (for folder selection UI/CLI).
    pub async fn list_top_level_folders(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        let query =
            format!("'root' in parents and mimeType = '{FOLDER_MIME_TYPE}' and trashed = false");
        let files = read_all_file_pages(|pt| {
            let query = &query;
            async move {
                self.governor
                    .run_with_retry(
                        self.governor.config.cost_list_or_changes,
                        PriorityLane::UserInitiated,
                        5,
                        || {
                            self.client
                                .list_files_raw(query, pt.as_deref(), FILE_FIELDS)
                        },
                    )
                    .await
            }
        })
        .await?;
        Ok(files.into_iter().map(raw_file_to_remote_item).collect())
    }
}

impl RemoteProvider for DriveProvider {
    async fn list_shared_drives(&self) -> Result<Vec<SharedDriveInfo>, RemoteError> {
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let pt = page_token.clone();
            let resp = self
                .governor
                .run_with_retry(
                    self.governor.config.cost_list_or_changes,
                    PriorityLane::UserInitiated,
                    5,
                    || self.client.list_shared_drives(pt.as_deref()),
                )
                .await?;
            for d in resp.drives {
                all.push(SharedDriveInfo {
                    id: FileId(d.id),
                    name: d.name,
                    created_time: d
                        .created_time
                        .as_deref()
                        .and_then(|s| s.parse::<Timestamp>().ok()),
                    hidden: d.hidden.unwrap_or(false),
                });
            }
            if let Some(next) = resp.next_page_token {
                page_token = Some(next);
            } else {
                break;
            }
        }
        Ok(all)
    }

    async fn start_token(&self, feed: &FeedId) -> Result<PageToken, RemoteError> {
        let drive_id = feed.shared_drive_id();
        let tok = self
            .governor
            .run_with_retry(
                self.governor.config.cost_list_or_changes,
                PriorityLane::ChangePolling,
                5,
                || self.client.get_start_page_token_for_drive(drive_id),
            )
            .await?;
        Ok(PageToken(tok))
    }

    async fn changes(&self, feed: &FeedId, after: &PageToken) -> Result<ChangePage, RemoteError> {
        let drive_id = feed.shared_drive_id();
        let raw = self
            .governor
            .run_with_retry(
                self.governor.config.cost_list_or_changes,
                PriorityLane::ChangePolling,
                5,
                || self.client.list_changes_for_drive(&after.0, drive_id),
            )
            .await?;

        if raw_changes_include_drive(&raw.changes) {
            self.drives_changed
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let changes = raw
            .changes
            .into_iter()
            .filter_map(|c| {
                let id = c
                    .file_id
                    .or_else(|| c.file.as_ref().map(|f| f.id.clone()))?;
                Some(ChangeEntry {
                    file_id: FileId(id),
                    removed: c.removed.unwrap_or(false),
                    item: c.file.map(raw_file_to_remote_item),
                })
            })
            .collect();

        Ok(ChangePage {
            changes,
            next_page_token: raw.next_page_token.map(PageToken),
            new_start_page_token: raw.new_start_page_token.map(PageToken),
        })
    }

    async fn list(&self, feed: &FeedId, page: Option<&PageToken>) -> Result<ItemPage, RemoteError> {
        let page_tok = page.map(|p| p.0.as_str());
        let drive_id = feed.shared_drive_id();
        let resp: RawFileListResponse = self
            .governor
            .run_with_retry(
                self.governor.config.cost_list_or_changes,
                PriorityLane::BulkTransfers,
                5,
                || {
                    self.client.list_files_raw_in_drive(
                        "trashed = false",
                        page_tok,
                        FILE_FIELDS,
                        drive_id,
                    )
                },
            )
            .await?;

        Ok(ItemPage {
            items: resp
                .files
                .into_iter()
                .map(raw_file_to_remote_item)
                .collect(),
            next_page_token: resp.next_page_token.map(PageToken),
            incomplete_search: resp.incomplete_search.unwrap_or(false),
        })
    }

    async fn metadata(&self, id: &FileId) -> Result<RemoteItem, RemoteError> {
        let raw = self
            .governor
            .run_with_retry(
                self.governor.config.cost_metadata,
                PriorityLane::MetadataWrites,
                5,
                || self.client.get_metadata(&id.0),
            )
            .await?;
        Ok(raw_file_to_remote_item(raw))
    }

    async fn revisions(&self, id: &FileId) -> Result<Vec<Revision>, RemoteError> {
        let raw = read_all_revision_pages(|pt| async move {
            self.governor
                .run_with_retry(
                    self.governor.config.cost_metadata,
                    PriorityLane::MetadataWrites,
                    5,
                    || self.client.list_revisions(&id.0, pt.as_deref()),
                )
                .await
        })
        .await?;
        Ok(raw
            .into_iter()
            .map(|r| Revision {
                id: RevisionId(r.id),
                modified_time: r
                    .modified_time
                    .as_deref()
                    .and_then(|s| s.parse::<Timestamp>().ok()),
                size: r.size.and_then(|s| s.parse::<u64>().ok()),
                md5: r.md5_checksum,
                keep_forever: r.keep_forever.unwrap_or(false),
            })
            .collect())
    }

    async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, RemoteError> {
        let ids = self
            .governor
            .run_with_retry(
                self.governor.config.cost_metadata,
                PriorityLane::MetadataWrites,
                5,
                || self.client.generate_ids(count),
            )
            .await?;
        Ok(ids.into_iter().map(FileId).collect())
    }

    async fn create_folder(
        &self,
        reserved_id: &FileId,
        parent_id: &FileId,
        name: &str,
    ) -> Result<RemoteItem, RemoteError> {
        let _folder_lock = self.governor.acquire_folder_write_lock(parent_id).await;
        self.governor.pace_write().await;
        let raw = self
            .governor
            .run_with_retry(
                self.governor.config.cost_write,
                PriorityLane::MetadataWrites,
                5,
                || {
                    self.client
                        .create_folder(Some(&reserved_id.0), Some(&parent_id.0), name)
                },
            )
            .await?;
        Ok(raw_file_to_remote_item(raw))
    }

    async fn download(
        &self,
        id: &FileId,
        rev: &RevisionId,
        offset: u64,
        fs: &dyn LocalFs,
        to: &Staged,
    ) -> Result<u64, RemoteError> {
        let _slot = self.governor.acquire_transfer_slot().await;

        // Verified in Phase 0: `revisions.get?alt=media` supports HTTP 206 Range downloads!
        let url = if rev.0 == "head" {
            format!(
                "{}/files/{}?alt=media&supportsAllDrives=true",
                crate::endpoints::drive_api_base(),
                id.0
            )
        } else {
            format!(
                "{}/files/{}/revisions/{}?alt=media&supportsAllDrives=true",
                crate::endpoints::drive_api_base(),
                id.0,
                rev.0
            )
        };

        let mut resp = self
            .governor
            .run_with_retry(
                self.governor.config.cost_download_or_export,
                PriorityLane::BulkTransfers,
                5,
                || self.client.get_media_stream(&url, offset),
            )
            .await?;

        // If the server ignored Range and returned 200 OK on a non-zero offset, truncate/recreate
        // the staging file and write from byte 0 so stale trailing bytes never corrupt the download.
        let mut cursor = if offset > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            reset_staging_for_full_restart(fs, to)?;
            0
        } else {
            offset
        };
        let mut written = 0u64;

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(crate::client::redact_reqwest_error)?
        {
            let len = chunk.len() as u64;
            self.governor.throttle_download_bytes(len).await;
            fs.write_staged(to, cursor, &chunk)
                .map_err(RemoteError::from_local_write)?;
            cursor += len;
            written += len;
        }
        Ok(written)
    }

    async fn upload(
        &self,
        req: &UploadRequest,
        fs: &dyn LocalFs,
        resume: Option<&UploadSession>,
        journal: &dyn SessionJournal,
    ) -> Result<RemoteItem, RemoteError> {
        // Acquire per-folder write lock BEFORE taking a transfer slot so same-folder uploads
        // waiting on a sibling never hold a concurrency slot idle.
        let _folder_lock = match &req.target {
            gdrox_core::UploadTarget::Create { parent_id, .. } => {
                Some(self.governor.acquire_folder_write_lock(parent_id).await)
            }
            gdrox_core::UploadTarget::Update { .. } => None,
        };
        let _slot = self.governor.acquire_transfer_slot().await;
        self.governor.pace_write().await;

        let lane = if req.size <= 256 * 1024 {
            PriorityLane::SmallFiles
        } else {
            PriorityLane::BulkTransfers
        };

        let (create_meta, update_id, mime) = match &req.target {
            gdrox_core::UploadTarget::Create {
                reserved_id,
                parent_id,
                name,
                mime_type,
            } => (
                Some(serde_json::json!({
                    "id": reserved_id.0,
                    "name": name,
                    "parents": [parent_id.0],
                })),
                None,
                Some(mime_type.as_deref().unwrap_or("application/octet-stream")),
            ),
            gdrox_core::UploadTarget::Update {
                file_id, mime_type, ..
            } => (None, Some(file_id.0.as_str()), mime_type.as_deref()),
        };

        // 1. Try resuming an existing persisted session URI if supplied; fall back to new session
        //    only when the session actually expired (404/410), never on offline/transient errors.
        let mut session_uri_and_offset: Option<(String, u64)> = None;
        if let Some(prev) = resume {
            match self
                .governor
                .run_with_retry(self.governor.config.cost_write, lane, 3, || {
                    self.client
                        .query_resumable_upload_offset(&prev.session_uri, req.size)
                })
                .await
            {
                Ok(ResumableChunkOutcome::Complete(raw)) => {
                    return Ok(raw_file_to_remote_item(*raw));
                }
                Ok(ResumableChunkOutcome::Incomplete { next_offset }) => {
                    session_uri_and_offset = Some((prev.session_uri.clone(), next_offset));
                }
                Err(
                    e @ (RemoteError::Interrupted
                    | RemoteError::Transport(_)
                    | RemoteError::Transient { .. }
                    | RemoteError::RateLimited { .. }
                    | RemoteError::AuthRevoked),
                ) => {
                    return Err(e);
                }
                Err(_) => {
                    // Expired or invalid session (e.g. 404/410) -> initiate a fresh session below.
                }
            }
        }

        let (session_uri, mut offset) = match session_uri_and_offset {
            Some(pair) => pair,
            None => {
                let uri = self
                    .governor
                    .run_with_retry(self.governor.config.cost_write, lane, 5, || {
                        self.client.initiate_resumable_upload(
                            create_meta.clone(),
                            update_id,
                            req.size,
                            mime,
                        )
                    })
                    .await?;
                journal.save_session(&UploadSession {
                    session_uri: uri.clone(),
                    uploaded_bytes: 0,
                })?;
                (uri, 0)
            }
        };

        // Zero-byte files finalize with a single empty PUT (`Content-Range: bytes */0`).
        if req.size == 0 {
            let outcome = self
                .governor
                .run_with_retry(self.governor.config.cost_write, lane, 5, || {
                    self.client
                        .upload_resumable_chunk(&session_uri, 0, 0, Vec::new())
                })
                .await?;
            match outcome {
                ResumableChunkOutcome::Complete(raw) => return Ok(raw_file_to_remote_item(*raw)),
                ResumableChunkOutcome::Incomplete { .. } => {
                    return Err(RemoteError::Transport(
                        "unexpected 308 for 0-byte resumable upload".into(),
                    ));
                }
            }
        }

        while offset < req.size {
            let chunk_bytes = resumable_chunk_bytes(self.governor.upload_cap());
            let chunk = fs
                .read_snapshot_range(&req.snapshot, offset, chunk_bytes)
                .map_err(|e| RemoteError::Transport(e.to_string()))?;
            if chunk.is_empty() {
                return Err(RemoteError::Transport(
                    "unexpected EOF reading upload snapshot".into(),
                ));
            }
            let chunk_len = chunk.len() as u64;
            self.governor.throttle_upload_bytes(chunk_len).await;

            let outcome = self
                .send_chunk(&session_uri, offset, req.size, &chunk, lane)
                .await?;

            match outcome {
                ResumableChunkOutcome::Complete(raw) => return Ok(raw_file_to_remote_item(*raw)),
                ResumableChunkOutcome::Incomplete { next_offset } => {
                    offset = next_offset;
                }
            }
        }

        // If the final chunk returned 308 (rare), query status to obtain the finalized metadata.
        match self
            .governor
            .run_with_retry(self.governor.config.cost_write, lane, 5, || {
                self.client
                    .query_resumable_upload_offset(&session_uri, req.size)
            })
            .await?
        {
            ResumableChunkOutcome::Complete(raw) => Ok(raw_file_to_remote_item(*raw)),
            ResumableChunkOutcome::Incomplete { next_offset } => {
                Err(RemoteError::Transport(format!(
                    "resumable upload incomplete at offset {next_offset}/{}",
                    req.size
                )))
            }
        }
    }

    async fn update_metadata(
        &self,
        id: &FileId,
        change: &MetadataChange,
    ) -> Result<RemoteItem, RemoteError> {
        // A move writes to both folders; lock them in id order so two opposite moves can't
        // deadlock (#197).
        let mut folders: Vec<&FileId> = change
            .add_parent
            .iter()
            .chain(change.remove_parent.iter())
            .collect();
        folders.sort_by(|a, b| a.0.cmp(&b.0));
        folders.dedup();
        let mut _folder_locks = Vec::with_capacity(folders.len());
        for f in folders {
            _folder_locks.push(self.governor.acquire_folder_write_lock(f).await);
        }
        self.governor.pace_write().await;
        let raw = self
            .governor
            .run_with_retry(
                self.governor.config.cost_write,
                PriorityLane::MetadataWrites,
                5,
                || {
                    self.client.update_file_metadata(
                        &id.0,
                        change.name.as_deref(),
                        change.add_parent.as_ref().map(|p| p.0.as_str()),
                        change.remove_parent.as_ref().map(|p| p.0.as_str()),
                    )
                },
            )
            .await?;
        Ok(raw_file_to_remote_item(raw))
    }

    async fn export(
        &self,
        id: &FileId,
        kind: ExportType,
        fs: &dyn LocalFs,
        to: &Staged,
    ) -> Result<u64, RemoteError> {
        let mime = match kind {
            ExportType::Docx => {
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            }
            ExportType::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ExportType::Pptx => {
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            }
            ExportType::Pdf => "application/pdf",
        };
        let _slot = self.governor.acquire_transfer_slot().await;

        let url = format!(
            "{}/files/{}/export?mimeType={}",
            crate::endpoints::drive_api_base(),
            id.0,
            url::form_urlencoded::byte_serialize(mime.as_bytes()).collect::<String>()
        );
        let mut resp = self
            .governor
            .run_with_retry(
                self.governor.config.cost_download_or_export,
                PriorityLane::UserInitiated,
                5,
                || self.client.get_media_stream(&url, 0),
            )
            .await?;
        let mut cursor = 0u64;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(crate::client::redact_reqwest_error)?
        {
            let len = chunk.len() as u64;
            self.governor.throttle_download_bytes(len).await;
            fs.write_staged(to, cursor, &chunk)
                .map_err(RemoteError::from_local_write)?;
            cursor += len;
        }
        Ok(cursor)
    }

    async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), RemoteError> {
        self.governor.pace_write().await;
        let _ = self
            .governor
            .run_with_retry(
                self.governor.config.cost_write,
                PriorityLane::MetadataWrites,
                5,
                || self.client.set_trashed(&id.0, trashed),
            )
            .await?;
        Ok(())
    }
}

/// Only advances the resumable upload offset when the server explicitly confirmed bytes beyond
/// `current_offset`. A `308 Resume Incomplete` with no `Range` header (`next_offset == 0`) or
/// `next_offset <= current_offset` must NEVER skip uncommitted bytes.
fn advance_resumable_offset(current_offset: u64, next_offset: u64) -> Option<u64> {
    if next_offset > current_offset {
        Some(next_offset)
    } else {
        None
    }
}

/// Discards and recreates the staging file when a resumed download receives `200 OK` instead of
/// `206 Partial Content`, preventing stale trailing bytes from remaining in staging.
fn reset_staging_for_full_restart(fs: &dyn LocalFs, to: &Staged) -> Result<(), RemoteError> {
    fs.discard_staged(to)
        .map_err(|e| RemoteError::Transport(e.to_string()))?;
    fs.open_staging(to.op)
        .map_err(|e| RemoteError::Transport(e.to_string()))?;
    Ok(())
}

/// Reads every page of `revisions.list`; the newest revisions are on the last page (#129).
async fn read_all_revision_pages<F, Fut>(
    mut fetch: F,
) -> Result<Vec<crate::client::RawRevision>, RemoteError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<crate::client::RawRevisionList, RemoteError>>,
{
    let mut all = Vec::new();
    let mut page_token = None;
    loop {
        let page = fetch(page_token).await?;
        all.extend(page.revisions);
        match page.next_page_token {
            Some(next) => page_token = Some(next),
            None => return Ok(all),
        }
    }
}

/// Reads every page of a `files.list` query (#259: one page holds at most 1000 files).
async fn read_all_file_pages<F, Fut>(mut fetch: F) -> Result<Vec<RawFile>, RemoteError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<RawFileListResponse, RemoteError>>,
{
    let mut all = Vec::new();
    let mut page_token = None;
    loop {
        let page = fetch(page_token).await?;
        all.extend(page.files);
        match page.next_page_token {
            Some(next) => page_token = Some(next),
            None => return Ok(all),
        }
    }
}

fn is_retryable(err: &RemoteError) -> bool {
    matches!(
        err,
        RemoteError::RateLimited { .. } | RemoteError::Transient { .. } | RemoteError::Transport(_)
    )
}

#[cfg(test)]
mod tests {
    /// #197: at a low upload cap a chunk is about one second of it, in 256 KiB steps.
    #[test]
    fn chunk_size_follows_the_upload_cap() {
        const K: usize = 1024;
        assert_eq!(super::resumable_chunk_bytes(None), 2048 * K);
        assert_eq!(super::resumable_chunk_bytes(Some(64 * 1024)), 256 * K);
        assert_eq!(super::resumable_chunk_bytes(Some(1024 * 1024)), 1024 * K);
        assert_eq!(
            super::resumable_chunk_bytes(Some(100 * 1024 * 1024)),
            2048 * K
        );
    }

    /// #197: a Shared Drive change (no file) is noticed, not dropped unseen.
    #[test]
    fn a_drive_change_is_noticed() {
        let page: crate::client::RawChangeList = serde_json::from_str(
            r#"{"changes":[{"changeType":"drive","driveId":"d1"},{"fileId":"f1","changeType":"file"}]}"#,
        )
        .unwrap();
        assert!(super::raw_changes_include_drive(&page.changes));
        assert!(!super::raw_changes_include_drive(&page.changes[1..]));
    }

    /// #129: two pages, the newest revision only on the second; all of them come back.
    #[tokio::test]
    async fn revisions_read_every_page_newest_included() {
        let pages = [
            r#"{"revisions":[{"id":"r1"},{"id":"r2"}],"nextPageToken":"p2"}"#,
            r#"{"revisions":[{"id":"r3-newest"}]}"#,
        ];
        let mut seen = Vec::new();
        let revs = super::read_all_revision_pages(|pt| {
            seen.push(pt.clone());
            let body = pages[seen.len() - 1];
            async move { Ok(serde_json::from_str(body).unwrap()) }
        })
        .await
        .unwrap();
        let ids: Vec<_> = revs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["r1", "r2", "r3-newest"]);
        assert_eq!(seen, [None, Some("p2".to_string())]);
    }

    /// #259: a My Drive with more than one page of top-level folders keeps the folders on the
    /// second page, and the second request carries the first page's token.
    #[tokio::test]
    async fn top_level_folders_read_every_page() {
        let pages = [
            r#"{"files":[{"id":"f1","name":"A"},{"id":"f2","name":"B"}],"nextPageToken":"p2"}"#,
            r#"{"files":[{"id":"f1001","name":"Past the first page"}]}"#,
        ];
        let mut seen = Vec::new();
        let files = super::read_all_file_pages(|pt| {
            seen.push(pt.clone());
            let body = pages[seen.len() - 1];
            async move { Ok(serde_json::from_str(body).unwrap()) }
        })
        .await
        .unwrap();
        let ids: Vec<_> = files.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["f1", "f2", "f1001"]);
        assert_eq!(seen, [None, Some("p2".to_string())]);
    }

    use super::*;
    use std::time::Instant;

    /// Answers requests on one local port in order with `responses` ("429 Too Many Requests\r\n
    /// Retry-After: 1"), recording each request's Content-Range and arrival time.
    async fn scripted_server(
        responses: Vec<&'static str>,
    ) -> (String, Arc<std::sync::Mutex<Vec<(String, Instant)>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/upload?upload_id=x",
            listener.local_addr().unwrap()
        );
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut responses = responses.into_iter();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                loop {
                    let mut tmp = [0u8; 4096];
                    let Ok(n) = sock.read(&mut tmp).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let header = |name: &str| {
                        head.lines()
                            .find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_string()))
                    };
                    let body_len: usize = header("content-length:")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    if buf.len() < end + 4 + body_len {
                        continue;
                    }
                    log.lock()
                        .unwrap()
                        .push((header("content-range:").unwrap_or_default(), Instant::now()));
                    buf.drain(..end + 4 + body_len);
                    let Some(resp) = responses.next() else { return };
                    let reply = format!("HTTP/1.1 {resp}\r\nContent-Length: 0\r\n\r\n");
                    if sock.write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
        });
        (url, seen)
    }

    fn test_provider() -> DriveProvider {
        let tokens = crate::OAuthTokens {
            access_token: "test-access".into(),
            refresh_token: "test-refresh".into(),
            expires_at: Timestamp::now() + jiff::SignedDuration::from_hours(1),
            client_id: "test-client".into(),
            client_secret: None,
            scope: None,
        };
        let client = DriveClient::new(
            crate::http_client_builder().build().unwrap(),
            Arc::new(crate::client::tests::DummyHost),
            gdrox_core::ProfileId::new("test").unwrap(),
            tokens,
        );
        DriveProvider::new(
            Arc::new(client),
            Arc::new(QuotaGovernor::new(crate::quota::QuotaConfig::default())),
        )
    }

    /// #150: a chunk 429 holds every lane for its back-off, and a 410 on the offset query that
    /// follows ends the upload with an error instead of retrying. #254: that error is a
    /// rejected request, not an expired change token, so it never triggers a feed rebuild.
    #[tokio::test]
    async fn chunk_throttle_holds_other_lanes_and_a_gone_session_ends_the_upload() {
        let (url, seen) =
            scripted_server(vec!["429 Too Many Requests\r\nRetry-After: 1", "410 Gone"]).await;
        let provider = Arc::new(test_provider());
        let p = provider.clone();
        let upload = tokio::spawn(async move {
            p.send_chunk(&url, 0, 4, b"data", PriorityLane::BulkTransfers)
                .await
        });

        // Wait for the 429, then time another lane's quota request.
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let started = Instant::now();
        provider
            .governor
            .acquire_units(1, PriorityLane::ChangePolling)
            .await;
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(500),
            "polling waited {:?}",
            started.elapsed()
        );

        let result = upload.await.unwrap();
        assert!(
            matches!(result, Err(RemoteError::Rejected { status: 410, .. })),
            "{result:?}"
        );
        let seen = seen.lock().unwrap();
        let ranges: Vec<&str> = seen.iter().map(|(r, _)| r.as_str()).collect();
        assert_eq!(
            ranges,
            ["bytes 0-3/4", "bytes */4"],
            "no request after the 410"
        );
        assert!(seen[1].1 - seen[0].1 >= std::time::Duration::from_millis(950));
    }

    #[test]
    fn resumable_308_without_range_never_advances_offset_past_uncommitted_bytes() {
        assert_eq!(advance_resumable_offset(0, 0), None);
        assert_eq!(advance_resumable_offset(262_144, 0), None);
        assert_eq!(advance_resumable_offset(262_144, 262_144), None);
        assert_eq!(advance_resumable_offset(262_144, 524_288), Some(524_288));
    }
}
