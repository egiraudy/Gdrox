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

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use gdrox_core::{Host, HostError, ProfileConfig, ProfileId};

/// Persists non-secret profile metadata (`profile.json`) under `<data_dir>/profiles/<id>/`.
pub struct ProfileStore {
    root_dir: PathBuf,
}

impl ProfileStore {
    pub fn for_host(host: &dyn Host) -> Result<Self, HostError> {
        let root_dir = host.data_dir()?.join("profiles");
        Ok(Self { root_dir })
    }

    pub fn in_dir(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    pub fn profile_dir(&self, id: &ProfileId) -> PathBuf {
        self.root_dir.join(id.as_str())
    }

    fn config_path(&self, id: &ProfileId) -> PathBuf {
        self.profile_dir(id).join("profile.json")
    }

    pub fn load(&self, id: &ProfileId) -> Result<Option<ProfileConfig>, HostError> {
        let path = self.config_path(id);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| HostError::Other(format!("reading {}: {e}", path.display())))?;
        let cfg: ProfileConfig = serde_json::from_str(&raw)
            .map_err(|e| HostError::Other(format!("parsing {}: {e}", path.display())))?;
        Ok(Some(cfg))
    }

    pub fn save(&self, cfg: &ProfileConfig) -> Result<(), HostError> {
        let dir = self.profile_dir(&cfg.profile_id);
        fs::create_dir_all(&dir)
            .map_err(|e| HostError::Other(format!("creating {}: {e}", dir.display())))?;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));

        let path = self.config_path(&cfg.profile_id);
        let tmp = dir.join("profile.json.tmp");
        let serialized = serde_json::to_string_pretty(cfg)
            .map_err(|e| HostError::Other(format!("serializing profile: {e}")))?;
        fs::write(&tmp, serialized)
            .map_err(|e| HostError::Other(format!("writing {}: {e}", tmp.display())))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, &path)
            .map_err(|e| HostError::Other(format!("renaming to {}: {e}", path.display())))?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<ProfileConfig>, HostError> {
        if !self.root_dir.exists() {
            return Ok(Vec::new());
        }
        let mut profiles = Vec::new();
        for entry in fs::read_dir(&self.root_dir)
            .map_err(|e| HostError::Other(format!("listing {}: {e}", self.root_dir.display())))?
        {
            let entry = entry.map_err(|e| HostError::Other(e.to_string()))?;
            let path = entry.path().join("profile.json");
            if path.is_file() {
                let raw = fs::read_to_string(&path)
                    .map_err(|e| HostError::Other(format!("reading {}: {e}", path.display())))?;
                if let Ok(cfg) = serde_json::from_str::<ProfileConfig>(&raw) {
                    profiles.push(cfg);
                }
            }
        }
        profiles.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        Ok(profiles)
    }
}
