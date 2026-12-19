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

pub use gdrox_core::LocalizedMessage;
use gdrox_core::{ProfileSyncMode, QueueSnapshot, SyncPlanReport};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

/// Every `sync_phase_code` the agent may report in [`ProfileStatusDto`].
/// Keep in sync with `GdroxIPC` Swift mappings (`GdroxIPCTests` verifies every code).
pub const SYNC_PHASE_CODES: &[&str] = &[
    "refreshing_initial_status",
    "refreshing_status",
    "checking_interrupted_transfers",
    "checking_drive_changes",
    "comparing_local_and_drive",
    "syncing_changes",
];

/// Every structured message or error `code` the agent may emit in [`LocalizedMessage`].
/// Keep in sync with `GdroxIPC` Swift mappings (`GdroxIPCTests` verifies every code).
pub const AGENT_MESSAGE_CODES: &[&str] = &[
    "selection_no_changes",
    "selection_applied",
    "selection_blocked_dirty",
    "selection_blocked_moved",
    "selection_blocked_unreadable",
    "selection_detached_kept",
    "selection_detached_no_local",
    "holding_restored",
    "holding_deleted",
    "holding_emptied",
    "safety_hold_approved",
    "safety_hold_restored",
    "conflict_resolved_keep_both",
    "conflict_resolved_keep_remote",
    "conflict_resolved_keep_local",
    "conflict_resolved_delete_again",
    "disambiguated_renamed",
    "shared_drive_enabled",
    "shared_drive_disabled",
    "shared_drive_polled",
    "offline_copy_exported",
    "shutting_down",
    "error_drive_not_indexed",
    "error_report_before_approve",
    "error_root_files_cannot_detach",
    "error_invalid_target_filename",
    "error_write_mode_required_for_rename",
    "error_shared_drive_not_found",
    "error_approve_before_write_mode",
    "error_not_exportable_document",
    "error_unsupported_export_format",
    "error_export_too_large",
];

/// Every structured persisted message `code` stored alongside `activity_log.detail`,
/// `safety_hold.reason`, and `held_item.reason` (#340, #363).
/// Keep in sync with `GdroxIPC` Swift mappings (`GdroxIPCTests` verifies every code).
pub const PERSISTED_MESSAGE_CODES: &[&str] = &[
    "safety_reason_ransomware_burst",
    "safety_reason_upload_excluded_merge",
    "safety_reason_preconditions_not_met",
    "safety_reason_top_level_folder",
    "safety_reason_shared_drive_access_lost",
    "safety_reason_workspace_stubs",
    "safety_reason_10m_count",
    "safety_reason_10m_bytes",
    "safety_reason_10m_ratio",
    "safety_reason_24h_count",
    "safety_reason_24h_ratio",
    "journal_safety_hold",
    "journal_safety_hold_approved",
    "journal_safety_hold_restored",
    "journal_renamed_local",
    "journal_renamed_remote",
    "journal_hold_local",
    "journal_selective_merge",
    "journal_replace_partial",
    "journal_download_recovery_failed",
    "journal_index_rebuilt",
    "journal_shared_drive_access_revoked",
    "journal_restore_read_only",
    "journal_restore_not_trashable",
    "journal_conflict_edit_edit_local_preserved",
    "journal_conflict_edit_vs_delete_local_kept",
    "journal_skip_symlink",
    "journal_skip_detached_collision",
    "journal_detach_moved_item",
    "journal_name_held",
    "journal_trash_denied",
    "journal_trash_aborted_remote_edited",
    "journal_trash_folder_kept_unconfirmed",
    "journal_trash_folder_kept_children",
    "journal_trashed_to_drive",
    "journal_package_note",
    "journal_stub_duplicate_local",
    "journal_conflict_upload_remote_deleted",
    "journal_conflict_remote_changed_before_upload",
    "journal_conflict_revision_race",
    "journal_edit_beat_delete",
    "journal_upload_new_recovered",
    "journal_upload_new_resumed",
    "journal_upload_update_resumed",
    "journal_download_recovery_mismatch",
    "journal_conflict_swap_race",
    "journal_conflict_swap_interrupted",
    "journal_conflict_swap_recovered",
    "journal_conflict_staging_recovery_swap",
    "journal_conflict_verified_recovery_swap",
    "journal_conflict_resolved_keep_both",
    "journal_conflict_resolved_delete_again",
    "journal_conflict_resolved_keep_remote",
    "journal_conflict_resolved_keep_local",
    "journal_holding_restored",
    "journal_holding_deleted",
    "journal_holding_returned_edit",
    "journal_selective_excluded_absent",
    "journal_selective_blocked_dirty",
    "journal_selective_removed_clean",
    "journal_selective_detached_kept_local",
    "journal_selective_detached_no_local",
    "journal_selective_saved",
    "journal_held_unchecked_temp",
    "journal_held_unchecked_changed",
    "journal_mode_approved",
    "journal_mode_changed",
    "journal_config_saved",
    "journal_settings_updated",
    "journal_rename_disambiguated",
    "journal_export_offline_copy",
    "journal_pause_root_moved",
    "journal_pause_root_unavailable",
    "journal_pause_root_marker",
    "journal_pause_db_corrupt",
    "journal_pause_auth_revoked",
    "journal_pause_disk_full",
];

/// Every `conflict.kind` stored by `gdrox-core` (#264).
pub const CONFLICT_KINDS: &[&str] = &[
    "edit_edit_conflict",
    "edit_vs_delete",
    "initial_merge_conflict",
    "pre_upload_edit_conflict",
    "revision_race_conflict",
    "swap_race_conflict",
    "swap_race_conflict_recovered",
];

/// Every fixed `held_item.reason` stored by `gdrox-core` (#264).
pub const HELD_ITEM_REASONS: &[&str] = &[
    "remote_deleted_or_excluded",
    "shared_access_revoked",
    "conflict_resolved_delete_again",
    "conflict_resolved_keep_remote",
    "conflict_resolved_keep_local_displaced",
    "conflict_resolved_keep_local_source",
    "replaced_version",
    "replaced_version_recovered",
];

/// Every `safety_hold.status` stored by `gdrox-core` (#264).
pub const SAFETY_HOLD_STATUSES: &[&str] =
    &["pending", "approved", "restored", "executed", "superseded"];

/// Every `activity_log.action` recorded by `gdrox-core`, `gdrox-agent`, and `gdrox-cli` (#264).
pub const ACTIVITY_ACTIONS: &[&str] = &[
    "download_new",
    "download_replace",
    "restore_deleted",
    "write_stub",
    "create_dir",
    "create_remote_dir",
    "upload_new",
    "upload_update",
    "upload_new_recovered",
    "upload_new_resumed",
    "upload_update_resumed",
    "rename_local",
    "rename_remote",
    "rename_disambiguated",
    "trash_remote",
    "trash_remote_denied",
    "trash_remote_aborted",
    "trash_remote_folder_kept",
    "hold_local",
    "holding_restored",
    "holding_delete",
    "conflict_edit_edit",
    "conflict_edit_vs_delete",
    "conflict_revision_race",
    "conflict_preserved",
    "conflict_resolved",
    "safety_hold",
    "safety_hold_approved",
    "safety_hold_restored",
    "selective_include",
    "selective_exclude",
    "selective_exclude_hold",
    "selective_detach",
    "selective_merge",
    "export_offline_copy",
    "skip_symlink",
    "stub_duplicate_local",
    "replace_partial",
    "download_recovery_failed",
    "download_recovery_mismatch",
    "index_rebuilt",
    "shared_drive_access_revoked",
    "pause",
    "resume",
    "mode_approved",
    "mode_changed",
    "settings_updated",
    "config_saved",
    "auth_revoked_paused",
    "root_unmounted_paused",
    "root_marker_mismatch",
    "disk_full_paused",
    "db_corrupt_paused",
];

/// Every `activity_log.outcome` recorded by `gdrox-core`, `gdrox-agent`, and `gdrox-cli` (#264).
pub const ACTIVITY_OUTCOMES: &[&str] = &[
    "ok",
    "error",
    "skipped",
    "held",
    "blocked",
    "conflict",
    "approved",
    "restored",
    "paused_for_review",
    "deferred",
    "quarantined",
    "paused",
    "dry_run_pending_review",
    "incomplete",
];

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
    /// Optional structured code + arguments for localizable agent errors (#264).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<LocalizedMessage>,
}

impl ResponseEnvelope {
    pub fn ok(payload: Response) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            ok: true,
            payload: Some(payload),
            error: None,
            error_message: None,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            ok: false,
            payload: None,
            error: Some(message.into()),
            error_message: None,
        }
    }

    pub fn err_localized(message: impl Into<String>, localized: LocalizedMessage) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            ok: false,
            payload: None,
            error: Some(message.into()),
            error_message: Some(localized),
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
    /// Stable machine code matching `sync_phase` for UI localization (#264); absent from older agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_phase_code: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_message: Option<LocalizedMessage>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_message: Option<LocalizedMessage>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_message: Option<LocalizedMessage>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<LocalizedMessage>,
    },
}

impl Response {
    pub fn message(text: impl Into<String>) -> Self {
        Self::Message {
            text: text.into(),
            message: None,
        }
    }

    pub fn localized_message(text: impl Into<String>, message: LocalizedMessage) -> Self {
        Self::Message {
            text: text.into(),
            message: Some(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn localized_message_codes_are_unique_and_non_empty() {
        let mut seen = HashSet::new();
        for code in AGENT_MESSAGE_CODES
            .iter()
            .chain(SYNC_PHASE_CODES.iter())
            .chain(PERSISTED_MESSAGE_CODES.iter())
        {
            assert!(!code.is_empty());
            assert!(seen.insert(*code), "duplicate code: {code}");
        }
        for group in [
            CONFLICT_KINDS,
            HELD_ITEM_REASONS,
            SAFETY_HOLD_STATUSES,
            ACTIVITY_ACTIONS,
            ACTIVITY_OUTCOMES,
        ] {
            let mut group_seen = HashSet::new();
            for code in group {
                assert!(!code.is_empty());
                assert!(group_seen.insert(*code), "duplicate domain code: {code}");
            }
        }
    }

    #[test]
    fn safety_persisted_codes_are_registered_in_protocol() {
        let registered: HashSet<&str> = PERSISTED_MESSAGE_CODES.iter().copied().collect();
        for code in gdrox_core::safety::SAFETY_PERSISTED_MESSAGE_CODES {
            assert!(
                registered.contains(*code),
                "missing safety persisted code in PERSISTED_MESSAGE_CODES: {code}"
            );
        }
    }

    #[test]
    fn executor_persisted_codes_are_registered_in_protocol() {
        let registered: HashSet<&str> = PERSISTED_MESSAGE_CODES.iter().copied().collect();
        let executor_codes = gdrox_core::executor::executor_persisted_message_codes();
        assert!(executor_codes.len() >= 36, "executor lost journal codes");
        let mut seen = HashSet::new();
        for code in executor_codes {
            assert!(seen.insert(code), "duplicate executor code: {code}");
            assert!(
                registered.contains(code),
                "missing executor persisted code in PERSISTED_MESSAGE_CODES: {code}"
            );
        }
    }

    #[test]
    fn conflict_holding_and_selective_codes_are_registered_in_protocol() {
        let registered: HashSet<&str> = PERSISTED_MESSAGE_CODES.iter().copied().collect();
        let mut seen = HashSet::new();
        let groups = [
            gdrox_core::conflicts::CONFLICT_PERSISTED_MESSAGE_CODES,
            gdrox_core::holding::HOLDING_PERSISTED_MESSAGE_CODES,
            gdrox_core::selective::SELECTIVE_PERSISTED_MESSAGE_CODES,
        ];
        assert_eq!(groups.iter().map(|g| g.len()).sum::<usize>(), 15);
        for code in groups.iter().flat_map(|g| g.iter()) {
            assert!(seen.insert(*code), "duplicate code: {code}");
            assert!(
                registered.contains(code),
                "missing persisted code in PERSISTED_MESSAGE_CODES: {code}"
            );
        }
    }

    #[test]
    fn agent_and_cli_codes_are_registered_in_protocol() {
        let registered: HashSet<&str> = PERSISTED_MESSAGE_CODES.iter().copied().collect();
        let codes = gdrox_core::journal_messages::AGENT_CLI_PERSISTED_MESSAGE_CODES;
        assert_eq!(codes.len(), 12);
        for code in codes {
            assert!(
                registered.contains(code),
                "missing persisted code in PERSISTED_MESSAGE_CODES: {code}"
            );
        }
    }

    #[test]
    fn localized_message_round_trips_and_remains_backward_compatible() {
        let msg = LocalizedMessage::new("selection_applied")
            .with_arg("changes", 2)
            .with_arg("purged", 3)
            .with_arg("held", 1);
        let env = ResponseEnvelope::ok(Response::localized_message(
            "Saved 2 folder selection change(s).",
            msg.clone(),
        ));
        let json = serde_json::to_string(&env).unwrap();
        let decoded: ResponseEnvelope = serde_json::from_str(&json).unwrap();
        match decoded.payload {
            Some(Response::Message { text, message }) => {
                assert_eq!(text, "Saved 2 folder selection change(s).");
                assert_eq!(message, Some(msg));
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        // Legacy payload without `message` or `error_message` still decodes cleanly.
        let legacy = r#"{"version":1,"ok":true,"payload":{"kind":"message","text":"Done."}}"#;
        let decoded_legacy: ResponseEnvelope = serde_json::from_str(legacy).unwrap();
        assert!(decoded_legacy.error_message.is_none());
        match decoded_legacy.payload {
            Some(Response::Message { text, message }) => {
                assert_eq!(text, "Done.");
                assert!(message.is_none());
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn persisted_dtos_round_trip_localized_messages_and_stay_backward_compatible() {
        let act_msg = LocalizedMessage::new("act_code").with_arg("n", 3);
        let hold_msg = LocalizedMessage::new("hold_code").with_arg("count", 10);
        let held_msg = LocalizedMessage::new("held_code").with_arg("folder", "Taxes");

        let env = ResponseEnvelope::ok(Response::ActivityLog {
            entries: vec![ActivityItemDto {
                id: 1,
                timestamp_pst: "2026-12-15 10:00:00 PST".into(),
                action: "download_new".into(),
                rel_path: Some("a.txt".into()),
                bytes: Some(42),
                outcome: "ok".into(),
                detail: Some("English detail".into()),
                detail_message: Some(act_msg.clone()),
            }],
        });
        let decoded: ResponseEnvelope =
            serde_json::from_str(&serde_json::to_string(&env).unwrap()).unwrap();
        match decoded.payload {
            Some(Response::ActivityLog { entries }) => {
                assert_eq!(entries[0].detail_message, Some(act_msg));
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let hold_env = ResponseEnvelope::ok(Response::SafetyHolds {
            holds: vec![SafetyHoldDto {
                id: 2,
                status: "pending".into(),
                direction: "local_to_remote".into(),
                reason: "English reason".into(),
                reason_message: Some(hold_msg.clone()),
                item_count: 10,
                total_bytes: 1024,
                created_at_pst: "2026-12-15 10:00:00 PST".into(),
                sample_paths: vec!["a.txt".into()],
            }],
        });
        let decoded_hold: ResponseEnvelope =
            serde_json::from_str(&serde_json::to_string(&hold_env).unwrap()).unwrap();
        match decoded_hold.payload {
            Some(Response::SafetyHolds { holds }) => {
                assert_eq!(holds[0].reason_message, Some(hold_msg));
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let held_env = ResponseEnvelope::ok(Response::HoldingList {
            items: vec![HeldItemDto {
                id: 3,
                original_path: "Taxes/tmp~".into(),
                reason: "English held reason".into(),
                reason_message: Some(held_msg.clone()),
                size_bytes: 5,
                held_at_pst: "2026-12-15 10:00:00 PST".into(),
                expires_at_pst: "2027-01-14 10:00:00 PST".into(),
            }],
        });
        let decoded_held: ResponseEnvelope =
            serde_json::from_str(&serde_json::to_string(&held_env).unwrap()).unwrap();
        match decoded_held.payload {
            Some(Response::HoldingList { items }) => {
                assert_eq!(items[0].reason_message, Some(held_msg));
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        // Legacy JSON without `detail_message` or `reason_message` decodes cleanly.
        let legacy_act = r#"{"id":1,"timestamp_pst":"2026-12-15 10:00:00 PST","action":"download_new","rel_path":null,"bytes":null,"outcome":"ok","detail":"Legacy"}"#;
        let parsed_act: ActivityItemDto = serde_json::from_str(legacy_act).unwrap();
        assert_eq!(parsed_act.detail_message, None);

        let legacy_hold = r#"{"id":2,"status":"pending","direction":"local_to_remote","reason":"Legacy","item_count":1,"total_bytes":10,"created_at_pst":"2026-12-15 10:00:00 PST","sample_paths":[]}"#;
        let parsed_hold: SafetyHoldDto = serde_json::from_str(legacy_hold).unwrap();
        assert_eq!(parsed_hold.reason_message, None);

        let legacy_held = r#"{"id":3,"original_path":"a.txt","reason":"replaced_version","size_bytes":10,"held_at_pst":"2026-12-15 10:00:00 PST","expires_at_pst":"2027-01-14 10:00:00 PST"}"#;
        let parsed_held: HeldItemDto = serde_json::from_str(legacy_held).unwrap();
        assert_eq!(parsed_held.reason_message, None);
    }

    #[test]
    fn ipc_report_timestamp_round_trips_as_rfc3339_wire_format() {
        let whole: jiff::Timestamp = "2026-05-01T10:00:00Z".parse().unwrap();
        let report = SyncPlanReport {
            generated_at: Some(whole),
            adopt_count: 1,
            download_count: 2,
            download_bytes: 3,
            upload_count: 4,
            upload_bytes: 5,
            conflict_count: 0,
            disambiguation_count: 0,
            skipped_count: 0,
            action_count: 0,
            actions: Vec::new(),
        };
        let env = ResponseEnvelope::ok(Response::Report(report.clone()));
        let json = serde_json::to_string(&env).unwrap();
        assert!(
            json.contains(r#""generated_at":"2026-05-01T10:00:00Z""#),
            "unexpected wire JSON: {json}"
        );
        let decoded: ResponseEnvelope = serde_json::from_str(&json).unwrap();
        match decoded.payload {
            Some(Response::Report(round_tripped)) => assert_eq!(round_tripped, report),
            other => panic!("unexpected payload: {other:?}"),
        }

        // Subsecond precision serializes in RFC 3339 UTC (`Z`) and round-trips losslessly.
        let subsec = jiff::Timestamp::new(1_777_629_600, 123_456_789).unwrap();
        let subsec_env = ResponseEnvelope::ok(Response::Report(SyncPlanReport {
            generated_at: Some(subsec),
            ..SyncPlanReport::default()
        }));
        let subsec_json = serde_json::to_string(&subsec_env).unwrap();
        assert!(
            subsec_json.contains(r#""generated_at":"2026-05-01T10:00:00.123456789Z""#),
            "unexpected subsecond wire JSON: {subsec_json}"
        );
        let decoded_subsec: ResponseEnvelope = serde_json::from_str(&subsec_json).unwrap();
        match decoded_subsec.payload {
            Some(Response::Report(r)) => assert_eq!(r.generated_at, Some(subsec)),
            other => panic!("unexpected payload: {other:?}"),
        }

        // Legacy RFC 3339 forms (trailing-zero fractional seconds and explicit `+00:00` offset)
        // decode to the exact instant.
        for (raw, expected) in [
            (
                "2026-05-01T10:00:00Z",
                jiff::Timestamp::new(1_777_629_600, 0).unwrap(),
            ),
            (
                "2026-05-01T10:00:00.100Z",
                jiff::Timestamp::new(1_777_629_600, 100_000_000).unwrap(),
            ),
            (
                "2026-05-01T10:00:00.123456+00:00",
                jiff::Timestamp::new(1_777_629_600, 123_456_000).unwrap(),
            ),
        ] {
            let wire = format!(
                r#"{{"version":1,"ok":true,"payload":{{"kind":"report","generated_at":"{raw}","adopt_count":0,"download_count":0,"download_bytes":0,"upload_count":0,"upload_bytes":0,"conflict_count":0,"disambiguation_count":0,"skipped_count":0}}}}"#
            );
            let parsed: ResponseEnvelope = serde_json::from_str(&wire).unwrap();
            match parsed.payload {
                Some(Response::Report(r)) => assert_eq!(r.generated_at, Some(expected), "{raw}"),
                other => panic!("unexpected payload for {raw}: {other:?}"),
            }
        }
    }
}
