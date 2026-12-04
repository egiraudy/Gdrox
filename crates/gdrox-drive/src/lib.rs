//! Google Drive v3 client, interactive Desktop OAuth 2.0 PKCE flow, and Phase 0 API spike.

pub mod client;
pub mod oauth;
pub mod provider;
pub mod quota;
pub mod spike;

pub use client::{AboutInfo, DriveClient};
pub use oauth::{
    DRIVE_SCOPE, OAuthClientConfig, OAuthError, OAuthTokens, PendingOAuthLogin,
    SECRET_KEY_OAUTH_TOKENS, interactive_login, refresh_access_token,
};
pub use provider::DriveProvider;
pub use quota::{PriorityLane, QuotaConfig, QuotaGovernor};
pub use spike::{SpikeReport, run_drive_v3_spike};
