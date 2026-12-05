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

use chrono::{DateTime, Utc};
use gdrox_core::{
    ChangeEntry, ChangePage, CopyTarget, ExportType, FOLDER_MIME_TYPE, FeedId, FileId, ItemPage,
    LocalFs, MetadataChange, OpId, PageToken, RemoteError, RemoteItem, RemoteProvider, Revision,
    RevisionId, SessionJournal, SharedDriveInfo, Staged, UploadRequest, UploadSession,
};
use serde::Deserialize;

use crate::client::{DriveClient, RawFile, ResumableChunkOutcome};
use crate::quota::{PriorityLane, QuotaGovernor};

const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";

/// Resumable upload chunk granularity (8 * 256 KiB = 2 MiB; Google Drive requires multiples of 256 KiB).
const RESUMABLE_CHUNK_BYTES: usize = 8 * 256 * 1024;

const FILE_FIELDS: &str = "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime,ownedByMe,resourceKey,capabilities(canTrash,canEdit),shortcutDetails(targetId)";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRichFile {
    id: String,
    name: String,
    mime_type: String,
    parents: Option<Vec<String>>,
    size: Option<String>,
    md5_checksum: Option<String>,
    sha256_checksum: Option<String>,
    head_revision_id: Option<String>,
    version: Option<String>,
    trashed: Option<bool>,
    created_time: Option<String>,
    modified_time: Option<String>,
    owned_by_me: Option<bool>,
    resource_key: Option<String>,
    capabilities: Option<RawCapabilities>,
    shortcut_details: Option<RawShortcutDetails>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCapabilities {
    can_trash: Option<bool>,
    can_edit: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawShortcutDetails {
    target_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFileListResponse {
    next_page_token: Option<String>,
    incomplete_search: Option<bool>,
    #[serde(default)]
    files: Vec<RawRichFile>,
}

impl From<RawRichFile> for RemoteItem {
    fn from(f: RawRichFile) -> Self {
        Self {
            id: FileId(f.id),
            parent_id: f.parents.and_then(|mut p| {
                if p.is_empty() {
                    None
                } else {
                    Some(FileId(p.remove(0)))
                }
            }),
            name: f.name,
            mime_type: f.mime_type,
            size: f.size.and_then(|s| s.parse::<u64>().ok()),
            sha256: f.sha256_checksum,
            md5: f.md5_checksum,
            head_revision_id: f.head_revision_id.map(RevisionId),
            version: f.version.and_then(|v| v.parse::<i64>().ok()),
            trashed: f.trashed.unwrap_or(false),
            created_time: f
                .created_time
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc)),
            modified_time: f
                .modified_time
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc)),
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
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc)),
        modified_time: f
            .modified_time
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc)),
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
        owned_by_me: f.owned_by_me.unwrap_or(true),
        resource_key: f.resource_key,
        shortcut_target_id: f.shortcut_details.and_then(|s| s.target_id).map(FileId),
    }
}

pub struct DriveProvider {
    client: Arc<DriveClient>,
    governor: Arc<QuotaGovernor>,
}

impl DriveProvider {
    pub fn new(client: Arc<DriveClient>, governor: Arc<QuotaGovernor>) -> Self {
        Self { client, governor }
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
        let resp: RawFileListResponse = self
            .governor
            .run_with_retry(
                self.governor.config.cost_list_or_changes,
                PriorityLane::UserInitiated,
                5,
                || self.client.list_files_raw(&query, None, FILE_FIELDS),
            )
            .await?;
        Ok(resp.files.into_iter().map(RemoteItem::from).collect())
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
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&Utc)),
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
            items: resp.files.into_iter().map(RemoteItem::from).collect(),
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
        let raw = self
            .governor
            .run_with_retry(
                self.governor.config.cost_metadata,
                PriorityLane::MetadataWrites,
                5,
                || self.client.list_revisions(&id.0),
            )
            .await?;
        Ok(raw
            .into_iter()
            .map(|r| Revision {
                id: RevisionId(r.id),
                modified_time: r
                    .modified_time
                    .as_deref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.with_timezone(&Utc)),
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
                "{DRIVE_API_BASE}/files/{}?alt=media&supportsAllDrives=true",
                id.0
            )
        } else {
            format!(
                "{DRIVE_API_BASE}/files/{}/revisions/{}?alt=media&supportsAllDrives=true",
                id.0, rev.0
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
                .map_err(|e| RemoteError::Transport(e.to_string()))?;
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
        let _slot = self.governor.acquire_transfer_slot().await;
        let _folder_lock = match &req.target {
            gdrox_core::UploadTarget::Create { parent_id, .. } => {
                Some(self.governor.acquire_folder_write_lock(parent_id).await)
            }
            gdrox_core::UploadTarget::Update { .. } => None,
        };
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
                mime_type
                    .as_deref()
                    .unwrap_or("application/octet-stream")
                    .to_string(),
            ),
            gdrox_core::UploadTarget::Update { file_id, .. } => (
                None,
                Some(file_id.0.as_str()),
                "application/octet-stream".to_string(),
            ),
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
                            &mime,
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
            let chunk = fs
                .read_snapshot_range(&req.snapshot, offset, RESUMABLE_CHUNK_BYTES)
                .map_err(|e| RemoteError::Transport(e.to_string()))?;
            if chunk.is_empty() {
                return Err(RemoteError::Transport(
                    "unexpected EOF reading upload snapshot".into(),
                ));
            }
            let chunk_len = chunk.len() as u64;
            self.governor.throttle_upload_bytes(chunk_len).await;

            let mut attempt = 0u32;
            let outcome = loop {
                match self
                    .client
                    .upload_resumable_chunk(&session_uri, offset, req.size, chunk.clone())
                    .await
                {
                    Ok(ResumableChunkOutcome::Complete(raw)) => {
                        self.governor.on_success();
                        break ResumableChunkOutcome::Complete(raw);
                    }
                    Ok(ResumableChunkOutcome::Incomplete { next_offset }) => {
                        if let Some(advanced) = advance_resumable_offset(offset, next_offset) {
                            self.governor.on_success();
                            break ResumableChunkOutcome::Incomplete {
                                next_offset: advanced,
                            };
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
                    Err(RemoteError::RateLimited {
                        retry_after_secs,
                        message,
                    }) => {
                        self.governor.on_throttled();
                        if attempt >= 4 {
                            return Err(RemoteError::RateLimited {
                                retry_after_secs,
                                message,
                            });
                        }
                        tokio::time::sleep(QuotaGovernor::retry_backoff(attempt, retry_after_secs))
                            .await;
                        attempt += 1;
                        if let Ok(q) = self
                            .client
                            .query_resumable_upload_offset(&session_uri, req.size)
                            .await
                        {
                            match q {
                                ResumableChunkOutcome::Complete(raw) => {
                                    break ResumableChunkOutcome::Complete(raw);
                                }
                                ResumableChunkOutcome::Incomplete { next_offset }
                                    if next_offset > offset =>
                                {
                                    break ResumableChunkOutcome::Incomplete { next_offset };
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(RemoteError::Transient { status, message }) => {
                        if attempt >= 4 {
                            return Err(RemoteError::Transient { status, message });
                        }
                        tokio::time::sleep(QuotaGovernor::retry_backoff(attempt, None)).await;
                        attempt += 1;
                        if let Ok(q) = self
                            .client
                            .query_resumable_upload_offset(&session_uri, req.size)
                            .await
                        {
                            match q {
                                ResumableChunkOutcome::Complete(raw) => {
                                    break ResumableChunkOutcome::Complete(raw);
                                }
                                ResumableChunkOutcome::Incomplete { next_offset }
                                    if next_offset > offset =>
                                {
                                    break ResumableChunkOutcome::Incomplete { next_offset };
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(RemoteError::Transport(message)) => {
                        if attempt >= 4 {
                            return Err(RemoteError::Transport(message));
                        }
                        tokio::time::sleep(QuotaGovernor::retry_backoff(attempt, None)).await;
                        attempt += 1;
                        if let Ok(q) = self
                            .client
                            .query_resumable_upload_offset(&session_uri, req.size)
                            .await
                        {
                            match q {
                                ResumableChunkOutcome::Complete(raw) => {
                                    break ResumableChunkOutcome::Complete(raw);
                                }
                                ResumableChunkOutcome::Incomplete { next_offset }
                                    if next_offset > offset =>
                                {
                                    break ResumableChunkOutcome::Incomplete { next_offset };
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(e) => return Err(e),
                }
            };

            match outcome {
                ResumableChunkOutcome::Complete(raw) => return Ok(raw_file_to_remote_item(*raw)),
                ResumableChunkOutcome::Incomplete { next_offset } => {
                    offset = next_offset;
                }
            }
        }

        // If the final chunk returned 308 (rare), query status to obtain the finalized metadata.
        match self
            .client
            .query_resumable_upload_offset(&session_uri, req.size)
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
        let _folder_lock = if let Some(ref p) = change.add_parent {
            Some(self.governor.acquire_folder_write_lock(p).await)
        } else {
            None
        };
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

    async fn copy(
        &self,
        id: &FileId,
        to: &CopyTarget,
        op: OpId,
    ) -> Result<RemoteItem, RemoteError> {
        let _folder_lock = self.governor.acquire_folder_write_lock(&to.parent_id).await;
        self.governor.pace_write().await;
        let raw = self
            .governor
            .run_with_retry(
                self.governor.config.cost_write,
                PriorityLane::MetadataWrites,
                5,
                || {
                    self.client
                        .copy_file_with_op_id(&id.0, &to.parent_id.0, &to.name, op.0)
                },
            )
            .await?;
        Ok(raw_file_to_remote_item(raw))
    }

    async fn find_by_operation(&self, op: OpId) -> Result<Vec<RemoteItem>, RemoteError> {
        let files = self
            .governor
            .run_with_retry(
                self.governor.config.cost_list_or_changes,
                PriorityLane::MetadataWrites,
                5,
                || self.client.find_files_by_client_op_id(op.0),
            )
            .await?;
        Ok(files.into_iter().map(raw_file_to_remote_item).collect())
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
            "{DRIVE_API_BASE}/files/{}/export?mimeType={}",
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
                .map_err(|e| RemoteError::Transport(e.to_string()))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumable_308_without_range_never_advances_offset_past_uncommitted_bytes() {
        assert_eq!(advance_resumable_offset(0, 0), None);
        assert_eq!(advance_resumable_offset(262_144, 0), None);
        assert_eq!(advance_resumable_offset(262_144, 262_144), None);
        assert_eq!(advance_resumable_offset(262_144, 524_288), Some(524_288));
    }
}
