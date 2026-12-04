//! Google Drive v3 client, OAuth 2.0 PKCE & Service Account auth, and Phase 0 API spike.

pub mod client;
pub mod oauth;
pub mod provider;
pub mod quota;
pub mod spike;

pub use client::{AboutInfo, DriveClient};
pub use oauth::{
    DRIVE_SCOPE, DriveCredentials, OAuthClientConfig, OAuthError, OAuthTokens, PendingOAuthLogin,
    SECRET_KEY_OAUTH_TOKENS, SECRET_KEY_SERVICE_ACCOUNT, ServiceAccountCredentials,
    authenticate_service_account, delete_credentials, interactive_login, load_credentials,
    refresh_access_token, refresh_credentials, refresh_service_account_token, save_credentials,
};
pub use provider::DriveProvider;
pub use quota::{PriorityLane, QuotaConfig, QuotaGovernor};
pub use spike::{SpikeReport, run_drive_v3_spike};
