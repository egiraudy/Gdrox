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

//! Wire fixtures (#426): the exact JSON this crate puts on the socket for every request and
//! response, checked into `macos/Tests/GdroxIPCTests/Fixtures/` so the Swift tests decode what
//! the agent really sends instead of hand-written JSON.
//!
//! The test fails when a fixture is missing, stale or has no message behind it. Regenerate with
//! `GDROX_UPDATE_FIXTURES=1 cargo test -p gdrox-ipc --test wire_fixtures`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;

use gdrox_core::types::{ActiveWorkerInfo, QueueSnapshot, SyncPlanReport, WorkerDirection};
use gdrox_core::{LocalizedMessage, ProfileSyncMode};
use gdrox_ipc::protocol::{
    ActivityItemDto, BadgeState, ConflictDto, DisambiguatedItemDto, FolderSelectionChangeDto,
    FolderTreeNodeDto, HeldItemDto, PROTOCOL_VERSION, ProfileSettingsDto, ProfileStatusDto,
    Request, RequestEnvelope, Response, ResponseEnvelope, SafetyHoldDto, SharedDriveDto,
};

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../macos/Tests/GdroxIPCTests/Fixtures")
}

fn localized() -> LocalizedMessage {
    LocalizedMessage {
        code: "example_code".into(),
        args: BTreeMap::from([("count".to_string(), "3".to_string())]),
    }
}

fn queue() -> QueueSnapshot {
    QueueSnapshot {
        paused: false,
        queued_downloads: 3,
        queued_download_bytes: 4096,
        queued_uploads: 1,
        queued_upload_bytes: 512,
        queued_metadata_ops: 2,
        active_transfers: 1,
        bytes_per_sec_down: 1000,
        bytes_per_sec_up: 200,
        max_download_workers: 4,
        max_upload_workers: 2,
        active_workers: vec![ActiveWorkerInfo {
            worker_id: 1,
            direction: WorkerDirection::Download,
            rel_path: "Docs/a.txt".into(),
            size_bytes: 2048,
        }],
        quota_used_percent: 12,
        rate_limited_secs: 0,
    }
}

fn status() -> ProfileStatusDto {
    ProfileStatusDto {
        profile_id: "personal".into(),
        account_email: Some("user@example.com".into()),
        sync_root: Some("/Users/test/Gdrox".into()),
        sync_mode: ProfileSyncMode::ReadOnly,
        paused: false,
        pause_reason: Some("disk_full_paused".into()),
        last_sync_pst: Some("2026-12-01 21:45:00 PST".into()),
        queue: queue(),
        open_conflicts: 1,
        held_count: 2,
        pending_safety_holds: 1,
        disambiguated_count: 4,
        pause_on_metered: true,
        network_online: true,
        network_metered: false,
        on_battery: false,
        sync_phase: Some("Comparing local files with Google Drive…".into()),
        sync_phase_code: Some("comparing".into()),
        agent_version: Some("0.1.0".into()),
        agent_build: Some("139".into()),
    }
}

fn tree_node() -> FolderTreeNodeDto {
    FolderTreeNodeDto {
        folder_id: "f1".into(),
        name: "Projects".into(),
        total_files: 10,
        total_bytes: 1_000_000,
        rule: "sync".into(),
        has_explicit_rule: true,
        pending_changes: 2,
        active_syncing: true,
        children: vec![FolderTreeNodeDto {
            folder_id: "f2".into(),
            name: "Sub".into(),
            total_files: 1,
            total_bytes: 10,
            rule: "inherit".into(),
            has_explicit_rule: false,
            pending_changes: 0,
            active_syncing: false,
            children: vec![],
        }],
    }
}

/// One entry per request variant: (fixture name, request).
fn requests() -> Vec<(&'static str, Request)> {
    vec![
        ("ping", Request::Ping),
        ("status", Request::Status),
        ("pause", Request::Pause),
        ("resume", Request::Resume),
        ("sync_now", Request::SyncNow),
        ("report", Request::Report),
        ("approve", Request::Approve { enable_write: true }),
        (
            "query_activity_log",
            Request::QueryActivityLog {
                days: 7,
                action: Some("upload".into()),
                path_contains: Some("report".into()),
                limit: 50,
            },
        ),
        ("get_folder_tree", Request::GetFolderTree),
        ("get_folder_pending", Request::GetFolderPending),
        (
            "select_folder",
            Request::SelectFolder {
                folder: "Projects".into(),
                mode: "sync".into(),
                apply: false,
            },
        ),
        (
            "apply_folder_selections",
            Request::ApplyFolderSelections {
                changes: vec![FolderSelectionChangeDto {
                    folder_id: "f1".into(),
                    mode: "exclude".into(),
                }],
            },
        ),
        ("list_holding", Request::ListHolding),
        ("restore_holding", Request::RestoreHolding { id: 5 }),
        ("delete_holding", Request::DeleteHolding { id: 5 }),
        ("empty_holding", Request::EmptyHolding),
        ("list_safety_holds", Request::ListSafetyHolds),
        ("safety_hold_paths", Request::SafetyHoldPaths { id: 6 }),
        ("approve_safety_hold", Request::ApproveSafetyHold { id: 6 }),
        ("restore_safety_hold", Request::RestoreSafetyHold { id: 6 }),
        ("list_conflicts", Request::ListConflicts),
        (
            "resolve_conflict",
            Request::ResolveConflict {
                id: 7,
                resolution: "keep_both".into(),
            },
        ),
        ("list_disambiguated", Request::ListDisambiguated),
        (
            "rename_disambiguated",
            Request::RenameDisambiguated {
                file_id: "file1".into(),
                new_name: "New name.txt".into(),
            },
        ),
        ("list_shared_drives", Request::ListSharedDrives),
        (
            "enable_shared_drive",
            Request::EnableSharedDrive {
                drive_id: "d1".into(),
                enabled: true,
            },
        ),
        (
            "poll_shared_drive_now",
            Request::PollSharedDriveNow {
                drive_id: "d1".into(),
            },
        ),
        ("get_settings", Request::GetSettings),
        (
            "update_settings",
            Request::UpdateSettings {
                pause_on_metered: true,
                max_download_bytes_per_sec: Some(1_000_000),
                max_upload_bytes_per_sec: None,
                timezone: Some("America/Los_Angeles".into()),
                debug_api_logging: Some(false),
            },
        ),
        ("set_write_mode", Request::SetWriteMode { enabled: true }),
        (
            "badge_status",
            Request::BadgeStatus {
                rel_path: "Docs/a.txt".into(),
            },
        ),
        (
            "drive_link",
            Request::DriveLink {
                rel_path: "Docs/a.txt".into(),
            },
        ),
        (
            "export_offline_copy",
            Request::ExportOfflineCopy {
                rel_path: "Docs/a.gdoc".into(),
                format: "pdf".into(),
                dest_path: "/Users/test/Desktop/a.pdf".into(),
            },
        ),
        ("shutdown", Request::Shutdown),
    ]
}

/// One entry per response variant, plus the error envelopes.
fn responses() -> Vec<(&'static str, ResponseEnvelope)> {
    let report = SyncPlanReport {
        generated_at: Some("2026-12-01T21:45:00Z".parse().unwrap()),
        adopt_count: 1,
        download_count: 2,
        download_bytes: 3000,
        upload_count: 4,
        upload_bytes: 5000,
        conflict_count: 6,
        disambiguation_count: 7,
        skipped_count: 8,
        action_count: 2,
        actions: vec!["download Docs/a.txt".into(), "upload Docs/b.txt".into()],
    };
    let ok = ResponseEnvelope::ok;
    vec![
        (
            "pong",
            ok(Response::Pong {
                profile_id: "personal".into(),
            }),
        ),
        ("status", ok(Response::Status(status()))),
        ("report", ok(Response::Report(report))),
        (
            "activity_log",
            ok(Response::ActivityLog {
                entries: vec![ActivityItemDto {
                    id: 9,
                    timestamp_pst: "2026-12-01 21:45:00 PST".into(),
                    action: "upload".into(),
                    rel_path: Some("Docs/a.txt".into()),
                    bytes: Some(2048),
                    outcome: "ok".into(),
                    detail: Some("done".into()),
                    detail_message: Some(localized()),
                }],
            }),
        ),
        (
            "folder_tree",
            ok(Response::FolderTree {
                nodes: vec![tree_node()],
            }),
        ),
        (
            "folder_pending",
            ok(Response::FolderPending {
                pending_by_folder: HashMap::from([("f1".to_string(), 2)]),
                active_folder_id: Some("f1".into()),
            }),
        ),
        (
            "holding_list",
            ok(Response::HoldingList {
                items: vec![HeldItemDto {
                    id: 5,
                    original_path: "Docs/old.txt".into(),
                    reason: "remote_trashed".into(),
                    reason_message: Some(localized()),
                    size_bytes: 100,
                    held_at_pst: "2026-12-01 21:45:00 PST".into(),
                    expires_at_pst: "2026-12-31 21:45:00 PST".into(),
                }],
            }),
        ),
        (
            "safety_holds",
            ok(Response::SafetyHolds {
                holds: vec![SafetyHoldDto {
                    id: 6,
                    status: "pending".into(),
                    direction: "local_to_remote".into(),
                    reason: "mass_delete".into(),
                    reason_message: Some(localized()),
                    item_count: 120,
                    total_bytes: 9_000_000,
                    created_at_pst: "2026-12-01 21:45:00 PST".into(),
                    sample_paths: vec!["Docs/a.txt".into(), "Docs/b.txt".into()],
                }],
            }),
        ),
        (
            "conflicts",
            ok(Response::Conflicts {
                conflicts: vec![ConflictDto {
                    id: 7,
                    kind: "edit_edit".into(),
                    file_id: "file1".into(),
                    original_path: Some("Docs/a.txt".into()),
                    conflicted_copy_path: Some("Docs/a (conflicted copy).txt".into()),
                    detected_at_pst: "2026-12-01 21:45:00 PST".into(),
                    status: "open".into(),
                }],
            }),
        ),
        (
            "disambiguated",
            ok(Response::Disambiguated {
                items: vec![DisambiguatedItemDto {
                    file_id: "file1".into(),
                    drive_name: "a.txt".into(),
                    local_name: "a (1).txt".into(),
                    rel_path: "Docs/a (1).txt".into(),
                    is_stub: false,
                }],
            }),
        ),
        (
            "shared_drives",
            ok(Response::SharedDrives {
                drives: vec![SharedDriveDto {
                    drive_id: "d1".into(),
                    name: "Team".into(),
                    enabled: true,
                    last_polled_pst: Some("2026-12-01 21:45:00 PST".into()),
                    last_activity_pst: None,
                }],
            }),
        ),
        (
            "settings",
            ok(Response::Settings(ProfileSettingsDto {
                pause_on_metered: true,
                max_download_bytes_per_sec: Some(1_000_000),
                max_upload_bytes_per_sec: None,
                timezone: Some("America/Los_Angeles".into()),
                debug_api_logging: true,
            })),
        ),
        (
            "badge",
            ok(Response::Badge {
                state: BadgeState::Syncing,
            }),
        ),
        (
            "drive_link",
            ok(Response::DriveLink {
                url: "https://drive.google.com/file/d/file1/view".into(),
            }),
        ),
        ("message", ok(Response::message("Paused."))),
        (
            "message_localized",
            ok(Response::localized_message("Paused.", localized())),
        ),
        ("error", ResponseEnvelope::err("no such profile")),
        (
            "error_localized",
            ResponseEnvelope::err_localized("disk is full", localized()),
        ),
    ]
}

fn pretty<T: serde::Serialize>(value: &T) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap();
    text.push('\n');
    text
}

/// Compares `expected` (name → JSON text) with the files in `dir/<prefix>_*.json`, or rewrites
/// them when `GDROX_UPDATE_FIXTURES` is set.
fn check_fixtures(prefix: &str, expected: BTreeMap<String, String>) {
    let dir = fixtures_dir();
    let update = std::env::var_os("GDROX_UPDATE_FIXTURES").is_some();
    let on_disk = |name: &str| dir.join(format!("{prefix}_{name}.json"));
    if update {
        fs::create_dir_all(&dir).unwrap();
        for (name, text) in &expected {
            fs::write(on_disk(name), text).unwrap();
        }
        for entry in fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().file_name().to_string_lossy().into_owned();
            if let Some(name) = file
                .strip_prefix(&format!("{prefix}_"))
                .and_then(|n| n.strip_suffix(".json"))
                && !expected.contains_key(name)
            {
                fs::remove_file(dir.join(&file)).unwrap();
            }
        }
        return;
    }
    let hint =
        "regenerate with GDROX_UPDATE_FIXTURES=1 cargo test -p gdrox-ipc --test wire_fixtures";
    for (name, text) in &expected {
        let found = fs::read_to_string(on_disk(name))
            .unwrap_or_else(|_| panic!("fixture {prefix}_{name}.json is missing; {hint}"));
        assert_eq!(
            &found, text,
            "fixture {prefix}_{name}.json is stale; {hint}"
        );
    }
    for entry in fs::read_dir(&dir).unwrap() {
        let file = entry.unwrap().file_name().to_string_lossy().into_owned();
        if let Some(name) = file
            .strip_prefix(&format!("{prefix}_"))
            .and_then(|n| n.strip_suffix(".json"))
        {
            assert!(
                expected.contains_key(name),
                "fixture {file} has no message behind it; {hint}"
            );
        }
    }
}

#[test]
fn request_fixtures_match_the_protocol() {
    let mut expected = BTreeMap::new();
    for (name, request) in requests() {
        let envelope = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request,
        };
        let text = pretty(&envelope);
        // What the agent reads back is what we wrote.
        let parsed: RequestEnvelope = serde_json::from_str(&text).unwrap();
        assert_eq!(pretty(&parsed), text, "{name} does not round trip");
        assert!(expected.insert(name.to_string(), text).is_none());
    }
    check_fixtures("request", expected);
}

#[test]
fn response_fixtures_match_the_protocol() {
    let mut expected = BTreeMap::new();
    for (name, envelope) in responses() {
        let text = pretty(&envelope);
        let parsed: ResponseEnvelope = serde_json::from_str(&text).unwrap();
        assert_eq!(pretty(&parsed), text, "{name} does not round trip");
        assert!(expected.insert(name.to_string(), text).is_none());
    }
    check_fixtures("response", expected);
}

/// Adding a `Request` or `Response` variant breaks these matches, so a new message cannot ship
/// without a fixture entry above.
#[test]
fn every_message_variant_has_a_fixture() {
    for (_, request) in requests() {
        match request {
            Request::Ping
            | Request::Status
            | Request::Pause
            | Request::Resume
            | Request::SyncNow
            | Request::Report
            | Request::Approve { .. }
            | Request::QueryActivityLog { .. }
            | Request::GetFolderTree
            | Request::GetFolderPending
            | Request::SelectFolder { .. }
            | Request::ApplyFolderSelections { .. }
            | Request::ListHolding
            | Request::RestoreHolding { .. }
            | Request::DeleteHolding { .. }
            | Request::EmptyHolding
            | Request::ListSafetyHolds
            | Request::SafetyHoldPaths { .. }
            | Request::ApproveSafetyHold { .. }
            | Request::RestoreSafetyHold { .. }
            | Request::ListConflicts
            | Request::ResolveConflict { .. }
            | Request::ListDisambiguated
            | Request::RenameDisambiguated { .. }
            | Request::ListSharedDrives
            | Request::EnableSharedDrive { .. }
            | Request::PollSharedDriveNow { .. }
            | Request::GetSettings
            | Request::UpdateSettings { .. }
            | Request::SetWriteMode { .. }
            | Request::BadgeStatus { .. }
            | Request::DriveLink { .. }
            | Request::ExportOfflineCopy { .. }
            | Request::Shutdown => {}
        }
    }
    let kinds = |envelopes: Vec<(&str, ResponseEnvelope)>| -> usize {
        envelopes
            .into_iter()
            .filter_map(|(_, e)| e.payload)
            .inspect(|r| match r {
                Response::Pong { .. }
                | Response::Status(_)
                | Response::Report(_)
                | Response::ActivityLog { .. }
                | Response::FolderTree { .. }
                | Response::FolderPending { .. }
                | Response::HoldingList { .. }
                | Response::SafetyHolds { .. }
                | Response::Conflicts { .. }
                | Response::Disambiguated { .. }
                | Response::SharedDrives { .. }
                | Response::Settings(_)
                | Response::Badge { .. }
                | Response::DriveLink { .. }
                | Response::Message { .. } => {}
            })
            .count()
    };
    assert_eq!(
        kinds(responses()),
        15 + 1,
        "15 kinds plus the localized message"
    );
}
