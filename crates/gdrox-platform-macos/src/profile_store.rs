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
use std::path::{Path, PathBuf};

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

    /// The other profile whose sync folder equals, contains or sits inside `root`, if any: two
    /// agents must never write the same files (#145). Paths are resolved and compared ignoring
    /// case (APFS default), so a case-sensitive volume may refuse when unsure, never allow.
    pub fn overlapping_root(
        &self,
        profile_id: &ProfileId,
        root: &Path,
    ) -> Result<Option<(ProfileId, PathBuf)>, HostError> {
        // Resolve the nearest existing ancestor (symlinks, `/var` vs `/private/var`) and keep the
        // rest, so a folder that doesn't exist yet compares correctly.
        let key = |p: &Path| -> Vec<String> {
            let mut base = p;
            let mut rest = Vec::new();
            let resolved = loop {
                if let Ok(c) = fs::canonicalize(base) {
                    break c;
                }
                match (base.parent(), base.file_name()) {
                    (Some(parent), Some(name)) => {
                        rest.push(name.to_owned());
                        base = parent;
                    }
                    _ => break base.to_path_buf(),
                }
            };
            resolved
                .components()
                .map(|c| c.as_os_str().to_owned())
                .chain(rest.into_iter().rev())
                .map(|c| c.to_string_lossy().to_lowercase())
                .collect()
        };
        let mine = key(root);
        for other in self.list()? {
            if other.profile_id == *profile_id {
                continue;
            }
            if let Some(theirs) = other.sync_root.as_deref() {
                let t = key(theirs);
                if mine.starts_with(&t) || t.starts_with(&mine) {
                    return Ok(Some((other.profile_id, theirs.to_path_buf())));
                }
            }
        }
        Ok(None)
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

#[cfg(test)]
mod overlap_tests {
    use super::*;

    fn profile(store: &ProfileStore, id: &str, root: &Path) {
        let mut cfg = ProfileConfig::new(ProfileId::new(id).unwrap());
        cfg.sync_root = Some(root.to_path_buf());
        store.save(&cfg).unwrap();
    }

    /// #145: equal, parent and child folders of another profile's root are refused; a sibling
    /// and the profile's own folder are fine.
    #[test]
    fn overlapping_roots_across_profiles_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProfileStore::in_dir(tmp.path().join("profiles"));
        let drive = tmp.path().join("Drive");
        let work = drive.join("Work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(tmp.path().join("Other")).unwrap();
        profile(&store, "work", &work);
        let me = ProfileId::new("personal").unwrap();

        assert!(
            store.overlapping_root(&me, &drive).unwrap().is_some(),
            "parent"
        );
        assert!(
            store.overlapping_root(&me, &work).unwrap().is_some(),
            "equal"
        );
        assert!(
            store
                .overlapping_root(&me, &work.join("Sub"))
                .unwrap()
                .is_some(),
            "child"
        );
        let upper = tmp.path().join("DRIVE").join("work");
        assert!(
            store.overlapping_root(&me, &upper).unwrap().is_some(),
            "case"
        );
        assert!(
            store
                .overlapping_root(&me, &tmp.path().join("Other"))
                .unwrap()
                .is_none()
        );
        let work_id = ProfileId::new("work").unwrap();
        assert!(
            store.overlapping_root(&work_id, &work).unwrap().is_none(),
            "itself"
        );
    }
}
