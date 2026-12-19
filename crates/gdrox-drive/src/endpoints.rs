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

//! The one source for the Drive API, upload and token base URLs (#473).
//!
//! A normal build uses Google's URLs and never reads the environment. A build with the
//! `test-endpoints` cargo feature, used only by tests, reads `GDROX_TEST_DRIVE_BASE_URL` and
//! sends all Drive and token traffic there instead, so a test can run the agent against a local
//! fake Drive. The override must be plain `http` on `127.0.0.1` or `localhost`; anything else
//! stops the process rather than quietly falling back to Google.

pub(crate) const GOOGLE_DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
pub(crate) const GOOGLE_DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
pub(crate) const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Environment variable read by `test-endpoints` builds only, e.g. `http://127.0.0.1:8099`.
#[cfg(feature = "test-endpoints")]
pub const OVERRIDE_ENV: &str = "GDROX_TEST_DRIVE_BASE_URL";

#[cfg(not(feature = "test-endpoints"))]
pub(crate) fn drive_api_base() -> String {
    GOOGLE_DRIVE_API_BASE.to_string()
}

#[cfg(not(feature = "test-endpoints"))]
pub(crate) fn drive_upload_base() -> String {
    GOOGLE_DRIVE_UPLOAD_BASE.to_string()
}

#[cfg(not(feature = "test-endpoints"))]
pub(crate) fn token_url() -> String {
    GOOGLE_TOKEN_URL.to_string()
}

#[cfg(feature = "test-endpoints")]
pub(crate) fn drive_api_base() -> String {
    from_env().0
}

#[cfg(feature = "test-endpoints")]
pub(crate) fn drive_upload_base() -> String {
    from_env().1
}

#[cfg(feature = "test-endpoints")]
pub(crate) fn token_url() -> String {
    from_env().2
}

/// (api, upload, token) for the current environment.
#[cfg(feature = "test-endpoints")]
fn from_env() -> (String, String, String) {
    match std::env::var(OVERRIDE_ENV) {
        Ok(raw) => resolve(&raw).unwrap_or_else(|e| panic!("{OVERRIDE_ENV}: {e}")),
        Err(_) => (
            GOOGLE_DRIVE_API_BASE.to_string(),
            GOOGLE_DRIVE_UPLOAD_BASE.to_string(),
            GOOGLE_TOKEN_URL.to_string(),
        ),
    }
}

/// Turns an override such as `http://127.0.0.1:8099` into the three endpoints, or says why not.
#[cfg(any(test, feature = "test-endpoints"))]
pub(crate) fn resolve(raw: &str) -> Result<(String, String, String), String> {
    let url = url::Url::parse(raw.trim()).map_err(|e| format!("not a URL: {e}"))?;
    if url.scheme() != "http" {
        return Err("must use http (loopback only)".into());
    }
    if !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) {
        return Err("host must be 127.0.0.1 or localhost".into());
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("must be just scheme, host and port".into());
    }
    let base = url.as_str().trim_end_matches('/');
    Ok((
        format!("{base}/drive/v3"),
        format!("{base}/upload/drive/v3"),
        format!("{base}/token"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_override_maps_to_the_three_endpoints() {
        for host in ["127.0.0.1:8099", "localhost:8099"] {
            let (api, upload, token) = resolve(&format!("http://{host}")).unwrap();
            assert_eq!(api, format!("http://{host}/drive/v3"));
            assert_eq!(upload, format!("http://{host}/upload/drive/v3"));
            assert_eq!(token, format!("http://{host}/token"));
        }
    }

    #[test]
    fn non_loopback_or_odd_overrides_are_refused() {
        for bad in [
            "https://127.0.0.1:8099",
            "http://www.googleapis.com",
            "http://127.0.0.1.evil.test",
            "http://evil.test@127.0.0.1:1",
            "http://user:pw@127.0.0.1:1",
            "http://127.0.0.1:1/x",
            "http://127.0.0.1:1/?a=b",
            "http://[::1]:1",
            "http://0.0.0.0:1",
            "garbage",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
    }

    /// A build without the feature has Google's URLs, whatever the environment says.
    #[cfg(not(feature = "test-endpoints"))]
    #[test]
    fn without_the_feature_the_urls_are_googles() {
        assert_eq!(drive_api_base(), "https://www.googleapis.com/drive/v3");
        assert_eq!(
            drive_upload_base(),
            "https://www.googleapis.com/upload/drive/v3"
        );
        assert_eq!(token_url(), "https://oauth2.googleapis.com/token");
    }
}
