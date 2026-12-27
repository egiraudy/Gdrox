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
//! `update-manifest.json` is published with `update-manifest.json.sig`, a base64 Ed25519
//! signature over the manifest's exact bytes made by `scripts/build-macos-app.sh` with the
//! release signing key. A manifest is only trusted when that signature verifies against
//! [`UPDATE_SIGNING_PUBLIC_KEY_B64`]. On top of that this module enforces HTTPS-only download URLs on trusted release origins, strict SemVer
//! upgrade ordering (never downgrades), and SHA-256 artifact checksum validation
//! before staging any macOS `.app` update (which is further verified with `codesign`
//! and Gatekeeper `spctl` on macOS).

use jiff::Timestamp;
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
    #[error("release manifest signature is missing or invalid")]
    BadSignature,
}

/// Raw Ed25519 public key (base64) of the release signing key; the private half lives with the
/// maintainer (default `~/.gdrox/update-signing-key.pem`). Keep in sync with
/// `UpdateManifestValidator.signingPublicKeyBase64` in the macOS app.
pub const UPDATE_SIGNING_PUBLIC_KEY_B64: &str = "algU9C8t7Ic3BETV6JGw8Tyyq3vvOnUKCTGkREkAaXM=";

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
    /// SemVer 2.0.0: `MAJOR.MINOR.PATCH`, numbers without leading zeros, optional `-pre` and
    /// `+build` of non-empty `[0-9A-Za-z-]` identifiers (numeric pre ones without leading
    /// zeros), and one optional leading `v` (#197).
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let bad = || UpdateError::InvalidVersion(raw.to_string());
        let trimmed = raw.trim();
        let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let (rest, build) = match trimmed.split_once('+') {
            Some((r, b)) => (r, Some(b)),
            None => (trimmed, None),
        };
        let (core, pre_release) = match rest.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (rest, None),
        };
        let ident_ok =
            |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let numeric = |id: &str| id.bytes().all(|b| b.is_ascii_digit());
        let no_leading_zero = |id: &str| id == "0" || !id.starts_with('0');
        if let Some(b) = build
            && !b.split('.').all(ident_ok)
        {
            return Err(bad());
        }
        if let Some(p) = pre_release
            && !p
                .split('.')
                .all(|id| ident_ok(id) && (!numeric(id) || no_leading_zero(id)))
        {
            return Err(bad());
        }
        let parts: Vec<&str> = core.split('.').collect();
        let [major, minor, patch] = parts[..] else {
            return Err(bad());
        };
        let num = |p: &str| -> Result<u64, UpdateError> {
            if p.is_empty() || !numeric(p) || !no_leading_zero(p) {
                return Err(bad());
            }
            p.parse().map_err(|_| bad())
        };
        Ok(Self {
            major: num(major)?,
            minor: num(minor)?,
            patch: num(patch)?,
            pre_release: pre_release.map(str::to_string),
        })
    }
}

/// Whether OS version `current` (e.g. `15.2` or `26.1.1`) is at least `min`, comparing dotted
/// numbers with missing parts as 0. A version that doesn't parse counts as not meeting it.
pub fn os_version_at_least(current: &str, min: &str) -> bool {
    let parse =
        |v: &str| -> Option<Vec<u64>> { v.trim().split('.').map(|p| p.parse().ok()).collect() };
    let (Some(mut cur), Some(mut req)) = (parse(current), parse(min)) else {
        return false;
    };
    let len = cur.len().max(req.len());
    cur.resize(len, 0);
    req.resize(len, 0);
    cur >= req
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
    pub published_at: Option<Timestamp>,
    #[serde(default)]
    pub min_macos_version: Option<String>,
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

const ALLOWED_GITHUB_REPO_PREFIXES: &[&str] = &["/gdrox-app/gdrox/"];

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

/// Checks that `signature_b64` is a valid Ed25519 signature of `manifest` by `public_key_b64`.
pub fn verify_manifest_signature(
    manifest: &[u8],
    signature_b64: &str,
    public_key_b64: &str,
) -> Result<(), UpdateError> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let signature = b64
        .decode(signature_b64.trim())
        .map_err(|_| UpdateError::BadSignature)?;
    let public_key = b64
        .decode(public_key_b64.trim())
        .map_err(|_| UpdateError::BadSignature)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(manifest, &signature)
        .map_err(|_| UpdateError::BadSignature)
}

/// Signs `manifest` with a PKCS#8 PEM Ed25519 private key (as written by
/// `openssl genpkey -algorithm ed25519`), returning the base64 signature for `update-manifest.json.sig`.
pub fn sign_manifest(manifest: &[u8], private_key_pem: &str) -> Result<String, UpdateError> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let body: String = private_key_pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = b64
        .decode(body.trim())
        .map_err(|_| UpdateError::BadSignature)?;
    let key = ring::signature::Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
        .map_err(|_| UpdateError::BadSignature)?;
    Ok(b64.encode(key.sign(manifest).as_ref()))
}

/// Verifies the manifest's signature, then validates it and compares its SemVer against
/// `current_version`. The only entry point for manifests fetched from the network.
pub fn evaluate_signed_release_manifest(
    current_version: &str,
    manifest_json: &str,
    signature_b64: &str,
    public_key_b64: &str,
) -> Result<UpdateCheckOutcome, UpdateError> {
    verify_manifest_signature(manifest_json.as_bytes(), signature_b64, public_key_b64)?;
    evaluate_release_manifest(current_version, manifest_json, None)
}

/// Validates a parsed [`ReleaseManifest`] and compares its SemVer against `current_version`.
/// Private: callers go through [`evaluate_signed_release_manifest`] so the signature can't be skipped.
fn evaluate_release_manifest(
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

    /// #228: the download URL rules a signed manifest must still meet.
    #[test]
    fn update_url_rejects_credentials_and_other_ports() {
        let hosts = DEFAULT_ALLOWED_UPDATE_HOSTS;
        let ok = "https://releases.gdrox.app/Gdrox-1.2.3.zip";
        assert!(validate_update_url(ok, hosts).is_ok());
        assert!(validate_update_url("https://releases.gdrox.app:443/Gdrox.zip", hosts).is_ok());
        for bad in [
            "https://user@releases.gdrox.app/Gdrox.zip",
            "https://:secret@releases.gdrox.app/Gdrox.zip",
            "https://releases.gdrox.app:8443/Gdrox.zip",
        ] {
            assert!(validate_update_url(bad, hosts).is_err(), "{bad}");
        }
    }

    /// #228: a checksum must be 64 hex digits, so 64 characters of something else are refused.
    #[test]
    fn checksums_must_be_64_hex_digits() {
        let not_hex = "g".repeat(64);
        assert!(matches!(
            verify_artifact_sha256(b"x", &not_hex),
            Err(UpdateError::InvalidChecksum(_))
        ));
        let manifest = format!(
            r#"{{"version":"9.9.9","download_url":"https://releases.gdrox.app/Gdrox.zip","sha256":"{not_hex}","release_notes":""}}"#
        );
        assert!(matches!(
            evaluate_release_manifest("1.0.0", &manifest, None),
            Err(UpdateError::InvalidChecksum(_))
        ));
    }

    /// #228: prerelease identifiers are compared one by one until they differ.
    #[test]
    fn prerelease_precedence_compares_each_identifier() {
        let v = |s: &str| SemVer::parse(s).unwrap();
        assert!(v("1.0.0-alpha") < v("1.0.0-beta"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-alpha.2"));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
    }

    /// #197: only real SemVer 2.0 parses; malformed versions are refused, not guessed.
    #[test]
    fn semver_parse_is_strict() {
        for ok in [
            "1.2.3",
            "v1.2.3",
            "0.0.0",
            "1.2.3-rc.1",
            "1.2.3-0.beta",
            "1.2.3+build.7",
            "1.2.3-a-b+x",
        ] {
            assert!(SemVer::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.2.3-",
            "1.2.3-01",
            "1.2.3-a..b",
            "1.2.3+",
            "1.2.3-a_b",
            "+1.2.3",
            "1.2.x",
            "",
        ] {
            assert!(SemVer::parse(bad).is_err(), "{bad}");
        }
    }

    /// #197: a release that needs a newer macOS than this Mac's isn't offered.
    #[test]
    fn os_version_comparison() {
        assert!(os_version_at_least("15.2", "15"));
        assert!(os_version_at_least("26.1.1", "15.4"));
        assert!(os_version_at_least("15.4", "15.4.0"));
        assert!(!os_version_at_least("14.7", "15"));
        assert!(!os_version_at_least("15.3.9", "15.4"));
        assert!(!os_version_at_least("", "15"));
    }

    #[test]
    fn evaluates_semver_upgrade_rejects_downgrade_and_http_urls() {
        let (_, good_sha, _) = hash_bytes(b"signed-dmg-payload");
        let manifest = format!(
            r#"{{
              "version": "0.2.0",
              "download_url": "https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox-0.2.0-universal.zip",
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
    fn requires_a_valid_manifest_signature() {
        use base64::Engine as _;
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let b64 = base64::engine::general_purpose::STANDARD;
        let rng = ring::rand::SystemRandom::new();
        let key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let public_key = b64.encode(key.public_key().as_ref());
        let (_, sha, _) = hash_bytes(b"payload");
        let manifest = format!(
            r#"{{"version":"0.2.0","download_url":"https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox.zip","sha256":"{sha}"}}"#
        );
        let signature = b64.encode(key.sign(manifest.as_bytes()).as_ref());

        assert!(matches!(
            evaluate_signed_release_manifest("0.1.0", &manifest, &signature, &public_key),
            Ok(UpdateCheckOutcome::UpdateAvailable { .. })
        ));
        // A changed manifest, a garbage or missing signature, or another key must all fail.
        let tampered = manifest.replace("0.2.0", "9.9.9");
        for (m, sig, pk) in [
            (tampered.as_str(), signature.as_str(), public_key.as_str()),
            (manifest.as_str(), "not base64!", public_key.as_str()),
            (manifest.as_str(), "", public_key.as_str()),
            (
                manifest.as_str(),
                signature.as_str(),
                UPDATE_SIGNING_PUBLIC_KEY_B64,
            ),
        ] {
            assert_eq!(
                evaluate_signed_release_manifest("0.1.0", m, sig, pk),
                Err(UpdateError::BadSignature)
            );
        }
        assert_eq!(b64.decode(UPDATE_SIGNING_PUBLIC_KEY_B64).unwrap().len(), 32);
    }

    #[test]
    fn sign_manifest_round_trips_with_a_pem_key() {
        use base64::Engine as _;
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let b64 = base64::engine::general_purpose::STANDARD;
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let public_key = b64.encode(
            Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
                .unwrap()
                .public_key()
                .as_ref(),
        );
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            b64.encode(pkcs8.as_ref())
        );
        let signature = sign_manifest(b"{}", &pem).unwrap();
        assert!(verify_manifest_signature(b"{}", &signature, &public_key).is_ok());
        assert_eq!(
            sign_manifest(b"{}", "not a key"),
            Err(UpdateError::BadSignature)
        );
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

        // Neither is the address from before the move to the organization (#531). No release used it.
        assert!(matches!(
            validate_update_url(
                "https://github.com/egiraudy/Gdrox/releases/latest/download/update-manifest.json",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            ),
            Err(UpdateError::DisallowedUrl(_))
        ));

        // 3. Official repo path (gdrox-app/Gdrox) must be allowed.
        assert!(
            validate_update_url(
                "https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox-0.2.0-universal.zip",
                DEFAULT_ALLOWED_UPDATE_HOSTS
            )
            .is_ok()
        );

        // 4. Prerelease 0.2.0-rc.1 must upgrade to final 0.2.0; stable 0.1.0 must not upgrade to 0.2.0-alpha.1.
        let final_manifest = format!(
            r#"{{"version":"0.2.0","download_url":"https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox.zip","sha256":"{good_sha}"}}"#
        );
        let rc_to_final = evaluate_release_manifest("0.2.0-rc.1", &final_manifest, None).unwrap();
        assert!(matches!(
            rc_to_final,
            UpdateCheckOutcome::UpdateAvailable { .. }
        ));

        let alpha_manifest = format!(
            r#"{{"version":"0.2.0-alpha.1","download_url":"https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0-alpha.1/Gdrox.zip","sha256":"{good_sha}"}}"#
        );
        let stable_to_alpha = evaluate_release_manifest("0.1.0", &alpha_manifest, None).unwrap();
        assert!(matches!(
            stable_to_alpha,
            UpdateCheckOutcome::UpToDate { .. }
        ));
    }
}
