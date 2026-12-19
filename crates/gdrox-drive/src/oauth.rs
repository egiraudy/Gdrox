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

use std::fmt;
use std::path::Path;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use gdrox_core::{Host, ProfileId};
use jiff::{SignedDuration, Timestamp};
use rand::Rng;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::debug;
use url::Url;

pub const GOOGLE_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";
pub const SECRET_KEY_OAUTH_TOKENS: &str = "oauth_tokens_v1";
pub const SECRET_KEY_SERVICE_ACCOUNT: &str = "service_account_v1";
const JWT_BEARER_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error("OAuth refresh token revoked or expired (invalid_grant); sync must pause")]
    Revoked,
    #[error("user denied or OAuth authorization failed: {0}")]
    AuthorizationDenied(String),
    #[error("invalid Google Service Account JSON key: {0}")]
    InvalidServiceAccountKey(String),
    #[error("OAuth CSRF state mismatch")]
    StateMismatch,
    #[error("timed out waiting for browser OAuth callback")]
    CallbackTimeout,
    #[error("failed to start local loopback callback server: {0}")]
    LoopbackBind(String),
    #[error("failed to open system browser: {0}")]
    BrowserOpen(String),
    #[error("token endpoint error ({status}): {error} ({description})")]
    TokenEndpoint {
        status: u16,
        error: String,
        description: String,
    },
    #[error("HTTP/network error: {0}")]
    Http(String),
    #[error("secret store error: {0}")]
    SecretStore(String),
}

/// User-provided Desktop OAuth client credentials (from their own Google Cloud project).
#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
}

impl fmt::Debug for OAuthClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthClientConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Persisted OAuth token bundle stored ONLY in the OS secret store.
///
/// Custom `Debug` implementation ensures tokens and client secrets are never
/// written to logs or diagnostics.
#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub refresh_token: String,
    pub access_token: String,
    pub expires_at: Timestamp,
    pub scope: Option<String>,
}

impl fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("refresh_token", &"[REDACTED]")
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("scope", &self.scope)
            .finish()
    }
}

impl OAuthTokens {
    pub fn is_expiring_soon(&self) -> bool {
        Timestamp::now() + SignedDuration::from_secs(90) >= self.expires_at
    }
}

fn token_expires_at(now: Timestamp, expires_in_secs: i64) -> Timestamp {
    now.checked_add(SignedDuration::from_secs(expires_in_secs))
        .unwrap_or(if expires_in_secs >= 0 {
            Timestamp::MAX
        } else {
            Timestamp::MIN
        })
}

/// Raw Google Cloud Service Account JSON key file schema.
#[derive(Deserialize)]
struct ServiceAccountKeyFile {
    #[serde(rename = "type")]
    key_type: Option<String>,
    project_id: Option<String>,
    private_key_id: Option<String>,
    private_key: String,
    client_email: String,
    token_uri: Option<String>,
}

/// Persisted Google Cloud Service Account credential bundle stored ONLY in the OS secret store.
///
/// Custom `Debug` implementation ensures the RSA private key and access tokens are never
/// written to logs or diagnostics.
#[derive(Clone, Serialize, Deserialize)]
pub struct ServiceAccountCredentials {
    pub client_email: String,
    pub private_key_pem: String,
    pub private_key_id: Option<String>,
    pub project_id: Option<String>,
    pub token_uri: String,
    /// Optional Google Workspace user email to impersonate via domain-wide delegation (`sub` claim).
    pub subject: Option<String>,
    #[serde(default)]
    pub access_token: String,
    pub expires_at: Timestamp,
    pub scope: Option<String>,
}

impl fmt::Debug for ServiceAccountCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccountCredentials")
            .field("client_email", &self.client_email)
            .field("private_key_id", &self.private_key_id)
            .field("project_id", &self.project_id)
            .field("token_uri", &self.token_uri)
            .field("subject", &self.subject)
            .field("private_key_pem", &"[REDACTED]")
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("scope", &self.scope)
            .finish()
    }
}

impl ServiceAccountCredentials {
    /// Parses and validates a Google Cloud Service Account JSON key string.
    ///
    /// Rejects non-service-account JSON files, non-Google HTTPS token URIs, and invalid RSA PEM keys.
    pub fn from_json_str(raw: &str, subject: Option<String>) -> Result<Self, OAuthError> {
        let parsed: ServiceAccountKeyFile = serde_json::from_str(raw)
            .map_err(|e| OAuthError::InvalidServiceAccountKey(format!("JSON parse error: {e}")))?;

        match parsed.key_type.as_deref() {
            Some("service_account") => {}
            Some(other) => {
                return Err(OAuthError::InvalidServiceAccountKey(format!(
                    "expected \"type\": \"service_account\", got \"{other}\" (for OAuth desktop client files, use browser OAuth login instead)"
                )));
            }
            None => {
                return Err(OAuthError::InvalidServiceAccountKey(
                    "missing \"type\": \"service_account\" field".into(),
                ));
            }
        }

        let client_email = parsed.client_email.trim().to_string();
        if client_email.is_empty() || !client_email.contains('@') {
            return Err(OAuthError::InvalidServiceAccountKey(
                "missing or invalid client_email".into(),
            ));
        }

        let token_uri = parsed
            .token_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(crate::endpoints::token_url);
        validate_google_token_uri(&token_uri)?;

        // Validate that the private key parses into a usable RSA signing key up front.
        let _ = parse_rsa_keypair_from_pem(&parsed.private_key)?;

        let normalized_subject = subject
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Ok(Self {
            client_email,
            private_key_pem: parsed.private_key,
            private_key_id: parsed.private_key_id.filter(|s| !s.trim().is_empty()),
            project_id: parsed.project_id.filter(|s| !s.trim().is_empty()),
            token_uri,
            subject: normalized_subject,
            access_token: String::new(),
            expires_at: Timestamp::UNIX_EPOCH,
            scope: Some(DRIVE_SCOPE.to_string()),
        })
    }

    /// Reads and validates a Google Cloud Service Account JSON key file from disk.
    pub fn from_json_file(path: &Path, subject: Option<String>) -> Result<Self, OAuthError> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            OAuthError::InvalidServiceAccountKey(format!(
                "could not read key file '{}': {e}",
                path.display()
            ))
        })?;
        Self::from_json_str(&raw, subject)
    }

    pub fn is_expiring_soon(&self) -> bool {
        self.access_token.is_empty()
            || Timestamp::now() + SignedDuration::from_secs(90) >= self.expires_at
    }

    /// Builds a short-lived RS256-signed JWT assertion for Google's OAuth 2.0 token endpoint.
    pub fn build_jwt_assertion(&self, now: Timestamp) -> Result<String, OAuthError> {
        let key_pair = parse_rsa_keypair_from_pem(&self.private_key_pem)?;

        #[derive(Serialize)]
        struct JwtHeader<'a> {
            alg: &'static str,
            typ: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            kid: Option<&'a str>,
        }

        #[derive(Serialize)]
        struct JwtClaims<'a> {
            iss: &'a str,
            scope: &'a str,
            aud: &'a str,
            iat: i64,
            exp: i64,
            #[serde(skip_serializing_if = "Option::is_none")]
            sub: Option<&'a str>,
        }

        let header = JwtHeader {
            alg: "RS256",
            typ: "JWT",
            kid: self.private_key_id.as_deref(),
        };
        let iat = now.as_second();
        let claims = JwtClaims {
            iss: &self.client_email,
            scope: DRIVE_SCOPE,
            aud: &self.token_uri,
            iat,
            exp: iat + 3600,
            sub: self.subject.as_deref(),
        };

        let header_json = serde_json::to_vec(&header)
            .map_err(|e| OAuthError::InvalidServiceAccountKey(e.to_string()))?;
        let claims_json = serde_json::to_vec(&claims)
            .map_err(|e| OAuthError::InvalidServiceAccountKey(e.to_string()))?;

        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header_json),
            URL_SAFE_NO_PAD.encode(claims_json)
        );

        let rng = SystemRandom::new();
        let mut signature = vec![0u8; key_pair.public().modulus_len()];
        key_pair
            .sign(
                &RSA_PKCS1_SHA256,
                &rng,
                signing_input.as_bytes(),
                &mut signature,
            )
            .map_err(|_| {
                OAuthError::InvalidServiceAccountKey("failed to sign RS256 JWT assertion".into())
            })?;

        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

/// Supported authentication credentials for a Gdrox profile.
#[derive(Debug, Clone)]
pub enum DriveCredentials {
    OAuth(OAuthTokens),
    ServiceAccount(ServiceAccountCredentials),
}

impl From<OAuthTokens> for DriveCredentials {
    fn from(tokens: OAuthTokens) -> Self {
        Self::OAuth(tokens)
    }
}

impl From<ServiceAccountCredentials> for DriveCredentials {
    fn from(sa: ServiceAccountCredentials) -> Self {
        Self::ServiceAccount(sa)
    }
}

impl DriveCredentials {
    pub fn is_expiring_soon(&self) -> bool {
        match self {
            Self::OAuth(t) => t.is_expiring_soon(),
            Self::ServiceAccount(sa) => sa.is_expiring_soon(),
        }
    }

    pub fn access_token(&self) -> &str {
        match self {
            Self::OAuth(t) => &t.access_token,
            Self::ServiceAccount(sa) => &sa.access_token,
        }
    }

    pub fn auth_method_label(&self) -> &'static str {
        match self {
            Self::OAuth(_) => "OAuth 2.0 (Browser)",
            Self::ServiceAccount(_) => "Service Account (JSON Key)",
        }
    }
}

/// The only token endpoints a key file may name; the signed assertion goes nowhere else (#153).
const ALLOWED_TOKEN_URIS: [&str; 2] = [
    "https://oauth2.googleapis.com/token",
    "https://accounts.google.com/o/oauth2/token",
];

fn validate_google_token_uri(raw: &str) -> Result<(), OAuthError> {
    let parsed = Url::parse(raw)
        .map_err(|e| OAuthError::InvalidServiceAccountKey(format!("invalid token_uri: {e}")))?;
    // The parsed form lowercases the host and drops a default :443, but keeps any userinfo,
    // other port, path, query or fragment, so an exact match rejects all of them.
    // A `test-endpoints` build also accepts the loopback token URL it was pointed at (#473).
    #[cfg(feature = "test-endpoints")]
    if parsed.as_str() == crate::endpoints::token_url() {
        return Ok(());
    }
    if !ALLOWED_TOKEN_URIS.contains(&parsed.as_str()) {
        return Err(OAuthError::InvalidServiceAccountKey(format!(
            "token_uri '{raw}' is not a Google OAuth token endpoint"
        )));
    }
    Ok(())
}

fn extract_pem_block(pem: &str, begin_marker: &str, end_marker: &str) -> Option<Vec<u8>> {
    let start = pem.find(begin_marker)? + begin_marker.len();
    let rest = &pem[start..];
    let end = rest.find(end_marker)?;
    let b64: String = rest[..end]
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    STANDARD.decode(b64).ok()
}

fn parse_rsa_keypair_from_pem(pem: &str) -> Result<RsaKeyPair, OAuthError> {
    if let Some(der) = extract_pem_block(
        pem,
        "-----BEGIN PRIVATE KEY-----",
        "-----END PRIVATE KEY-----",
    ) {
        return RsaKeyPair::from_pkcs8(&der).map_err(|e| {
            OAuthError::InvalidServiceAccountKey(format!("invalid PKCS#8 RSA private key: {e}"))
        });
    }
    if let Some(der) = extract_pem_block(
        pem,
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
    ) {
        return RsaKeyPair::from_der(&der).map_err(|e| {
            OAuthError::InvalidServiceAccountKey(format!("invalid PKCS#1 RSA private key: {e}"))
        });
    }
    Err(OAuthError::InvalidServiceAccountKey(
        "private_key must be a PEM-encoded PKCS#8 ('BEGIN PRIVATE KEY') or PKCS#1 ('BEGIN RSA PRIVATE KEY') RSA key".into(),
    ))
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

fn generate_random_url_safe(byte_len: usize) -> String {
    let mut buf = vec![0u8; byte_len];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

pub fn build_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> Result<Url, OAuthError> {
    let mut url = Url::parse(GOOGLE_AUTH_URL).map_err(|e| OAuthError::Http(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", DRIVE_SCOPE)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent select_account")
        .append_pair("state", state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url)
}

/// An in-progress interactive Desktop OAuth 2.0 login waiting on a loopback callback.
pub struct PendingOAuthLogin {
    listener: TcpListener,
    redirect_uri: String,
    verifier: String,
    expected_state: String,
    auth_url: Url,
    client_cfg: OAuthClientConfig,
}

impl PendingOAuthLogin {
    /// Binds an ephemeral `127.0.0.1:0` loopback listener and constructs the PKCE authorize URL.
    pub async fn start(client_cfg: OAuthClientConfig) -> Result<Self, OAuthError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| OAuthError::LoopbackBind(e.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|e| OAuthError::LoopbackBind(e.to_string()))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");

        let verifier = generate_random_url_safe(48);
        let challenge = pkce_s256_challenge(&verifier);
        let expected_state = generate_random_url_safe(24);

        let auth_url = build_authorize_url(
            &client_cfg.client_id,
            &redirect_uri,
            &expected_state,
            &challenge,
        )?;

        Ok(Self {
            listener,
            redirect_uri,
            verifier,
            expected_state,
            auth_url,
            client_cfg,
        })
    }

    pub fn auth_url(&self) -> &Url {
        &self.auth_url
    }

    /// Waits for the browser callback and exchanges the code for tokens. The caller stores them
    /// with [`save_tokens`] once it has checked which account they belong to.
    pub async fn finish(
        self,
        http: &reqwest::Client,
        timeout: Duration,
    ) -> Result<OAuthTokens, OAuthError> {
        let code = tokio::time::timeout(
            timeout,
            wait_for_oauth_callback(self.listener, &self.expected_state),
        )
        .await
        .map_err(|_| OAuthError::CallbackTimeout)??;

        let tokens = exchange_code(
            http,
            &self.client_cfg,
            &code,
            &self.verifier,
            &self.redirect_uri,
        )
        .await?;
        Ok(tokens)
    }
}

#[derive(Debug)]
enum CallbackOutcome {
    Ignored,
    Code(String),
}

async fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, OAuthError> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|e| OAuthError::LoopbackBind(e.to_string()))?;

        match handle_callback_stream(&mut stream, expected_state).await? {
            CallbackOutcome::Ignored => continue,
            CallbackOutcome::Code(code) => return Ok(code),
        }
    }
}

async fn handle_callback_stream<S>(
    stream: &mut S,
    expected_state: &str,
) -> Result<CallbackOutcome, OAuthError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 8192];
    let n = stream
        .read(&mut buf)
        .await
        .map_err(|e| OAuthError::LoopbackBind(e.to_string()))?;
    if n == 0 {
        return Ok(CallbackOutcome::Ignored);
    }
    let req_text = String::from_utf8_lossy(&buf[..n]);
    let Some(request_line) = req_text.lines().next() else {
        return Ok(CallbackOutcome::Ignored);
    };
    let mut parts = request_line.split_whitespace();
    let _method = parts.next();
    let Some(target) = parts.next() else {
        return Ok(CallbackOutcome::Ignored);
    };

    // Ignore incidental browser probes such as /favicon.ico.
    if !target.starts_with("/callback") {
        let _ = write_http_response(stream, "404 Not Found", "Not found").await;
        return Ok(CallbackOutcome::Ignored);
    }

    let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|e| OAuthError::AuthorizationDenied(e.to_string()))?;

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_desc = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_desc = Some(v.into_owned()),
            _ => {}
        }
    }

    if let Some(err) = error {
        let msg = match error_desc {
            Some(d) => format!("{err}: {d}"),
            None => err,
        };
        let _ = write_http_response(
            stream,
            "400 Bad Request",
            "<h1>Gdrox sign-in failed</h1><p>Authorization was denied or cancelled. You can close this tab.</p>",
        )
        .await;
        return Err(OAuthError::AuthorizationDenied(msg));
    }

    if state.as_deref() != Some(expected_state) {
        let _ = write_http_response(
            stream,
            "400 Bad Request",
            "<h1>Gdrox sign-in failed</h1><p>Security state mismatch. You can close this tab.</p>",
        )
        .await;
        return Err(OAuthError::StateMismatch);
    }

    let Some(auth_code) = code else {
        let _ = write_http_response(
            stream,
            "400 Bad Request",
            "<h1>Gdrox sign-in failed</h1><p>Missing authorization code.</p>",
        )
        .await;
        return Err(OAuthError::AuthorizationDenied(
            "missing authorization code".into(),
        ));
    };

    let _ = write_http_response(
        stream,
        "200 OK",
        "<!doctype html><html><body style='font-family:-apple-system,sans-serif;padding:2rem'><h1>Gdrox signed in</h1><p>Authorization received. You can close this tab and return to Gdrox.</p></body></html>",
    )
    .await;
    Ok(CallbackOutcome::Code(auth_code))
}

async fn write_http_response<S>(stream: &mut S, status: &str, body: &str) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

async fn exchange_code(
    http: &reqwest::Client,
    client_cfg: &OAuthClientConfig,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthTokens, OAuthError> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", client_cfg.client_id.as_str()),
        ("code_verifier", code_verifier),
        ("redirect_uri", redirect_uri),
    ];
    if let Some(secret) = client_cfg.client_secret.as_deref()
        && !secret.is_empty()
    {
        form.push(("client_secret", secret));
    }

    let resp = post_token_form(http, "authorization_code", &form).await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(parse_token_error(status.as_u16(), resp).await);
    }

    let body: TokenResponse = resp
        .json()
        .await
        .map_err(|e| OAuthError::Http(crate::client::sanitize_reqwest_error_msg(e)))?;

    let refresh_token = body.refresh_token.ok_or_else(|| {
        OAuthError::AuthorizationDenied(
            "Google did not return a refresh_token; ensure prompt=consent and access_type=offline"
                .into(),
        )
    })?;

    Ok(OAuthTokens {
        client_id: client_cfg.client_id.clone(),
        client_secret: client_cfg.client_secret.clone(),
        refresh_token,
        access_token: body.access_token,
        expires_at: token_expires_at(Timestamp::now(), body.expires_in),
        scope: body.scope,
    })
}

pub async fn refresh_access_token(
    http: &reqwest::Client,
    host: &dyn Host,
    profile: &ProfileId,
    existing: &OAuthTokens,
) -> Result<OAuthTokens, OAuthError> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", existing.refresh_token.as_str()),
        ("client_id", existing.client_id.as_str()),
    ];
    if let Some(secret) = existing.client_secret.as_deref()
        && !secret.is_empty()
    {
        form.push(("client_secret", secret));
    }

    let resp = post_token_form(http, "refresh_token", &form).await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(parse_token_error(status.as_u16(), resp).await);
    }

    let body: TokenResponse = resp
        .json()
        .await
        .map_err(|e| OAuthError::Http(crate::client::sanitize_reqwest_error_msg(e)))?;

    let updated = OAuthTokens {
        client_id: existing.client_id.clone(),
        client_secret: existing.client_secret.clone(),
        refresh_token: body
            .refresh_token
            .unwrap_or_else(|| existing.refresh_token.clone()),
        access_token: body.access_token,
        expires_at: token_expires_at(Timestamp::now(), body.expires_in),
        scope: body.scope.or_else(|| existing.scope.clone()),
    };
    save_tokens(host, profile, &updated)?;
    Ok(updated)
}

/// Mints a fresh OAuth 2.0 Bearer access token for a Google Cloud Service Account using
/// an RS256-signed JWT assertion and persists the updated credential bundle in the OS secret store.
pub async fn refresh_service_account_token(
    http: &reqwest::Client,
    host: &dyn Host,
    profile: &ProfileId,
    existing: &ServiceAccountCredentials,
) -> Result<ServiceAccountCredentials, OAuthError> {
    let updated = mint_service_account_token(http, existing).await?;
    save_service_account(host, profile, &updated)?;
    Ok(updated)
}

/// Mints an access token without storing anything.
async fn mint_service_account_token(
    http: &reqwest::Client,
    existing: &ServiceAccountCredentials,
) -> Result<ServiceAccountCredentials, OAuthError> {
    // Stored credentials were checked when saved; check again before signing for them (#153).
    validate_google_token_uri(&existing.token_uri)?;
    let assertion = existing.build_jwt_assertion(Timestamp::now())?;
    let form: [(&str, &str); 2] = [
        ("grant_type", JWT_BEARER_GRANT_TYPE),
        ("assertion", assertion.as_str()),
    ];

    let resp = post_token_form_to(http, &existing.token_uri, JWT_BEARER_GRANT_TYPE, &form).await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(parse_token_error(status.as_u16(), resp).await);
    }

    let body: TokenResponse = resp
        .json()
        .await
        .map_err(|e| OAuthError::Http(crate::client::sanitize_reqwest_error_msg(e)))?;

    let mut updated = existing.clone();
    updated.access_token = body.access_token;
    updated.expires_at = token_expires_at(Timestamp::now(), body.expires_in);
    updated.scope = body.scope.or_else(|| existing.scope.clone());
    Ok(updated)
}

/// Exchanges a Service Account key for an access token. Stores nothing: the caller saves the
/// credentials with `save_service_account` once it has checked which account they reach (#153).
pub async fn authenticate_service_account(
    http: &reqwest::Client,
    creds: &ServiceAccountCredentials,
) -> Result<ServiceAccountCredentials, OAuthError> {
    mint_service_account_token(http, creds).await
}

/// Refreshes either OAuth 2.0 tokens or Service Account credentials and persists the result.
pub async fn refresh_credentials(
    http: &reqwest::Client,
    host: &dyn Host,
    profile: &ProfileId,
    existing: &DriveCredentials,
) -> Result<DriveCredentials, OAuthError> {
    match existing {
        DriveCredentials::OAuth(tokens) => {
            let refreshed = refresh_access_token(http, host, profile, tokens).await?;
            Ok(DriveCredentials::OAuth(refreshed))
        }
        DriveCredentials::ServiceAccount(sa) => {
            let refreshed = refresh_service_account_token(http, host, profile, sa).await?;
            Ok(DriveCredentials::ServiceAccount(refreshed))
        }
    }
}

async fn post_token_form(
    http: &reqwest::Client,
    grant_type: &str,
    form: &[(&str, &str)],
) -> Result<reqwest::Response, OAuthError> {
    post_token_form_to(http, &crate::endpoints::token_url(), grant_type, form).await
}

async fn post_token_form_to(
    http: &reqwest::Client,
    token_url: &str,
    grant_type: &str,
    form: &[(&str, &str)],
) -> Result<reqwest::Response, OAuthError> {
    debug!(
        api = "oauth.token",
        method = "POST",
        url = token_url,
        grant_type,
        "google api request"
    );
    let started = std::time::Instant::now();
    let resp = http
        .post(token_url)
        .form(form)
        .send()
        .await
        .map_err(|e| OAuthError::Http(crate::client::sanitize_reqwest_error_msg(e)))?;
    debug!(
        api = "oauth.token",
        method = "POST",
        grant_type,
        status = resp.status().as_u16(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "google api response"
    );
    Ok(resp)
}

async fn parse_token_error(status: u16, resp: reqwest::Response) -> OAuthError {
    let raw = resp.text().await.unwrap_or_default();
    if let Ok(parsed) = serde_json::from_str::<TokenErrorResponse>(&raw) {
        let err = parsed.error.unwrap_or_else(|| "unknown_error".into());
        let desc = parsed.error_description.unwrap_or_default();
        if err == "invalid_grant" {
            return OAuthError::Revoked;
        }
        return OAuthError::TokenEndpoint {
            status,
            error: err,
            description: desc,
        };
    }
    OAuthError::TokenEndpoint {
        status,
        error: "unparseable_error".into(),
        description: raw,
    }
}

pub fn save_tokens(
    host: &dyn Host,
    profile: &ProfileId,
    tokens: &OAuthTokens,
) -> Result<(), OAuthError> {
    let serialized =
        serde_json::to_string(tokens).map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    host.set_secret(profile, SECRET_KEY_OAUTH_TOKENS, &serialized)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    // Ensure any previous Service Account key on this profile is cleared when switching to OAuth.
    let _ = host.delete_secret(profile, SECRET_KEY_SERVICE_ACCOUNT);
    Ok(())
}

pub fn load_tokens(
    host: &dyn Host,
    profile: &ProfileId,
) -> Result<Option<OAuthTokens>, OAuthError> {
    let Some(raw) = host
        .get_secret(profile, SECRET_KEY_OAUTH_TOKENS)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))?
    else {
        return Ok(None);
    };
    let tokens = serde_json::from_str(&raw).map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    Ok(Some(tokens))
}

pub fn save_service_account(
    host: &dyn Host,
    profile: &ProfileId,
    creds: &ServiceAccountCredentials,
) -> Result<(), OAuthError> {
    let serialized =
        serde_json::to_string(creds).map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    host.set_secret(profile, SECRET_KEY_SERVICE_ACCOUNT, &serialized)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    // Ensure any previous OAuth tokens on this profile are cleared when switching to a Service Account.
    let _ = host.delete_secret(profile, SECRET_KEY_OAUTH_TOKENS);
    Ok(())
}

pub fn load_service_account(
    host: &dyn Host,
    profile: &ProfileId,
) -> Result<Option<ServiceAccountCredentials>, OAuthError> {
    let Some(raw) = host
        .get_secret(profile, SECRET_KEY_SERVICE_ACCOUNT)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))?
    else {
        return Ok(None);
    };
    let creds = serde_json::from_str(&raw).map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    Ok(Some(creds))
}

pub fn load_credentials(
    host: &dyn Host,
    profile: &ProfileId,
) -> Result<Option<DriveCredentials>, OAuthError> {
    if let Some(sa) = load_service_account(host, profile)? {
        return Ok(Some(DriveCredentials::ServiceAccount(sa)));
    }
    if let Some(tokens) = load_tokens(host, profile)? {
        return Ok(Some(DriveCredentials::OAuth(tokens)));
    }
    Ok(None)
}

pub fn delete_credentials(host: &dyn Host, profile: &ProfileId) -> Result<(), OAuthError> {
    host.delete_secret(profile, SECRET_KEY_OAUTH_TOKENS)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    host.delete_secret(profile, SECRET_KEY_SERVICE_ACCOUNT)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn oauth_tokens_debug_redacts_secrets() {
        let t = OAuthTokens {
            client_id: "123.apps.googleusercontent.com".into(),
            client_secret: Some("super-secret-client".into()),
            refresh_token: "1//super-secret-refresh".into(),
            access_token: "ya29.super-secret-access".into(),
            expires_at: Timestamp::now(),
            scope: Some(DRIVE_SCOPE.into()),
        };
        let rendered = format!("{t:?}");
        assert!(!rendered.contains("super-secret"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn authorize_url_contains_pkce_and_offline_params() {
        let url = build_authorize_url(
            "cid.apps.googleusercontent.com",
            "http://127.0.0.1:4242/callback",
            "state123",
            "chal456",
        )
        .unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            pairs.get("access_type").map(String::as_str),
            Some("offline")
        );
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(pairs.get("scope").map(String::as_str), Some(DRIVE_SCOPE));
    }

    #[tokio::test]
    async fn callback_handler_ignores_favicon_and_extracts_code() {
        // First simulate browser probing /favicon.ico
        let (mut client1, mut server1) = tokio::io::duplex(4096);
        client1
            .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let outcome1 = handle_callback_stream(&mut server1, "ok-state")
            .await
            .unwrap();
        assert!(matches!(outcome1, CallbackOutcome::Ignored));
        let mut resp1 = Vec::new();
        client1.read_to_end(&mut resp1).await.unwrap();
        assert!(String::from_utf8_lossy(&resp1).starts_with("HTTP/1.1 404"));

        // Then deliver valid callback
        let (mut client2, mut server2) = tokio::io::duplex(4096);
        client2
            .write_all(
                b"GET /callback?state=ok-state&code=auth-code-123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();
        let outcome2 = handle_callback_stream(&mut server2, "ok-state")
            .await
            .unwrap();
        match outcome2 {
            CallbackOutcome::Code(code) => assert_eq!(code, "auth-code-123"),
            CallbackOutcome::Ignored => panic!("expected authorization code"),
        }
        let mut resp2 = Vec::new();
        client2.read_to_end(&mut resp2).await.unwrap();
        assert!(String::from_utf8_lossy(&resp2).starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn callback_handler_rejects_state_mismatch_and_denied() {
        let (mut client1, mut server1) = tokio::io::duplex(4096);
        client1
            .write_all(b"GET /callback?state=wrong&code=abc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let err1 = handle_callback_stream(&mut server1, "expected")
            .await
            .unwrap_err();
        assert!(matches!(err1, OAuthError::StateMismatch));
        let mut resp1 = Vec::new();
        client1.read_to_end(&mut resp1).await.unwrap();
        assert!(String::from_utf8_lossy(&resp1).starts_with("HTTP/1.1 400"));

        let (mut client2, mut server2) = tokio::io::duplex(4096);
        client2
            .write_all(
                b"GET /callback?error=access_denied&error_description=user_cancelled HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .unwrap();
        let err2 = handle_callback_stream(&mut server2, "expected")
            .await
            .unwrap_err();
        assert!(matches!(err2, OAuthError::AuthorizationDenied(_)));
    }

    fn generate_ephemeral_rsa_pkcs8_pem() -> String {
        let out = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .expect("openssl must be available to generate ephemeral test RSA key");
        assert!(
            out.status.success(),
            "openssl genpkey failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("PEM is valid UTF-8")
    }

    #[test]
    fn service_account_json_validation_rejects_bad_inputs() {
        let wrong_type = r#"{"type":"authorized_user","client_email":"a@b.com","private_key":"x"}"#;
        let err = ServiceAccountCredentials::from_json_str(wrong_type, None).unwrap_err();
        assert!(matches!(err, OAuthError::InvalidServiceAccountKey(_)));

        let pem = generate_ephemeral_rsa_pkcs8_pem();
        let bad_uri = serde_json::json!({
            "type": "service_account",
            "client_email": "sync@proj.iam.gserviceaccount.com",
            "private_key": pem,
            "token_uri": "https://evil.example.com/token"
        })
        .to_string();
        let err = ServiceAccountCredentials::from_json_str(&bad_uri, None).unwrap_err();
        assert!(matches!(err, OAuthError::InvalidServiceAccountKey(_)));

        let bad_pem = serde_json::json!({
            "type": "service_account",
            "client_email": "sync@proj.iam.gserviceaccount.com",
            "private_key": "not-a-valid-pem"
        })
        .to_string();
        let err = ServiceAccountCredentials::from_json_str(&bad_pem, None).unwrap_err();
        assert!(matches!(err, OAuthError::InvalidServiceAccountKey(_)));
    }

    /// #153: only Google's two token endpoints, exactly; and stored credentials are checked
    /// again before an assertion is signed for them.
    #[tokio::test]
    async fn token_uri_must_be_an_exact_google_endpoint() {
        for ok in [
            "https://oauth2.googleapis.com/token",
            "https://accounts.google.com/o/oauth2/token",
            "HTTPS://OAUTH2.GOOGLEAPIS.COM:443/token",
        ] {
            assert!(validate_google_token_uri(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://storage.googleapis.com/token",
            "https://oauth2.googleapis.com:8443/token",
            "https://user@oauth2.googleapis.com/token",
            "https://oauth2.googleapis.com/token/../upload",
            "https://oauth2.googleapis.com/other",
            "https://oauth2.googleapis.com/token?x=1",
            "http://oauth2.googleapis.com/token",
            "https://oauth2.googleapis.com.evil.com/token",
        ] {
            assert!(validate_google_token_uri(bad).is_err(), "{bad}");
        }

        let pem = generate_ephemeral_rsa_pkcs8_pem();
        let json = serde_json::json!({
            "type": "service_account",
            "client_email": "sync@proj.iam.gserviceaccount.com",
            "private_key": pem,
        })
        .to_string();
        let mut stored = ServiceAccountCredentials::from_json_str(&json, None).unwrap();
        stored.token_uri = "https://storage.googleapis.com/token".into();
        let http = crate::http_client_builder().build().unwrap();
        let err = mint_service_account_token(&http, &stored)
            .await
            .unwrap_err();
        assert!(
            matches!(err, OAuthError::InvalidServiceAccountKey(_)),
            "{err:?}"
        );
    }

    #[test]
    fn service_account_signs_verifiable_rs256_jwt_and_redacts_debug() {
        use ring::signature::{KeyPair, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

        let pem = generate_ephemeral_rsa_pkcs8_pem();
        let json = serde_json::json!({
            "type": "service_account",
            "project_id": "gdrox-test-proj",
            "private_key_id": "key-id-42",
            "client_email": "gdrox-sync@gdrox-test-proj.iam.gserviceaccount.com",
            "private_key": pem,
            "token_uri": "https://oauth2.googleapis.com/token"
        })
        .to_string();

        let mut creds =
            ServiceAccountCredentials::from_json_str(&json, Some("alice@example.com".into()))
                .unwrap();
        creds.access_token = "ya29.super-secret-sa-token".into();

        // Debug output must redact both PEM private key and access token.
        let rendered = format!("{creds:?}");
        assert!(!rendered.contains("BEGIN PRIVATE KEY"));
        assert!(!rendered.contains("super-secret-sa-token"));
        assert!(rendered.contains("[REDACTED]"));

        let now = Timestamp::from_second(1_750_000_000).unwrap();
        let jwt = creds.build_jwt_assertion(now).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);

        let header: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(header["typ"], "JWT");
        assert_eq!(header["kid"], "key-id-42");

        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            claims["iss"],
            "gdrox-sync@gdrox-test-proj.iam.gserviceaccount.com"
        );
        assert_eq!(claims["scope"], DRIVE_SCOPE);
        assert_eq!(claims["aud"], "https://oauth2.googleapis.com/token");
        assert_eq!(claims["sub"], "alice@example.com");
        assert_eq!(claims["iat"], 1_750_000_000);
        assert_eq!(claims["exp"], 1_750_003_600);

        // Verify the RS256 signature cryptographically using the public key.
        let key_pair = parse_rsa_keypair_from_pem(&creds.private_key_pem).unwrap();
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let verifier =
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key_pair.public_key().as_ref());
        verifier
            .verify(signing_input.as_bytes(), &sig_bytes)
            .expect("RS256 signature must verify against public key");
    }

    #[test]
    fn credentials_store_switches_cleanly_between_oauth_and_service_account() {
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::sync::Mutex;

        use gdrox_core::{HostConditions, HostError};

        struct MemHost(Mutex<HashMap<(String, String), String>>);
        impl Host for MemHost {
            fn get_secret(
                &self,
                profile: &ProfileId,
                key: &str,
            ) -> Result<Option<String>, HostError> {
                Ok(self
                    .0
                    .lock()
                    .unwrap()
                    .get(&(profile.as_str().to_string(), key.to_string()))
                    .cloned())
            }
            fn set_secret(
                &self,
                profile: &ProfileId,
                key: &str,
                value: &str,
            ) -> Result<(), HostError> {
                self.0.lock().unwrap().insert(
                    (profile.as_str().to_string(), key.to_string()),
                    value.into(),
                );
                Ok(())
            }
            fn delete_secret(&self, profile: &ProfileId, key: &str) -> Result<(), HostError> {
                self.0
                    .lock()
                    .unwrap()
                    .remove(&(profile.as_str().to_string(), key.to_string()));
                Ok(())
            }
            fn data_dir(&self) -> Result<PathBuf, HostError> {
                Ok(PathBuf::from("/tmp"))
            }
            fn socket_path(&self, _profile: &ProfileId) -> Result<PathBuf, HostError> {
                Ok(PathBuf::from("/tmp/gdrox.sock"))
            }
            fn open_google_url(&self, _url: &str) -> Result<(), HostError> {
                Ok(())
            }
            fn conditions(&self) -> HostConditions {
                HostConditions {
                    network_online: true,
                    network_metered: false,
                    on_battery: false,
                }
            }
        }

        let host = MemHost(Mutex::new(HashMap::new()));
        let profile = ProfileId::new("work").unwrap();

        let oauth = OAuthTokens {
            client_id: "cid".into(),
            client_secret: None,
            refresh_token: "rt".into(),
            access_token: "at".into(),
            expires_at: Timestamp::now() + SignedDuration::from_hours(1),
            scope: Some(DRIVE_SCOPE.into()),
        };
        save_tokens(&host, &profile, &oauth).unwrap();
        assert!(matches!(
            load_credentials(&host, &profile).unwrap(),
            Some(DriveCredentials::OAuth(_))
        ));

        let pem = generate_ephemeral_rsa_pkcs8_pem();
        let sa_json = serde_json::json!({
            "type": "service_account",
            "client_email": "bot@proj.iam.gserviceaccount.com",
            "private_key": pem
        })
        .to_string();
        let sa = ServiceAccountCredentials::from_json_str(&sa_json, None).unwrap();
        save_service_account(&host, &profile, &sa).unwrap();
        assert!(matches!(
            load_credentials(&host, &profile).unwrap(),
            Some(DriveCredentials::ServiceAccount(_))
        ));
        // Switching to Service Account must remove legacy OAuth entry.
        assert!(load_tokens(&host, &profile).unwrap().is_none());

        // Switching back to OAuth must remove Service Account entry.
        save_tokens(&host, &profile, &oauth).unwrap();
        assert!(matches!(
            load_credentials(&host, &profile).unwrap(),
            Some(DriveCredentials::OAuth(_))
        ));
        assert!(load_service_account(&host, &profile).unwrap().is_none());

        delete_credentials(&host, &profile).unwrap();
        assert!(load_credentials(&host, &profile).unwrap().is_none());
    }

    #[test]
    fn persisted_credentials_round_trip_rfc3339_timestamps() {
        let expires = Timestamp::new(1_777_629_600, 123_456_789).unwrap();
        let oauth = OAuthTokens {
            client_id: "cid".into(),
            client_secret: None,
            refresh_token: "rt".into(),
            access_token: "at".into(),
            expires_at: expires,
            scope: Some(DRIVE_SCOPE.into()),
        };
        let encoded = serde_json::to_string(&oauth).unwrap();
        assert!(
            encoded.contains(r#""expires_at":"2026-05-01T10:00:00.123456789Z""#),
            "{encoded}"
        );
        let decoded: OAuthTokens = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.expires_at, expires);

        // Legacy chrono-serialized Keychain JSON (`Z` or `+00:00`, trailing fractional zeros).
        let legacy_oauth = r#"{
            "client_id": "cid",
            "client_secret": null,
            "refresh_token": "rt",
            "access_token": "at",
            "expires_at": "2026-05-01T10:00:00.100+00:00",
            "scope": null
        }"#;
        let parsed_oauth: OAuthTokens = serde_json::from_str(legacy_oauth).unwrap();
        assert_eq!(
            parsed_oauth.expires_at,
            Timestamp::new(1_777_629_600, 100_000_000).unwrap()
        );
    }
}
