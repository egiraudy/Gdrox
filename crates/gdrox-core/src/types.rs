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

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Short, filesystem- and socket-safe identifier for an isolated Gdrox profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProfileId(String);

impl ProfileId {
    /// Validates that a profile ID is short (`<= 16` ASCII lowercase alphanumeric / `-` / `_`)
    /// so Unix socket paths inside macOS App Group containers stay strictly below `sun_path` (104 bytes).
    pub fn new(raw: impl Into<String>) -> Result<Self, ProfileIdError> {
        let s = raw.into();
        if s.is_empty() || s.len() > 16 {
            return Err(ProfileIdError::InvalidLength(s.len()));
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(ProfileIdError::InvalidCharacters(s));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProfileIdError {
    #[error("profile id length must be 1..=16 ASCII characters, got {0}")]
    InvalidLength(usize),
    #[error("profile id '{0}' must contain only lowercase ASCII letters, digits, '-' or '_'")]
    InvalidCharacters(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AccountId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RevisionId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageToken(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FeedId {
    MyDrive,
    SharedDrive(String),
}

impl FeedId {
    pub fn shared_drive_id(&self) -> Option<&str> {
        match self {
            Self::MyDrive => None,
            Self::SharedDrive(id) => Some(id.as_str()),
        }
    }
}

/// Metadata for a Google Shared Drive discovered via `drives.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedDriveInfo {
    pub id: FileId,
    pub name: String,
    pub created_time: Option<Timestamp>,
    pub hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OpId(pub u64);

/// Opaque platform-supplied local file identity (e.g., inode on POSIX, file index on Windows).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LocalFileId(pub Vec<u8>);

/// Opaque platform-supplied volume identity (e.g., APFS volume UUID, Windows volume serial).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VolumeId(pub Vec<u8>);

/// Platform-independent relative path inside a sync root, represented as path segments.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RelPath {
    segments: Vec<String>,
}

impl RelPath {
    pub fn root() -> Self {
        Self {
            segments: Vec::new(),
        }
    }

    pub fn new(segments: Vec<String>) -> Self {
        Self { segments }
    }

    pub fn join(&self, segment: impl Into<String>) -> Self {
        let mut next = self.segments.clone();
        next.push(segment.into());
        Self { segments: next }
    }

    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    pub fn is_root(&self) -> bool {
        self.segments.is_empty()
    }

    pub fn parent(&self) -> Option<Self> {
        if self.segments.is_empty() {
            None
        } else {
            Some(Self {
                segments: self.segments[..self.segments.len() - 1].to_vec(),
            })
        }
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.segments.join("/"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub local_file_id: LocalFileId,
    pub size: u64,
    pub mtime_nanos: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaseSensitivity {
    Insensitive,
    Sensitive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Normalization {
    Nfd,
    Nfc,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRules {
    pub case_sensitivity: CaseSensitivity,
    pub normalization: Normalization,
    pub max_name_bytes: usize,
    /// Windows device names, `<>"\\|?*` and trailing spaces or dots are made safe.
    pub disallow_windows_reserved: bool,
    /// A Drive `/` is stored as `:` on disk (Finder shows it as `/`), and a local `:` goes back to
    /// Drive as `/`: the macOS convention. Elsewhere a `/` becomes `_`. Separate from
    /// `disallow_windows_reserved`, which used to stand in for "not macOS" (#197).
    #[serde(default = "default_true")]
    pub slash_maps_to_colon: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootInfo {
    pub volume_id: VolumeId,
    pub root_file_id: LocalFileId,
    pub volume_rules: VolumeRules,
    pub supports_atomic_swap: bool,
    pub supports_exclusive_create: bool,
    pub supports_cow_clone: bool,
    pub fs_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Depth {
    One,
    Infinite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Package,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub rel_path: RelPath,
    pub kind: EntryKind,
    pub fingerprint: Fingerprint,
    pub item_tag: Option<ItemTag>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scan {
    pub entries: Vec<Entry>,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemTag {
    pub key: String,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    pub op: OpId,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub op: OpId,
    pub path: PathBuf,
    pub fingerprint: Fingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub fingerprint: Fingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub op: OpId,
    pub path: PathBuf,
    pub original_path: RelPath,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DurableItem {
    Staged(PathBuf),
    Dir(RelPath),
    StagingDir,
    HoldingDir,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Replaced {
    Done { new: Fingerprint, displaced: Held },
    Stale,
    Busy,
    Partial { leftovers: Vec<RelPath> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchEvent {
    Dirty { path: RelPath, recursive: bool },
    Lost,
    RootChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteItem {
    pub id: FileId,
    pub parent_id: Option<FileId>,
    pub name: String,
    pub mime_type: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub md5: Option<String>,
    pub head_revision_id: Option<RevisionId>,
    pub version: Option<i64>,
    pub trashed: bool,
    pub created_time: Option<Timestamp>,
    pub modified_time: Option<Timestamp>,
    pub can_trash: bool,
    pub can_edit: bool,
    pub owned_by_me: bool,
    pub resource_key: Option<String>,
    pub shortcut_target_id: Option<FileId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeEntry {
    pub file_id: FileId,
    pub removed: bool,
    pub item: Option<RemoteItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePage {
    pub changes: Vec<ChangeEntry>,
    pub next_page_token: Option<PageToken>,
    pub new_start_page_token: Option<PageToken>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPage {
    pub items: Vec<RemoteItem>,
    pub next_page_token: Option<PageToken>,
    pub incomplete_search: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub id: RevisionId,
    pub modified_time: Option<Timestamp>,
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub keep_forever: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UploadTarget {
    Create {
        reserved_id: FileId,
        parent_id: FileId,
        name: String,
        mime_type: Option<String>,
    },
    Update {
        file_id: FileId,
        expected_head_rev: Option<RevisionId>,
        /// The file's MIME type on Drive, sent with the new content so Drive keeps it
        /// (#124). `None` leaves the type out instead of guessing.
        #[serde(default)]
        mime_type: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadRequest {
    pub target: UploadTarget,
    pub snapshot: Snapshot,
    pub size: u64,
}

/// In-memory resumable upload session handle.
///
/// `session_uri` is a bearer token and MUST only be persisted via the OS secret store
/// (`Host::set_secret`), never in SQLite or logs.
#[derive(Clone, PartialEq, Eq)]
pub struct UploadSession {
    pub session_uri: String,
    pub uploaded_bytes: u64,
}

impl std::fmt::Debug for UploadSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadSession")
            .field("session_uri", &"<redacted>")
            .field("uploaded_bytes", &self.uploaded_bytes)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataChange {
    pub name: Option<String>,
    pub add_parent: Option<FileId>,
    pub remove_parent: Option<FileId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportType {
    Docx,
    Xlsx,
    Pptx,
    Pdf,
}

/// Summary of a dry-run sync plan shown to the user before approving writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPlanReport {
    pub generated_at: Option<Timestamp>,
    pub adopt_count: u64,
    pub download_count: u64,
    pub download_bytes: u64,
    pub upload_count: u64,
    pub upload_bytes: u64,
    pub conflict_count: u64,
    pub disambiguation_count: u64,
    pub skipped_count: u64,
    /// Every planned action; `actions` holds the first [`REPORT_ACTIONS`] as report lines
    /// (`PlannedOp::describe`), for the app's detailed report (#196).
    #[serde(default)]
    pub action_count: u64,
    #[serde(default)]
    pub actions: Vec<String>,
}

/// How many action lines a report sent to the app carries.
pub const REPORT_ACTIONS: usize = 1000;

/// Direction of an in-flight worker transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerDirection {
    Download,
    Upload,
}

/// Live state of one active transfer worker slot for Dashboard/CLI observability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWorkerInfo {
    /// 1-based slot index within its pool (`1..=max_download_workers` or `1..=max_upload_workers`).
    pub worker_id: usize,
    pub direction: WorkerDirection,
    pub rel_path: String,
    pub size_bytes: u64,
}

/// Real-time telemetry for the synchronization queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    pub paused: bool,
    pub queued_downloads: u64,
    pub queued_download_bytes: u64,
    pub queued_uploads: u64,
    pub queued_upload_bytes: u64,
    pub queued_metadata_ops: u64,
    pub active_transfers: u64,
    pub bytes_per_sec_down: u64,
    pub bytes_per_sec_up: u64,
    #[serde(default)]
    pub max_download_workers: usize,
    #[serde(default)]
    pub max_upload_workers: usize,
    #[serde(default)]
    pub active_workers: Vec<ActiveWorkerInfo>,
    /// Share of the per-minute Drive API unit budget currently drawn down (0-100).
    #[serde(default)]
    pub quota_used_percent: u8,
    /// Seconds left in a backoff after Drive rate-limited us (0 = not throttled).
    #[serde(default)]
    pub rate_limited_secs: u64,
}

/// Structured, localizable message accompanying an English fallback string (#264, #363).
///
/// The Mac UI renders `code` + `args` in the active language and falls back to the English text
/// if `code` is unrecognized or absent (older agents or pre-v4 database rows). CLI callers
/// continue printing the English fallback text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalizedMessage {
    pub code: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, String>,
}

impl LocalizedMessage {
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            args: BTreeMap::new(),
        }
    }

    pub fn with_arg(mut self, key: impl Into<String>, value: impl ToString) -> Self {
        self.args.insert(key.into(), value.to_string());
        self
    }
}

/// User-facing journal record of a synchronization action (retained for 45 days).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityLogEntry {
    pub id: i64,
    pub timestamp: Timestamp,
    pub action: String,
    pub file_id: Option<FileId>,
    pub rel_path: Option<RelPath>,
    pub bytes: Option<u64>,
    pub outcome: String,
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_message: Option<LocalizedMessage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_id_validation() {
        assert!(ProfileId::new("default").is_ok());
        assert!(ProfileId::new("work-01").is_ok());
        assert!(ProfileId::new("").is_err());
        assert!(ProfileId::new("BadUpper").is_err());
        assert!(ProfileId::new("way-too-long-profile-identifier").is_err());
        assert!(ProfileId::new("../escape").is_err());
    }

    #[test]
    fn localized_message_builders_and_json_round_trip() {
        let bare = LocalizedMessage::new("no_args");
        assert_eq!(bare.code, "no_args");
        assert!(bare.args.is_empty());
        let bare_json = serde_json::to_string(&bare).unwrap();
        assert_eq!(bare_json, r#"{"code":"no_args"}"#);
        assert_eq!(
            serde_json::from_str::<LocalizedMessage>(r#"{"code":"x"}"#).unwrap(),
            LocalizedMessage::new("x")
        );

        let with_args = LocalizedMessage::new("with_args")
            .with_arg("name", "Report.pdf")
            .with_arg("count", 3u64);
        assert_eq!(
            with_args.args.get("name").map(String::as_str),
            Some("Report.pdf")
        );
        assert_eq!(with_args.args.get("count").map(String::as_str), Some("3"));
        let json = serde_json::to_string(&with_args).unwrap();
        assert_eq!(
            serde_json::from_str::<LocalizedMessage>(&json).unwrap(),
            with_args
        );
    }
}
