use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use gdrox_core::{Host, ProfileId};
use rand::RngCore;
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

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error("OAuth refresh token revoked or expired (invalid_grant); sync must pause")]
    Revoked,
    #[error("user denied or OAuth authorization failed: {0}")]
    AuthorizationDenied(String),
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
    pub expires_at: DateTime<Utc>,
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
        Utc::now() + chrono::Duration::seconds(90) >= self.expires_at
    }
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

    /// Waits for the browser callback, exchanges the code for tokens, and stores them in the OS secret store.
    pub async fn finish(
        self,
        http: &reqwest::Client,
        host: &dyn Host,
        profile: &ProfileId,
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
        save_tokens(host, profile, &tokens)?;
        Ok(tokens)
    }
}

/// Convenience helper running the full interactive Desktop OAuth 2.0 flow in one call.
pub async fn interactive_login(
    http: &reqwest::Client,
    host: &dyn Host,
    profile: &ProfileId,
    client_cfg: &OAuthClientConfig,
    timeout: Duration,
) -> Result<(OAuthTokens, Url), OAuthError> {
    let pending = PendingOAuthLogin::start(client_cfg.clone()).await?;
    let auth_url = pending.auth_url().clone();
    if let Err(err) = host.open_google_url(auth_url.as_str()) {
        return Err(OAuthError::BrowserOpen(err.to_string()));
    }
    let tokens = pending.finish(http, host, profile, timeout).await?;
    Ok((tokens, auth_url))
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
        .map_err(|e| OAuthError::Http(e.to_string()))?;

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
        expires_at: Utc::now() + chrono::Duration::seconds(body.expires_in),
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
        .map_err(|e| OAuthError::Http(e.to_string()))?;

    let updated = OAuthTokens {
        client_id: existing.client_id.clone(),
        client_secret: existing.client_secret.clone(),
        refresh_token: body
            .refresh_token
            .unwrap_or_else(|| existing.refresh_token.clone()),
        access_token: body.access_token,
        expires_at: Utc::now() + chrono::Duration::seconds(body.expires_in),
        scope: body.scope.or_else(|| existing.scope.clone()),
    };
    save_tokens(host, profile, &updated)?;
    Ok(updated)
}

async fn post_token_form(
    http: &reqwest::Client,
    grant_type: &str,
    form: &[(&str, &str)],
) -> Result<reqwest::Response, OAuthError> {
    debug!(
        api = "oauth.token",
        method = "POST",
        url = GOOGLE_TOKEN_URL,
        grant_type,
        "google api request"
    );
    let started = std::time::Instant::now();
    let resp = http
        .post(GOOGLE_TOKEN_URL)
        .form(form)
        .send()
        .await
        .map_err(|e| OAuthError::Http(e.to_string()))?;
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
        .map_err(|e| OAuthError::SecretStore(e.to_string()))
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

pub fn delete_tokens(host: &dyn Host, profile: &ProfileId) -> Result<(), OAuthError> {
    host.delete_secret(profile, SECRET_KEY_OAUTH_TOKENS)
        .map_err(|e| OAuthError::SecretStore(e.to_string()))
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
            expires_at: Utc::now(),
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
}
