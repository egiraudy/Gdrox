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

//! Shared HTTP client builder configured for Gdrox's TLS threat model.
//!
//! Gdrox trusts only the bundled WebPKI roots (never the operating system's
//! trust store) and uses `ring` as the `rustls` crypto provider, per the
//! "Network interception & API downgrade" row of `specs/Gdrox architecture.md`.
//! Every `reqwest::Client` in production and tests must be built through
//! [`http_client_builder`].

use std::sync::Once;

/// Returns a `reqwest::ClientBuilder` pinned to the bundled WebPKI root
/// certificates and the `ring` crypto provider.
///
/// # Panics
/// Panics if a bundled root certificate in `webpki-root-certs` fails to parse.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    static INSTALL_PROVIDER: Once = Once::new();
    INSTALL_PROVIDER.call_once(|| {
        // `rustls` deprecated `ring::default_provider()` because `ring` does not
        // implement post-quantum key exchange; Gdrox intentionally stays on
        // pure-Rust `ring` instead of pulling in `aws-lc-rs` (see #360).
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        // `Err` means another caller already installed a process-wide provider.
        let _ = provider.install_default();
    });

    let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().map(|der| {
        reqwest::Certificate::from_der(der.as_ref()).expect("bundled WebPKI root parses")
    });
    reqwest::Client::builder().tls_certs_only(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_ring_crypto_provider() {
        let _ = http_client_builder();
        let installed = rustls::crypto::CryptoProvider::get_default()
            .expect("http_client_builder must install a default rustls CryptoProvider");
        #[allow(deprecated)]
        let ring = rustls::crypto::ring::default_provider();
        assert_eq!(installed.cipher_suites, ring.cipher_suites);
        assert_eq!(installed.kx_groups.len(), ring.kx_groups.len());
    }

    #[test]
    fn builds_client_with_tls_certs_only_and_bundled_webpki_roots() {
        assert!(
            !webpki_root_certs::TLS_SERVER_ROOT_CERTS.is_empty(),
            "bundled WebPKI roots must not be empty"
        );
        let _ = http_client_builder()
            .build()
            .expect("building HTTP client with bundled WebPKI roots");

        // reqwest 0.13 only allows disabling hostname verification when
        // `tls_certs_only()` is active (otherwise it uses the OS trust store
        // via `rustls-platform-verifier` and rejects the builder). This proves
        // `http_client_builder()` disabled the OS trust store.
        http_client_builder()
            .tls_danger_accept_invalid_hostnames(true)
            .build()
            .expect("tls_certs_only must be active on http_client_builder");

        let bare_err = reqwest::Client::builder()
            .tls_danger_accept_invalid_hostnames(true)
            .build()
            .expect_err("a bare Client::builder() uses the OS trust store and must reject this");
        let source = std::error::Error::source(&bare_err)
            .expect("bare builder error has a source")
            .to_string();
        assert!(
            source.contains("tls_certs_only"),
            "unexpected error from bare builder: {source}"
        );
    }
}
