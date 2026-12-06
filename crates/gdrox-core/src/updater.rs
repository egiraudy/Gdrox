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

//! Signed release manifest parsing and verification for Gdrox auto-updates.
//!
//! Enforces HTTPS-only download URLs on trusted release origins, strict SemVer
//! upgrade ordering (never downgrades), and SHA-256 artifact checksum validation
//! before staging any macOS `.app` update (which is further verified with `codesign`
//! and Gatekeeper `spctl` on macOS).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::hash::hash_bytes;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UpdateError {
    #[error("invalid semantic version '{0}'")]
    InvalidVersion(String),
    #[error("disallowed update URL '{0}' (must be HTTPS on an allowed release host)")]
    DisallowedUrl(String),
    #[error("invalid SHA-256 digest '{0}'")]
    InvalidChecksum(String),
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("manifest JSON error: {0}")]
    ParseError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre_release: Option<String>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let base =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if base != std::cmp::Ordering::Equal {
            return base;
        }
        // Per SemVer 2.0.0: a release without prerelease tag has higher precedence than a prerelease.
        match (&self.pre_release, &other.pre_release) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => compare_prerelease(a, b),
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    for (pa, pb) in a.split('.').zip(b.split('.')) {
        let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            (Err(_), Err(_)) => pa.cmp(pb),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.split('.').count().cmp(&b.split('.').count())
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let trimmed = raw.trim().trim_start_matches('v');
        let without_build = trimmed.split('+').next().unwrap_or("");
        let (core, pre_release) = match without_build.split_once('-') {
            Some((c, pre)) if !pre.is_empty() => (c, Some(pre.to_string())),
            Some(_) => return Err(UpdateError::InvalidVersion(raw.to_string())),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| UpdateError::InvalidVersion(raw.to_string()))?;
        let minor = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| UpdateError::InvalidVersion(raw.to_string()))?;
        let patch = parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| UpdateError::InvalidVersion(raw.to_string()))?;
        if parts.next().is_some() {
            return Err(UpdateError::InvalidVersion(raw.to_string()));
        }
        Ok(Self {
            major,
            minor,
            patch,
            pre_release,
        })
    }
}

/// JSON release manifest published alongside signed/notarized macOS `.zip`/`.dmg` builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    pub download_url: String,
    pub sha256: String,
    #[serde(default)]
    pub release_notes: String,
    #[serde(default)]
    pub published_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub min_macos_version: Option<String>,
    /// Optional detached signature (hex) for release signing verification.
    #[serde(default)]
    pub signature_hex: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current: String,
    },
    UpdateAvailable {
        current: String,
        manifest: ReleaseManifest,
    },
}

pub const DEFAULT_ALLOWED_UPDATE_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "releases.gdrox.app",
];

const ALLOWED_GITHUB_REPO_PREFIXES: &[&str] = &["/egiraudy/gdrox/"];

/// Validates that `url` uses HTTPS on one of the allowed release hosts, has no userinfo (`@`),
/// uses only the default HTTPS port, and (for `github.com`) points to an official Gdrox repo path.
pub fn validate_update_url(raw_url: &str, allowed_hosts: &[&str]) -> Result<(), UpdateError> {
    let parsed =
        Url::parse(raw_url).map_err(|_| UpdateError::DisallowedUrl(raw_url.to_string()))?;
    if parsed.scheme() != "https" {
        return Err(UpdateError::DisallowedUrl(raw_url.to_string()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UpdateError::DisallowedUrl(raw_url.to_string()));
    }
    if parsed.port().is_some_and(|p| p != 443) {
        return Err(UpdateError::DisallowedUrl(raw_url.to_string()));
    }
    let Some(host) = parsed.host_str() else {
        return Err(UpdateError::DisallowedUrl(raw_url.to_string()));
    };
    if !allowed_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return Err(UpdateError::DisallowedUrl(raw_url.to_string()));
    }
    if host.eq_ignore_ascii_case("github.com") {
        let path_lower = parsed.path().to_ascii_lowercase();
        if !ALLOWED_GITHUB_REPO_PREFIXES
            .iter()
            .any(|prefix| path_lower.starts_with(prefix))
        {
            return Err(UpdateError::DisallowedUrl(raw_url.to_string()));
        }
    }
    Ok(())
}

/// Validates a parsed [`ReleaseManifest`] and compares its SemVer against `current_version`.
pub fn evaluate_release_manifest(
    current_version: &str,
    manifest_json: &str,
    allowed_hosts: Option<&[&str]>,
) -> Result<UpdateCheckOutcome, UpdateError> {
    let manifest: ReleaseManifest =
        serde_json::from_str(manifest_json).map_err(|e| UpdateError::ParseError(e.to_string()))?;
    let current = SemVer::parse(current_version)?;
    let remote = SemVer::parse(&manifest.version)?;
    let hosts = allowed_hosts.unwrap_or(DEFAULT_ALLOWED_UPDATE_HOSTS);
    validate_update_url(&manifest.download_url, hosts)?;

    let sha = manifest.sha256.trim();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidChecksum(manifest.sha256.clone()));
    }

    // Never upgrade a stable build onto a prerelease manifest.
    if current.pre_release.is_none() && remote.pre_release.is_some() {
        return Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_string(),
        });
    }

    if remote > current {
        Ok(UpdateCheckOutcome::UpdateAvailable {
            current: current_version.to_string(),
            manifest,
        })
    } else {
        Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_string(),
        })
    }
}

/// Verifies downloaded artifact bytes against the manifest's expected SHA-256 digest.
pub fn verify_artifact_sha256(bytes: &[u8], expected_sha256: &str) -> Result<(), UpdateError> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidChecksum(expected_sha256.to_string()));
    }
    let (_, actual_sha256, _) = hash_bytes(bytes);
    if actual_sha256 != expected {
        return Err(UpdateError::ChecksumMismatch {
            expected,
            actual: actual_sha256,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_semver_upgrade_rejects_downgrade_and_http_urls() {
        let (_, good_sha, _) = hash_bytes(b"signed-dmg-payload");
        let manifest = format!(
            r#"{{
              "version": "0.2.0",
              "download_url": "https://github.com/egiraudy/Gdrox/releases/download/v0.2.0/Gdrox-0.2.0-arm64.zip",
              "sha256": "{good_sha}",
              "release_notes": "Shared Drives & notarized builds"
            }}"#
        );

        let upgrade = evaluate_release_manifest("0.1.0", &manifest, None).unwrap();
        assert!(matches!(
            upgrade,
            UpdateCheckOutcome::UpdateAvailable { .. }
        ));

        let same = evaluate_release_manifest("0.2.0", &manifest, None).unwrap();
        assert!(matches!(same, UpdateCheckOutcome::UpToDate { .. }));

        let downgrade = evaluate_release_manifest("0.3.0", &manifest, None).unwrap();
        assert!(matches!(downgrade, UpdateCheckOutcome::UpToDate { .. }));

        // Verify artifact SHA-256 check passes on exact bytes and fails on tampered bytes.
        assert!(verify_artifact_sha256(b"signed-dmg-payload", &good_sha).is_ok());
        assert!(matches!(
            verify_artifact_sha256(b"tampered-payload", &good_sha),
            Err(UpdateError::ChecksumMismatch { .. })
        ));

        // HTTP or untrusted host must be rejected.
        let bad_url = manifest.replace("https://github.com", "http://github.com");
        assert!(matches!(
            evaluate_release_manifest("0.1.0", &bad_url, None),
            Err(UpdateError::DisallowedUrl(_))
        ));
        let evil_host = manifest.replace("https://github.com", "https://evil.example.com");
        assert!(matches!(
            evaluate_release_manifest("0.1.0", &evil_host, None),
            Err(UpdateError::DisallowedUrl(_))
        ));
    }

    #[test]
    fn rejects_userinfo_url_spoofing_untrusted_github_repos_and_handles_prereleases() {
        let (_, good_sha, _) = hash_bytes(b"payload");

        // 1. Userinfo '@' spoofing must be rejected!
        assert!(matches!(
            validate_update_url(
                "https://github.com:443@evil.example.com/Gdrox.zip",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            ),
            Err(UpdateError::DisallowedUrl(_))
        ));
        assert!(matches!(
            validate_update_url(
                "https://github.com@evil.example.com/Gdrox.zip",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            ),
            Err(UpdateError::DisallowedUrl(_))
        ));

        // 2. Arbitrary third-party GitHub repo paths must be rejected!
        assert!(matches!(
            validate_update_url(
                "https://github.com/attacker/fake-gdrox/releases/download/v9.9.9/Gdrox.zip",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            ),
            Err(UpdateError::DisallowedUrl(_))
        ));
        // The unowned `gdrox/gdrox` account is not a release source (#73).
        assert!(matches!(
            validate_update_url(
                "https://github.com/gdrox/gdrox/releases/latest/download/update-manifest.json",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            ),
            Err(UpdateError::DisallowedUrl(_))
        ));

        // 3. Official repo path (egiraudy/Gdrox) must be allowed.
        assert!(
            validate_update_url(
                "https://github.com/egiraudy/Gdrox/releases/download/v0.2.0/Gdrox-0.2.0-arm64.zip",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            )
            .is_ok()
        );

        // 4. Prerelease 0.2.0-rc.1 must upgrade to final 0.2.0; stable 0.1.0 must not upgrade to 0.2.0-alpha.1.
        let final_manifest = format!(
            r#"{{"version":"0.2.0","download_url":"https://github.com/egiraudy/Gdrox/releases/download/v0.2.0/Gdrox.zip","sha256":"{good_sha}"}}"#
        );
        let rc_to_final = evaluate_release_manifest("0.2.0-rc.1", &final_manifest, None).unwrap();
        assert!(matches!(
            rc_to_final,
            UpdateCheckOutcome::UpdateAvailable { .. }
        ));

        let alpha_manifest = format!(
            r#"{{"version":"0.2.0-alpha.1","download_url":"https://github.com/egiraudy/Gdrox/releases/download/v0.2.0-alpha.1/Gdrox.zip","sha256":"{good_sha}"}}"#
        );
        let stable_to_alpha = evaluate_release_manifest("0.1.0", &alpha_manifest, None).unwrap();
        assert!(matches!(
            stable_to_alpha,
            UpdateCheckOutcome::UpToDate { .. }
        ));
    }
}
