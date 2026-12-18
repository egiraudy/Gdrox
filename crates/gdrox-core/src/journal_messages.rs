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

//! Localizable Journal details written by the agent and the CLI (#367).
//!
//! The agent and the CLI log the same events (a mode change, a saved configuration) and must
//! use the same code for the same event, so the builders live here. Each call site still
//! writes its English `detail` (what the CLI prints); these messages let the macOS app render
//! the detail in the active language. Keep this list, the `gdrox-ipc` registry and the Swift
//! renderer in step (a parity test checks all three).

use crate::profile::ProfileSyncMode;
use crate::types::LocalizedMessage;

pub const JOURNAL_MODE_APPROVED: &str = "journal_mode_approved";
pub const JOURNAL_MODE_CHANGED: &str = "journal_mode_changed";
pub const JOURNAL_CONFIG_SAVED: &str = "journal_config_saved";
pub const JOURNAL_SETTINGS_UPDATED: &str = "journal_settings_updated";
pub const JOURNAL_RENAME_DISAMBIGUATED: &str = "journal_rename_disambiguated";
pub const JOURNAL_EXPORT_OFFLINE_COPY: &str = "journal_export_offline_copy";
pub const JOURNAL_PAUSE_ROOT_MOVED: &str = "journal_pause_root_moved";
pub const JOURNAL_PAUSE_ROOT_UNAVAILABLE: &str = "journal_pause_root_unavailable";
pub const JOURNAL_PAUSE_ROOT_MARKER: &str = "journal_pause_root_marker";
pub const JOURNAL_PAUSE_DB_CORRUPT: &str = "journal_pause_db_corrupt";
pub const JOURNAL_PAUSE_AUTH_REVOKED: &str = "journal_pause_auth_revoked";
pub const JOURNAL_PAUSE_DISK_FULL: &str = "journal_pause_disk_full";

/// Every persisted message code written by the agent and the CLI (#367).
pub const AGENT_CLI_PERSISTED_MESSAGE_CODES: &[&str] = &[
    JOURNAL_MODE_APPROVED,
    JOURNAL_MODE_CHANGED,
    JOURNAL_CONFIG_SAVED,
    JOURNAL_SETTINGS_UPDATED,
    JOURNAL_RENAME_DISAMBIGUATED,
    JOURNAL_EXPORT_OFFLINE_COPY,
    JOURNAL_PAUSE_ROOT_MOVED,
    JOURNAL_PAUSE_ROOT_UNAVAILABLE,
    JOURNAL_PAUSE_ROOT_MARKER,
    JOURNAL_PAUSE_DB_CORRUPT,
    JOURNAL_PAUSE_AUTH_REVOKED,
    JOURNAL_PAUSE_DISK_FULL,
];

fn mode_arg(mode: ProfileSyncMode) -> &'static str {
    match mode {
        ProfileSyncMode::Unconfigured => "unconfigured",
        ProfileSyncMode::DryRunPendingReview => "dry_run_pending_review",
        ProfileSyncMode::ReadOnly => "read_only",
        ProfileSyncMode::ReadWrite => "read_write",
    }
}

/// The initial report was approved and the profile is now in `mode`.
pub fn mode_approved(mode: ProfileSyncMode) -> LocalizedMessage {
    LocalizedMessage::new(JOURNAL_MODE_APPROVED).with_arg("mode", mode_arg(mode))
}

/// The sync mode was changed to `mode`.
pub fn mode_changed(mode: ProfileSyncMode) -> LocalizedMessage {
    LocalizedMessage::new(JOURNAL_MODE_CHANGED).with_arg("mode", mode_arg(mode))
}

/// The sync folder and Drive folder were saved and await dry-run review.
pub fn config_saved(root: &str) -> LocalizedMessage {
    LocalizedMessage::new(JOURNAL_CONFIG_SAVED).with_arg("root", root)
}

/// Settings were saved. A limit of `None` means unlimited.
pub fn settings_updated(
    pause_on_metered: bool,
    download_limit: Option<u64>,
    upload_limit: Option<u64>,
    timezone: &str,
    debug_api_logging: bool,
) -> LocalizedMessage {
    let mut msg = LocalizedMessage::new(JOURNAL_SETTINGS_UPDATED)
        .with_arg("pause_on_metered", pause_on_metered)
        .with_arg("timezone", timezone)
        .with_arg("debug_api_logging", debug_api_logging);
    if let Some(v) = download_limit {
        msg = msg.with_arg("download_bytes_per_sec", v);
    }
    if let Some(v) = upload_limit {
        msg = msg.with_arg("upload_bytes_per_sec", v);
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn codes_are_unique_and_prefixed() {
        let mut seen = HashSet::new();
        for code in AGENT_CLI_PERSISTED_MESSAGE_CODES {
            assert!(code.starts_with("journal_"), "{code}");
            assert!(seen.insert(*code), "duplicate code: {code}");
        }
    }

    #[test]
    fn mode_messages_name_the_mode() {
        let m = mode_changed(ProfileSyncMode::ReadWrite);
        assert_eq!(m.code, JOURNAL_MODE_CHANGED);
        assert_eq!(m.args["mode"], "read_write");
        assert_eq!(
            mode_approved(ProfileSyncMode::ReadOnly).args["mode"],
            "read_only"
        );
    }

    #[test]
    fn settings_message_omits_unlimited_limits() {
        let m = settings_updated(true, None, Some(2048), "UTC", false);
        assert_eq!(m.args["pause_on_metered"], "true");
        assert!(!m.args.contains_key("download_bytes_per_sec"));
        assert_eq!(m.args["upload_bytes_per_sec"], "2048");
        assert_eq!(m.args["debug_api_logging"], "false");
    }
}
