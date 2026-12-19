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
use jiff::Timestamp;
use reqwest::header::{AUTHORIZATION, RANGE, RETRY_AFTER};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tracing::debug;

use crate::oauth::{DriveCredentials, OAuthError, refresh_credentials};

/// The file fields every read and write endpoint asks for, so a created, uploaded, moved or
/// trashed item is stored with its ownership, capabilities, resource key and shortcut target
/// (#128).
macro_rules! file_fields {
    () => {
        "id,name,mimeType,parents,size,md5Checksum,sha256Checksum,headRevisionId,version,trashed,createdTime,modifiedTime,ownedByMe,resourceKey,capabilities(canTrash,canEdit),shortcutDetails(targetId)"
    };
}
pub const FILE_FIELDS: &str = file_fields!();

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
pub struct RawRevisionList {
    #[serde(default)]
    pub revisions: Vec<RawRevision>,
    pub next_page_token: Option<String>,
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

    /// Swaps in credentials saved by a new sign-in, so a running agent stops using revoked ones.
    pub async fn replace_credentials(&self, credentials: impl Into<DriveCredentials>) {
        *self.credentials.lock().await = credentials.into();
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

    /// Refreshes the access token only if the stored token still matches `stale_token`,
    /// preventing concurrent 401 responses (e.g. after Mac sleep) from issuing redundant refreshes.
    async fn refresh_if_stale(&self, stale_token: &str) -> Result<String, RemoteError> {
        let mut guard = self.credentials.lock().await;
        if guard.access_token() != stale_token {
            return Ok(guard.access_token().to_string());
        }
        let refreshed = refresh_credentials(&self.http, self.host.as_ref(), &self.profile, &guard)
            .await
            .map_err(map_oauth_error)?;
        *guard = refreshed;
        Ok(guard.access_token().to_string())
    }

    /// Executes a prepared Drive HTTP request while logging every call at `DEBUG` level
    /// (method, URL, optional `Range`, HTTP status, elapsed ms, content-length) without ever
    /// logging `Authorization` headers or bearer tokens.
    ///
    /// If an authenticated request receives HTTP `401 Unauthorized`, attempts a single token
    /// refresh and replays the request once before surfacing `AuthRevoked`.
    async fn send_logged(
        &self,
        api: &'static str,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RemoteError> {
        let req = builder.build().map_err(redact_reqwest_error)?;
        execute_with_single_401_refresh(
            req,
            |r| self.execute_logged_once(api, r),
            |stale| async move { self.refresh_if_stale(&stale).await },
            |resp| resp.status() == reqwest::StatusCode::UNAUTHORIZED,
        )
        .await
    }

    async fn execute_logged_once(
        &self,
        api: &'static str,
        req: reqwest::Request,
    ) -> Result<reqwest::Response, RemoteError> {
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
            .get(format!("{}/about", crate::endpoints::drive_api_base()))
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
            .get(format!("{}/drives", crate::endpoints::drive_api_base()))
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
            .get(format!(
                "{}/changes/startPageToken",
                crate::endpoints::drive_api_base()
            ))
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
        let query = build_changes_list_query(page_token, drive_id);
        let req = self
            .http
            .get(format!("{}/changes", crate::endpoints::drive_api_base()))
            .bearer_auth(token)
            .query(&query);
        let resp = self
            .send_logged("changes.list", req)
            .await
            .map_err(changes_list_error)?;
        parse_json_response(resp).await.map_err(changes_list_error)
    }

    pub async fn generate_ids(&self, count: u32) -> Result<Vec<String>, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!(
                "{}/files/generateIds",
                crate::endpoints::drive_api_base()
            ))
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
            .post(format!("{}/files", crate::endpoints::drive_api_base()))
            .bearer_auth(token)
            .query(&[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)])
            .json(&body);
        let resp = self.send_logged("files.create(folder)", req).await?;
        parse_json_response(resp).await
    }

    pub async fn get_metadata(&self, file_id: &str) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .get(format!(
                "{}/files/{file_id}",
                crate::endpoints::drive_api_base()
            ))
            .bearer_auth(token)
            .query(&[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)]);
        let resp = self.send_logged("files.get(metadata)", req).await?;
        parse_json_response(resp).await
    }

    /// One page of `revisions.list`. Drive returns revisions oldest first, so a caller that
    /// needs the newest must read every page (#129).
    pub async fn list_revisions(
        &self,
        file_id: &str,
        page_token: Option<&str>,
    ) -> Result<RawRevisionList, RemoteError> {
        let token = self.bearer_token().await?;
        let mut query = vec![
            ("pageSize", "1000"),
            (
                "fields",
                "nextPageToken,revisions(id,modifiedTime,size,md5Checksum,keepForever)",
            ),
        ];
        if let Some(pt) = page_token {
            query.push(("pageToken", pt));
        }
        let req = self
            .http
            .get(format!(
                "{}/files/{file_id}/revisions",
                crate::endpoints::drive_api_base()
            ))
            .bearer_auth(token)
            .query(&query);
        let resp = self.send_logged("revisions.list", req).await?;
        parse_json_response(resp).await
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
                "{}/files/{file_id}/revisions/{revision_id}",
                crate::endpoints::drive_api_base()
            ))
            .bearer_auth(token)
            .query(&[("alt", "media")])
            .header(RANGE, format!("bytes={start}-{end_inclusive}"));
        let resp = self.send_logged("revisions.get(media)", req).await?;
        parse_bytes_response(resp).await
    }

    /// Initiates a Google Drive resumable upload session (Create with optional reserved ID or Update)
    /// and returns the opaque `Location` session URI (must be stored as a secret, never logged).
    pub async fn initiate_resumable_upload(
        &self,
        create_meta: Option<serde_json::Value>,
        update_file_id: Option<&str>,
        total_size: u64,
        mime_type: Option<&str>,
    ) -> Result<String, RemoteError> {
        let token = self.bearer_token().await?;
        let builder = resumable_upload_request(
            &self.http,
            &token,
            create_meta,
            update_file_id,
            total_size,
            mime_type,
        );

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
        let mut query: Vec<(&str, &str)> =
            vec![("supportsAllDrives", "true"), ("fields", FILE_FIELDS)];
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
            .patch(format!(
                "{}/files/{file_id}",
                crate::endpoints::drive_api_base()
            ))
            .bearer_auth(token)
            .query(&query)
            .json(&body);
        let resp = self.send_logged("files.update(metadata)", req).await?;
        parse_json_response(resp).await
    }

    /// Marks an item as trashed (reversibly). Gdrox intentionally NEVER calls `files.delete`.
    pub async fn set_trashed(&self, file_id: &str, trashed: bool) -> Result<RawFile, RemoteError> {
        let token = self.bearer_token().await?;
        let req = self
            .http
            .patch(format!(
                "{}/files/{file_id}",
                crate::endpoints::drive_api_base()
            ))
            .bearer_auth(token)
            .query(&[("supportsAllDrives", "true"), ("fields", FILE_FIELDS)])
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
            .get(format!("{}/files", crate::endpoints::drive_api_base()))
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

async fn execute_with_single_401_refresh<T, S, SFut, R, RFut>(
    req: reqwest::Request,
    mut send: S,
    mut refresh: R,
    is_unauthorized: impl Fn(&T) -> bool,
) -> Result<T, RemoteError>
where
    S: FnMut(reqwest::Request) -> SFut,
    SFut: std::future::Future<Output = Result<T, RemoteError>>,
    R: FnMut(String) -> RFut,
    RFut: std::future::Future<Output = Result<String, RemoteError>>,
{
    let stale_bearer = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let retry_req = if stale_bearer.is_some() {
        req.try_clone()
    } else {
        None
    };

    let resp = send(req).await?;
    if !is_unauthorized(&resp) {
        return Ok(resp);
    }

    let (Some(stale_token), Some(mut retry)) = (stale_bearer, retry_req) else {
        return Ok(resp);
    };
    let fresh_token = refresh(stale_token).await?;
    let header_val = reqwest::header::HeaderValue::from_str(&format!("Bearer {fresh_token}"))
        .map_err(|e| RemoteError::Transport(format!("invalid bearer token header: {e}")))?;
    retry.headers_mut().insert(AUTHORIZATION, header_val);
    send(retry).await
}

fn build_changes_list_query<'a>(
    page_token: &'a str,
    drive_id: Option<&'a str>,
) -> Vec<(&'static str, &'a str)> {
    let mut query: Vec<(&'static str, &'a str)> = vec![
        ("pageToken", page_token),
        ("pageSize", "1000"),
        ("includeRemoved", "true"),
        (
            "fields",
            concat!(
                "nextPageToken,newStartPageToken,changes(fileId,removed,changeType,file(",
                file_fields!(),
                "))"
            ),
        ),
    ];
    if let Some(did) = drive_id {
        query.push(("supportsAllDrives", "true"));
        query.push(("includeItemsFromAllDrives", "true"));
        query.push(("driveId", did));
        query.push(("includeCorpusRemovals", "true"));
    } else {
        query.push(("restrictToMyDrive", "true"));
    }
    query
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

/// Maps a failed token refresh. Errors that fail the same way however often they are retried (a
/// 4xx from the token endpoint such as `invalid_client`, or a broken service-account key) become
/// `AuthRevoked`, so the agent pauses and asks to sign in again instead of retrying forever (#255).
/// Network errors, 408, 429 and 5xx answers stay `Transport` and are retried.
fn map_oauth_error(err: OAuthError) -> RemoteError {
    match err {
        OAuthError::Revoked => RemoteError::AuthRevoked,
        OAuthError::TokenEndpoint { status, .. }
            if (400..500).contains(&status) && status != 408 && status != 429 =>
        {
            tracing::warn!(error = %err, "token refresh rejected; sign in again");
            RemoteError::AuthRevoked
        }
        OAuthError::InvalidServiceAccountKey(_) => {
            tracing::warn!(error = %err, "service-account key is invalid; sign in again");
            RemoteError::AuthRevoked
        }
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
        .and_then(|s| parse_retry_after(s, Timestamp::now()));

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
    let message = redact_upload_id_in_text(&message);

    debug!(status, reason = %reason, message = %message, retry_after_secs, "gdrive api error");
    classify_drive_error(status, &reason, message, retry_after_secs)
}

/// `Retry-After` as seconds: either a number of seconds or an HTTP date (#176).
fn parse_retry_after(value: &str, now: Timestamp) -> Option<u64> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(secs);
    }
    let at = jiff::fmt::rfc2822::parse(value).ok()?.timestamp();
    Some(at.duration_since(now).as_secs().max(0) as u64)
}

/// `changes.list` answers an expired or invalid page token with 410 Gone, so only there is a
/// 410 an [`RemoteError::InvalidChangeToken`] that rebuilds the change feed (#254). A 410 from
/// any other endpoint, such as an expired resumable upload session, stays a rejected request.
fn changes_list_error(e: RemoteError) -> RemoteError {
    match e {
        RemoteError::Rejected { status: 410, .. } => RemoteError::InvalidChangeToken,
        other => other,
    }
}

/// Maps a Drive error answer to what the retry and sync logic act on.
fn classify_drive_error(
    status: u16,
    reason: &str,
    message: String,
    retry_after_secs: Option<u64>,
) -> RemoteError {
    match status {
        401 => RemoteError::AuthRevoked,
        404 => RemoteError::NotFound(message),
        409 => RemoteError::Conflict(message),
        429 => RemoteError::RateLimited {
            retry_after_secs,
            message,
        },
        403 => match reason {
            // `quotaExceeded`: the project's per-minute quota; it refills, so wait and retry.
            "rateLimitExceeded"
            | "userRateLimitExceeded"
            | "sharingRateLimitExceeded"
            | "quotaExceeded"
            | "backendError" => RemoteError::RateLimited {
                retry_after_secs,
                message,
            },
            "storageQuotaExceeded" => RemoteError::StorageQuotaExceeded,
            "exportSizeLimitExceeded" => RemoteError::ExportTooLarge(message),
            _ => RemoteError::PermissionDenied(format!("{reason}: {message}")),
        },
        408 | 500..=599 => RemoteError::Transient { status, message },
        // Other 4xx answers fail the same way on every retry: stop at the first (#176).
        400..=499 => RemoteError::Rejected {
            status,
            message: format!("{reason}: {message}"),
        },
        _ => RemoteError::Transport(format!("HTTP {status} ({reason}): {message}")),
    }
}

/// Builds the request that starts a resumable upload: an update of `update_file_id`, or a
/// create with `create_meta`. An update with no known MIME type sends none, so Drive keeps the
/// file's current type instead of turning it into `application/octet-stream` (#124).
fn resumable_upload_request(
    http: &reqwest::Client,
    token: &str,
    create_meta: Option<serde_json::Value>,
    update_file_id: Option<&str>,
    total_size: u64,
    mime_type: Option<&str>,
) -> reqwest::RequestBuilder {
    let query = [
        ("uploadType", "resumable"),
        ("supportsAllDrives", "true"),
        ("fields", FILE_FIELDS),
    ];
    let builder = match update_file_id {
        Some(fid) => http.patch(format!(
            "{}/files/{fid}",
            crate::endpoints::drive_upload_base()
        )),
        None => http
            .post(format!("{}/files", crate::endpoints::drive_upload_base()))
            .json(&create_meta.unwrap_or_else(|| json!({}))),
    };
    let mime_type = match update_file_id {
        Some(_) => mime_type,
        None => Some(mime_type.unwrap_or("application/octet-stream")),
    };
    let builder = match mime_type {
        Some(m) => builder.header("X-Upload-Content-Type", m),
        None => builder,
    };
    builder
        .bearer_auth(token)
        .header("X-Upload-Content-Length", total_size.to_string())
        .query(&query)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// #255: permanent token-refresh failures pause with "sign in again"; transient ones retry.
    #[test]
    fn permanent_oauth_errors_ask_to_sign_in_again() {
        let endpoint = |status: u16, error: &str| OAuthError::TokenEndpoint {
            status,
            error: error.into(),
            description: String::new(),
        };
        let revoked = |e: OAuthError| matches!(map_oauth_error(e), RemoteError::AuthRevoked);
        let retried = |e: OAuthError| matches!(map_oauth_error(e), RemoteError::Transport(_));

        assert!(revoked(OAuthError::Revoked));
        assert!(revoked(endpoint(400, "unauthorized_client")));
        assert!(revoked(endpoint(401, "invalid_client")));
        assert!(revoked(endpoint(403, "access_denied")));
        assert!(revoked(endpoint(499, "unparseable_error")));
        assert!(revoked(OAuthError::InvalidServiceAccountKey(
            "bad key".into()
        )));

        assert!(retried(endpoint(399, "unknown_error")));
        assert!(retried(endpoint(408, "timeout")));
        assert!(retried(endpoint(429, "rate_limit_exceeded")));
        assert!(retried(endpoint(500, "internal_failure")));
        assert!(retried(endpoint(503, "unparseable_error")));
        assert!(retried(OAuthError::Http("connection reset".into())));
        assert!(retried(OAuthError::SecretStore("keychain locked".into())));
    }

    /// #176: which Drive answers are retried, and how long to wait.
    #[test]
    fn drive_errors_are_classified_for_retry() {
        let c = |status, reason| classify_drive_error(status, reason, "m".into(), Some(7));
        assert!(matches!(
            c(403, "quotaExceeded"),
            RemoteError::RateLimited {
                retry_after_secs: Some(7),
                ..
            }
        ));
        assert!(matches!(
            c(403, "storageQuotaExceeded"),
            RemoteError::StorageQuotaExceeded
        ));
        assert!(matches!(
            c(403, "exportSizeLimitExceeded"),
            RemoteError::ExportTooLarge(_)
        ));
        assert!(matches!(
            c(403, "insufficientFilePermissions"),
            RemoteError::PermissionDenied(_)
        ));
        assert!(matches!(c(429, ""), RemoteError::RateLimited { .. }));
        assert!(matches!(
            c(408, ""),
            RemoteError::Transient { status: 408, .. }
        ));
        assert!(matches!(
            c(503, ""),
            RemoteError::Transient { status: 503, .. }
        ));
        for status in [400, 405, 411, 413, 416] {
            assert!(
                matches!(c(status, "badRequest"), RemoteError::Rejected { .. }),
                "{status}"
            );
        }
        assert!(matches!(c(404, ""), RemoteError::NotFound(_)));
        // #254: a 410 from an upload session or any other endpoint is not an expired change
        // token; only `changes.list` turns it into one.
        assert!(matches!(
            c(410, ""),
            RemoteError::Rejected { status: 410, .. }
        ));
    }

    /// #254: `changes.list` answers an expired page token with 410, and only there does it mean
    /// the change feed must be rebuilt. Other errors pass through unchanged.
    #[test]
    fn only_a_changes_list_410_is_an_invalid_change_token() {
        let gone = classify_drive_error(410, "", "m".into(), None);
        assert!(matches!(
            changes_list_error(gone),
            RemoteError::InvalidChangeToken
        ));
        let rejected = classify_drive_error(400, "badRequest", "m".into(), None);
        assert!(matches!(
            changes_list_error(rejected),
            RemoteError::Rejected { status: 400, .. }
        ));
        assert!(matches!(
            changes_list_error(RemoteError::NotFound("m".into())),
            RemoteError::NotFound(_)
        ));
    }

    #[test]
    fn retry_after_reads_seconds_and_http_dates() {
        let now: Timestamp = "2026-12-09T10:00:00Z".parse().unwrap();
        assert_eq!(parse_retry_after("120", now), Some(120));
        assert_eq!(
            parse_retry_after("Wed, 09 Dec 2026 10:01:30 GMT", now),
            Some(90)
        );
        assert_eq!(
            parse_retry_after("Wed, 09 Dec 2026 09:00:00 GMT", now),
            Some(0),
            "past"
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }
    use crate::oauth::OAuthTokens;
    use gdrox_core::{HostConditions, HostError};
    use std::path::PathBuf;

    pub(crate) struct DummyHost;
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

    /// #124: an update keeps the file's Drive type, or sends none; it never claims
    /// `application/octet-stream`. A create without a type still falls back to it.
    #[test]
    fn update_upload_sends_the_known_type_or_none() {
        let http = crate::http_client_builder().build().unwrap();
        let content_type = |update: Option<&str>, mime: Option<&str>| {
            resumable_upload_request(&http, "t", None, update, 10, mime)
                .build()
                .unwrap()
                .headers()
                .get("X-Upload-Content-Type")
                .map(|v| v.to_str().unwrap().to_string())
        };
        assert_eq!(
            content_type(Some("f1"), Some("application/pdf")).as_deref(),
            Some("application/pdf")
        );
        assert_eq!(content_type(Some("f1"), None), None);
        assert_eq!(
            content_type(None, None).as_deref(),
            Some("application/octet-stream")
        );
        let req = resumable_upload_request(&http, "t", None, Some("f1"), 10, None)
            .build()
            .unwrap();
        assert_eq!(req.method(), reqwest::Method::PATCH);
        assert!(req.url().path().ends_with("/files/f1"));
    }

    #[tokio::test]
    async fn transport_errors_never_leak_resumable_upload_id() {
        let http = crate::http_client_builder()
            .timeout(std::time::Duration::from_millis(250))
            .build()
            .unwrap();
        let tokens = OAuthTokens {
            access_token: "ya29.test-access-token".into(),
            refresh_token: "1//test-refresh-token".into(),
            expires_at: Timestamp::now() + jiff::SignedDuration::from_hours(1),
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

    /// #128: every endpoint that returns a file object asks for the shared field list; a
    /// hand-written list would drop ownership or capabilities on just-created items.
    #[test]
    fn every_file_endpoint_uses_the_shared_field_list() {
        let src = include_str!("client.rs");
        let start = src.find("pub const FILE_FIELDS").unwrap();
        let body = &src[start..src.find("#[cfg(test)]").unwrap()];
        assert!(
            !body.contains("\"id,name") && !body.contains("headRevisionId,"),
            "a hand-written file field list is back; use FILE_FIELDS"
        );
        for f in [
            "ownedByMe",
            "resourceKey",
            "capabilities(canTrash,canEdit)",
            "shortcutDetails(targetId)",
        ] {
            assert!(FILE_FIELDS.contains(f), "{f}");
        }
    }

    #[test]
    fn changes_list_query_includes_timestamps_and_isolates_my_drive_from_shared_drives() {
        let my_drive_q = build_changes_list_query("tok-1", None);
        let my_fields = my_drive_q
            .iter()
            .find(|(k, _)| *k == "fields")
            .map(|(_, v)| *v)
            .expect("fields param");
        assert!(
            my_fields.contains("createdTime") && my_fields.contains("modifiedTime"),
            "changes.list fields must include createdTime and modifiedTime: {my_fields}"
        );
        assert!(
            !my_drive_q
                .iter()
                .any(|(k, v)| *k == "includeItemsFromAllDrives" && *v == "true"),
            "MyDrive changes.list must not pass includeItemsFromAllDrives=true: {my_drive_q:?}"
        );
        assert!(
            my_drive_q
                .iter()
                .any(|(k, v)| *k == "restrictToMyDrive" && *v == "true"),
            "MyDrive changes.list must restrict to My Drive: {my_drive_q:?}"
        );

        let shared_q = build_changes_list_query("tok-2", Some("drive-abc"));
        assert!(
            shared_q
                .iter()
                .any(|(k, v)| *k == "includeItemsFromAllDrives" && *v == "true")
        );
        assert!(
            shared_q
                .iter()
                .any(|(k, v)| *k == "supportsAllDrives" && *v == "true")
        );
        assert!(
            shared_q
                .iter()
                .any(|(k, v)| *k == "driveId" && *v == "drive-abc")
        );
        assert!(
            shared_q
                .iter()
                .any(|(k, v)| *k == "includeCorpusRemovals" && *v == "true")
        );
        assert!(
            !shared_q.iter().any(|(k, _)| *k == "restrictToMyDrive"),
            "Shared Drive changes.list must not set restrictToMyDrive"
        );
    }

    #[tokio::test]
    async fn http_401_refreshes_once_and_retries_authenticated_requests() {
        let http = crate::http_client_builder().build().unwrap();

        // 1. Expired token receives 401 -> refreshes once -> retry succeeds with new token.
        let req1 = http
            .get("https://www.googleapis.com/drive/v3/about")
            .bearer_auth("stale-tok")
            .build()
            .unwrap();
        let mut seen_auth = Vec::new();
        let mut refresh_calls = 0usize;
        let status = execute_with_single_401_refresh(
            req1,
            |r| {
                let auth = r
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                seen_auth.push(auth.clone());
                async move {
                    if auth == "Bearer stale-tok" {
                        Ok(401u16)
                    } else {
                        Ok(200u16)
                    }
                }
            },
            |stale| {
                assert_eq!(stale, "stale-tok");
                refresh_calls += 1;
                async { Ok("fresh-tok".to_string()) }
            },
            |code| *code == 401,
        )
        .await
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(refresh_calls, 1);
        assert_eq!(seen_auth, vec!["Bearer stale-tok", "Bearer fresh-tok"]);

        // 2. Persistent 401 after single refresh stops retrying (caller maps to AuthRevoked).
        let req2 = http
            .get("https://www.googleapis.com/drive/v3/about")
            .bearer_auth("stale-tok")
            .build()
            .unwrap();
        let mut attempts = 0usize;
        let mut refreshes = 0usize;
        let status2 = execute_with_single_401_refresh(
            req2,
            |_| {
                attempts += 1;
                async { Ok(401u16) }
            },
            |_| {
                refreshes += 1;
                async { Ok("still-bad".to_string()) }
            },
            |code| *code == 401,
        )
        .await
        .unwrap();
        assert_eq!(status2, 401);
        assert_eq!(attempts, 2);
        assert_eq!(refreshes, 1);

        // 3. Revoked refresh token surfaces AuthRevoked immediately without a second send.
        let req3 = http
            .get("https://www.googleapis.com/drive/v3/about")
            .bearer_auth("stale-tok")
            .build()
            .unwrap();
        let mut attempts3 = 0usize;
        let err3 = execute_with_single_401_refresh(
            req3,
            |_| {
                attempts3 += 1;
                async { Ok(401u16) }
            },
            |_| async { Err(RemoteError::AuthRevoked) },
            |code| *code == 401,
        )
        .await
        .unwrap_err();
        assert!(matches!(err3, RemoteError::AuthRevoked));
        assert_eq!(attempts3, 1);

        // 4. Unauthenticated resumable chunk request does not trigger OAuth refresh.
        let req4 = http
            .put(
                "https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=x",
            )
            .build()
            .unwrap();
        let mut refreshes4 = 0usize;
        let status4 = execute_with_single_401_refresh(
            req4,
            |_| async { Ok(401u16) },
            |_| {
                refreshes4 += 1;
                async { Ok("unused".to_string()) }
            },
            |code| *code == 401,
        )
        .await
        .unwrap();
        assert_eq!(status4, 401);
        assert_eq!(refreshes4, 0);

        // 5. Concurrent refresh_if_stale reuses an already-refreshed token without network calls.
        let tokens = OAuthTokens {
            access_token: "already-refreshed-tok".into(),
            refresh_token: "1//test-refresh-token".into(),
            expires_at: Timestamp::now() + jiff::SignedDuration::from_hours(1),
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
        let reused = client.refresh_if_stale("older-stale-tok").await.unwrap();
        assert_eq!(reused, "already-refreshed-tok");
    }
}
