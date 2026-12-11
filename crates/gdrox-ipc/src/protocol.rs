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

use gdrox_core::{ProfileSyncMode, QueueSnapshot, SyncPlanReport};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

/// The Gdrox version, shared by every crate (the workspace version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The build number from `scripts/build-number.sh` (#272): `139` for a build of a commit on
/// `main`, which every merged PR raises by one, `138-dev.1a2b3c4` for any other build, or
/// `0-unknown` outside git. The app compares it with the agent's to spot an agent left running
/// from another build.
pub const BUILD: &str = env!("GDROX_BUILD");

/// `0.1.0 (build 139)`, for `--version`.
pub const VERSION_LINE: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (build ",
    env!("GDROX_BUILD"),
    ")"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeState {
    Synced,
    Syncing,
    Detached,
    Conflict,
    Excluded,
    Paused,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub version: u32,
    pub request: Request,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Status,
    Pause,
    Resume,
    SyncNow,
    Report,
    Approve {
        enable_write: bool,
    },
    QueryActivityLog {
        days: i64,
        action: Option<String>,
        #[serde(default)]
        path_contains: Option<String>,
        limit: usize,
    },
    GetFolderTree,
    GetFolderPending,
    SelectFolder {
        folder: String,
        mode: String,
        apply: bool,
    },
    ApplyFolderSelections {
        changes: Vec<FolderSelectionChangeDto>,
    },
    ListHolding,
    RestoreHolding {
        id: i64,
    },
    DeleteHolding {
        id: i64,
    },
    EmptyHolding,
    ListSafetyHolds,
    /// One hold with every held path (a listing shows only the first few), #196.
    SafetyHoldPaths {
        id: i64,
    },
    ApproveSafetyHold {
        id: i64,
    },
    RestoreSafetyHold {
        id: i64,
    },
    ListConflicts,
    ResolveConflict {
        id: i64,
        resolution: String,
    },
    ListDisambiguated,
    RenameDisambiguated {
        file_id: String,
        new_name: String,
    },
    ListSharedDrives,
    EnableSharedDrive {
        drive_id: String,
        enabled: bool,
    },
    PollSharedDriveNow {
        drive_id: String,
    },
    GetSettings,
    UpdateSettings {
        pause_on_metered: bool,
        max_download_bytes_per_sec: Option<u64>,
        max_upload_bytes_per_sec: Option<u64>,
        #[serde(default)]
        timezone: Option<String>,
        /// `None` leaves the setting as it is.
        #[serde(default)]
        debug_api_logging: Option<bool>,
    },
    SetWriteMode {
        enabled: bool,
    },
    BadgeStatus {
        rel_path: String,
    },
    DriveLink {
        rel_path: String,
    },
    ExportOfflineCopy {
        rel_path: String,
        format: String,
        dest_path: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub version: u32,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Response>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ResponseEnvelope {
    pub fn ok(payload: Response) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            ok: true,
            payload: Some(payload),
            error: None,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            ok: false,
            payload: None,
            error: Some(message.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileStatusDto {
    pub profile_id: String,
    pub account_email: Option<String>,
    pub sync_root: Option<String>,
    pub sync_mode: ProfileSyncMode,
    pub paused: bool,
    /// Set when the agent paused itself and needs the user: `auth_revoked_paused`,
    /// `root_unmounted_paused`, `root_marker_mismatch` or `disk_full_paused`.
    #[serde(default)]
    pub pause_reason: Option<String>,
    pub last_sync_pst: Option<String>,
    pub queue: QueueSnapshot,
    pub open_conflicts: u64,
    pub held_count: u64,
    pub pending_safety_holds: u64,
    #[serde(default)]
    pub disambiguated_count: u64,
    #[serde(default)]
    pub pause_on_metered: bool,
    #[serde(default = "default_true")]
    pub network_online: bool,
    #[serde(default)]
    pub network_metered: bool,
    #[serde(default)]
    pub on_battery: bool,
    #[serde(default)]
    pub sync_phase: Option<String>,
    /// The agent's [`VERSION`] and [`BUILD`] (#272). Absent from agents older than that.
    #[serde(default)]
    pub agent_version: Option<String>,
    #[serde(default)]
    pub agent_build: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileSettingsDto {
    pub pause_on_metered: bool,
    pub max_download_bytes_per_sec: Option<u64>,
    pub max_upload_bytes_per_sec: Option<u64>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub debug_api_logging: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisambiguatedItemDto {
    pub file_id: String,
    pub drive_name: String,
    pub local_name: String,
    pub rel_path: String,
    pub is_stub: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedDriveDto {
    pub drive_id: String,
    pub name: String,
    pub enabled: bool,
    pub last_polled_pst: Option<String>,
    pub last_activity_pst: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityItemDto {
    pub id: i64,
    pub timestamp_pst: String,
    pub action: String,
    pub rel_path: Option<String>,
    pub bytes: Option<u64>,
    pub outcome: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderSelectionChangeDto {
    pub folder_id: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderTreeNodeDto {
    pub folder_id: String,
    pub name: String,
    pub total_files: u64,
    pub total_bytes: u64,
    pub rule: String,
    pub has_explicit_rule: bool,
    #[serde(default)]
    pub pending_changes: u64,
    #[serde(default)]
    pub active_syncing: bool,
    pub children: Vec<FolderTreeNodeDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldItemDto {
    pub id: i64,
    pub original_path: String,
    pub reason: String,
    pub size_bytes: u64,
    pub held_at_pst: String,
    pub expires_at_pst: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyHoldDto {
    pub id: i64,
    pub status: String,
    pub direction: String,
    pub reason: String,
    pub item_count: u64,
    pub total_bytes: u64,
    pub created_at_pst: String,
    pub sample_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictDto {
    pub id: i64,
    pub kind: String,
    pub file_id: String,
    pub original_path: Option<String>,
    pub conflicted_copy_path: Option<String>,
    pub detected_at_pst: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
// One value per IPC round trip; boxing the status variant would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Pong {
        profile_id: String,
    },
    Status(ProfileStatusDto),
    Report(SyncPlanReport),
    ActivityLog {
        entries: Vec<ActivityItemDto>,
    },
    FolderTree {
        nodes: Vec<FolderTreeNodeDto>,
    },
    FolderPending {
        pending_by_folder: std::collections::HashMap<String, u64>,
        active_folder_id: Option<String>,
    },
    HoldingList {
        items: Vec<HeldItemDto>,
    },
    SafetyHolds {
        holds: Vec<SafetyHoldDto>,
    },
    Conflicts {
        conflicts: Vec<ConflictDto>,
    },
    Disambiguated {
        items: Vec<DisambiguatedItemDto>,
    },
    SharedDrives {
        drives: Vec<SharedDriveDto>,
    },
    Settings(ProfileSettingsDto),
    Badge {
        state: BadgeState,
    },
    DriveLink {
        url: String,
    },
    Message {
        text: String,
    },
}
