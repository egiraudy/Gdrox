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

//! Portable Gdrox sync engine core.
//!
//! Contains all domain types, portable platform/provider traits, safety gate
//! primitives, and profile state definitions. This crate must never directly
//! invoke OS APIs or perform network I/O.

pub mod conflicts;
pub mod db;
pub mod executor;
pub mod hash;
pub mod holding;
pub mod journal_messages;
pub mod naming;
pub mod planner;
pub mod profile;
pub mod safety;
pub mod selective;
pub mod stubs;
pub mod timezone;
pub mod traits;
pub mod types;
pub mod updater;

pub use conflicts::{
    ConflictError, ConflictPaths, ConflictResolution, resolve_conflict, resolve_conflict_paths,
};
pub use db::{
    ACTIVITY_LOG_RETENTION_DAYS, ConflictRow, DbError, HeldItemRow, SafetyHoldRow, SelectionMode,
    SharedDriveRow, StateDb,
};
pub use executor::{
    CrashPoint, DEFAULT_CONCURRENT_DOWNLOADS, DEFAULT_CONCURRENT_UPLOADS, EchoTracker, ExecError,
    ExecOptions, ExecutionSummary, FolderPendingSnapshot, SyncController,
    compute_pending_by_folder, execute_plan, execute_plan_with_options, poll_feed_changes,
    rebuild_remote_index_no_deletes, recover_on_launch, remove_keychain_upload_sessions,
    should_poll_shared_drive, sync_shared_drives_discovery,
};
pub use hash::{DualHasher, hash_bytes};
pub use holding::{
    HoldingError, delete_held_item, empty_holding, purge_expired_held_items, restore_held_item,
    return_edited_held_items,
};
pub use naming::{
    AssignedName, IgnoreKind, SiblingCandidate, classify_ignore, local_name_to_drive_name, name_key,
};
pub use planner::{
    LOCAL_DISAPPEARANCE_HOLD_SECS, PlanContext, PlannedOp, SyncPlan, TreeState, format_bytes, plan,
};
pub use profile::{ProfileConfig, ProfileSyncMode};
pub use safety::{
    AllowedDeletes, ApprovedUploads, DeleteDirection, GateDecision, PurgePermit, SAMPLE_PATHS,
    SafetyGate, SafetyHoldManifest, SafetyPreconditions, SafetyThresholds, looks_scrambled,
};
pub use selective::{
    ApplySelectionBatchOutcome, BlockReason, BlockedFolder, DetachOutcome, FolderSelectionChange,
    FolderSelectionChangeMode, FolderSizeSummary, FolderTreeNode, ROOT_FILES_ROW_NAME,
    ROOT_FILES_RULE_ID, SelectiveCrashPoint, SelectiveError, UncheckOutcome,
    apply_folder_selection_batch, build_folder_tree, check_selection_fits,
    compute_top_level_folder_sizes, detach_folder, find_selectable_folder, recheck_folder_preview,
    resolve_folder_rel_path, root_file_mode, root_files_rule_id, selection_download_bytes,
    uncheck_folder,
};
pub use stubs::{
    FOLDER_MIME_TYPE, SHORTCUT_MIME_TYPE, StubKind, StubPayload, append_google_url_hints,
    is_drive_folder,
};
pub use timezone::{DisplayTimeZone, detect_system_timezone, resolve_timezone, validate_timezone};
pub use traits::{
    FsError, Host, HostConditions, HostError, LocalFs, RemoteError, RemoteProvider, SessionJournal,
    Watcher,
};
pub use types::*;
pub use updater::{
    DEFAULT_ALLOWED_UPDATE_HOSTS, ReleaseManifest, SemVer, UPDATE_SIGNING_PUBLIC_KEY_B64,
    UpdateCheckOutcome, UpdateError, evaluate_signed_release_manifest, os_version_at_least,
    sign_manifest, validate_update_url, verify_artifact_sha256, verify_manifest_signature,
};
