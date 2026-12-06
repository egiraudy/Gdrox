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
use std::process::Command;

use gdrox_core::{Host, HostConditions, HostError, ProfileId};
use url::Url;

/// macOS `sockaddr_un.sun_path` holds 104 bytes including the trailing NUL.
pub const MACOS_SUN_PATH_MAX: usize = 103;

const ALLOWED_GOOGLE_HOSTS: &[&str] = &[
    "accounts.google.com",
    "drive.google.com",
    "docs.google.com",
    "sheets.google.com",
    "slides.google.com",
    "forms.google.com",
    "sites.google.com",
    "drawings.google.com",
    "mymaps.google.com",
];

#[derive(Debug, Clone)]
pub struct MacOsHost {
    app_group_id: Option<String>,
}

impl MacOsHost {
    pub fn new(app_group_id: Option<String>) -> Self {
        crate::bridge::start_network_monitor();
        Self { app_group_id }
    }

    pub fn from_env() -> Self {
        crate::bridge::start_network_monitor();
        let app_group_id = std::env::var("GDROX_APP_GROUP")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self { app_group_id }
    }

    fn keychain_service(profile: &ProfileId) -> String {
        format!("com.gdrox.profile.{}", profile.as_str())
    }

    fn home_dir() -> Result<PathBuf, HostError> {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| HostError::Other("HOME environment variable is not set".into()))
    }
}

pub fn validate_google_url(raw: &str) -> Result<Url, HostError> {
    let parsed = Url::parse(raw).map_err(|e| HostError::DisallowedUrl(e.to_string()))?;
    if parsed.scheme() != "https" {
        return Err(HostError::DisallowedUrl(format!(
            "only https URLs are allowed, got '{}'",
            parsed.scheme()
        )));
    }
    let Some(host) = parsed.host_str() else {
        return Err(HostError::DisallowedUrl("URL missing host".into()));
    };
    if !ALLOWED_GOOGLE_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return Err(HostError::DisallowedUrl(format!(
            "host '{host}' is not an allowed Google domain"
        )));
    }
    Ok(parsed)
}

#[cfg(target_os = "macos")]
mod keychain {
    use gdrox_core::HostError;
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };

    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    pub fn get(service: &str, account: &str) -> Result<Option<String>, HostError> {
        match get_generic_password(service, account) {
            Ok(bytes) => {
                let s = String::from_utf8(bytes)
                    .map_err(|e| HostError::Other(format!("keychain UTF-8 error: {e}")))?;
                Ok(Some(s))
            }
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(err) => Err(HostError::Other(format!("keychain read error: {err}"))),
        }
    }

    pub fn set(service: &str, account: &str, value: &str) -> Result<(), HostError> {
        set_generic_password(service, account, value.as_bytes())
            .map_err(|err| HostError::Other(format!("keychain write error: {err}")))
    }

    pub fn delete(service: &str, account: &str) -> Result<(), HostError> {
        match delete_generic_password(service, account) {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(err) => Err(HostError::Other(format!("keychain delete error: {err}"))),
        }
    }

    /// Account names under `service`, read from attributes only (no data, so no access prompt).
    pub fn list_accounts(service: &str) -> Result<Vec<String>, HostError> {
        use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(service)
            .load_attributes(true)
            .limit(Limit::All)
            .search();
        match found {
            Ok(items) => Ok(items
                .iter()
                .filter_map(|r| r.simplify_dict()?.get("acct").cloned())
                .collect()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(Vec::new()),
            Err(err) => Err(HostError::Other(format!("keychain list error: {err}"))),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    use gdrox_core::HostError;

    pub fn get(_service: &str, _account: &str) -> Result<Option<String>, HostError> {
        Err(HostError::Other(
            "macOS Keychain unavailable on this OS".into(),
        ))
    }
    pub fn set(_service: &str, _account: &str, _value: &str) -> Result<(), HostError> {
        Err(HostError::Other(
            "macOS Keychain unavailable on this OS".into(),
        ))
    }
    pub fn delete(_service: &str, _account: &str) -> Result<(), HostError> {
        Err(HostError::Other(
            "macOS Keychain unavailable on this OS".into(),
        ))
    }
    pub fn list_accounts(_service: &str) -> Result<Vec<String>, HostError> {
        Ok(Vec::new())
    }
}

/// This Mac's short hostname (e.g. `Alexs-MacBook-Pro`), used in conflicted-copy names.
pub fn device_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for buf.len() bytes; gethostname NUL-terminates on success.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let name = ok
        .then(|| std::ffi::CStr::from_bytes_until_nul(&buf).ok())
        .flatten()
        .and_then(|c| c.to_str().ok())
        .map(|s| s.trim_end_matches(".local").trim().to_string())
        .unwrap_or_default();
    if name.is_empty() { "Mac".into() } else { name }
}

impl Host for MacOsHost {
    fn get_secret(&self, profile: &ProfileId, key: &str) -> Result<Option<String>, HostError> {
        keychain::get(&Self::keychain_service(profile), key)
    }

    fn set_secret(&self, profile: &ProfileId, key: &str, value: &str) -> Result<(), HostError> {
        keychain::set(&Self::keychain_service(profile), key, value)
    }

    fn delete_secret(&self, profile: &ProfileId, key: &str) -> Result<(), HostError> {
        keychain::delete(&Self::keychain_service(profile), key)
    }

    fn list_secret_keys(&self, profile: &ProfileId) -> Result<Vec<String>, HostError> {
        keychain::list_accounts(&Self::keychain_service(profile))
    }

    fn data_dir(&self) -> Result<PathBuf, HostError> {
        Ok(Self::home_dir()?
            .join("Library")
            .join("Application Support")
            .join("Gdrox"))
    }

    fn socket_path(&self, profile: &ProfileId) -> Result<PathBuf, HostError> {
        let base = if let Some(group) = &self.app_group_id {
            Self::home_dir()?
                .join("Library")
                .join("Group Containers")
                .join(group)
                .join("s")
        } else {
            Self::home_dir()?
                .join("Library")
                .join("Caches")
                .join("gdrox")
                .join("s")
        };
        let path = base.join(format!("{}.sock", profile.as_str()));
        let len = path.as_os_str().len();
        if len > MACOS_SUN_PATH_MAX {
            return Err(HostError::SocketPathTooLong {
                path: path.display().to_string(),
                len,
                max: MACOS_SUN_PATH_MAX,
            });
        }
        Ok(path)
    }

    fn open_google_url(&self, url: &str) -> Result<(), HostError> {
        let validated = validate_google_url(url)?;
        let status = Command::new("/usr/bin/open")
            .arg(validated.as_str())
            .status()
            .map_err(|e| HostError::Other(format!("failed to invoke /usr/bin/open: {e}")))?;
        if !status.success() {
            return Err(HostError::Other(format!(
                "/usr/bin/open exited with status {status}"
            )));
        }
        Ok(())
    }

    fn conditions(&self) -> HostConditions {
        crate::bridge::query_host_conditions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_name_is_nonempty_without_local_suffix() {
        let name = device_name();
        assert!(!name.is_empty());
        assert!(!name.ends_with(".local"));
    }

    #[test]
    fn google_url_validation_rejects_non_google_and_http() {
        assert!(validate_google_url("https://accounts.google.com/o/oauth2/v2/auth").is_ok());
        assert!(validate_google_url("https://docs.google.com/document/d/abc/edit").is_ok());
        assert!(validate_google_url("http://accounts.google.com/o/oauth2/v2/auth").is_err());
        assert!(validate_google_url("https://evil.example.com/phish").is_err());
        assert!(validate_google_url("https://accounts.google.com.evil.com/").is_err());
    }

    #[test]
    fn socket_path_fits_within_sun_path_limit() {
        let host = MacOsHost::new(None);
        let id = ProfileId::new("personal").unwrap();
        let path = host.socket_path(&id).unwrap();
        assert!(path.as_os_str().len() <= MACOS_SUN_PATH_MAX);
    }

    #[test]
    fn host_conditions_queries_macos_network_and_power_without_panicking() {
        let host = MacOsHost::new(None);
        let cond = host.conditions();
        // Exercise the live NWPathMonitor + IOKit power source path; booleans should be readable.
        let _ = (cond.network_online, cond.network_metered, cond.on_battery);
    }
}
