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

mod sync_ops;

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use gdrox_core::{
    AccountId, Host, LocalFs, ProfileConfig, ProfileId, ProfileSyncMode, detect_system_timezone,
    resolve_timezone, validate_timezone,
};
use gdrox_drive::oauth::{delete_credentials, load_credentials};
use gdrox_drive::{
    DriveClient, DriveCredentials, OAuthClientConfig, OAuthTokens, PendingOAuthLogin,
    ServiceAccountCredentials, authenticate_service_account,
};
use gdrox_platform_macos::{MacOsHost, MacOsLocalFs, ProfileLock, ProfileStore};
use jiff::Timestamp;

#[derive(Debug, Parser)]
#[command(
    name = "gdrox",
    version = gdrox_ipc::VERSION_LINE,
    about = "Gdrox — Google Drive sync client"
)]
struct Cli {
    /// Enable debug logging (logs every Google Drive API request and response, redacting tokens)
    #[arg(long, short = 'd', global = true)]
    debug: bool,
    /// Log level override (error, warn, info, debug, trace); overrides --debug if set
    #[arg(long, global = true, value_name = "LEVEL")]
    log_level: Option<String>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage Google Drive OAuth authentication per profile
    Auth {
        #[command(subcommand)]
        action: AuthCommands,
    },
    /// Manage isolated Gdrox profiles
    Profile {
        #[command(subcommand)]
        action: ProfileCommands,
    },
    /// List Google Drive folders for selective sync configuration
    Folders {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Show cached recursive file counts, sizes, and selection rules from local DB
        #[arg(long)]
        sizes: bool,
        /// Show full recursive subdirectory tree from cached metadata
        #[arg(long)]
        tree: bool,
        /// Optional maximum subdirectory depth when using --tree
        #[arg(long)]
        max_depth: Option<usize>,
    },
    /// Manage selective sync rules for a folder (exclude, detach, or preview/apply include)
    Select {
        #[command(subcommand)]
        action: SelectCommands,
    },
    /// Inspect or restore files in the 30-day local holding area
    Holding {
        #[command(subcommand)]
        action: HoldingCommands,
    },
    /// Review, approve, or reject Safety Gate mass-delete holds
    Safety {
        #[command(subcommand)]
        action: SafetyCommands,
    },
    /// Export a Google Workspace document once as an offline copy (PDF, DOCX, XLSX, PPTX)
    Export {
        /// Google Drive file ID of the Workspace document
        file_id: String,
        #[arg(long, default_value = "pdf")]
        format: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Talk to a running per-profile `gdrox-agent` background daemon over the short-path IPC socket
    Daemon {
        #[command(subcommand)]
        action: DaemonCommands,
    },
    /// Configure local sync directory (may be non-empty) and Drive folder selection; generates a dry-run report without writing
    Config {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Local directory path on an APFS volume (may already contain files)
        #[arg(long)]
        root: PathBuf,
        /// Drive folder IDs to include (if specified, all other top-level folders are excluded)
        #[arg(long = "include")]
        include: Vec<String>,
        /// Drive folder IDs to exclude
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        /// Pause sync automatically on metered / Low Data Mode networks
        #[arg(long)]
        pause_on_metered: Option<bool>,
        /// Optional persistent download bandwidth cap in KiB/s (0 = unlimited)
        #[arg(long)]
        download_limit_kbps: Option<u64>,
        /// Optional persistent upload bandwidth cap in KiB/s (0 = unlimited)
        #[arg(long)]
        upload_limit_kbps: Option<u64>,
        /// Optional display timezone (IANA name like America/Los_Angeles or UTC; auto-detected if omitted)
        #[arg(long)]
        timezone: Option<String>,
        /// Maximum number of planned actions to print
        #[arg(long, default_value_t = 40)]
        limit: usize,
        /// Only save the folder (fast); generate the dry-run report later by running config again
        #[arg(long)]
        skip_report: bool,
    },
    /// Generate and display the dry-run synchronization diff report without making any writes
    Report {
        #[arg(long, default_value = "default")]
        profile: String,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Approve the initial dry-run report to unlock read-only mirroring (and optionally enable write mode)
    Approve {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Opt in to bidirectional Write Mode (local -> Drive writes)
        #[arg(long)]
        enable_write: bool,
    },
    /// Run a synchronization pass (read-only or bidirectional depending on profile mode)
    Sync {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Optional download bandwidth cap in KiB/s
        #[arg(long)]
        download_limit_kbps: Option<u64>,
        /// Optional upload bandwidth cap in KiB/s
        #[arg(long)]
        upload_limit_kbps: Option<u64>,
    },
    /// Inspect and resolve sync conflicts (keep-both, keep-remote, keep-local, delete-again)
    Conflicts {
        #[command(subcommand)]
        action: ConflictCommands,
    },
    /// Switch an approved profile between ReadOnly and ReadWrite (bidirectional) sync mode
    Mode {
        /// Target mode: `readonly` or `write`
        target: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Show synchronization queue info (queued items, data volume, pause state, conflicts)
    Queue {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// View the 45-day synchronization action journal
    Log {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Lookback window in days (1..=45)
        #[arg(long, default_value_t = 45)]
        days: i64,
        /// Filter by action name (e.g. download_new, adopt_file, hold_local)
        #[arg(long)]
        action: Option<String>,
        /// Only entries whose path contains this text
        #[arg(long)]
        path: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show or change a profile's settings (bandwidth caps, metered pause, timezone, debug API
    /// logging); with no flags it shows them. Applies live when the agent runs.
    Settings {
        #[arg(long, default_value = "default")]
        profile: String,
        #[arg(long)]
        pause_on_metered: Option<bool>,
        /// Download cap in KiB/s (0 = unlimited)
        #[arg(long)]
        download_limit_kbps: Option<u64>,
        /// Upload cap in KiB/s (0 = unlimited)
        #[arg(long)]
        upload_limit_kbps: Option<u64>,
        /// Display timezone (IANA name like Europe/Paris, or UTC)
        #[arg(long)]
        timezone: Option<String>,
        /// Log every Google Drive API call (tokens redacted)
        #[arg(long)]
        debug_api_logging: Option<bool>,
    },
    /// Items kept under disambiguated names (duplicate or colliding Drive names)
    Duplicates {
        #[command(subcommand)]
        action: DuplicateCommands,
    },
    /// Google Workspace stub files (.gdoc, .gsheet, ...)
    Stubs {
        #[command(subcommand)]
        action: StubCommands,
    },
    /// Pause synchronization immediately for a profile
    Pause {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Resume synchronization for a paused profile
    Resume {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Discover, enable, disable, or poll Google Shared Drives
    Drives {
        #[command(subcommand)]
        action: DriveCommands,
    },
    /// Check signed release manifests for Gdrox updates
    Update {
        #[command(subcommand)]
        action: UpdateCommands,
    },
}

#[derive(Debug, Subcommand)]
enum DriveCommands {
    /// List available Google Shared Drives for a profile
    List {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Enable syncing a Google Shared Drive
    Enable {
        drive_id: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Disable syncing a Google Shared Drive
    Disable {
        drive_id: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Immediately poll a Shared Drive feed for changes
    Poll {
        drive_id: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum UpdateCommands {
    /// Fetch and verify a signed release manifest JSON over HTTPS
    Check {
        /// HTTPS URL of the release manifest JSON
        #[arg(
            long,
            default_value = "https://github.com/gdrox-app/Gdrox/releases/latest/download/update-manifest.json"
        )]
        manifest_url: String,
    },
    /// Sign a release manifest with the Ed25519 release key, writing `<manifest>.sig` (maintainers)
    SignManifest {
        /// Path to update-manifest.json
        manifest: PathBuf,
        /// PKCS#8 PEM private key (`openssl genpkey -algorithm ed25519`)
        #[arg(long)]
        key: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommands {
    /// Sign in via browser OAuth 2.0 (PKCE + loopback redirect) or a Google Cloud Service Account JSON key
    Login {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Path to a Google Cloud Service Account JSON key file (headless JWT auth instead of browser OAuth)
        #[arg(long, conflicts_with_all = ["client_id", "client_secret"])]
        service_account_key: Option<PathBuf>,
        /// Optional Google Workspace user email to impersonate via domain-wide delegation (only with --service-account-key)
        #[arg(long, requires = "service_account_key")]
        subject: Option<String>,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        client_secret: Option<String>,
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
    },
    /// Verify stored Keychain token and print authenticated account info
    Status {
        #[arg(long, default_value = "default")]
        profile: String,
        #[arg(long)]
        refresh: bool,
    },
    /// Remove stored OAuth tokens from Keychain for a profile
    Logout {
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum ProfileCommands {
    /// List configured Gdrox profiles
    List,
    /// Remove a profile: its settings, sync database and Keychain credentials. Files in its sync
    /// folder are kept. Stop its agent first.
    Remove {
        #[arg(long)]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum SelectCommands {
    /// Exclude a folder and remove its clean local copy (never deletes from Drive)
    Exclude {
        folder: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Keep local copies in place and stop syncing the folder in either direction
    Detach {
        folder: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Preview (or apply with --apply) re-including an excluded or detached folder via union merge
    Include {
        folder: String,
        #[arg(long, default_value = "default")]
        profile: String,
        #[arg(long)]
        apply: bool,
    },
    /// Clear an explicit folder override so this subdirectory inherits its parent's sync rule
    Inherit {
        folder: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum DuplicateCommands {
    /// List items kept under a disambiguated local name
    List {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Rename an item on this Mac and on Google Drive (needs the running agent)
    Rename {
        file_id: String,
        new_name: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum StubCommands {
    /// Open a stub in the browser. Inside a sync folder the agent's link is used; the stub's
    /// own link only when no agent runs.
    Open { path: PathBuf },
}

#[derive(Debug, Subcommand)]
enum HoldingCommands {
    /// List items currently held in the 30-day local holding area
    List {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Restore a held item back into the sync root (never clobbers existing files)
    Restore {
        id: i64,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Permanently delete a held item from the 30-day holding area (requires --yes)
    Delete {
        id: i64,
        #[arg(long, default_value = "default")]
        profile: String,
        /// Confirm the permanent deletion
        #[arg(long)]
        yes: bool,
    },
    /// Permanently delete EVERY item in the 30-day holding area (requires --yes)
    Empty {
        #[arg(long, default_value = "default")]
        profile: String,
        /// Confirm the permanent deletion
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConflictCommands {
    /// List recorded sync conflicts and their local/conflicted copy paths
    List {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Resolve an open conflict by ID
    Resolve {
        id: i64,
        /// Resolution strategy: keep-both, keep-remote, keep-local, or delete-again
        #[arg(long)]
        resolution: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum SafetyCommands {
    /// List safety-gate holds and sample affected paths
    List {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Approve a pending safety hold for its exact set of items
    Approve {
        id: i64,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Reject a pending safety hold and keep local files
    Restore {
        id: i64,
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommands {
    /// Ping the running `gdrox-agent` over IPC
    Ping {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Query live status, queue metrics, conflicts, and holds from `gdrox-agent`
    Status {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Trigger an immediate sync cycle on the running `gdrox-agent`
    SyncNow {
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Query Finder Sync badge state for a relative path inside the sync root
    Badge {
        rel_path: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Resolve canonical Google Drive URL for a relative path inside the sync root
    Link {
        rel_path: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Gracefully shut down the running `gdrox-agent`
    Stop {
        #[arg(long, default_value = "default")]
        profile: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let level = if let Some(lvl) = cli.log_level.as_deref() {
        lvl.to_string()
    } else if cli.debug {
        "debug".to_string()
    } else {
        "info".to_string()
    };
    let default_filter = format!("gdrox={level},gdrox_drive={level},gdrox_core={level}");
    let env_filter = if cli.log_level.is_some() || cli.debug {
        tracing_subscriber::EnvFilter::new(default_filter)
    } else {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter))
    };
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_timer(LocalTzTimer)
        .with_writer(std::io::stderr)
        .init();
    let host = Arc::new(MacOsHost::from_env());
    let profiles = ProfileStore::for_host(host.as_ref())?;
    let http = gdrox_drive::http_client_builder()
        .user_agent(concat!("gdrox/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")?;

    match cli.command {
        Commands::Auth { action } => match action {
            AuthCommands::Login {
                profile,
                service_account_key,
                subject,
                client_id,
                client_secret,
                timeout_secs,
            } => {
                let profile_id = ProfileId::new(profile)?;
                // No agent lock: sign-in only saves new credentials and account details, and must work
                // while a paused agent holds the lock (it reloads credentials on Resume).
                let cfg = profiles
                    .load(&profile_id)?
                    .unwrap_or_else(|| ProfileConfig::new(profile_id.clone()));

                if let Some(key_path) = service_account_key {
                    // A running agent would keep using the old key, so this path still needs it
                    // stopped (the app restarts it afterwards).
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let parsed = ServiceAccountCredentials::from_json_file(&key_path, subject)
                        .with_context(|| {
                            format!(
                                "loading Google Service Account JSON key '{}'",
                                key_path.display()
                            )
                        })?;
                    println!(
                        "Authenticating profile '{}' with Google Service Account '{}'...",
                        profile_id, parsed.client_email
                    );
                    let authenticated = authenticate_service_account(&http, &parsed)
                        .await
                        .context("service account JWT token exchange failed")?;

                    let drive = DriveClient::new(
                        http.clone(),
                        host.clone(),
                        profile_id.clone(),
                        authenticated.clone(),
                    );
                    let about = drive
                        .about_get()
                        .await
                        .context("verifying Drive identity via about.get")?;
                    save_service_account_sign_in(
                        host.as_ref(),
                        &profiles,
                        cfg,
                        &authenticated,
                        &about.user,
                    )?;

                    println!("Signed in successfully!");
                    println!("  Profile: {}", profile_id);
                    println!("  Auth:    Service Account (JSON Key)");
                    println!("  Service: {}", authenticated.client_email);
                    if let Some(sub) = &authenticated.subject {
                        println!("  Subject: {}", sub);
                    }
                    println!("  Account: {}", about.user.email_address);
                    println!(
                        "  Key:     stored in macOS Keychain (service: com.gdrox.profile.{})",
                        profile_id
                    );
                    if authenticated.subject.is_none() {
                        println!(
                            "  Note:    Share any target Google Drive folders or Shared Drives with '{}'.",
                            authenticated.client_email
                        );
                    }
                    return Ok(());
                }

                let dotenv_vars = load_dotenv_local();
                let embedded_client_id = option_env!("GDROX_OAUTH_CLIENT_ID")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let embedded_client_secret = option_env!("GDROX_OAUTH_CLIENT_SECRET")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);

                let env_client_id = std::env::var("GDROX_OAUTH_CLIENT_ID")
                    .ok()
                    .or_else(|| std::env::var("GDROX_CLIENT_ID").ok())
                    .or_else(|| dotenv_vars.get("GDROX_OAUTH_CLIENT_ID").cloned());
                let env_client_secret = std::env::var("GDROX_OAUTH_CLIENT_SECRET")
                    .ok()
                    .or_else(|| std::env::var("GDROX_CLIENT_SECRET").ok())
                    .or_else(|| dotenv_vars.get("GDROX_OAUTH_CLIENT_SECRET").cloned());

                let has_app_default = embedded_client_id.is_some()
                    || dotenv_vars.contains_key("GDROX_OAUTH_CLIENT_ID");
                let using_app_default = client_id.is_none() && has_app_default;

                let resolved_client_id = match client_id
                    .or(embedded_client_id)
                    .or(env_client_id)
                    .or_else(|| cfg.oauth_client_id.clone())
                {
                    Some(id) if !id.trim().is_empty() => id.trim().to_string(),
                    _ => {
                        println!(
                            "This source build has no embedded Gdrox OAuth client configured.\n\
                             For one-click browser sign-in without prompts, add GDROX_OAUTH_CLIENT_ID\n\
                             (and GDROX_OAUTH_CLIENT_SECRET) to a git-ignored `.env.local` or build with\n\
                             those env vars set. See docs/oauth-setup.md for maintainer setup.\n"
                        );
                        prompt_line("Google OAuth Client ID: ")?
                    }
                };
                if resolved_client_id.is_empty() {
                    bail!("OAuth Client ID cannot be empty");
                }

                let resolved_client_secret = match client_secret
                    .or(embedded_client_secret)
                    .or(env_client_secret)
                {
                    Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    _ if using_app_default => None,
                    _ => {
                        let s = prompt_line(
                            "Google OAuth Client Secret (press Enter if none/optional): ",
                        )?;
                        if s.is_empty() { None } else { Some(s) }
                    }
                };

                let client_cfg = OAuthClientConfig {
                    client_id: resolved_client_id.clone(),
                    client_secret: resolved_client_secret,
                };

                let pending = PendingOAuthLogin::start(client_cfg)
                    .await
                    .context("starting OAuth loopback listener")?;

                println!(
                    "Opening your default browser for Google sign-in (profile '{}')...",
                    profile_id
                );
                println!(
                    "If the browser does not open (or to use a specific browser profile), open:\n  {}\n",
                    pending.auth_url()
                );
                if let Err(err) = host.open_google_url(pending.auth_url().as_str()) {
                    eprintln!(
                        "Warning: could not auto-open browser ({err}); please open the URL above manually."
                    );
                }
                println!("Waiting for Google OAuth callback on 127.0.0.1...");

                let tokens = pending
                    .finish(&http, Duration::from_secs(timeout_secs))
                    .await
                    .context("interactive OAuth login failed")?;

                let drive = DriveClient::new(
                    http.clone(),
                    host.clone(),
                    profile_id.clone(),
                    tokens.clone(),
                );
                let about = drive
                    .about_get()
                    .await
                    .context("verifying Drive identity via about.get")?;
                // Reload: a running agent may have saved the profile (Write Mode, pause, settings)
                // while the browser step ran, and saving the copy from the start would undo that.
                let cfg = profiles
                    .load(&profile_id)?
                    .unwrap_or_else(|| ProfileConfig::new(profile_id.clone()));
                save_browser_sign_in(
                    host.as_ref(),
                    &profiles,
                    cfg,
                    &tokens,
                    resolved_client_id,
                    &about.user,
                )?;

                println!("Signed in successfully!");
                println!("  Profile: {}", profile_id);
                println!("  Account: {}", about.user.email_address);
                println!(
                    "  Tokens:  stored in macOS Keychain (service: com.gdrox.profile.{})",
                    profile_id
                );
            }
            AuthCommands::Status { profile, refresh } => {
                let profile_id = ProfileId::new(profile)?;
                let Some(credentials) = load_credentials(host.as_ref(), &profile_id)? else {
                    println!("Profile '{}' is not signed in.", profile_id);
                    return Ok(());
                };
                let auth_label = credentials.auth_method_label();
                let sa_details = match &credentials {
                    DriveCredentials::ServiceAccount(sa) => {
                        Some((sa.client_email.clone(), sa.subject.clone()))
                    }
                    DriveCredentials::OAuth(_) => None,
                };
                let drive =
                    DriveClient::new(http.clone(), host.clone(), profile_id.clone(), credentials);
                if refresh {
                    drive
                        .force_refresh()
                        .await
                        .context("refreshing access token failed")?;
                }
                let about = drive.about_get().await.context("calling Drive about.get")?;
                println!("Profile: {}", profile_id);
                println!("Status:  authenticated");
                println!("Auth:    {}", auth_label);
                if let Some((client_email, subject)) = sa_details {
                    println!("Service: {}", client_email);
                    if let Some(sub) = subject {
                        println!("Subject: {}", sub);
                    }
                }
                println!("Account: {}", about.user.email_address);
                if let Some(cfg) = profiles.load(&profile_id)? {
                    println!("Mode:    {:?}", cfg.sync_mode);
                    println!("Paused:  {}", cfg.paused);
                    if let Some(tz) = cfg.timezone {
                        println!("TZ:      {}", tz);
                    }
                    if let Some(root) = cfg.sync_root {
                        println!("Root:    {}", root.display());
                    }
                }
                println!("Socket:  {}", host.socket_path(&profile_id)?.display());
            }
            AuthCommands::Logout { profile } => {
                let profile_id = ProfileId::new(profile)?;
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                sign_out(host.as_ref(), &profiles, &profile_id)?;
                println!(
                    "Removed Keychain Google Drive credentials for profile '{}'.",
                    profile_id
                );
            }
        },
        Commands::Profile { action } => match action {
            ProfileCommands::List => {
                let list = profiles.list()?;
                if list.is_empty() {
                    println!("No profiles configured yet. Run `gdrox auth login` to start.");
                } else {
                    for p in list {
                        println!(
                            "{:<16}  {:<30}  {:?}  paused={}",
                            p.profile_id,
                            p.account_email.as_deref().unwrap_or("(unauthenticated)"),
                            p.sync_mode,
                            p.paused
                        );
                    }
                }
            }
            ProfileCommands::Remove { profile } => {
                let profile_id = ProfileId::new(profile)?;
                let dir = profiles.profile_dir(&profile_id);
                if !dir.exists() {
                    bail!("profile '{profile_id}' not found");
                }
                let sock = host.socket_path(&profile_id)?;
                let lock = match acquire_cli_lock(&profiles, &profile_id) {
                    Ok(lock) => lock,
                    // A running agent is stopped first, as the app does (#197).
                    Err(locked) => {
                        match agent_or_offline(&sock, gdrox_ipc::Request::Shutdown).await {
                            Some(Ok(_)) => {
                                wait_for_cli_lock(&profiles, &profile_id, Duration::from_secs(20))
                                    .await?
                            }
                            Some(Err(e)) => return Err(e),
                            None => return Err(locked),
                        }
                    }
                };
                delete_credentials(host.as_ref(), &profile_id)?;
                // Removed while still locked, so no agent can start on it halfway through.
                std::fs::remove_dir_all(&dir)
                    .with_context(|| format!("removing {}", dir.display()))?;
                let _ = std::fs::remove_file(&sock);
                drop(lock);
                println!(
                    "Removed profile '{profile_id}'. Files in its sync folder were left in place."
                );
            }
        },
        Commands::Folders {
            profile,
            sizes,
            tree,
            max_depth,
        } => {
            let profile_id = ProfileId::new(profile)?;
            let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
            if tree {
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                sync_ops::print_folder_tree(&provider, &profiles, &cfg, max_depth).await?;
            } else if sizes {
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                sync_ops::print_folders_with_sizes(&provider, &profiles, &cfg).await?;
            } else {
                let folders = provider.list_top_level_folders().await?;
                println!("Top-level folders in My Drive ({}):", folders.len());
                for f in folders {
                    println!("  {}  {}", f.id.0, f.name);
                }
            }
        }
        Commands::Select { action } => match action {
            SelectCommands::Exclude { folder, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::SelectFolder {
                        folder: folder.clone(),
                        mode: "exclude".into(),
                        apply: false,
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_select_action(
                        &provider, &profiles, &cfg, "exclude", &folder, false,
                    )
                    .await?;
                }
            }
            SelectCommands::Detach { folder, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::SelectFolder {
                        folder: folder.clone(),
                        mode: "detach".into(),
                        apply: false,
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_select_action(
                        &provider, &profiles, &cfg, "detach", &folder, false,
                    )
                    .await?;
                }
            }
            SelectCommands::Include {
                folder,
                profile,
                apply,
            } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::SelectFolder {
                        folder: folder.clone(),
                        mode: "include".into(),
                        apply,
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_select_action(
                        &provider, &profiles, &cfg, "include", &folder, apply,
                    )
                    .await?;
                }
            }
            SelectCommands::Inherit { folder, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::SelectFolder {
                        folder: folder.clone(),
                        mode: "inherit".into(),
                        apply: true,
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_select_action(
                        &provider, &profiles, &cfg, "inherit", &folder, true,
                    )
                    .await?;
                }
            }
        },
        Commands::Holding { action } => match action {
            HoldingCommands::List { profile } => {
                let profile_id = ProfileId::new(profile)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                sync_ops::handle_holding_list(&profiles, &cfg)?;
            }
            HoldingCommands::Restore { id, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::RestoreHolding { id },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    sync_ops::handle_holding_restore(&profiles, &cfg, id)?;
                }
            }
            HoldingCommands::Delete { id, profile, yes } => {
                if !yes {
                    bail!("this permanently deletes held item {id}; re-run with --yes to confirm");
                }
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) =
                    try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::DeleteHolding { id })
                        .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    sync_ops::handle_holding_delete(&profiles, &cfg, id)?;
                }
            }
            HoldingCommands::Empty { profile, yes } => {
                if !yes {
                    bail!("this permanently deletes every held item; re-run with --yes to confirm");
                }
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) =
                    try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::EmptyHolding).await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    sync_ops::handle_holding_empty(&profiles, &cfg)?;
                }
            }
        },
        Commands::Safety { action } => match action {
            SafetyCommands::List { profile } => {
                let profile_id = ProfileId::new(profile)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                sync_ops::handle_safety_list(&profiles, &cfg)?;
            }
            SafetyCommands::Approve { id, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::ApproveSafetyHold { id },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    sync_ops::handle_safety_decision(&profiles, &cfg, id, true)?;
                }
            }
            SafetyCommands::Restore { id, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::RestoreSafetyHold { id },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    sync_ops::handle_safety_decision(&profiles, &cfg, id, false)?;
                }
            }
        },
        Commands::Export {
            file_id,
            format,
            out,
            profile,
        } => {
            let profile_id = ProfileId::new(profile)?;
            let cfg = profiles
                .load(&profile_id)?
                .with_context(|| format!("profile '{profile_id}' not found"))?;
            let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
            sync_ops::handle_export_offline_copy(&provider, &cfg, &file_id, &format, &out).await?;
        }
        Commands::Daemon { action } => {
            let (profile, req) = match action {
                DaemonCommands::Ping { profile } => (profile, gdrox_ipc::Request::Ping),
                DaemonCommands::Status { profile } => (profile, gdrox_ipc::Request::Status),
                DaemonCommands::SyncNow { profile } => (profile, gdrox_ipc::Request::SyncNow),
                DaemonCommands::Badge { rel_path, profile } => {
                    (profile, gdrox_ipc::Request::BadgeStatus { rel_path })
                }
                DaemonCommands::Link { rel_path, profile } => {
                    (profile, gdrox_ipc::Request::DriveLink { rel_path })
                }
                DaemonCommands::Stop { profile } => (profile, gdrox_ipc::Request::Shutdown),
            };
            let profile_id = ProfileId::new(profile)?;
            let sock = host.socket_path(&profile_id)?;
            let resp = gdrox_ipc::call_unix_socket(&sock, req)
                .await
                .with_context(|| {
                    format!(
                        "connecting to gdrox-agent at {} (is `gdrox-agent --profile {}` running?)",
                        sock.display(),
                        profile_id
                    )
                })?;
            if resp.ok {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&resp.payload).unwrap_or_default()
                );
            } else {
                bail!(
                    "agent error: {}",
                    resp.error.unwrap_or_else(|| "unknown error".into())
                );
            }
        }
        Commands::Config {
            profile,
            root,
            include,
            exclude,
            pause_on_metered,
            download_limit_kbps,
            upload_limit_kbps,
            timezone,
            limit,
            skip_report,
        } => {
            let profile_id = ProfileId::new(profile)?;
            let _lock = acquire_cli_lock(&profiles, &profile_id)?;
            let mut cfg = profiles
                .load(&profile_id)?
                .with_context(|| format!("profile '{profile_id}' not found; sign in first"))?;
            if let Some(metered) = pause_on_metered {
                cfg.pause_on_metered = metered;
            }
            if let Some(dl) = download_limit_kbps {
                cfg.max_download_bytes_per_sec = if dl == 0 {
                    None
                } else {
                    Some(dl.saturating_mul(1024))
                };
            }
            if let Some(ul) = upload_limit_kbps {
                cfg.max_upload_bytes_per_sec = if ul == 0 {
                    None
                } else {
                    Some(ul.saturating_mul(1024))
                };
            }
            if let Some(tz_raw) = timezone {
                let canonical = validate_timezone(&tz_raw).map_err(|e| anyhow::anyhow!(e))?;
                cfg.timezone = Some(canonical);
            } else if cfg.timezone.is_none() {
                cfg.timezone = Some(detect_system_timezone());
            }
            let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
            let plan = sync_ops::configure_profile(
                &provider,
                &profiles,
                &mut cfg,
                &root,
                &include,
                &exclude,
                !skip_report,
            )
            .await?;
            if let Some(plan) = plan {
                sync_ops::print_plan_report(&plan, limit);
                println!(
                    "\nConfiguration saved in DryRunPendingReview mode, sync paused (zero writes executed).\n\
                     Review the report above, then run:\n  gdrox approve --profile {profile_id}\n  gdrox resume --profile {profile_id}"
                );
            } else {
                println!(
                    "Sync folder saved for '{profile_id}' (sync paused). Generate the dry-run report with:\n  \
                     gdrox config --profile {profile_id} --root {}",
                    root.display()
                );
            }
        }
        Commands::Report { profile, limit } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::Report).await {
                match res? {
                    gdrox_ipc::Response::Report(report) => {
                        sync_ops::print_plan_report_summary(&report);
                    }
                    other => print_agent_response(other)?,
                }
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                let root = cfg
                    .sync_root
                    .as_ref()
                    .context("profile has no sync_root configured; run `gdrox config` first")?;
                let root_id = match cfg.root_folder_id.clone() {
                    Some(id) => id,
                    None => {
                        let provider =
                            sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                        provider.resolve_my_drive_root_id().await?
                    }
                };
                let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                // Without a Drive index the plan would wrongly list every local file as new.
                if db
                    .load_cursor(acct, &gdrox_core::FeedId::MyDrive)?
                    .is_none()
                {
                    bail!(
                        "Google Drive is not indexed yet: generate the dry-run report first: gdrox config --profile {profile_id} --root {}",
                        root.display()
                    );
                }
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                let info = fs.probe(root)?;
                let plan = sync_ops::compute_plan(&cfg, &db, &fs, root_id, &info)?;
                sync_ops::print_plan_report(&plan, limit);
            }
        }
        Commands::Approve {
            profile,
            enable_write,
        } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(
                &host,
                &profile_id,
                gdrox_ipc::Request::Approve { enable_write },
            )
            .await
            {
                print_agent_response(res?)?;
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let mut cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                if cfg.sync_root.is_none() {
                    bail!("configure a local sync directory first with `gdrox config`");
                }
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                if db
                    .load_cursor(acct, &gdrox_core::FeedId::MyDrive)?
                    .is_none()
                {
                    bail!(
                        "generate the dry-run report first: gdrox config --profile {profile_id} --root <folder>"
                    );
                }
                cfg.sync_mode = if enable_write {
                    ProfileSyncMode::ReadWrite
                } else {
                    ProfileSyncMode::ReadOnly
                };
                cfg.updated_at = Timestamp::now();
                profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    db.record_activity_localized(
                        acct,
                        Timestamp::now(),
                        "mode_approved",
                        None,
                        None,
                        None,
                        "ok",
                        Some(&format!("sync_mode={:?}", cfg.sync_mode)),
                        Some(&gdrox_core::journal_messages::mode_approved(cfg.sync_mode)),
                    )?;
                }
                println!(
                    "Approved profile '{}' -> mode {:?}.",
                    profile_id, cfg.sync_mode
                );
                if enable_write {
                    println!(
                        "Bidirectional Write Mode enabled (uploads, edits, moves, and Safety-Gated Drive Trash)."
                    );
                }
            }
        }
        Commands::Sync {
            profile,
            download_limit_kbps,
            upload_limit_kbps,
        } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::SyncNow).await
            {
                println!("Forwarded sync trigger to running gdrox-agent for '{profile_id}'.");
                print_agent_response(res?)?;
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                // A flag overrides the saved cap for this run; 0 is unlimited (#197).
                let kbps = |flag: Option<u64>, saved: Option<u64>| {
                    kbps_to_cap(flag, saved).map(|b| b.div_ceil(1024))
                };
                let provider = sync_ops::build_drive_provider_with_limits(
                    &http,
                    &host,
                    &profile_id,
                    kbps(download_limit_kbps, cfg.max_download_bytes_per_sec),
                    kbps(upload_limit_kbps, cfg.max_upload_bytes_per_sec),
                )?;
                sync_ops::run_read_only_sync_once(&provider, &profiles, &cfg, &host).await?;
            }
        }
        Commands::Settings {
            profile,
            pause_on_metered,
            download_limit_kbps,
            upload_limit_kbps,
            timezone,
            debug_api_logging,
        } => {
            let profile_id = ProfileId::new(profile)?;
            let change = pause_on_metered.is_some()
                || download_limit_kbps.is_some()
                || upload_limit_kbps.is_some()
                || timezone.is_some()
                || debug_api_logging.is_some();
            let sock = host.socket_path(&profile_id)?;
            let shown = match agent_or_offline(&sock, gdrox_ipc::Request::GetSettings).await {
                Some(res) => {
                    let gdrox_ipc::Response::Settings(cur) = res? else {
                        bail!("unexpected answer from the agent");
                    };
                    if !change {
                        cur
                    } else {
                        // The agent's update replaces every field: unchanged ones are sent back.
                        let req = gdrox_ipc::Request::UpdateSettings {
                            pause_on_metered: pause_on_metered.unwrap_or(cur.pause_on_metered),
                            max_download_bytes_per_sec: kbps_to_cap(
                                download_limit_kbps,
                                cur.max_download_bytes_per_sec,
                            ),
                            max_upload_bytes_per_sec: kbps_to_cap(
                                upload_limit_kbps,
                                cur.max_upload_bytes_per_sec,
                            ),
                            timezone,
                            debug_api_logging,
                        };
                        match agent_or_offline(&sock, req).await {
                            Some(res) => match res? {
                                gdrox_ipc::Response::Settings(s) => s,
                                _ => bail!("unexpected answer from the agent"),
                            },
                            None => bail!("the agent stopped before saving; run this again"),
                        }
                    }
                }
                None => {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let mut cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    if change {
                        if let Some(v) = pause_on_metered {
                            cfg.pause_on_metered = v;
                        }
                        cfg.max_download_bytes_per_sec =
                            kbps_to_cap(download_limit_kbps, cfg.max_download_bytes_per_sec);
                        cfg.max_upload_bytes_per_sec =
                            kbps_to_cap(upload_limit_kbps, cfg.max_upload_bytes_per_sec);
                        if let Some(tz) = timezone {
                            cfg.timezone = Some(
                                gdrox_core::validate_timezone(tz.trim())
                                    .map_err(|e| anyhow::anyhow!(e))?,
                            );
                        }
                        if let Some(v) = debug_api_logging {
                            cfg.debug_api_logging = v;
                        }
                        cfg.updated_at = Timestamp::now();
                        profiles.save(&cfg)?;
                    }
                    gdrox_ipc::ProfileSettingsDto {
                        pause_on_metered: cfg.pause_on_metered,
                        max_download_bytes_per_sec: cfg.max_download_bytes_per_sec,
                        max_upload_bytes_per_sec: cfg.max_upload_bytes_per_sec,
                        timezone: cfg.timezone,
                        debug_api_logging: cfg.debug_api_logging,
                    }
                }
            };
            let cap = |c: Option<u64>| {
                c.map_or("unlimited".to_string(), |b| format!("{} KiB/s", b / 1024))
            };
            println!("Settings for '{profile_id}':");
            println!("  pause on metered:   {}", shown.pause_on_metered);
            println!(
                "  download limit:     {}",
                cap(shown.max_download_bytes_per_sec)
            );
            println!(
                "  upload limit:       {}",
                cap(shown.max_upload_bytes_per_sec)
            );
            println!(
                "  timezone:           {}",
                shown.timezone.as_deref().unwrap_or("system")
            );
            println!("  debug API logging:  {}", shown.debug_api_logging);
        }
        Commands::Duplicates { action } => match action {
            DuplicateCommands::List { profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) =
                    try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::ListDisambiguated).await
                {
                    let gdrox_ipc::Response::Disambiguated { items } = res? else {
                        bail!("unexpected answer from the agent");
                    };
                    if items.is_empty() {
                        println!("No items are kept under a disambiguated name.");
                    }
                    for i in items {
                        println!(
                            "  {}  {}  (Drive name: {})",
                            i.file_id, i.rel_path, i.drive_name
                        );
                    }
                } else {
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let acct = cfg
                        .account_id
                        .as_ref()
                        .context("profile missing account_id")?;
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    let rows = db.list_disambiguated_synced_nodes(acct)?;
                    if rows.is_empty() {
                        println!("No items are kept under a disambiguated name.");
                    }
                    for r in rows {
                        println!(
                            "  {}  {}  (Drive name: {})",
                            r.file_id.0, r.agreed_local_name, r.agreed_drive_name
                        );
                    }
                }
            }
            DuplicateCommands::Rename {
                file_id,
                new_name,
                profile,
            } => {
                let profile_id = ProfileId::new(profile)?;
                let req = gdrox_ipc::Request::RenameDisambiguated { file_id, new_name };
                match try_agent_ipc(&host, &profile_id, req).await {
                    Some(res) => print_agent_response(res?)?,
                    None => bail!(
                        "renaming on this Mac and on Google Drive needs the agent: start it with `gdrox-agent --profile {profile_id}`"
                    ),
                }
            }
        },
        Commands::Stubs { action } => match action {
            StubCommands::Open { path } => {
                let url = match locate_in_sync_folders(&path, &profiles.list()?) {
                    Some((pid, rel_path)) => {
                        let sock = host.socket_path(&pid)?;
                        match agent_or_offline(&sock, gdrox_ipc::Request::DriveLink { rel_path })
                            .await
                        {
                            Some(res) => match res? {
                                gdrox_ipc::Response::DriveLink { url } => url,
                                _ => bail!("unexpected answer from the agent"),
                            },
                            // No agent: the stub's own link is all there is.
                            None => stub_file_url(&path)?,
                        }
                    }
                    None => stub_file_url(&path)?,
                };
                let url = gdrox_platform_macos::validate_google_url(&url)?;
                let status = std::process::Command::new("/usr/bin/open")
                    .arg(url.as_str())
                    .status()?;
                if !status.success() {
                    bail!("could not open {url}");
                }
                println!("Opened {url}");
            }
        },
        Commands::Conflicts { action } => match action {
            ConflictCommands::List { profile } => {
                let profile_id = ProfileId::new(profile)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                sync_ops::handle_conflicts_list(&profiles, &cfg)?;
            }
            ConflictCommands::Resolve {
                id,
                resolution,
                profile,
            } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::ResolveConflict {
                        id,
                        resolution: resolution.clone(),
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_conflicts_resolve(&provider, &profiles, &cfg, id, &resolution)
                        .await?;
                }
            }
        },
        Commands::Mode { target, profile } => {
            let profile_id = ProfileId::new(profile)?;
            let new_mode = match target.to_lowercase().as_str() {
                "write" | "readwrite" | "rw" => ProfileSyncMode::ReadWrite,
                "readonly" | "ro" => ProfileSyncMode::ReadOnly,
                other => bail!("unsupported mode '{other}'; use `write` or `readonly`"),
            };
            if let Some(res) = try_agent_ipc(
                &host,
                &profile_id,
                gdrox_ipc::Request::SetWriteMode {
                    enabled: new_mode == ProfileSyncMode::ReadWrite,
                },
            )
            .await
            {
                print_agent_response(res?)?;
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let mut cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                if matches!(
                    cfg.sync_mode,
                    ProfileSyncMode::Unconfigured | ProfileSyncMode::DryRunPendingReview
                ) {
                    bail!(
                        "review and approve the initial dry-run report (`gdrox report` + `gdrox approve`) before changing mode"
                    );
                }
                cfg.sync_mode = new_mode;
                cfg.updated_at = Timestamp::now();
                profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    db.record_activity_localized(
                        acct,
                        Timestamp::now(),
                        "mode_changed",
                        None,
                        None,
                        None,
                        "ok",
                        Some(&format!("sync_mode={new_mode:?}")),
                        Some(&gdrox_core::journal_messages::mode_changed(new_mode)),
                    )?;
                }
                println!("Profile '{}' sync mode set to {:?}.", profile_id, new_mode);
            }
        }
        Commands::Queue { profile } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::Status).await {
                match res? {
                    gdrox_ipc::Response::Status(st) => {
                        println!("=== Gdrox Queue Status ({}) ===", st.profile_id);
                        println!("  Mode:              {:?}", st.sync_mode);
                        println!("  Paused:            {}", st.paused);
                        println!(
                            "  Queued downloads:  {} items ({})",
                            st.queue.queued_downloads,
                            sync_ops::format_bytes(st.queue.queued_download_bytes)
                        );
                        println!(
                            "  Queued uploads:    {} items ({})",
                            st.queue.queued_uploads,
                            sync_ops::format_bytes(st.queue.queued_upload_bytes)
                        );
                        println!("  Open conflicts:    {}", st.open_conflicts);
                        println!("  Held items (30d):  {}", st.held_count);
                        println!("  {}", agent_build_line(&st));
                    }
                    other => print_agent_response(other)?,
                }
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                let root = cfg
                    .sync_root
                    .as_ref()
                    .context("profile has no sync_root configured")?;
                let acct = cfg
                    .account_id
                    .as_ref()
                    .context("profile missing account_id")?;
                let root_id = match cfg.root_folder_id.clone() {
                    Some(id) => id,
                    None => {
                        let provider =
                            sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                        provider.resolve_my_drive_root_id().await?
                    }
                };
                let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                let info = fs.probe(root)?;
                let plan = sync_ops::compute_plan(&cfg, &db, &fs, root_id, &info)?;
                let conflicts = db.count_open_conflicts(acct)?;
                let held = db.count_held_items(acct)?;
                println!("=== Gdrox Queue Status ({}) ===", profile_id);
                println!("  Mode:              {:?}", cfg.sync_mode);
                println!("  Paused:            {}", cfg.paused);
                println!(
                    "  Queued downloads:  {} items ({})",
                    plan.queue_preview.queued_downloads,
                    sync_ops::format_bytes(plan.queue_preview.queued_download_bytes)
                );
                println!(
                    "  Queued uploads:    {} items ({})",
                    plan.queue_preview.queued_uploads,
                    sync_ops::format_bytes(plan.queue_preview.queued_upload_bytes)
                );
                println!("  Open conflicts:    {conflicts}");
                println!("  Held items (30d):  {held}");
            }
        }
        Commands::Log {
            profile,
            days,
            action,
            path,
            limit,
        } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(
                &host,
                &profile_id,
                gdrox_ipc::Request::QueryActivityLog {
                    days,
                    action: action.clone(),
                    path_contains: path.clone(),
                    limit,
                },
            )
            .await
            {
                match res? {
                    gdrox_ipc::Response::ActivityLog { entries } => {
                        if entries.is_empty() {
                            println!("No journal entries found in the last {days} day(s).");
                        } else {
                            println!(
                                "=== Gdrox Sync Journal (last {days} days, max 45-day retention) ==="
                            );
                            for e in entries {
                                let path = e.rel_path.as_deref().unwrap_or("-");
                                let size = e
                                    .bytes
                                    .map(sync_ops::format_bytes)
                                    .unwrap_or_else(|| "-".into());
                                let detail = e.detail.as_deref().unwrap_or("");
                                println!(
                                    "{}  {:<18} {:<10} {:>10}  {}  {}",
                                    e.timestamp_pst, e.action, e.outcome, size, path, detail
                                );
                            }
                        }
                    }
                    other => print_agent_response(other)?,
                }
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                let acct = cfg
                    .account_id
                    .as_ref()
                    .context("profile missing account_id")?;
                let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                db.prune_expired_activity(Timestamp::now())?;
                sync_ops::print_activity_log(
                    &db,
                    acct,
                    days,
                    action.as_deref(),
                    path.as_deref(),
                    limit,
                    cfg.timezone.as_deref(),
                )?;
            }
        }
        Commands::Pause { profile } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::Pause).await {
                print_agent_response(res?)?;
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let mut cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                cfg.paused = true;
                cfg.updated_at = Timestamp::now();
                profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    db.record_activity(
                        acct,
                        Timestamp::now(),
                        "pause",
                        None,
                        None,
                        None,
                        "ok",
                        None,
                    )?;
                }
                println!("Paused synchronization for profile '{}'.", profile_id);
            }
        }
        Commands::Resume { profile } => {
            let profile_id = ProfileId::new(profile)?;
            if let Some(res) = try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::Resume).await {
                print_agent_response(res?)?;
            } else {
                let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                let mut cfg = profiles
                    .load(&profile_id)?
                    .with_context(|| format!("profile '{profile_id}' not found"))?;
                cfg.paused = false;
                cfg.pause_reason = None;
                cfg.updated_at = Timestamp::now();
                profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    db.record_activity(
                        acct,
                        Timestamp::now(),
                        "resume",
                        None,
                        None,
                        None,
                        "ok",
                        None,
                    )?;
                }
                println!("Resumed synchronization for profile '{}'.", profile_id);
            }
        }
        Commands::Drives { action } => match action {
            DriveCommands::List { profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) =
                    try_agent_ipc(&host, &profile_id, gdrox_ipc::Request::ListSharedDrives).await
                {
                    let resp = res?;
                    if let gdrox_ipc::Response::SharedDrives { drives } = resp {
                        if drives.is_empty() {
                            println!("No Google Shared Drives found for profile '{profile_id}'.");
                        } else {
                            for d in drives {
                                println!(
                                    "{}  {}  [{}]  polled={}",
                                    d.drive_id,
                                    d.name,
                                    if d.enabled { "enabled" } else { "disabled" },
                                    d.last_polled_pst.as_deref().unwrap_or("never")
                                );
                            }
                        }
                    } else {
                        print_agent_response(resp)?;
                    }
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let acct = cfg
                        .account_id
                        .as_ref()
                        .context("profile missing account_id")?;
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    let root_id = match cfg.root_folder_id.clone() {
                        Some(id) => id,
                        None => provider.resolve_my_drive_root_id().await?,
                    };
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    let drives = gdrox_core::sync_shared_drives_discovery(
                        acct,
                        &root_id,
                        Timestamp::now(),
                        &db,
                        &provider,
                    )
                    .await?;
                    if drives.is_empty() {
                        println!("No Google Shared Drives found for profile '{profile_id}'.");
                    } else {
                        for d in drives {
                            println!(
                                "{}  {}  [{}]",
                                d.drive_id.0,
                                d.name,
                                if d.enabled { "enabled" } else { "disabled" }
                            );
                        }
                    }
                }
            }
            DriveCommands::Enable { drive_id, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::EnableSharedDrive {
                        drive_id: drive_id.clone(),
                        enabled: true,
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let acct = cfg
                        .account_id
                        .as_ref()
                        .context("profile missing account_id")?;
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    let did = gdrox_core::FileId(drive_id.clone());
                    if !db
                        .list_shared_drives(acct)?
                        .iter()
                        .any(|d| d.drive_id == did)
                    {
                        bail!("Shared Drive '{drive_id}' not found; run `gdrox drives list` first");
                    }
                    // The selection Save path checks disk space and dirty files first (#197).
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_select_action(
                        &provider, &profiles, &cfg, "include", &drive_id, true,
                    )
                    .await?;
                    db.set_shared_drive_enabled(acct, &did, true)?;
                    println!("Enabled Shared Drive '{drive_id}' for profile '{profile_id}'.");
                }
            }
            DriveCommands::Disable { drive_id, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::EnableSharedDrive {
                        drive_id: drive_id.clone(),
                        enabled: false,
                    },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    let _lock = acquire_cli_lock(&profiles, &profile_id)?;
                    let cfg = profiles
                        .load(&profile_id)?
                        .with_context(|| format!("profile '{profile_id}' not found"))?;
                    let acct = cfg
                        .account_id
                        .as_ref()
                        .context("profile missing account_id")?;
                    let db = sync_ops::open_profile_db(&profiles, &profile_id)?;
                    let did = gdrox_core::FileId(drive_id.clone());
                    if !db
                        .list_shared_drives(acct)?
                        .iter()
                        .any(|d| d.drive_id == did)
                    {
                        bail!("Shared Drive '{drive_id}' not found; run `gdrox drives list` first");
                    }
                    // The selection Save path checks disk space and dirty files first (#197).
                    let provider = sync_ops::build_drive_provider(&http, &host, &profile_id, None)?;
                    sync_ops::handle_select_action(
                        &provider, &profiles, &cfg, "exclude", &drive_id, true,
                    )
                    .await?;
                    db.set_shared_drive_enabled(acct, &did, false)?;
                    println!("Disabled Shared Drive '{drive_id}' for profile '{profile_id}'.");
                }
            }
            DriveCommands::Poll { drive_id, profile } => {
                let profile_id = ProfileId::new(profile)?;
                if let Some(res) = try_agent_ipc(
                    &host,
                    &profile_id,
                    gdrox_ipc::Request::PollSharedDriveNow { drive_id },
                )
                .await
                {
                    print_agent_response(res?)?;
                } else {
                    bail!(
                        "gdrox-agent for profile '{profile_id}' is not running; start it or run `gdrox sync --profile {profile_id}`"
                    );
                }
            }
        },
        Commands::Update { action } => match action {
            UpdateCommands::SignManifest { manifest, key } => {
                let bytes = std::fs::read(&manifest)
                    .with_context(|| format!("reading {}", manifest.display()))?;
                let pem = std::fs::read_to_string(&key)
                    .with_context(|| format!("reading {}", key.display()))?;
                let signature = gdrox_core::sign_manifest(&bytes, &pem)?;
                // Don't publish a signature the app would reject.
                gdrox_core::verify_manifest_signature(
                    &bytes,
                    &signature,
                    gdrox_core::UPDATE_SIGNING_PUBLIC_KEY_B64,
                )
                .context("this key doesn't match the public key built into Gdrox")?;
                let sig_path = PathBuf::from(format!("{}.sig", manifest.display()));
                std::fs::write(&sig_path, format!("{signature}\n"))?;
                println!("Wrote {}", sig_path.display());
            }
            UpdateCommands::Check { manifest_url } => {
                gdrox_core::validate_update_url(
                    &manifest_url,
                    gdrox_core::DEFAULT_ALLOWED_UPDATE_HOSTS,
                )?;
                let update_http = gdrox_drive::http_client_builder()
                    .user_agent(concat!("gdrox/", env!("CARGO_PKG_VERSION")))
                    .redirect(reqwest::redirect::Policy::custom(|attempt| {
                        if attempt.previous().len() >= 5 {
                            return attempt.error("too many redirects");
                        }
                        match gdrox_core::validate_update_url(
                            attempt.url().as_str(),
                            gdrox_core::DEFAULT_ALLOWED_UPDATE_HOSTS,
                        ) {
                            Ok(()) => attempt.follow(),
                            Err(e) => attempt.error(e),
                        }
                    }))
                    .build()
                    .context("building update HTTP client")?;
                let mut texts = Vec::with_capacity(2);
                for url in [manifest_url.clone(), format!("{manifest_url}.sig")] {
                    texts.push(
                        update_http
                            .get(&url)
                            .send()
                            .await
                            .with_context(|| format!("fetching {url}"))?
                            .error_for_status()?
                            .text()
                            .await?,
                    );
                }
                let current = env!("CARGO_PKG_VERSION");
                match gdrox_core::evaluate_signed_release_manifest(
                    current,
                    &texts[0],
                    &texts[1],
                    gdrox_core::UPDATE_SIGNING_PUBLIC_KEY_B64,
                )? {
                    gdrox_core::UpdateCheckOutcome::UpToDate { current } => {
                        println!("Gdrox {current} is up to date.");
                    }
                    gdrox_core::UpdateCheckOutcome::UpdateAvailable { current, manifest } => {
                        // A release this Mac can't run is not offered (#197).
                        if let Some(min) = manifest.min_macos_version.as_deref() {
                            let os = std::process::Command::new("/usr/bin/sw_vers")
                                .arg("-productVersion")
                                .output()
                                .ok()
                                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                                .unwrap_or_default();
                            if !gdrox_core::os_version_at_least(&os, min) {
                                println!(
                                    "Gdrox {} needs macOS {min} or later (this Mac: {}); staying on {current}.",
                                    manifest.version,
                                    if os.is_empty() { "unknown" } else { &os }
                                );
                                return Ok(());
                            }
                        }
                        println!("Update available: {current} -> {}", manifest.version);
                        println!("  Download: {}", manifest.download_url);
                        println!("  SHA-256:  {}", manifest.sha256);
                        if !manifest.release_notes.is_empty() {
                            println!("  Notes:    {}", manifest.release_notes);
                        }
                    }
                }
            }
        },
    }

    Ok(())
}

static CACHED_LOCAL_TZ: std::sync::OnceLock<gdrox_core::DisplayTimeZone> =
    std::sync::OnceLock::new();

fn cached_local_timezone() -> &'static gdrox_core::DisplayTimeZone {
    CACHED_LOCAL_TZ.get_or_init(|| resolve_timezone(None))
}

struct LocalTzTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTzTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(
            w,
            "{}",
            cached_local_timezone().format_timestamp_millis(Timestamp::now())
        )
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn load_dotenv_local() -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Ok(contents) = std::fs::read_to_string(".env.local") else {
        return map;
    };
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

/// Routes a mutating CLI request through a running `gdrox-agent` over Unix socket IPC when
/// active (preserving single-writer isolation). Returns `None` only if no agent is listening.
async fn try_agent_ipc(
    host: &MacOsHost,
    profile_id: &ProfileId,
    req: gdrox_ipc::Request,
) -> Option<Result<gdrox_ipc::Response>> {
    agent_or_offline(&host.socket_path(profile_id).ok()?, req).await
}

/// Any failure other than "no agent" is reported: working offline beside a running agent would
/// break its single-writer rule (#191).
async fn agent_or_offline(
    sock: &std::path::Path,
    req: gdrox_ipc::Request,
) -> Option<Result<gdrox_ipc::Response>> {
    match gdrox_ipc::call_unix_socket(sock, req).await {
        Ok(env) if env.ok => env.payload.map(Ok),
        Ok(env) => Some(Err(anyhow::anyhow!(
            "agent error: {}",
            env.error.unwrap_or_else(|| "unknown error".into())
        ))),
        Err(gdrox_ipc::IpcError::NotRunning(_)) => None,
        Err(e) => Some(Err(anyhow::anyhow!(
            "the gdrox agent is running but did not answer: {e}"
        ))),
    }
}

/// `Agent: 0.1.0 (build 139)`, flagged when it differs from this CLI's build (#272).
fn agent_build_line(st: &gdrox_ipc::ProfileStatusDto) -> String {
    match (&st.agent_version, &st.agent_build) {
        (Some(v), Some(b)) if b == gdrox_ipc::BUILD => format!("Agent: {v} (build {b})"),
        (Some(v), Some(b)) => format!(
            "Agent: {v} (build {b}); this gdrox is build {}: restart the agent to finish updating",
            gdrox_ipc::BUILD
        ),
        _ => format!(
            "Agent: an older build; this gdrox is build {}: restart the agent to finish updating",
            gdrox_ipc::BUILD
        ),
    }
}

fn print_agent_response(resp: gdrox_ipc::Response) -> Result<()> {
    match resp {
        gdrox_ipc::Response::Message { text, .. } => println!("{text}"),
        gdrox_ipc::Response::Status(st) => {
            println!(
                "Profile '{}' [mode={:?}, paused={}, queued_down={}, queued_up={}]",
                st.profile_id,
                st.sync_mode,
                st.paused,
                st.queue.queued_downloads,
                st.queue.queued_uploads
            );
            println!("{}", agent_build_line(&st));
        }
        other => println!(
            "{}",
            serde_json::to_string_pretty(&other).unwrap_or_default()
        ),
    }
    Ok(())
}

/// Refuses a sign-in to a different Google account than the one the profile already syncs:
/// its database and sync folder belong to that account.
fn check_same_account(
    cfg: &ProfileConfig,
    signed_in: Option<&AccountId>,
    signed_in_email: &str,
) -> Result<()> {
    match (&cfg.account_id, signed_in) {
        (Some(existing), Some(new)) if existing != new => bail!(
            "profile '{}' syncs {}, but you signed in as {signed_in_email}; sign in with {} \
             or add a new profile for this account",
            cfg.profile_id,
            cfg.account_email.as_deref().unwrap_or("another account"),
            cfg.account_email.as_deref().unwrap_or("that account"),
        ),
        _ => Ok(()),
    }
}

/// Stores a service-account sign-in once Drive has said which account the key reaches. Like the
/// browser sign-in, the account is checked before the Keychain or the profile changes, so a key
/// for another account can't take over an existing profile (#153).
fn save_service_account_sign_in(
    host: &dyn Host,
    profiles: &ProfileStore,
    mut cfg: ProfileConfig,
    creds: &ServiceAccountCredentials,
    user: &gdrox_drive::client::AboutUser,
) -> Result<()> {
    let signed_in = user.permission_id.clone().map(AccountId);
    check_same_account(&cfg, signed_in.as_ref(), &user.email_address)?;
    gdrox_drive::save_service_account(host, &cfg.profile_id, creds)
        .context("storing the Service Account key in the Keychain")?;
    cfg.oauth_client_id = None;
    cfg.account_email = Some(user.email_address.clone());
    cfg.account_id = signed_in;
    cfg.signed_out = false;
    cfg.updated_at = Timestamp::now();
    profiles.save(&cfg)?;
    Ok(())
}

/// The browser sign-in's counterpart of [`save_service_account_sign_in`].
fn save_browser_sign_in(
    host: &dyn Host,
    profiles: &ProfileStore,
    mut cfg: ProfileConfig,
    tokens: &OAuthTokens,
    client_id: String,
    user: &gdrox_drive::client::AboutUser,
) -> Result<()> {
    let signed_in = user.permission_id.clone().map(AccountId);
    check_same_account(&cfg, signed_in.as_ref(), &user.email_address)?;
    gdrox_drive::save_tokens(host, &cfg.profile_id, tokens)
        .context("storing OAuth tokens in the Keychain")?;
    cfg.oauth_client_id = Some(client_id);
    cfg.account_email = Some(user.email_address.clone());
    cfg.account_id = signed_in;
    cfg.signed_out = false;
    cfg.updated_at = Timestamp::now();
    profiles.save(&cfg)?;
    Ok(())
}

/// Deletes the profile's Keychain credentials and keeps everything else (#544). The profile is
/// marked first, so no agent is started once the credentials are gone; the mark is taken back if
/// they could not be removed, and the account keeps syncing.
fn sign_out(host: &dyn Host, profiles: &ProfileStore, profile_id: &ProfileId) -> Result<()> {
    let saved = profiles.load(profile_id)?;
    if let Some(mut cfg) = saved.clone() {
        cfg.signed_out = true;
        cfg.updated_at = Timestamp::now();
        profiles.save(&cfg)?;
    }
    if let Err(err) = delete_credentials(host, profile_id) {
        if let Some(cfg) = saved
            && !matches!(load_credentials(host, profile_id), Ok(None))
        {
            profiles.save(&cfg)?;
        }
        return Err(err).context("removing the Keychain credentials");
    }
    Ok(())
}

/// Acquires the exclusive per-profile writer lock (`agent.lock`) before any offline CLI
/// mutation so two processes can never write `state.db` or the sync root simultaneously.
/// A KiB/s flag as a byte cap: absent keeps `current`, 0 means unlimited.
fn kbps_to_cap(flag: Option<u64>, current: Option<u64>) -> Option<u64> {
    match flag {
        None => current,
        Some(0) => None,
        Some(k) => Some(k.saturating_mul(1024)),
    }
}

/// The profile whose sync folder holds `path`, and the path inside it. Symlinks are resolved
/// on both sides; the file itself is not followed (#197, as the app does in #196).
fn locate_in_sync_folders(
    path: &std::path::Path,
    profiles: &[ProfileConfig],
) -> Option<(ProfileId, String)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let full = std::fs::canonicalize(parent).ok()?.join(path.file_name()?);
    profiles.iter().find_map(|p| {
        let root = std::fs::canonicalize(p.sync_root.as_ref()?).ok()?;
        let rel = full.strip_prefix(&root).ok()?;
        (!rel.as_os_str().is_empty())
            .then(|| (p.profile_id.clone(), rel.to_string_lossy().into_owned()))
    })
}

/// The link written in a stub file, with the account and resource key hints.
fn stub_file_url(path: &std::path::Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let stub: gdrox_core::StubPayload = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not a Gdrox stub file", path.display()))?;
    Ok(stub.open_url_with_hints())
}

/// Waits for a stopping agent to release the profile lock.
async fn wait_for_cli_lock(
    profiles: &ProfileStore,
    profile_id: &ProfileId,
    timeout: Duration,
) -> Result<ProfileLock> {
    let started = std::time::Instant::now();
    loop {
        match acquire_cli_lock(profiles, profile_id) {
            Ok(lock) => return Ok(lock),
            Err(e) if started.elapsed() >= timeout => {
                return Err(e.context("the agent did not stop in time"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

fn acquire_cli_lock(profiles: &ProfileStore, profile_id: &ProfileId) -> Result<ProfileLock> {
    let lock_path = profiles.profile_dir(profile_id).join("agent.lock");
    ProfileLock::acquire(&lock_path).with_context(|| {
        format!(
            "profile '{profile_id}' is locked by a running gdrox-agent; stop it (`gdrox daemon stop --profile {profile_id}`) before running offline writes"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_from(
        agent_version: Option<&str>,
        agent_build: Option<&str>,
    ) -> gdrox_ipc::ProfileStatusDto {
        serde_json::from_value(serde_json::json!({
            "profile_id": "p", "account_email": null, "sync_root": null, "sync_mode": "ReadOnly",
            "paused": false, "last_sync_pst": null,
            "queue": gdrox_core::QueueSnapshot::default(),
            "open_conflicts": 0, "held_count": 0, "pending_safety_holds": 0,
            "agent_version": agent_version, "agent_build": agent_build,
        }))
        .unwrap()
    }

    #[test]
    fn agent_build_line_flags_another_build() {
        let same = status_from(Some("0.1.0"), Some(gdrox_ipc::BUILD));
        assert_eq!(
            agent_build_line(&same),
            format!("Agent: 0.1.0 (build {})", gdrox_ipc::BUILD)
        );
        let other = agent_build_line(&status_from(Some("0.1.0"), Some("1-dev.abcdef0")));
        assert!(other.starts_with("Agent: 0.1.0 (build 1-dev.abcdef0); this gdrox is build"));
        assert!(other.ends_with("restart the agent to finish updating"));
        let older = agent_build_line(&status_from(None, None));
        assert!(older.starts_with("Agent: an older build;"), "{older}");
    }

    /// #191: only "no agent" falls back to offline; an agent that fails to answer is an error.
    #[tokio::test]
    async fn only_a_missing_agent_falls_back_to_offline() {
        let dir = std::env::temp_dir().join(format!("gdrox-ipc-191-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("agent.sock");

        // No socket file.
        assert!(
            agent_or_offline(&sock, gdrox_ipc::Request::Report)
                .await
                .is_none()
        );

        // A stale socket file nobody listens on.
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        assert!(
            agent_or_offline(&sock, gdrox_ipc::Request::Report)
                .await
                .is_none()
        );

        // An agent that answers with a bad frame.
        std::fs::remove_file(&sock).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            s.write_all(b"not a frame\n").await.unwrap();
        });
        let res = agent_or_offline(&sock, gdrox_ipc::Request::Report).await;
        let err = res.expect("must not fall back to offline").unwrap_err();
        assert!(err.to_string().contains("agent"), "{err}");
        server.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cached_local_timezone_returns_stable_pointer_and_formats() {
        let first = cached_local_timezone() as *const gdrox_core::DisplayTimeZone;
        let second = cached_local_timezone() as *const gdrox_core::DisplayTimeZone;
        assert_eq!(first, second, "timezone must be cached in OnceLock");
        let rendered = cached_local_timezone().format_timestamp_millis(Timestamp::now());
        assert!(!rendered.is_empty());
    }

    #[test]
    fn sign_in_refuses_a_different_account_than_the_profile_syncs() {
        let mut cfg = ProfileConfig::new(ProfileId::new("personal").unwrap());
        let first = AccountId("perm-a".into());
        // A new profile, or a profile signing back in to its own account, is accepted.
        assert!(check_same_account(&cfg, Some(&first), "a@example.com").is_ok());
        cfg.account_id = Some(first.clone());
        cfg.account_email = Some("a@example.com".into());
        assert!(check_same_account(&cfg, Some(&first), "a@example.com").is_ok());

        let err = check_same_account(&cfg, Some(&AccountId("perm-b".into())), "b@example.com")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("a@example.com") && err.contains("b@example.com"),
            "{err}"
        );
    }

    /// #153: a key for another account leaves the Keychain and the profile as they were.
    #[test]
    fn service_account_key_for_another_account_changes_nothing() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        use gdrox_core::{HostConditions, HostError};

        struct MemHost(Mutex<HashMap<String, String>>);
        impl Host for MemHost {
            fn get_secret(&self, _: &ProfileId, key: &str) -> Result<Option<String>, HostError> {
                Ok(self.0.lock().unwrap().get(key).cloned())
            }
            fn set_secret(&self, _: &ProfileId, key: &str, value: &str) -> Result<(), HostError> {
                self.0.lock().unwrap().insert(key.into(), value.into());
                Ok(())
            }
            fn delete_secret(&self, _: &ProfileId, key: &str) -> Result<(), HostError> {
                if self.0.lock().unwrap().contains_key("locked") {
                    return Err(HostError::Other("keychain is locked".into()));
                }
                self.0.lock().unwrap().remove(key);
                Ok(())
            }
            fn data_dir(&self) -> Result<std::path::PathBuf, HostError> {
                Ok("/tmp".into())
            }
            fn socket_path(&self, _: &ProfileId) -> Result<std::path::PathBuf, HostError> {
                Ok("/tmp/gdrox.sock".into())
            }
            fn open_google_url(&self, _: &str) -> Result<(), HostError> {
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

        let tmp = tempfile::tempdir().unwrap();
        let profiles = ProfileStore::in_dir(tmp.path().to_path_buf());
        let host = MemHost(Mutex::new(HashMap::new()));
        let pid = ProfileId::new("work").unwrap();
        let mut cfg = ProfileConfig::new(pid.clone());
        cfg.account_id = Some(AccountId("perm-a".into()));
        cfg.account_email = Some("a@example.com".into());
        profiles.save(&cfg).unwrap();
        let creds = ServiceAccountCredentials {
            client_email: "sync@proj.iam.gserviceaccount.com".into(),
            private_key_pem: "pem".into(),
            private_key_id: None,
            project_id: None,
            token_uri: "https://oauth2.googleapis.com/token".into(),
            subject: None,
            access_token: "tok".into(),
            expires_at: Timestamp::now(),
            scope: None,
        };
        let user = |perm: &str, email: &str| gdrox_drive::client::AboutUser {
            display_name: None,
            email_address: email.into(),
            permission_id: Some(perm.into()),
        };

        let err = save_service_account_sign_in(
            &host,
            &profiles,
            cfg.clone(),
            &creds,
            &user("perm-b", "b@example.com"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("b@example.com"), "{err}");
        assert!(
            host.0.lock().unwrap().is_empty(),
            "the Keychain is untouched"
        );
        let kept = profiles.load(&pid).unwrap().unwrap();
        assert_eq!(kept.account_email.as_deref(), Some("a@example.com"));

        // Its own account signs in and is stored.
        save_service_account_sign_in(
            &host,
            &profiles,
            cfg,
            &creds,
            &user("perm-a", "a@example.com"),
        )
        .unwrap();
        assert!(!host.0.lock().unwrap().is_empty());

        // #544: a sign-out that can't remove the key leaves the account as it was.
        let mut cfg = profiles.load(&pid).unwrap().unwrap();
        cfg.sync_mode = ProfileSyncMode::ReadWrite;
        cfg.sync_root = Some("/tmp/Drive".into());
        profiles.save(&cfg).unwrap();
        host.set_secret(&pid, "locked", "").unwrap();
        sign_out(&host, &profiles, &pid).unwrap_err();
        assert!(!profiles.load(&pid).unwrap().unwrap().signed_out);
        assert!(load_credentials(&host, &pid).unwrap().is_some());
        host.0.lock().unwrap().remove("locked");

        // Signing out removes the credentials and keeps the setup.
        sign_out(&host, &profiles, &pid).unwrap();
        let out = profiles.load(&pid).unwrap().unwrap();
        assert!(out.signed_out);
        assert_eq!(out.sync_mode, ProfileSyncMode::ReadWrite);
        assert_eq!(out.sync_root, cfg.sync_root);
        assert_eq!(out.account_id, cfg.account_id);
        assert!(load_credentials(&host, &pid).unwrap().is_none());

        // Only the same account signs back in, by key or in the browser.
        let tokens = OAuthTokens {
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: Timestamp::now(),
            client_id: "cid".into(),
            client_secret: None,
            scope: None,
        };
        let other = user("perm-b", "b@example.com");
        save_browser_sign_in(&host, &profiles, out.clone(), &tokens, "cid".into(), &other)
            .unwrap_err();
        assert!(profiles.load(&pid).unwrap().unwrap().signed_out);
        let same = user("perm-a", "a@example.com");
        save_browser_sign_in(&host, &profiles, out.clone(), &tokens, "cid".into(), &same).unwrap();
        let back = profiles.load(&pid).unwrap().unwrap();
        assert!(!back.signed_out);
        assert_eq!(back.sync_mode, ProfileSyncMode::ReadWrite);
        assert!(load_credentials(&host, &pid).unwrap().is_some());

        sign_out(&host, &profiles, &pid).unwrap();
        save_service_account_sign_in(&host, &profiles, out, &creds, &same).unwrap();
        assert!(!profiles.load(&pid).unwrap().unwrap().signed_out);
    }

    #[test]
    fn kbps_flags_keep_or_clear_the_saved_cap() {
        assert_eq!(kbps_to_cap(None, Some(2048)), Some(2048), "absent keeps it");
        assert_eq!(kbps_to_cap(Some(0), Some(2048)), None, "0 is unlimited");
        assert_eq!(kbps_to_cap(Some(4), None), Some(4096));
    }

    /// #197: a direct sync skips like an agent cycle when offline or metered.
    #[test]
    fn direct_sync_skips_offline_and_metered() {
        let mut cfg = ProfileConfig::new(ProfileId::new("p").unwrap());
        let cond = |online, metered| gdrox_core::HostConditions {
            network_online: online,
            network_metered: metered,
            on_battery: false,
        };
        assert!(sync_ops::skip_reason(&cfg, &cond(false, false)).is_some());
        assert!(sync_ops::skip_reason(&cfg, &cond(true, true)).is_none());
        cfg.pause_on_metered = true;
        assert!(sync_ops::skip_reason(&cfg, &cond(true, true)).is_some());
        assert!(sync_ops::skip_reason(&cfg, &cond(true, false)).is_none());
    }

    /// #197: `gdrox stubs open` finds a stub under a symlinked sync folder, and reads the
    /// stub's own link for the no-agent case.
    #[test]
    fn stubs_open_locates_the_profile_and_reads_the_stub() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("Docs")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let stub = real.join("Docs/Notes.gdoc");
        std::fs::write(
            &stub,
            br#"{"doc_id":"abc","url":"https://docs.google.com/document/d/abc/edit","resource_key":"","email":"u@example.com"}"#,
        )
        .unwrap();
        let mut cfg = ProfileConfig::new(ProfileId::new("work").unwrap());
        cfg.sync_root = Some(link);
        let (pid, rel) = locate_in_sync_folders(&stub, &[cfg]).expect("inside the sync folder");
        assert_eq!(pid.to_string(), "work");
        assert_eq!(rel, "Docs/Notes.gdoc");
        assert!(locate_in_sync_folders(&tmp.path().join("x.gdoc"), &[]).is_none());
        let url = stub_file_url(&stub).unwrap();
        assert!(url.starts_with("https://docs.google.com/document/d/abc/edit"));
        assert!(url.contains("authuser="));
    }

    /// #197: `profile remove` waits for a stopping agent to release the lock.
    #[tokio::test]
    async fn waits_for_a_stopping_agent_to_release_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProfileStore::in_dir(tmp.path().to_path_buf());
        let pid = ProfileId::new("work").unwrap();
        let held = acquire_cli_lock(&store, &pid).unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(held);
        });
        wait_for_cli_lock(&store, &pid, Duration::from_secs(5))
            .await
            .expect("acquired once released");
        release.await.unwrap();
        let still = acquire_cli_lock(&store, &pid).unwrap();
        assert!(
            wait_for_cli_lock(&store, &pid, Duration::from_millis(300))
                .await
                .is_err(),
            "gives up when the lock stays held"
        );
        drop(still);
    }

    #[test]
    fn acquire_cli_lock_blocks_concurrent_writer_and_releases_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProfileStore::in_dir(tmp.path().to_path_buf());
        let pid = ProfileId::new("work").unwrap();

        let lock1 = acquire_cli_lock(&store, &pid).expect("first lock acquisition must succeed");
        let err = acquire_cli_lock(&store, &pid)
            .err()
            .expect("second concurrent lock acquisition must fail");
        assert!(
            err.to_string().contains("locked by a running gdrox-agent"),
            "unexpected error message: {err}"
        );

        drop(lock1);
        let _lock2 = acquire_cli_lock(&store, &pid)
            .expect("lock acquisition must succeed after previous lock is dropped");
    }
}
