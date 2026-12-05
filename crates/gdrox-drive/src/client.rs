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

use std::sync::Arc;

use bytes::Bytes;
use gdrox_core::{Host, ProfileId, RemoteError};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RANGE, RETRY_AFTER};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tracing::debug;

use crate::oauth::{DriveCredentials, OAuthError, refresh_credentials};

const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
const DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AboutInfo {
    pub user: AboutUser,
    pub storage_quota: Option<StorageQuota>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AboutUser {
    pub display_name: Option<String>,
    pub email_address: String,
    pub permission_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageQuota {
    pub limit: Option<String>,
    pub usage: Option<String>,
    pub usage_in_drive: Option<String>,
    pub usage_in_drive_trash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawFileCapabilities {
    pub can_trash: Option<bool>,
    pub can_edit: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawFileShortcutDetails {
    pub target_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawFile {
    pub id: String,
    pub name: Option<String>,
    pub mime_type: Option<String>,
    pub parents: Option<Vec<String>>,
    pub size: Option<String>,
    pub md5_checksum: Option<String>,
    pub sha256_checksum: Option<String>,
    pub head_revision_id: Option<String>,
    pub version: Option<String>,
    pub trashed: Option<bool>,
    pub created_time: Option<String>,
    pub modified_time: Option<String>,
    pub owned_by_me: Option<bool>,
    pub resource_key: Option<String>,
    pub capabilities: Option<RawFileCapabilities>,
    pub shortcut_details: Option<RawFileShortcutDetails>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawChange {
    pub file_id: Option<String>,
    pub removed: Option<bool>,
    pub file: Option<RawFile>,
    pub change_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawChangeList {
    pub next_page_token: Option<String>,
    pub new_start_page_token: Option<String>,
    #[serde(default)]
    pub changes: Vec<RawChange>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawRevision {
    pub id: String,
    pub modified_time: Option<String>,
    pub size: Option<String>,
    pub md5_checksum: Option<String>,
    pub keep_forever: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRevisionList {
    #[serde(default)]
    revisions: Vec<RawRevision>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawSharedDrive {
    pub id: String,
    pub name: String,
    pub created_time: Option<String>,
    pub hidden: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawSharedDriveList {
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub drives: Vec<RawSharedDrive>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartPageTokenResponse {
    start_page_token: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateIdsResponse {
    ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleApiErrorEnvelope {
    error: Option<GoogleApiErrorBody>,
}

#[derive(Debug, Deserialize)]
struct GoogleApiErrorBody {
    message: Option<String>,
    #[serde(default)]
    errors: Vec<GoogleApiErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GoogleApiErrorItem {
    reason: Option<String>,
    message: Option<String>,
}

pub struct DriveClient {
    http: reqwest::Client,
    host: Arc<dyn Host>,
    profile: ProfileId,
    credentials: Mutex<DriveCredentials>,
}

#[derive(Debug)]
pub enum ResumableChunkOutcome {
    /// Drive accepted the chunk (`308 Resume Incomplete`) and expects the next byte at `next_offset`.
    Incomplete { next_offset: u64 },
    /// Drive finalized the upload (`200 OK` / `201 Created`).
    Complete(Box<RawFile>),
}

impl DriveClient {
    pub fn new(
        http: reqwest::Client,
        host: Arc<dyn Host>,
        profile: ProfileId,
        credentials: impl Into<DriveCredentials>,
    ) -> Self {
        Self {
            http,
            host,
            profile,
            credentials: Mutex::new(credentials.into()),
        }
    }

    async fn bearer_token(&self) -> Result<String, RemoteError> {
        let mut guard = self.credentials.lock().await;
        if guard.is_expiring_soon() {
            let refreshed =
                refresh_credentials(&self.http, self.host.as_ref(), &self.profile, &guard)
                    .await
                    .map_err(map_oauth_error)?;
            *guard = refreshed;
        }
        Ok(guard.access_token().to_string())
    }

    /// Forces a refresh of the access token (useful for `auth status` verification).
    pub async fn force_refresh(&self) -> Result<(), RemoteError> {
        let mut guard = self.credentials.lock().await;
        let refreshed = refresh_credentials(&self.http, self.host.as_ref(), &self.profile, &guard)
            .await
            .map_err(map_oauth_error)?;
        *guard = refreshed;
        Ok(())
    }

    /// Executes a prepared Drive HTTP request while logging every call at `DEBUG` level
    /// (method, URL, optional `Range`, HTTP status, elapsed ms, content-length) without ever
    /// logging `Authorization` headers or bearer tokens.
    async fn send_logged(
        &self,
        api: &'static str,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RemoteError> {
        let req = builder.build().map_err(redact_reqwest_error)?;
        let method = req.method().as_str().to_string();
        let raw_url = req.url().as_str();
        let url = if raw_url.contains("upload_id=") {
            // Never log resumable upload session URIs (they act like bearer tokens).
            format!(
                "{}?uploadType=resumable&upload_id=<redacted>",
                raw_url.split('?').next().unwrap_or(raw_url)
            )
        } else {
            raw_url.to_string()
        };
        let range = req
            .headers()
            .get(RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        debug!(
            api,
            method = %method,
            url = %url,
            range = range.as_deref().unwrap_or(""),
            "gdrive api request"
        );

        let started = std::time::Instant::now();
        let resp = self.http.execute(req).await.map_err(redact_reqwest_error)?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        debug!(
            api,
            method = %method,
            status = resp.status().as_u16(),
            elapsed_ms,
            content_length = resp.content_length(),
            "gdrive api response"
        );
        Ok(resp)
    }

    pub async fn about_get(&self) -> Result<AboutInfo, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/about"))
            .bearer_auth(token)
            .query(&[(
                "fields",
                "user(displayName,emailAddress,permissionId),storageQuota(limit,usage,usageInDrive,usageInDriveTrash)",
            )]);
        let resp = self.send_logged("about.get", req).await?;
        parse_json_response(resp).await
    }

    pub async fn list_shared_drives(
        &self,
        page_token: Option<&str>,
    ) -> Result<RawSharedDriveList, RemoteError> {
        let token = self.bearer_token().await?;
        let mut query = vec![
            ("pageSize", "100".to_string()),
            (
                "fields",
                "nextPageToken,drives(id,name,createdTime,hidden)".to_string(),
            ),
        ];
        if let Some(pt) = page_token {
            query.push(("pageToken", pt.to_string()));
        }
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/drives"))
            .bearer_auth(token)
            .query(&query);
        let resp = self.send_logged("drives.list", req).await?;
        parse_json_response(resp).await
    }

    pub async fn get_start_page_token(&self) -> Result<String, RemoteError> {
        self.get_start_page_token_for_drive(None).await
    }

    pub async fn get_start_page_token_for_drive(
        &self,
        drive_id: Option<&str>,
    ) -> Result<String, RemoteError> {
        let token = self.bearer_token().await?;
        let mut query: Vec<(&str, &str)> = Vec::new();
        if let Some(did) = drive_id {
            query.push(("supportsAllDrives", "true"));
            query.push(("driveId", did));
        }
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/changes/startPageToken"))
            .bearer_auth(token)
            .query(&query);
        let resp = self.send_logged("changes.getStartPageToken", req).await?;
        let parsed: StartPageTokenResponse = parse_json_response(resp).await?;
        Ok(parsed.start_page_token)
    }

    pub async fn list_changes(&self, page_token: &str) -> Result<RawChangeList, RemoteError> {
        self.list_changes_for_drive(page_token, None).await
    }

    pub async fn list_changes_for_drive(
        &self,
        page_token: &str,
        drive_id: Option<&str>,
    ) -> Result<RawChangeList, RemoteError> {
        let token = self.bearer_token().await?;
        let mut query: Vec<(&str, &str)> = vec![
            ("pageToken", page_token),
            ("pageSize", "1000"),
            ("includeRemoved", "true"),
            ("supportsAllDrives", "true"),
            ("includeItemsFromAllDrives", "true"),
            (
                "fields",
                "nextPageToken,newStartPageToken,changes(fileId,removed,changeType,file(id,name,mimeType,parents,trashed,headRevisionId,version,sha256Checksum,md5Checksum,size,ownedByMe,resourceKey,capabilities(canTrash,canEdit),shortcutDetails(targetId)))",
            ),
        ];
        if let Some(did) = drive_id {
            query.push(("driveId", did));
            query.push(("includeCorpusRemovals", "true"));
        }
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/changes"))
            .bearer_auth(token)
            .query(&query);
        let resp = self.send_logged("changes.list", req).await?;
        parse_json_response(resp).await
    }

    pub async fn generate_ids(&self, count: u32) -> Result<Vec<String>, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/files/generateIds"))
            .bearer_auth(token)
            .query(&[("count", count.to_string()), ("space", "drive".into())]);
        let resp = self.send_logged("files.generateIds", req).await?;
        let parsed: GenerateIdsResponse = parse_json_response(resp).await?;
        Ok(parsed.ids)
    }

    pub async fn create_folder(
        &self,
        reserved_id: Option<&str>,
        parent_id: Option<&str>,
        name: &str,
    ) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let mut body = json!({
            "name": name,
            "mimeType": "application/vnd.google-apps.folder",
        });
        if let Some(id) = reserved_id {
            body["id"] = json!(id);
        }
        if let Some(parent) = parent_id {
            body["parents"] = json!([parent]);
        }

        let req = self
            .http
            .post(format!("{DRIVE_API_BASE}/files"))
            .bearer_auth(token)
            .query(&[
                ("supportsAllDrives", "true"),
                (
                    "fields",
                    "id,name,mimeType,parents,trashed,version,createdTime,modifiedTime",
                ),
            ])
            .json(&body);
        let resp = self.send_logged("files.create(folder)", req).await?;
        parse_json_response(resp).await
    }

    /// Creates a small binary file using multipart upload (suitable for tests/spikes and small files).
    pub async fn create_file_multipart(
        &self,
        reserved_id: Option<&str>,
        parent_id: &str,
        name: &str,
        mime_type: &str,
        content: &[u8],
    ) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let mut meta = json!({
            "name": name,
            "parents": [parent_id],
        });
        if let Some(id) = reserved_id {
            meta["id"] = json!(id);
        }
        let meta_json =
            serde_json::to_string(&meta).map_err(|e| RemoteError::Transport(e.to_string()))?;

        let boundary = "gdrox_multipart_boundary_7f9a";
        let mut payload = Vec::with_capacity(meta_json.len() + content.len() + 256);
        payload.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta_json}\r\n--{boundary}\r\nContent-Type: {mime_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        payload.extend_from_slice(content);
        payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let req = self
            .http
            .post(format!("{DRIVE_UPLOAD_BASE}/files"))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(
                CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .query(&[
                ("uploadType", "multipart"),
                (
                    "fields",
                    "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed",
                ),
            ])
            .body(payload);
        let resp = self.send_logged("files.create(multipart)", req).await?;
        parse_json_response(resp).await
    }

    pub async fn update_file_media(
        &self,
        file_id: &str,
        mime_type: &str,
        content: &[u8],
    ) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .patch(format!("{DRIVE_UPLOAD_BASE}/files/{file_id}"))
            .bearer_auth(token)
            .header(CONTENT_TYPE, mime_type)
            .query(&[
                ("uploadType", "media"),
                (
                    "fields",
                    "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed",
                ),
            ])
            .body(content.to_vec());
        let resp = self.send_logged("files.update(media)", req).await?;
        parse_json_response(resp).await
    }

    pub async fn get_metadata(&self, file_id: &str) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(token)
            .query(&[
                ("supportsAllDrives", "true"),
                (
                    "fields",
                    "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime,ownedByMe,resourceKey,capabilities(canTrash,canEdit),shortcutDetails(targetId)",
                ),
            ]);
        let resp = self.send_logged("files.get(metadata)", req).await?;
        parse_json_response(resp).await
    }

    pub async fn list_revisions(&self, file_id: &str) -> Result<Vec<RawRevision>, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/files/{file_id}/revisions"))
            .bearer_auth(token)
            .query(&[(
                "fields",
                "revisions(id,modifiedTime,size,md5Checksum,keepForever)",
            )]);
        let resp = self.send_logged("revisions.list", req).await?;
        let parsed: RawRevisionList = parse_json_response(resp).await?;
        Ok(parsed.revisions)
    }

    pub async fn download_revision_range(
        &self,
        file_id: &str,
        revision_id: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<(u16, Bytes), RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!(
                "{DRIVE_API_BASE}/files/{file_id}/revisions/{revision_id}"
            ))
            .bearer_auth(token)
            .query(&[("alt", "media")])
            .header(RANGE, format!("bytes={start}-{end_inclusive}"));
        let resp = self.send_logged("revisions.get(media)", req).await?;
        parse_bytes_response(resp).await
    }

    pub async fn download_file_range(
        &self,
        file_id: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<(u16, Bytes), RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(token)
            .query(&[("alt", "media")])
            .header(RANGE, format!("bytes={start}-{end_inclusive}"));
        let resp = self.send_logged("files.get(media)", req).await?;
        parse_bytes_response(resp).await
    }

    /// Initiates a Google Drive resumable upload session (Create with optional reserved ID or Update)
    /// and returns the opaque `Location` session URI (must be stored as a secret, never logged).
    pub async fn initiate_resumable_upload(
        &self,
        create_meta: Option<serde_json::Value>,
        update_file_id: Option<&str>,
        total_size: u64,
        mime_type: &str,
    ) -> Result<String, RemoteError> {
        let token = self.bearer_token().await?;
        let builder = if let Some(fid) = update_file_id {
            self.http
                .patch(format!("{DRIVE_UPLOAD_BASE}/files/{fid}"))
                .bearer_auth(token)
                .header("X-Upload-Content-Type", mime_type)
                .header("X-Upload-Content-Length", total_size.to_string())
                .query(&[
                    ("uploadType", "resumable"),
                    ("supportsAllDrives", "true"),
                    (
                        "fields",
                        "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime",
                    ),
                ])
        } else {
            let meta = create_meta.unwrap_or_else(|| json!({}));
            self.http
                .post(format!("{DRIVE_UPLOAD_BASE}/files"))
                .bearer_auth(token)
                .header("X-Upload-Content-Type", mime_type)
                .header("X-Upload-Content-Length", total_size.to_string())
                .query(&[
                    ("uploadType", "resumable"),
                    ("supportsAllDrives", "true"),
                    (
                        "fields",
                        "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime",
                    ),
                ])
                .json(&meta)
        };

        let resp = self
            .send_logged("files.resumable.initiate", builder)
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(parse_drive_error(resp).await);
        }
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| {
                RemoteError::Transport("resumable upload response missing Location header".into())
            })?;
        Ok(loc)
    }

    /// Uploads a single chunk (multiples of 256 KiB except for the final chunk) to a resumable session URI.
    pub async fn upload_resumable_chunk(
        &self,
        session_uri: &str,
        start: u64,
        total_size: u64,
        chunk: Vec<u8>,
    ) -> Result<ResumableChunkOutcome, RemoteError> {
        let mut req = self.http.put(session_uri);
        if total_size == 0 {
            req = req
                .header("Content-Length", "0")
                .header("Content-Range", "bytes */0");
        } else {
            let end = start + (chunk.len() as u64) - 1;
            req = req
                .header("Content-Length", chunk.len().to_string())
                .header("Content-Range", format!("bytes {start}-{end}/{total_size}"))
                .body(chunk);
        }
        let resp = self.send_logged("files.resumable.chunk", req).await?;
        let status = resp.status();
        if status.as_u16() == 308 {
            let next_offset = parse_committed_range_next_offset(resp.headers());
            return Ok(ResumableChunkOutcome::Incomplete { next_offset });
        }
        let parsed: RawFile = parse_json_response(resp).await?;
        Ok(ResumableChunkOutcome::Complete(Box::new(parsed)))
    }

    /// Queries the committed byte offset of an existing resumable upload session.
    pub async fn query_resumable_upload_offset(
        &self,
        session_uri: &str,
        total_size: u64,
    ) -> Result<ResumableChunkOutcome, RemoteError> {
        let req = self
            .http
            .put(session_uri)
            .header("Content-Length", "0")
            .header("Content-Range", format!("bytes */{total_size}"));
        let resp = self.send_logged("files.resumable.status", req).await?;
        let status = resp.status();
        if status.as_u16() == 308 {
            let next_offset = parse_committed_range_next_offset(resp.headers());
            return Ok(ResumableChunkOutcome::Incomplete { next_offset });
        }
        let parsed: RawFile = parse_json_response(resp).await?;
        Ok(ResumableChunkOutcome::Complete(Box::new(parsed)))
    }

    /// Updates a Drive file's name and/or parent folder while preserving its exact `fileId`.
    pub async fn update_file_metadata(
        &self,
        file_id: &str,
        name: Option<&str>,
        add_parent: Option<&str>,
        remove_parent: Option<&str>,
    ) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let mut query: Vec<(&str, &str)> = vec![
            ("supportsAllDrives", "true"),
            (
                "fields",
                "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime",
            ),
        ];
        if let Some(add) = add_parent {
            query.push(("addParents", add));
        }
        if let Some(rem) = remove_parent {
            query.push(("removeParents", rem));
        }
        let body = if let Some(n) = name {
            json!({ "name": n })
        } else {
            json!({})
        };
        let req = self
            .http
            .patch(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(token)
            .query(&query)
            .json(&body);
        let resp = self.send_logged("files.update(metadata)", req).await?;
        parse_json_response(resp).await
    }

    /// Copies a Drive file tagged with `appProperties.clientOpId` so lost replies can be deduplicated.
    pub async fn copy_file_with_op_id(
        &self,
        file_id: &str,
        parent_id: &str,
        name: &str,
        op_id: u64,
    ) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let body = json!({
            "name": name,
            "parents": [parent_id],
            "appProperties": {
                "clientOpId": op_id.to_string(),
            }
        });
        let req = self
            .http
            .post(format!("{DRIVE_API_BASE}/files/{file_id}/copy"))
            .bearer_auth(token)
            .query(&[
                ("supportsAllDrives", "true"),
                (
                    "fields",
                    "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime",
                ),
            ])
            .json(&body);
        let resp = self.send_logged("files.copy", req).await?;
        parse_json_response(resp).await
    }

    /// Searches Drive for items created by a tagged `files.copy` operation ID.
    pub async fn find_files_by_client_op_id(
        &self,
        op_id: u64,
    ) -> Result<Vec<RawFile>, RemoteError> {
        #[derive(Deserialize)]
        struct FileListResp {
            #[serde(default)]
            files: Vec<RawFile>,
        }
        let query = format!(
            "appProperties has {{ key='clientOpId' and value='{op_id}' }} and trashed = false"
        );
        let resp: FileListResp = self
            .list_files_raw(
                &query,
                None,
                "files(id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime)",
            )
            .await?;
        Ok(resp.files)
    }

    pub async fn move_file(
        &self,
        file_id: &str,
        add_parent: &str,
        remove_parent: &str,
    ) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .patch(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(token)
            .query(&[
                ("addParents", add_parent),
                ("removeParents", remove_parent),
                ("fields", "id,name,parents,trashed,version"),
            ])
            .json(&json!({}));
        let resp = self.send_logged("files.update(move)", req).await?;
        parse_json_response(resp).await
    }

    /// Marks an item as trashed (reversibly). Gdrox intentionally NEVER calls `files.delete`.
    pub async fn set_trashed(&self, file_id: &str, trashed: bool) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .patch(format!("{DRIVE_API_BASE}/files/{file_id}"))
            .bearer_auth(token)
            .query(&[
                ("supportsAllDrives", "true"),
                ("fields", "id,name,parents,trashed,version"),
            ])
            .json(&json!({ "trashed": trashed }));
        let resp = self.send_logged("files.update(trash)", req).await?;
        parse_json_response(resp).await
    }

    pub async fn list_files_raw<T: serde::de::DeserializeOwned>(
        &self,
        query: &str,
        page_token: Option<&str>,
        item_fields: &str,
    ) -> Result<T, RemoteError> {
        self.list_files_raw_in_drive(query, page_token, item_fields, None)
            .await
    }

    pub async fn list_files_raw_in_drive<T: serde::de::DeserializeOwned>(
        &self,
        query: &str,
        page_token: Option<&str>,
        item_fields: &str,
        drive_id: Option<&str>,
    ) -> Result<T, RemoteError> {
        let token = self.bearer_token().await?;
        let fields = format!("nextPageToken,incompleteSearch,files({item_fields})");
        let mut params = vec![
            ("q", query.to_string()),
            ("pageSize", "1000".to_string()),
            ("spaces", "drive".to_string()),
            ("fields", fields),
        ];
        if let Some(did) = drive_id {
            params.push(("supportsAllDrives", "true".to_string()));
            params.push(("includeItemsFromAllDrives", "true".to_string()));
            params.push(("corpora", "drive".to_string()));
            params.push(("driveId", did.to_string()));
        }
        if let Some(tok) = page_token {
            params.push(("pageToken", tok.to_string()));
        }
        let req = self
            .http
            .get(format!("{DRIVE_API_BASE}/files"))
            .bearer_auth(token)
            .query(&params);
        let resp = self.send_logged("files.list", req).await?;
        parse_json_response(resp).await
    }

    pub async fn get_media_stream(
        &self,
        url: &str,
        offset: u64,
    ) -> Result<reqwest::Response, RemoteError> {
        let token = self.bearer_token().await?;
        let mut req = self.http.get(url).bearer_auth(token);
        if offset > 0 {
            req = req.header(RANGE, format!("bytes={offset}-"));
        }
        let resp = self.send_logged("media.download", req).await?;
        if !resp.status().is_success() {
            return Err(parse_drive_error(resp).await);
        }
        Ok(resp)
    }
}

/// Strips any URL (including resumable `upload_id=` bearer tokens or query secrets)
/// from a `reqwest::Error` before surfacing it to logs, UI, or SQLite.
pub(crate) fn sanitize_reqwest_error_msg(err: reqwest::Error) -> String {
    let msg = err.without_url().to_string();
    redact_upload_id_in_text(&msg)
}

pub(crate) fn redact_reqwest_error(err: reqwest::Error) -> RemoteError {
    RemoteError::Transport(sanitize_reqwest_error_msg(err))
}

fn redact_upload_id_in_text(text: &str) -> String {
    if !text.contains("upload_id=") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find("upload_id=") {
        out.push_str(&rest[..idx]);
        out.push_str("upload_id=<redacted>");
        let after = &rest[idx + "upload_id=".len()..];
        let token_len = after
            .find(['&', ')', ' ', '"', '\''])
            .unwrap_or(after.len());
        rest = &after[token_len..];
    }
    out.push_str(rest);
    out
}

fn map_oauth_error(err: OAuthError) -> RemoteError {
    match err {
        OAuthError::Revoked => RemoteError::AuthRevoked,
        other => RemoteError::Transport(other.to_string()),
    }
}

async fn parse_json_response<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T, RemoteError> {
    if !resp.status().is_success() {
        return Err(parse_drive_error(resp).await);
    }
    resp.json::<T>().await.map_err(redact_reqwest_error)
}

async fn parse_bytes_response(resp: reqwest::Response) -> Result<(u16, Bytes), RemoteError> {
    let status = resp.status();
    if !status.is_success() {
        return Err(parse_drive_error(resp).await);
    }
    let bytes = resp.bytes().await.map_err(redact_reqwest_error)?;
    Ok((status.as_u16(), bytes))
}

fn parse_committed_range_next_offset(headers: &reqwest::header::HeaderMap) -> u64 {
    // Google Drive 308 responses return `Range: bytes=0-<last_committed_byte>`.
    let Some(val) = headers.get(RANGE).and_then(|v| v.to_str().ok()) else {
        return 0;
    };
    val.rsplit('-')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|end| end.saturating_add(1))
        .unwrap_or(0)
}

async fn parse_drive_error(resp: reqwest::Response) -> RemoteError {
    let status = resp.status().as_u16();
    let retry_after_secs = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let raw = resp.text().await.unwrap_or_default();
    let (reason, message) = serde_json::from_str::<GoogleApiErrorEnvelope>(&raw)
        .ok()
        .and_then(|env| env.error)
        .map(|body| {
            let reason = body
                .errors
                .first()
                .and_then(|e| e.reason.clone())
                .unwrap_or_default();
            let message = body
                .message
                .or_else(|| body.errors.first().and_then(|e| e.message.clone()))
                .unwrap_or_else(|| raw.clone());
            (reason, message)
        })
        .unwrap_or_else(|| (String::new(), raw));

    debug!(status, reason = %reason, message = %message, retry_after_secs, "gdrive api error");

    match status {
        401 => RemoteError::AuthRevoked,
        404 => RemoteError::NotFound(message),
        409 => RemoteError::Conflict(message),
        410 => RemoteError::InvalidChangeToken,
        429 => RemoteError::RateLimited {
            retry_after_secs,
            message,
        },
        403 => match reason.as_str() {
            "rateLimitExceeded"
            | "userRateLimitExceeded"
            | "sharingRateLimitExceeded"
            | "backendError" => RemoteError::RateLimited {
                retry_after_secs,
                message,
            },
            "storageQuotaExceeded" => RemoteError::StorageQuotaExceeded,
            _ => RemoteError::PermissionDenied(format!("{reason}: {message}")),
        },
        500..=599 => RemoteError::Transient { status, message },
        _ => RemoteError::Transport(format!("HTTP {status} ({reason}): {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::OAuthTokens;
    use gdrox_core::{HostConditions, HostError};
    use std::path::PathBuf;

    struct DummyHost;
    impl Host for DummyHost {
        fn get_secret(&self, _: &ProfileId, _: &str) -> Result<Option<String>, HostError> {
            Ok(None)
        }
        fn set_secret(&self, _: &ProfileId, _: &str, _: &str) -> Result<(), HostError> {
            Ok(())
        }
        fn delete_secret(&self, _: &ProfileId, _: &str) -> Result<(), HostError> {
            Ok(())
        }
        fn data_dir(&self) -> Result<PathBuf, HostError> {
            Ok(PathBuf::from("/tmp"))
        }
        fn socket_path(&self, _: &ProfileId) -> Result<PathBuf, HostError> {
            Ok(PathBuf::from("/tmp/gdrox.sock"))
        }
        fn open_google_url(&self, _: &str) -> Result<(), HostError> {
            Ok(())
        }
        fn conditions(&self) -> HostConditions {
            HostConditions {
                network_online: true,
                network_metered: false,
                on_battery: false,
            }
        }
    }

    #[tokio::test]
    async fn transport_errors_never_leak_resumable_upload_id() {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(250))
            .build()
            .unwrap();
        let tokens = OAuthTokens {
            access_token: "ya29.test-access-token".into(),
            refresh_token: "1//test-refresh-token".into(),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            client_id: "test-client-id".into(),
            client_secret: None,
            scope: None,
        };
        let client = DriveClient::new(
            http,
            Arc::new(DummyHost),
            ProfileId::new("test").unwrap(),
            tokens,
        );

        let secret_token = "SUPER_SECRET_UPLOAD_SESSION_TOKEN_987654";
        let session_uri = format!(
            "http://127.0.0.1:1/upload/drive/v3/files?uploadType=resumable&upload_id={secret_token}"
        );

        let err1 = client
            .upload_resumable_chunk(&session_uri, 0, 4, b"data".to_vec())
            .await
            .expect_err("connect to closed loopback port must fail");
        let msg1 = err1.to_string();
        assert!(
            !msg1.contains(secret_token) && !msg1.contains("upload_id="),
            "upload_resumable_chunk leaked upload_id in error: {msg1}"
        );

        let err2 = client
            .query_resumable_upload_offset(&session_uri, 4)
            .await
            .expect_err("connect to closed loopback port must fail");
        let msg2 = err2.to_string();
        assert!(
            !msg2.contains(secret_token) && !msg2.contains("upload_id="),
            "query_resumable_upload_offset leaked upload_id in error: {msg2}"
        );

        let redacted = redact_upload_id_in_text(&format!(
            "failed at https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id={secret_token}&foo=bar"
        ));
        assert!(!redacted.contains(secret_token));
        assert!(redacted.contains("upload_id=<redacted>&foo=bar"));
    }
}
