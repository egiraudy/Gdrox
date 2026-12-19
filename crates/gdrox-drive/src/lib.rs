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

//! Google Drive v3 client, OAuth 2.0 PKCE & Service Account auth.

pub mod client;
mod endpoints;
pub mod oauth;
pub mod provider;
pub mod quota;
mod tls;

pub use client::{AboutInfo, DriveClient};
pub use oauth::{
    DRIVE_SCOPE, DriveCredentials, OAuthClientConfig, OAuthError, OAuthTokens, PendingOAuthLogin,
    SECRET_KEY_OAUTH_TOKENS, SECRET_KEY_SERVICE_ACCOUNT, ServiceAccountCredentials,
    authenticate_service_account, delete_credentials, load_credentials, refresh_access_token,
    refresh_credentials, refresh_service_account_token, save_service_account, save_tokens,
};
pub use provider::DriveProvider;
pub use quota::{PriorityLane, QuotaConfig, QuotaGovernor};
pub use tls::http_client_builder;

#[cfg(feature = "test-endpoints")]
pub use endpoints::OVERRIDE_ENV as TEST_BASE_URL_ENV;
