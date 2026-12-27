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

use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::types::{AccountId, FileId, ProfileId};

/// Explicit lifecycle mode for a profile, enforcing dry-run review and opt-in write mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileSyncMode {
    /// Authenticated, but local sync root and/or Drive folder selection not yet configured.
    Unconfigured,
    /// Configuration saved; dry-run diff report generated and awaiting user review.
    /// Zero local or remote writes are permitted in this mode.
    DryRunPendingReview,
    /// Initial report approved; Drive -> local mirroring only.
    ReadOnly,
    /// User explicitly enabled write mode; bidirectional sync active.
    ReadWrite,
}

/// Non-secret metadata for a profile, stored in `<data_dir>/profiles/<id>/profile.json`.
///
/// Secrets (OAuth client secret, refresh token, access token) are NEVER written to this file;
/// they live exclusively in the OS secret store. Upload session URIs are never written here
/// either; they are journaled in plaintext in `op_journal` (`state.db`, #82).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub profile_id: ProfileId,
    pub account_id: Option<AccountId>,
    pub account_email: Option<String>,
    pub oauth_client_id: Option<String>,
    /// Set by `gdrox auth logout` and cleared by the next sign-in; the app and the Supervisor
    /// start no agent while it is set (#544).
    #[serde(default)]
    pub signed_out: bool,
    pub sync_root: Option<PathBuf>,
    pub sync_mode: ProfileSyncMode,
    pub paused: bool,
    /// Why the agent paused itself (e.g. `auth_revoked_paused`); `None` when the user paused or it is running.
    #[serde(default)]
    pub pause_reason: Option<String>,
    #[serde(default)]
    pub pause_on_metered: bool,
    #[serde(default)]
    pub max_download_bytes_per_sec: Option<u64>,
    #[serde(default)]
    pub max_upload_bytes_per_sec: Option<u64>,
    #[serde(default)]
    pub timezone: Option<String>,
    /// Logs every Drive API call (endpoint, method, query, status, latency, errors; tokens and
    /// upload session URIs redacted) at debug level (#196).
    #[serde(default)]
    pub debug_api_logging: bool,
    /// Also make local names Windows-safe (device names, `<>"\\|?*`, trailing dots or spaces),
    /// for a sync folder that may be copied to Windows. Choose it before the first sync:
    /// turning it on later gives existing items with such names new local names (#197).
    #[serde(default)]
    pub portable_strict_names: bool,
    /// Cached Google Drive "My Drive" root folder ID so `gdrox-agent` can start offline
    /// without making a blocking HTTPS call before binding its IPC socket.
    #[serde(default)]
    pub root_folder_id: Option<FileId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl ProfileConfig {
    /// The naming rules for this profile: the volume's, plus `portable_strict_names`.
    pub fn volume_rules(&self, probed: crate::VolumeRules) -> crate::VolumeRules {
        crate::VolumeRules {
            disallow_windows_reserved: probed.disallow_windows_reserved
                || self.portable_strict_names,
            ..probed
        }
    }

    pub fn new(profile_id: ProfileId) -> Self {
        let now = Timestamp::now();
        Self {
            profile_id,
            account_id: None,
            account_email: None,
            oauth_client_id: None,
            signed_out: false,
            sync_root: None,
            sync_mode: ProfileSyncMode::Unconfigured,
            paused: false,
            pause_reason: None,
            pause_on_metered: false,
            max_download_bytes_per_sec: None,
            max_upload_bytes_per_sec: None,
            timezone: Some(crate::timezone::detect_system_timezone()),
            debug_api_logging: false,
            portable_strict_names: false,
            root_folder_id: None,
            created_at: now,
            updated_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_config_caches_root_folder_id_and_loads_legacy_json() {
        let mut cfg = ProfileConfig::new(ProfileId::new("personal").unwrap());
        cfg.root_folder_id = Some(FileId("0ABRootId123".into()));
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: ProfileConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.root_folder_id, Some(FileId("0ABRootId123".into())));

        // Legacy profile.json without root_folder_id must deserialize with None.
        let legacy = json.replace(r#","root_folder_id":"0ABRootId123""#, "");
        let parsed_legacy: ProfileConfig = serde_json::from_str(&legacy).unwrap();
        assert_eq!(parsed_legacy.root_folder_id, None);
    }
}

#[cfg(test)]
mod portable_names_tests {
    use super::*;

    /// #197: `portable_strict_names` adds Windows-safe names to whatever the volume reports.
    #[test]
    fn portable_strict_names_adds_windows_rules() {
        let mut cfg = ProfileConfig::new(ProfileId::new("p").unwrap());
        let mac = crate::VolumeRules::macos_apfs_default();
        assert_eq!(cfg.volume_rules(mac.clone()), mac);
        cfg.portable_strict_names = true;
        let rules = cfg.volume_rules(mac.clone());
        assert!(rules.disallow_windows_reserved);
        assert_eq!(rules.case_sensitivity, mac.case_sensitivity);
    }
}
