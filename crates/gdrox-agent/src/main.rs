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

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use gdrox_core::{
    AccountId, ConflictResolution, DisplayTimeZone, EchoTracker, ExecOptions, ExportType, FeedId,
    FileId, FolderPendingSnapshot, Host, LocalFs, OpId, PlanContext, ProfileConfig, ProfileId,
    ProfileSyncMode, RelPath, RemoteProvider, SafetyGate, SafetyHoldManifest, SafetyPreconditions,
    StateDb, StubKind, SyncController, TreeState, append_google_url_hints, build_folder_tree,
    compute_pending_by_folder, delete_held_item, detach_folder, detect_system_timezone,
    empty_holding, execute_plan_with_options, journal_messages, plan, poll_feed_changes,
    purge_expired_held_items, rebuild_remote_index_no_deletes, recheck_folder_preview,
    recover_on_launch, resolve_conflict, resolve_conflict_paths, resolve_folder_rel_path,
    resolve_timezone, restore_held_item, return_edited_held_items, should_poll_shared_drive,
    sync_shared_drives_discovery, validate_timezone,
};
use gdrox_drive::oauth::load_credentials;
use gdrox_drive::{DriveClient, DriveProvider, QuotaConfig, QuotaGovernor};
use gdrox_ipc::{
    ActivityItemDto, BadgeState, ConflictDto, DisambiguatedItemDto, FolderTreeNodeDto, HeldItemDto,
    LocalizedMessage, PROTOCOL_VERSION, ProfileSettingsDto, ProfileStatusDto, Request, Response,
    ResponseEnvelope, SafetyHoldDto, SharedDriveDto, read_frame, verify_peer_same_uid, write_frame,
};
use gdrox_platform_macos::{
    DirtyScan, MacOsHost, MacOsLocalFs, MacOsWatcher, ProfileLock, ProfileStore, ScanMode,
    scan_local_cached_into_db,
};
use jiff::{SignedDuration, Timestamp};
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Mutex, Notify};
use tracing::{debug, error, info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "gdrox-agent",
    version = gdrox_ipc::VERSION_LINE,
    about = "Per-profile Gdrox background sync daemon"
)]
struct Args {
    /// Short profile identifier (1..=16 lowercase ASCII chars)
    #[arg(long, default_value = "default")]
    profile: String,
    /// Active Drive change polling interval in seconds
    #[arg(long, default_value_t = 30)]
    poll_secs: u64,
    /// Optional download bandwidth limit in KiB/s
    #[arg(long)]
    download_limit_kbps: Option<u64>,
    /// Optional upload bandwidth limit in KiB/s
    #[arg(long)]
    upload_limit_kbps: Option<u64>,
    /// Enable debug logging (logs all Drive API calls and local scan timings in configured timezone)
    #[arg(long, short = 'd')]
    debug: bool,
}

struct AgentState {
    profile_id: ProfileId,
    host: Arc<MacOsHost>,
    profiles: ProfileStore,
    db: Arc<StateDb>,
    provider: Arc<DriveProvider>,
    root_folder_id: std::sync::RwLock<FileId>,
    root_folder_id_resolved: AtomicBool,
    controller: Arc<SyncController>,
    echo: Arc<EchoTracker>,
    rebuild_in_progress: AtomicBool,
    /// Set by the independent FSEvents watcher task when local disk changes settle, signaling
    /// any active transfer slice to yield cleanly at its next worker boundary for a re-scan.
    local_dirty: AtomicBool,
    /// Disk rows from the last local scan and when the last full scan ran, so the next cycle
    /// can rescan only the paths the watcher reported.
    scan_baseline: std::sync::Mutex<Option<(Vec<gdrox_core::db::LocalNodeRow>, Instant)>>,
    sync_lock: Mutex<()>,
    last_sync: Mutex<Option<Timestamp>>,
    /// `(code, english_fallback)` for the active sync phase (#264).
    sync_phase: std::sync::Mutex<Option<(&'static str, &'static str)>>,
    last_shared_drive_discovery: Mutex<Option<Instant>>,
    sync_trigger: Notify,
    interrupt: Arc<Notify>,
    shutdown: Notify,
}

impl AgentState {
    fn root_folder_id(&self) -> FileId {
        self.root_folder_id
            .read()
            .expect("root_folder_id rwlock poisoned")
            .clone()
    }

    async fn ensure_root_folder_id_resolved(&self) -> Result<FileId> {
        if self.root_folder_id_resolved.load(Ordering::SeqCst) {
            return Ok(self.root_folder_id());
        }
        let resolved = self
            .provider
            .resolve_my_drive_root_id()
            .await
            .context("resolving My Drive root ID")?;
        if let Ok(mut guard) = self.root_folder_id.write() {
            *guard = resolved.clone();
        }
        self.root_folder_id_resolved.store(true, Ordering::SeqCst);
        if let Ok(Some(mut cfg)) = self.profiles.load(&self.profile_id)
            && cfg.root_folder_id.as_ref() != Some(&resolved)
        {
            cfg.root_folder_id = Some(resolved.clone());
            cfg.updated_at = Timestamp::now();
            let _ = self.profiles.save(&cfg);
        }
        Ok(resolved)
    }
}

/// RAII guard that preempts an in-progress background sync cycle so interactive UI/CLI
/// commands (`SelectFolder`, `RestoreHolding`) acquire `sync_lock` immediately instead of
/// waiting for a long download queue.
struct PreemptGuard {
    state: Arc<AgentState>,
    resume_sync_on_drop: bool,
}

impl PreemptGuard {
    fn acquire(state: Arc<AgentState>, resume_sync_on_drop: bool) -> Self {
        state.controller.begin_preempt();
        state.interrupt.notify_waiters();
        Self {
            state,
            resume_sync_on_drop,
        }
    }
}

impl Drop for PreemptGuard {
    fn drop(&mut self) {
        self.state.controller.end_preempt();
        if self.resume_sync_on_drop
            && !self.state.controller.is_paused()
            && !self.state.controller.is_shutting_down()
        {
            self.state.sync_trigger.notify_one();
        }
    }
}

/// Wraps `DriveProvider` so in-flight HTTP calls and streaming media downloads abort promptly
/// when paused, preempted by a UI command, or shutting down (leaving `.staging` intact for
/// HTTP Range resume on the next pass).
struct InterruptibleProvider {
    inner: Arc<DriveProvider>,
    controller: Arc<SyncController>,
    interrupt: Arc<Notify>,
}

impl InterruptibleProvider {
    async fn race<T, F>(&self, fut: F) -> Result<T, gdrox_core::RemoteError>
    where
        F: std::future::Future<Output = Result<T, gdrox_core::RemoteError>>,
    {
        if self.controller.should_stop() {
            return Err(gdrox_core::RemoteError::Interrupted);
        }
        let stop_fut = async {
            loop {
                let notified = self.interrupt.notified();
                if self.controller.should_stop() {
                    return;
                }
                notified.await;
                if self.controller.should_stop() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = stop_fut => Err(gdrox_core::RemoteError::Interrupted),
            res = fut => res,
        }
    }
}

impl RemoteProvider for InterruptibleProvider {
    async fn list_shared_drives(
        &self,
    ) -> Result<Vec<gdrox_core::SharedDriveInfo>, gdrox_core::RemoteError> {
        self.race(self.inner.list_shared_drives()).await
    }

    async fn start_token(
        &self,
        feed: &FeedId,
    ) -> Result<gdrox_core::PageToken, gdrox_core::RemoteError> {
        self.race(self.inner.start_token(feed)).await
    }

    async fn changes(
        &self,
        feed: &FeedId,
        after: &gdrox_core::PageToken,
    ) -> Result<gdrox_core::ChangePage, gdrox_core::RemoteError> {
        self.race(self.inner.changes(feed, after)).await
    }

    async fn list(
        &self,
        feed: &FeedId,
        page: Option<&gdrox_core::PageToken>,
    ) -> Result<gdrox_core::ItemPage, gdrox_core::RemoteError> {
        self.race(self.inner.list(feed, page)).await
    }

    async fn metadata(
        &self,
        id: &FileId,
    ) -> Result<gdrox_core::RemoteItem, gdrox_core::RemoteError> {
        self.race(self.inner.metadata(id)).await
    }

    async fn revisions(
        &self,
        id: &FileId,
    ) -> Result<Vec<gdrox_core::Revision>, gdrox_core::RemoteError> {
        self.race(self.inner.revisions(id)).await
    }

    async fn reserve_ids(&self, count: u32) -> Result<Vec<FileId>, gdrox_core::RemoteError> {
        self.race(self.inner.reserve_ids(count)).await
    }

    async fn create_folder(
        &self,
        reserved_id: &FileId,
        parent_id: &FileId,
        name: &str,
    ) -> Result<gdrox_core::RemoteItem, gdrox_core::RemoteError> {
        self.race(self.inner.create_folder(reserved_id, parent_id, name))
            .await
    }

    async fn download(
        &self,
        id: &FileId,
        rev: &gdrox_core::RevisionId,
        offset: u64,
        fs: &dyn LocalFs,
        to: &gdrox_core::Staged,
    ) -> Result<u64, gdrox_core::RemoteError> {
        self.race(self.inner.download(id, rev, offset, fs, to))
            .await
    }

    async fn upload(
        &self,
        req: &gdrox_core::UploadRequest,
        fs: &dyn LocalFs,
        resume: Option<&gdrox_core::UploadSession>,
        journal: &dyn gdrox_core::SessionJournal,
    ) -> Result<gdrox_core::RemoteItem, gdrox_core::RemoteError> {
        self.race(self.inner.upload(req, fs, resume, journal)).await
    }

    async fn update_metadata(
        &self,
        id: &FileId,
        change: &gdrox_core::MetadataChange,
    ) -> Result<gdrox_core::RemoteItem, gdrox_core::RemoteError> {
        self.race(self.inner.update_metadata(id, change)).await
    }

    async fn export(
        &self,
        id: &FileId,
        kind: ExportType,
        fs: &dyn LocalFs,
        to: &gdrox_core::Staged,
    ) -> Result<u64, gdrox_core::RemoteError> {
        self.race(self.inner.export(id, kind, fs, to)).await
    }

    async fn set_trashed(&self, id: &FileId, trashed: bool) -> Result<(), gdrox_core::RemoteError> {
        self.race(self.inner.set_trashed(id, trashed)).await
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let launched = Instant::now();
    let args = Args::parse();
    init_logging(args.debug);

    let profile_id = ProfileId::new(args.profile)?;
    let host = Arc::new(MacOsHost::from_env());
    let profiles = ProfileStore::for_host(host.as_ref())?;
    let mut cfg = profiles.load(&profile_id)?.with_context(|| {
        format!("profile '{profile_id}' not found; sign in and configure first")
    })?;
    if cfg.timezone.is_none() {
        cfg.timezone = Some(detect_system_timezone());
        cfg.updated_at = Timestamp::now();
        let _ = profiles.save(&cfg);
    }
    set_current_timezone(resolve_timezone(cfg.timezone.as_deref()));
    if cfg.debug_api_logging {
        apply_debug_api_logging(true);
    }

    // Acquire exclusive single-writer profile lock (`agent.lock`).
    let lock_path = profiles.profile_dir(&profile_id).join("agent.lock");
    let _profile_lock = ProfileLock::acquire(&lock_path)?;

    // Can block for as long as a macOS keychain access prompt stays unanswered.
    let keychain_started = Instant::now();
    let Some(credentials) = load_credentials(host.as_ref(), &profile_id)? else {
        bail!("profile '{profile_id}' has no stored Google Drive credentials");
    };
    let keychain_ms = keychain_started.elapsed().as_millis() as u64;
    let http = gdrox_drive::http_client_builder()
        .user_agent(concat!("gdrox-agent/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let client = Arc::new(DriveClient::new(
        http,
        host.clone(),
        profile_id.clone(),
        credentials,
    ));
    let governor = Arc::new(QuotaGovernor::new(QuotaConfig {
        max_download_bytes_per_sec: args
            .download_limit_kbps
            .map(|k| k.saturating_mul(1024))
            .or(cfg.max_download_bytes_per_sec),
        max_upload_bytes_per_sec: args
            .upload_limit_kbps
            .map(|k| k.saturating_mul(1024))
            .or(cfg.max_upload_bytes_per_sec),
        ..QuotaConfig::default()
    }));
    let provider = Arc::new(DriveProvider::new(client, governor));
    // Prefer cached root_folder_id so gdrox-agent always boots cleanly offline and binds its
    // IPC socket immediately; if uncached, try resolving once and fall back to lazy resolution.
    let (root_folder_id, root_folder_id_resolved) = if let Some(cached) = cfg.root_folder_id.clone()
    {
        (cached, true)
    } else {
        match provider.resolve_my_drive_root_id().await {
            Ok(resolved) => {
                cfg.root_folder_id = Some(resolved.clone());
                cfg.updated_at = Timestamp::now();
                let _ = profiles.save(&cfg);
                (resolved, true)
            }
            Err(e) => {
                warn!(
                    profile = %profile_id,
                    error = %e,
                    "offline or unreachable during startup; deferring My Drive root ID resolution until online"
                );
                (FileId("root".into()), false)
            }
        }
    };

    let db_started = Instant::now();
    let (db_raw, rebuilt_from_corrupt) = open_db(&profiles, &profile_id)?;
    let db_ms = db_started.elapsed().as_millis() as u64;
    let _ = db_raw.set_clean_shutdown(false);
    if rebuilt_from_corrupt {
        warn!(
            profile = %profile_id,
            "corrupt state database detected on launch; rebuilt in union mode (zero deletes)"
        );
    }
    let db = Arc::new(db_raw);

    let controller = SyncController::new();
    if cfg.paused {
        controller.pause();
    }

    // Bind short-path Unix domain socket (<= 103 bytes sun_path) with 0700 dir / 0600 socket.
    let socket_path = host.socket_path(&profile_id)?;
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("binding IPC socket {}", socket_path.display()))?;
    let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));

    info!(
        profile = %profile_id,
        socket = %socket_path.display(),
        poll_secs = args.poll_secs,
        startup_ms = launched.elapsed().as_millis() as u64,
        keychain_ms,
        db_ms,
        "gdrox-agent started"
    );

    match gdrox_core::remove_keychain_upload_sessions(host.as_ref(), &profile_id) {
        Ok(0) => {}
        Ok(n) => info!(removed = n, "removed legacy upload-session keychain items"),
        Err(e) => warn!(error = %e, "could not remove legacy upload-session keychain items"),
    }

    // Start macOS FSEvents watcher if sync root is configured.
    let watcher = if let Some(root) = &cfg.sync_root {
        let since_id = cfg
            .account_id
            .as_ref()
            .and_then(|a| db.load_cursor(a, &FeedId::MyDrive).ok().flatten())
            .and_then(|(_, w)| w)
            .and_then(|s| s.parse::<u64>().ok());
        match MacOsWatcher::start(root, since_id) {
            Ok(w) => {
                info!(root = %root.display(), "FSEvents watcher active");
                Some(Arc::new(w))
            }
            Err(e) => {
                warn!(error = %e, "could not start FSEvents watcher; relying on polling");
                None
            }
        }
    } else {
        None
    };

    let last_sync = stored_last_sync(&db);
    let state = Arc::new(AgentState {
        profile_id: profile_id.clone(),
        host: host.clone(),
        profiles,
        db,
        provider,
        root_folder_id: std::sync::RwLock::new(root_folder_id),
        root_folder_id_resolved: AtomicBool::new(root_folder_id_resolved),
        controller,
        echo: Arc::new(EchoTracker::default()),
        rebuild_in_progress: AtomicBool::new(rebuilt_from_corrupt),
        local_dirty: AtomicBool::new(false),
        scan_baseline: std::sync::Mutex::new(None),
        sync_lock: Mutex::new(()),
        last_sync: Mutex::new(last_sync),
        sync_phase: std::sync::Mutex::new(Some((
            "refreshing_initial_status",
            "Refreshing initial status…",
        ))),
        last_shared_drive_discovery: Mutex::new(None),
        sync_trigger: Notify::new(),
        interrupt: Arc::new(Notify::new()),
        shutdown: Notify::new(),
    });

    // Dedicated FSEvents discovery task (runs independently of `sync_lock` and long transfers so
    // `RootChanged` pauses immediately and new local edits signal active transfer slices to yield).
    let watch_state = state.clone();
    let watch_handle = watcher.clone();
    let watch_task = tokio::spawn(async move {
        let Some(w) = watch_handle else {
            return;
        };
        let mut watch_tick = tokio::time::interval(Duration::from_secs(1));
        let mut last_dirty_at: Option<Instant> = None;
        const QUIET_PERIOD: Duration = Duration::from_secs(2);
        loop {
            if watch_state.controller.is_shutting_down() {
                break;
            }
            tokio::select! {
                biased;
                _ = watch_state.shutdown.notified() => break,
                _ = watch_tick.tick() => {
                    let mut saw_dirty = false;
                    let mut cached_fs: Option<Option<MacOsLocalFs>> = None;
                    while let Some(ev) = w.try_next_event() {
                        match ev {
                            gdrox_core::WatchEvent::RootChanged => {
                                warn!("FSEvents reported RootChanged; pausing profile");
                                match load_cfg(&watch_state).ok().and_then(|c| c.account_id) {
                                    // Saved so the pause survives a restart and is shown (#121).
                                    Some(acct) => {
                                        let _ = pause_profile_due_to_error(
                                            &watch_state,
                                            &acct,
                                            "root_unmounted_paused",
                                            "the sync folder or a folder above it was moved, renamed, deleted or unmounted",
                                            &LocalizedMessage::new(
                                                journal_messages::JOURNAL_PAUSE_ROOT_MOVED,
                                            ),
                                        );
                                    }
                                    None => {
                                        watch_state.controller.pause();
                                        watch_state.interrupt.notify_waiters();
                                    }
                                }
                            }
                            gdrox_core::WatchEvent::Lost => {
                                debug!("FSEvents overflow/gap; scheduling full rescan");
                                saw_dirty = true;
                            }
                            gdrox_core::WatchEvent::Dirty { path, .. } => {
                                // Echo suppression: ignore FSEvents whose current on-disk
                                // fingerprint exactly matches the agent's own recent write.
                                let fs_opt = cached_fs.get_or_insert_with(|| {
                                    load_cfg(&watch_state)
                                        .ok()
                                        .and_then(|c| c.sync_root)
                                        .and_then(|r| MacOsLocalFs::with_internal_dirs(r).ok())
                                });
                                let is_own_echo = fs_opt
                                    .as_ref()
                                    .and_then(|fs| fs.stat(&path).ok().flatten())
                                    .is_some_and(|entry| {
                                        watch_state
                                            .echo
                                            .consume_local_echo(&path, &entry.fingerprint)
                                    });
                                if is_own_echo {
                                    debug!(path = %path, "suppressed agent-initiated FSEvents echo");
                                } else {
                                    debug!(path = %path, "FSEvents dirty path");
                                    saw_dirty = true;
                                }
                            }
                        }
                    }
                    if saw_dirty {
                        last_dirty_at = Some(Instant::now());
                    } else if let Some(since) = last_dirty_at
                        && since.elapsed() >= QUIET_PERIOD
                        && !watch_state.controller.should_stop()
                    {
                        last_dirty_at = None;
                        watch_state.local_dirty.store(true, Ordering::SeqCst);
                        watch_state.sync_trigger.notify_one();
                    }
                }
            }
        }
    });

    // Background adaptive polling + time-sliced sync loop (honors battery, offline, and metered).
    let bg_state = state.clone();
    let bg_watcher = watcher.clone();
    let base_poll_secs = args.poll_secs.max(5);
    let bg_task = tokio::spawn(async move {
        let mut last_activity_at = Instant::now();
        // Run the first status refresh & comparison immediately on startup rather than waiting poll_secs.
        let mut next_poll_at = Instant::now();
        let mut jitter_seq: u64 = 1;
        loop {
            if bg_state.controller.is_shutting_down() {
                break;
            }
            let sleep_until = tokio::time::Instant::from_std(next_poll_at);
            tokio::select! {
                biased;
                _ = bg_state.shutdown.notified() => break,
                _ = bg_state.sync_trigger.notified() => {
                    last_activity_at = Instant::now();
                    let outcome = if !bg_state.controller.should_stop() {
                        match run_sync_cycle_checked(&bg_state, bg_watcher.as_deref()).await {
                            Ok(o) => o,
                            Err(e) => {
                                warn!(error = %e, "sync cycle error");
                                SyncCycleOutcome::IdleOrComplete
                            }
                        }
                    } else {
                        SyncCycleOutcome::IdleOrComplete
                    };
                    if outcome == SyncCycleOutcome::MoreWorkPending
                        && !bg_state.controller.should_stop()
                    {
                        next_poll_at = Instant::now();
                    } else {
                        jitter_seq = jitter_seq.wrapping_add(1);
                        next_poll_at = Instant::now() + adaptive_poll_delay(base_poll_secs, &bg_state.host.conditions(), last_activity_at, jitter_seq);
                    }
                }
                _ = tokio::time::sleep_until(sleep_until) => {
                    let outcome = if !bg_state.controller.should_stop() {
                        match run_sync_cycle_checked(&bg_state, bg_watcher.as_deref()).await {
                            Ok(o) => o,
                            Err(e) => {
                                warn!(error = %e, "scheduled sync cycle error");
                                SyncCycleOutcome::IdleOrComplete
                            }
                        }
                    } else {
                        SyncCycleOutcome::IdleOrComplete
                    };
                    if outcome == SyncCycleOutcome::MoreWorkPending
                        && !bg_state.controller.should_stop()
                    {
                        last_activity_at = Instant::now();
                        next_poll_at = Instant::now();
                    } else {
                        jitter_seq = jitter_seq.wrapping_add(1);
                        next_poll_at = Instant::now() + adaptive_poll_delay(base_poll_secs, &bg_state.host.conditions(), last_activity_at, jitter_seq);
                    }
                }
            }
        }
    });

    // Main IPC accept loop + OS signal handling (SIGINT / SIGTERM / IPC Shutdown).
    let mut sigterm = signal(SignalKind::terminate())?;
    let ipc_state = state.clone();
    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                info!("received Ctrl-C; interrupting active transfers and shutting down cleanly");
                ipc_state.controller.request_shutdown();
                ipc_state.interrupt.notify_waiters();
                ipc_state.shutdown.notify_waiters();
                break;
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM; interrupting active transfers and shutting down cleanly");
                ipc_state.controller.request_shutdown();
                ipc_state.interrupt.notify_waiters();
                ipc_state.shutdown.notify_waiters();
                break;
            }
            _ = ipc_state.shutdown.notified() => {
                info!("received IPC shutdown; exiting cleanly");
                ipc_state.controller.request_shutdown();
                ipc_state.interrupt.notify_waiters();
                break;
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let st = ipc_state.clone();
                        let w = watcher.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_ipc_connection(stream, st, w).await {
                                debug!(error = %e, "IPC connection error");
                            }
                        });
                    }
                    Err(e) => {
                        error!(error = %e, "UnixListener accept error");
                    }
                }
            }
        }
    }

    // Give the background sync and watcher loops up to 3 seconds to exit cleanly.
    let bg_abort = bg_task.abort_handle();
    let watch_abort = watch_task.abort_handle();
    tokio::select! {
        _ = async {
            let _ = tokio::join!(bg_task, watch_task);
        } => {}
        _ = tokio::signal::ctrl_c() => {
            warn!("received second Ctrl-C; forcing immediate shutdown");
            bg_abort.abort();
            watch_abort.abort();
        }
        _ = tokio::time::sleep(Duration::from_secs(3)) => {
            warn!("background sync did not stop within 3s grace period; aborting tasks");
            bg_abort.abort();
            watch_abort.abort();
        }
    }

    let _ = state.db.set_clean_shutdown(true);
    let _ = fs::remove_file(&socket_path);
    info!(profile = %state.profile_id, "gdrox-agent stopped cleanly");
    Ok(())
}

async fn handle_ipc_connection(
    stream: UnixStream,
    state: Arc<AgentState>,
    watcher: Option<Arc<MacOsWatcher>>,
) -> Result<()> {
    verify_peer_same_uid(&stream)?;
    gdrox_ipc::set_no_sigpipe(&stream)?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // A client that connects and sends nothing must not hold a task forever (#197).
    const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
    let Some(env): Option<gdrox_ipc::protocol::RequestEnvelope> =
        tokio::time::timeout(REQUEST_READ_TIMEOUT, read_frame(&mut reader))
            .await
            .context("IPC client sent no request in time")??
    else {
        return Ok(());
    };

    if env.version != PROTOCOL_VERSION {
        let resp = ResponseEnvelope::err(format!(
            "protocol version mismatch: expected {PROTOCOL_VERSION}, got {}",
            env.version
        ));
        write_frame(&mut write_half, &resp).await?;
        return Ok(());
    }

    let req_label = request_label(&env.request);
    let log_info = is_mutating_request(&env.request);
    let resp = match dispatch_request(env.request, state, watcher).await {
        Ok(payload) => {
            if log_info {
                info!(request = req_label, "IPC request succeeded");
            } else {
                debug!(request = req_label, "IPC request succeeded");
            }
            ResponseEnvelope::ok(payload)
        }
        Err(err) => {
            warn!(request = req_label, error = %err, "IPC request failed");
            if let Some(loc_err) = err.downcast_ref::<AgentLocalizedError>() {
                ResponseEnvelope::err_localized(loc_err.text.clone(), loc_err.localized.clone())
            } else {
                ResponseEnvelope::err(err.to_string())
            }
        }
    };
    write_frame(&mut write_half, &resp).await?;
    Ok(())
}

fn request_label(req: &Request) -> &'static str {
    match req {
        Request::Ping => "ping",
        Request::Status => "status",
        Request::Pause => "pause",
        Request::Resume => "resume",
        Request::SyncNow => "sync_now",
        Request::Report => "report",
        Request::Approve { .. } => "approve",
        Request::QueryActivityLog { .. } => "activity_log",
        Request::GetFolderTree => "folder_tree",
        Request::GetFolderPending => "folder_pending",
        Request::SelectFolder { .. } => "select_folder",
        Request::ApplyFolderSelections { .. } => "apply_folder_selections",
        Request::ListHolding => "list_holding",
        Request::RestoreHolding { .. } => "restore_holding",
        Request::DeleteHolding { .. } => "delete_holding",
        Request::EmptyHolding => "empty_holding",
        Request::ListSafetyHolds => "list_safety_holds",
        Request::SafetyHoldPaths { .. } => "safety_hold_paths",
        Request::ApproveSafetyHold { .. } => "approve_safety_hold",
        Request::RestoreSafetyHold { .. } => "restore_safety_hold",
        Request::ListConflicts => "list_conflicts",
        Request::ResolveConflict { .. } => "resolve_conflict",
        Request::ListDisambiguated => "list_disambiguated",
        Request::RenameDisambiguated { .. } => "rename_disambiguated",
        Request::ListSharedDrives => "list_shared_drives",
        Request::EnableSharedDrive { .. } => "enable_shared_drive",
        Request::PollSharedDriveNow { .. } => "poll_shared_drive_now",
        Request::GetSettings => "get_settings",
        Request::UpdateSettings { .. } => "update_settings",
        Request::SetWriteMode { .. } => "set_write_mode",
        Request::BadgeStatus { .. } => "badge_status",
        Request::DriveLink { .. } => "drive_link",
        Request::ExportOfflineCopy { .. } => "export_offline_copy",
        Request::Shutdown => "shutdown",
    }
}

fn export_install_error(e: gdrox_core::FsError, dest: &Path) -> anyhow::Error {
    if matches!(e, gdrox_core::FsError::AlreadyExists) {
        anyhow::anyhow!("{} already exists; choose another name", dest.display())
    } else {
        e.into()
    }
}

/// A hold for the app, with at most `max_paths` of its paths (`None`: all of them).
fn safety_hold_dto(h: gdrox_core::SafetyHoldRow, max_paths: Option<usize>) -> SafetyHoldDto {
    let mut sample_paths = serde_json::from_str::<SafetyHoldManifest>(&h.manifest_json)
        .map(|m| m.sample_paths)
        .unwrap_or_default();
    if let Some(max) = max_paths {
        sample_paths.truncate(max);
    }
    SafetyHoldDto {
        id: h.id,
        status: h.status,
        direction: h.direction,
        reason: h.reason,
        reason_message: h.reason_message,
        item_count: h.item_count,
        total_bytes: h.total_bytes,
        created_at_pst: format_pst(h.created_at),
        sample_paths,
    }
}

fn activity_item_dto(r: gdrox_core::ActivityLogEntry) -> ActivityItemDto {
    ActivityItemDto {
        id: r.id,
        timestamp_pst: format_pst(r.timestamp),
        action: r.action,
        rel_path: r.rel_path.map(|p| p.to_string()),
        bytes: r.bytes,
        outcome: r.outcome,
        detail: r.detail,
        detail_message: r.detail_message,
    }
}

fn held_item_dto(h: gdrox_core::HeldItemRow) -> HeldItemDto {
    HeldItemDto {
        id: h.id,
        original_path: h.original_rel_path.to_string(),
        reason: h.reason,
        reason_message: h.reason_message,
        // Folder rows held before #53 recorded only the folder entry (~224 B); measure.
        size_bytes: disk_size(std::path::Path::new(&h.held_path)).unwrap_or(h.size_bytes),
        held_at_pst: format_pst(h.held_at),
        expires_at_pst: format_pst(h.expires_at),
    }
}

/// Total bytes of the files at `path`, recursing into folders without following symlinks.
fn disk_size(path: &std::path::Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return Some(meta.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path).ok()?.flatten() {
        total += disk_size(&entry.path()).unwrap_or(0);
    }
    Some(total)
}

/// Carries a structured [`LocalizedMessage`] alongside an English fallback error string (#264).
#[derive(Debug)]
struct AgentLocalizedError {
    text: String,
    localized: LocalizedMessage,
}

impl std::fmt::Display for AgentLocalizedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for AgentLocalizedError {}

fn format_blocked_folders(blocked: &[gdrox_core::BlockedFolder]) -> String {
    blocked
        .iter()
        .map(|b| b.describe())
        .collect::<Vec<_>>()
        .join("; ")
}

/// The app text for a blocked save: the dirty-files wording whenever any folder is dirty,
/// else the moved wording, else the unreadable one (#341). Each folder names its own reason.
fn blocked_selection_code(blocked: &[gdrox_core::BlockedFolder]) -> &'static str {
    use gdrox_core::BlockReason;
    let has = |r: BlockReason| blocked.iter().any(|b| b.reason == r);
    if has(BlockReason::Dirty) {
        "selection_blocked_dirty"
    } else if has(BlockReason::Moved) {
        "selection_blocked_moved"
    } else {
        "selection_blocked_unreadable"
    }
}

/// A saved selection is a message; a blocked one is an error, so the app shows it as one.
fn selection_outcome_response(
    outcome: &gdrox_core::ApplySelectionBatchOutcome,
) -> Result<Response> {
    match outcome {
        gdrox_core::ApplySelectionBatchOutcome::Applied {
            changes_applied,
            purged_items,
            held_items,
        } => Ok(Response::localized_message(
            outcome.summary(),
            LocalizedMessage::new("selection_applied")
                .with_arg("changes", changes_applied)
                .with_arg("purged", purged_items)
                .with_arg("held", held_items),
        )),
        gdrox_core::ApplySelectionBatchOutcome::BlockedDirty { blocked } => {
            Err(AgentLocalizedError {
                text: outcome.summary(),
                localized: LocalizedMessage::new(blocked_selection_code(blocked))
                    .with_arg("count", blocked.len())
                    .with_arg("folders", format_blocked_folders(blocked)),
            }
            .into())
        }
    }
}

fn is_mutating_request(req: &Request) -> bool {
    matches!(
        req,
        Request::Pause
            | Request::Resume
            | Request::SyncNow
            | Request::Approve { .. }
            | Request::SelectFolder { .. }
            | Request::ApplyFolderSelections { .. }
            | Request::RestoreHolding { .. }
            | Request::DeleteHolding { .. }
            | Request::EmptyHolding
            | Request::ApproveSafetyHold { .. }
            | Request::RestoreSafetyHold { .. }
            | Request::ResolveConflict { .. }
            | Request::RenameDisambiguated { .. }
            | Request::EnableSharedDrive { .. }
            | Request::PollSharedDriveNow { .. }
            | Request::UpdateSettings { .. }
            | Request::SetWriteMode { .. }
            | Request::ExportOfflineCopy { .. }
            | Request::Shutdown
    )
}

async fn dispatch_request(
    req: Request,
    state: Arc<AgentState>,
    _watcher: Option<Arc<MacOsWatcher>>,
) -> Result<Response> {
    match req {
        Request::Ping => Ok(Response::Pong {
            profile_id: state.profile_id.to_string(),
        }),
        Request::Status => Ok(Response::Status(build_status_dto(&state).await?)),
        Request::Pause => {
            state.controller.pause();
            state.interrupt.notify_waiters();
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                if let Some(mut cfg) = st.profiles.load(&st.profile_id)? {
                    cfg.paused = true;
                    cfg.updated_at = Timestamp::now();
                    st.profiles.save(&cfg)?;
                    if let Some(acct) = &cfg.account_id {
                        st.db.record_activity(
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
                }
                Ok(())
            })
            .await??;
            Ok(Response::Status(build_status_dto(&state).await?))
        }
        Request::Resume => {
            // After a revoked sign-in, `gdrox auth login` saved new credentials to the Keychain;
            // this agent read the old ones at startup, so load the new ones before resuming.
            let st = state.clone();
            let fresh = tokio::task::spawn_blocking(move || -> Result<_> {
                let revoked = st
                    .profiles
                    .load(&st.profile_id)?
                    .is_some_and(|c| c.pause_reason.as_deref() == Some("auth_revoked_paused"));
                if !revoked {
                    return Ok(None);
                }
                Ok(load_credentials(st.host.as_ref(), &st.profile_id)?)
            })
            .await??;
            if let Some(credentials) = fresh {
                state.provider.replace_credentials(credentials).await;
                info!(profile = %state.profile_id, "reloaded credentials after re-sign-in");
            }
            state.controller.resume();
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                if let Some(mut cfg) = st.profiles.load(&st.profile_id)? {
                    cfg.paused = false;
                    cfg.pause_reason = None;
                    cfg.updated_at = Timestamp::now();
                    st.profiles.save(&cfg)?;
                    if let Some(acct) = &cfg.account_id {
                        st.db.record_activity(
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
                }
                Ok(())
            })
            .await??;
            state.sync_trigger.notify_one();
            Ok(Response::Status(build_status_dto(&state).await?))
        }
        Request::SyncNow => {
            // Trigger the background sync loop asynchronously so UI/CLI callers never hang
            // while a large download queue runs.
            state.sync_trigger.notify_one();
            Ok(Response::Status(build_status_dto(&state).await?))
        }
        Request::Report => {
            // It writes local_node and pending folders, so it must not run beside a sync cycle (#191).
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let st = state.clone();
            let report = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let root = cfg.sync_root.as_ref().context("sync_root not configured")?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                // Without a Drive index the plan would wrongly list every local file as new.
                if st.db.load_cursor(acct, &FeedId::MyDrive)?.is_none() {
                    return Err(AgentLocalizedError {
                        text: "Google Drive is not indexed yet: generate the dry-run report first"
                            .into(),
                        localized: LocalizedMessage::new("error_drive_not_indexed"),
                    }
                    .into());
                }
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                let info = fs.probe(root)?;
                let root_id = st.root_folder_id();
                let (p, _) =
                    compute_plan_cached(&cfg, acct, &st.db, &fs, &root_id, &info, ScanMode::Full)?;
                let remote = st.db.list_remote_nodes(acct)?;
                let synced = st.db.list_synced_nodes(acct)?;
                let (pending_map, _) =
                    compute_pending_by_folder(&p.ops, &remote, &synced, &root_id);
                let active = st.controller.pending_folders_snapshot().active_folder_id;
                st.controller.set_pending_folders(pending_map, active);
                let mut report = p.report;
                report.action_count = p.ops.len() as u64;
                report.actions = p
                    .ops
                    .iter()
                    .take(gdrox_core::REPORT_ACTIONS)
                    .map(gdrox_core::PlannedOp::describe)
                    .collect();
                Ok(report)
            })
            .await??;
            Ok(Response::Report(report))
        }
        Request::Approve { enable_write } => {
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut cfg = load_cfg(&st)?;
                // Setup may save only the folder; Drive is indexed when the report is generated.
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                if st.db.load_cursor(acct, &FeedId::MyDrive)?.is_none() {
                    return Err(AgentLocalizedError {
                        text: "generate the dry-run report before approving".into(),
                        localized: LocalizedMessage::new("error_report_before_approve"),
                    }
                    .into());
                }
                cfg.sync_mode = if enable_write {
                    ProfileSyncMode::ReadWrite
                } else {
                    ProfileSyncMode::ReadOnly
                };
                cfg.updated_at = Timestamp::now();
                st.profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    st.db.record_activity_localized(
                        acct,
                        Timestamp::now(),
                        "mode_approved",
                        None,
                        None,
                        None,
                        "ok",
                        Some(&format!("sync_mode={:?}", cfg.sync_mode)),
                        Some(&journal_messages::mode_approved(cfg.sync_mode)),
                    )?;
                }
                Ok(())
            })
            .await??;
            state.sync_trigger.notify_one();
            Ok(Response::Status(build_status_dto(&state).await?))
        }
        Request::QueryActivityLog {
            days,
            action,
            path_contains,
            limit,
        } => {
            let st = state.clone();
            let entries = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let since = Timestamp::now() - SignedDuration::from_hours(days.clamp(1, 45) * 24);
                let rows = st.db.query_activity(
                    acct,
                    Some(since),
                    action.as_deref(),
                    path_contains.as_deref(),
                    limit.min(500),
                )?;
                Ok(rows.into_iter().map(activity_item_dto).collect())
            })
            .await??;
            Ok(Response::ActivityLog { entries })
        }
        Request::GetFolderTree => {
            let st = state.clone();
            let nodes = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let remote = st.db.list_remote_nodes(acct)?;
                let rules = st.db.list_selection_rules(acct)?;
                let root_id = st.root_folder_id();
                let tree = build_folder_tree(&remote, &root_id, &rules);
                let pending = st.controller.pending_folders_snapshot();
                Ok(tree
                    .into_iter()
                    .map(|n| folder_node_to_dto(n, &pending))
                    .collect())
            })
            .await??;
            Ok(Response::FolderTree { nodes })
        }
        Request::GetFolderPending => {
            let snap = state.controller.pending_folders_snapshot();
            let pending_by_folder = snap
                .pending_by_folder
                .into_iter()
                .filter(|(_, count)| *count > 0)
                .map(|(fid, count)| (fid.0, count))
                .collect();
            let active_folder_id = snap.active_folder_id.map(|f| f.0);
            Ok(Response::FolderPending {
                pending_by_folder,
                active_folder_id,
            })
        }
        Request::SelectFolder {
            folder,
            mode,
            apply,
        } => {
            // Preempt any in-progress download queue so the folder rule change executes immediately.
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<Response> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref().context("sync_root missing")?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                let remote = st.db.list_remote_nodes(acct)?;
                let (folder_id, name) = gdrox_core::find_selectable_folder(&remote, &folder)?;
                let now = Timestamp::now();
                // Exclude, inherit and applied include share the app's Save path (#147).
                let change_mode = match mode.as_str() {
                    "exclude" => gdrox_core::FolderSelectionChangeMode::Exclude,
                    "inherit" => gdrox_core::FolderSelectionChangeMode::Inherit,
                    "include" if apply => gdrox_core::FolderSelectionChangeMode::Include,
                    "include" => {
                        let info = fs.probe(root)?;
                        let local_rows =
                            scan_local_cached(acct, &st.db, &fs, &info, ScanMode::Full)?;
                        let ctx = PlanContext {
                            now,
                            device_name: gdrox_platform_macos::device_name(),
                            account_email: cfg.account_email.clone().unwrap_or_default(),
                            volume_rules: cfg.volume_rules(info.volume_rules.clone()),
                            sync_mode: ProfileSyncMode::DryRunPendingReview,
                            root_folder_id: st.root_folder_id(),
                        };
                        let preview =
                            recheck_folder_preview(&ctx, acct, &folder_id, local_rows, &st.db)?;
                        return Ok(Response::Report(preview.report));
                    }
                    "detach" => {
                        if folder_id.0 == gdrox_core::ROOT_FILES_RULE_ID {
                            return Err(AgentLocalizedError {
                                text: "files at the top of My Drive can't be detached; exclude them instead".into(),
                                localized: LocalizedMessage::new("error_root_files_cannot_detach"),
                            }
                            .into());
                        }
                        let synced = st.db.list_synced_nodes(acct)?;
                        let rel_path = resolve_folder_rel_path(
                            &remote,
                            &synced,
                            &st.root_folder_id(),
                            &folder_id,
                        )
                        .unwrap_or_else(|| RelPath::new(vec![name.clone()]));
                        let out = detach_folder(
                            &st.profile_id,
                            acct,
                            &folder_id,
                            &rel_path,
                            now,
                            &st.db,
                            &fs,
                        )?;
                        let (text, code) = if out.local_copy_present {
                            (
                                format!("Detached '{name}' (local copies kept)."),
                                "selection_detached_kept",
                            )
                        } else {
                            (
                                format!("Marked '{name}' detached (no local copy on disk)."),
                                "selection_detached_no_local",
                            )
                        };
                        return Ok(Response::localized_message(
                            text,
                            LocalizedMessage::new(code).with_arg("name", &name),
                        ));
                    }
                    other => bail!("unsupported select mode '{other}'"),
                };
                let outcome = gdrox_core::apply_folder_selection_batch(
                    acct,
                    &st.root_folder_id(),
                    &[gdrox_core::FolderSelectionChange {
                        folder_id,
                        mode: change_mode,
                    }],
                    now,
                    &st.db,
                    &fs,
                )?;
                selection_outcome_response(&outcome)
            })
            .await?
        }
        Request::ApplyFolderSelections { changes } => {
            if changes.is_empty() {
                return Ok(Response::localized_message(
                    "No folder selection changes to save.",
                    LocalizedMessage::new("selection_no_changes"),
                ));
            }
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<Response> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref().context("sync_root missing")?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;

                let mut parsed = Vec::with_capacity(changes.len());
                for ch in &changes {
                    let mode = match ch.mode.as_str() {
                        "include" => gdrox_core::FolderSelectionChangeMode::Include,
                        "exclude" => gdrox_core::FolderSelectionChangeMode::Exclude,
                        "inherit" => gdrox_core::FolderSelectionChangeMode::Inherit,
                        other => bail!("unsupported folder selection mode '{other}'"),
                    };
                    parsed.push(gdrox_core::FolderSelectionChange {
                        folder_id: FileId(ch.folder_id.clone()),
                        mode,
                    });
                }

                let outcome = gdrox_core::apply_folder_selection_batch(
                    acct,
                    &st.root_folder_id(),
                    &parsed,
                    Timestamp::now(),
                    &st.db,
                    &fs,
                )?;
                selection_outcome_response(&outcome)
            })
            .await?
        }
        Request::ListHolding => {
            let st = state.clone();
            let items = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                Ok(st
                    .db
                    .list_held_items(acct)?
                    .into_iter()
                    .map(held_item_dto)
                    .collect())
            })
            .await??;
            Ok(Response::HoldingList { items })
        }
        Request::RestoreHolding { id } => {
            // The interrupted cycle runs again afterwards (#197).
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let st = state.clone();
            let restored = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref().context("sync_root missing")?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                Ok(restore_held_item(
                    acct,
                    id,
                    Timestamp::now(),
                    255,
                    &st.db,
                    &fs,
                )?)
            })
            .await??;
            Ok(Response::localized_message(
                format!("Restored #{id} to {restored}"),
                LocalizedMessage::new("holding_restored")
                    .with_arg("id", id)
                    .with_arg("path", &restored),
            ))
        }
        Request::DeleteHolding { id } => {
            // The interrupted cycle runs again afterwards (#197).
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let st = state.clone();
            let deleted = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref().context("sync_root missing")?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                Ok(delete_held_item(acct, id, Timestamp::now(), &st.db, &fs)?)
            })
            .await??;
            Ok(Response::localized_message(
                format!("Deleted holding #{id} ({})", deleted.original_rel_path),
                LocalizedMessage::new("holding_deleted")
                    .with_arg("id", id)
                    .with_arg("path", &deleted.original_rel_path),
            ))
        }
        Request::EmptyHolding => {
            // The interrupted cycle runs again afterwards (#197).
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let st = state.clone();
            let items = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref().context("sync_root missing")?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                Ok(empty_holding(acct, Timestamp::now(), &st.db, &fs)?)
            })
            .await??;
            Ok(Response::localized_message(
                format!("Emptied holding: permanently deleted {items} item(s)"),
                LocalizedMessage::new("holding_emptied").with_arg("count", items),
            ))
        }
        Request::ListSafetyHolds => {
            let st = state.clone();
            let holds = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                Ok(st
                    .db
                    .list_safety_holds(acct, None)?
                    .into_iter()
                    .map(|h| safety_hold_dto(h, Some(gdrox_core::SAMPLE_PATHS)))
                    .collect())
            })
            .await??;
            Ok(Response::SafetyHolds { holds })
        }
        Request::SafetyHoldPaths { id } => {
            let st = state.clone();
            let hold = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let hold = st
                    .db
                    .get_safety_hold(id)?
                    .filter(|h| &h.account_id == acct)
                    .with_context(|| format!("safety hold {id} not found"))?;
                Ok(safety_hold_dto(hold, None))
            })
            .await??;
            Ok(Response::SafetyHolds { holds: vec![hold] })
        }
        Request::ApproveSafetyHold { id } => {
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                SafetyGate::approve_hold(&st.db, acct, id, Timestamp::now())?;
                Ok(())
            })
            .await??;
            state.sync_trigger.notify_one();
            Ok(Response::localized_message(
                format!("Approved safety hold #{id}"),
                LocalizedMessage::new("safety_hold_approved").with_arg("id", id),
            ))
        }
        Request::RestoreSafetyHold { id } => {
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                SafetyGate::restore_hold(&st.db, acct, id, Timestamp::now())?;
                Ok(())
            })
            .await??;
            state.sync_trigger.notify_one();
            Ok(Response::localized_message(
                format!("Rejected safety hold #{id}; files kept/restoring"),
                LocalizedMessage::new("safety_hold_restored").with_arg("id", id),
            ))
        }
        Request::ListConflicts => {
            let st = state.clone();
            let conflicts = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref();
                let fs = root
                    .map(|r| MacOsLocalFs::with_internal_dirs(r.clone()))
                    .transpose()?;
                let rows = st.db.list_conflicts(acct, None)?;
                let mut out = Vec::with_capacity(rows.len());
                for c in rows {
                    let (orig, copy) = if let Some(ref local_fs) = fs {
                        match resolve_conflict_paths(acct, &c, &st.db, local_fs) {
                            Ok(p) => (
                                p.original_path.map(|x| x.to_string()),
                                p.conflicted_copy_path.map(|x| x.to_string()),
                            ),
                            Err(_) => (None, None),
                        }
                    } else {
                        (None, None)
                    };
                    out.push(ConflictDto {
                        id: c.id,
                        kind: c.kind,
                        file_id: c.file_id.0,
                        original_path: orig,
                        conflicted_copy_path: copy,
                        detected_at_pst: format_pst(c.detected_at),
                        status: c.status,
                    });
                }
                Ok(out)
            })
            .await??;
            Ok(Response::Conflicts { conflicts })
        }
        Request::ResolveConflict { id, resolution } => {
            let res = ConflictResolution::parse(&resolution)
                .with_context(|| format!("unsupported conflict resolution '{resolution}'"))?;
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let cfg = load_cfg(&state)?;
            let acct = cfg.account_id.clone().context("account_id missing")?;
            let root = cfg.sync_root.clone().context("sync_root missing")?;
            let fs = MacOsLocalFs::with_internal_dirs(root)?;
            let msg = resolve_conflict(
                &acct,
                id,
                res,
                cfg.sync_mode,
                SafetyPreconditions {
                    rebuild_in_progress: state.rebuild_in_progress.load(Ordering::SeqCst),
                    ..SafetyPreconditions::default()
                },
                Timestamp::now(),
                &state.db,
                &fs,
                state.provider.as_ref(),
            )
            .await?;
            let code = match res {
                ConflictResolution::KeepBoth => "conflict_resolved_keep_both",
                ConflictResolution::KeepRemote => "conflict_resolved_keep_remote",
                ConflictResolution::KeepLocal => "conflict_resolved_keep_local",
                ConflictResolution::DeleteAgain => "conflict_resolved_delete_again",
            };
            Ok(Response::localized_message(
                msg,
                LocalizedMessage::new(code).with_arg("id", id),
            ))
        }
        Request::ListDisambiguated => {
            let st = state.clone();
            let items = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let disamb = st.db.list_disambiguated_synced_nodes(acct)?;
                let root_id = st.root_folder_id();
                let mut out = Vec::with_capacity(disamb.len());
                for s in &disamb {
                    let rel = resolve_synced_rel_path_indexed(&st.db, acct, &root_id, s)?
                        .unwrap_or_else(|| RelPath::new(vec![s.agreed_local_name.clone()]));
                    out.push(DisambiguatedItemDto {
                        file_id: s.file_id.0.clone(),
                        drive_name: s.agreed_drive_name.clone(),
                        local_name: s.agreed_local_name.clone(),
                        rel_path: rel.to_string(),
                        is_stub: s.is_stub,
                    });
                }
                out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                Ok(out)
            })
            .await??;
            Ok(Response::Disambiguated { items })
        }
        Request::RenameDisambiguated { file_id, new_name } => {
            let trimmed = new_name.trim().to_string();
            if trimmed.is_empty()
                || trimmed == "."
                || trimmed == ".."
                || trimmed.contains('/')
                || trimmed.contains('\0')
            {
                return Err(AgentLocalizedError {
                    text: format!("invalid target filename '{new_name}'"),
                    localized: LocalizedMessage::new("error_invalid_target_filename")
                        .with_arg("name", &new_name),
                }
                .into());
            }
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let cfg = load_cfg(&state)?;
            if cfg.sync_mode != ProfileSyncMode::ReadWrite {
                return Err(AgentLocalizedError {
                    text:
                        "Write Mode must be enabled to rename disambiguated items on Google Drive"
                            .into(),
                    localized: LocalizedMessage::new("error_write_mode_required_for_rename"),
                }
                .into());
            }
            let acct = cfg.account_id.clone().context("account_id missing")?;
            let root = cfg.sync_root.clone().context("sync_root missing")?;
            let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
            let fid = FileId(file_id.clone());
            let synced = state
                .db
                .get_synced_node(&acct, &fid)?
                .with_context(|| format!("synced item '{file_id}' not found"))?;
            let old_rel = resolve_synced_rel_path_indexed(
                &state.db,
                &acct,
                &state.root_folder_id(),
                &synced,
            )?
            .with_context(|| format!("could not resolve local path for '{file_id}'"))?;
            let parent_rel = old_rel.parent().unwrap_or_else(RelPath::root);
            let new_rel = if parent_rel.is_root() {
                RelPath::new(vec![trimmed.clone()])
            } else {
                parent_rel.join(&trimmed)
            };
            let cur_entry = fs
                .stat(&old_rel)?
                .with_context(|| format!("local item '{old_rel}' not found on disk"))?;

            // Only the local rename (exclusive, coordinated) happens here. The next cycle sees it
            // like a rename in Finder and renames on Drive through the planner's rename path,
            // which a crash can't leave half done (#197).
            fs.rename(&old_rel, &new_rel, &cur_entry.fingerprint)?;
            fs.make_durable(&[gdrox_core::DurableItem::Dir(parent_rel)])?;
            if let Ok(mut baseline) = state.scan_baseline.lock() {
                *baseline = None; // a full scan next cycle, so the rename can't be missed
            }
            state.db.record_activity_localized(
                &acct,
                Timestamp::now(),
                "rename_disambiguated",
                Some(&fid),
                Some(&new_rel),
                None,
                "ok",
                Some(&format!(
                    "renamed '{old_rel}' -> '{new_rel}' on this Mac; Google Drive follows"
                )),
                Some(
                    &LocalizedMessage::new(journal_messages::JOURNAL_RENAME_DISAMBIGUATED)
                        .with_arg("from", old_rel.to_string())
                        .with_arg("to", new_rel.to_string()),
                ),
            )?;
            Ok(Response::localized_message(
                format!(
                    "Renamed to '{trimmed}' on this Mac; Google Drive follows on the next sync."
                ),
                LocalizedMessage::new("disambiguated_renamed").with_arg("name", trimmed),
            ))
        }
        Request::ListSharedDrives => {
            let cfg = load_cfg(&state)?;
            let acct = cfg.account_id.clone().context("account_id missing")?;
            let rows = match sync_shared_drives_discovery(
                &acct,
                &state.root_folder_id(),
                Timestamp::now(),
                &state.db,
                state.provider.as_ref(),
            )
            .await
            {
                Ok(list) => {
                    *state.last_shared_drive_discovery.lock().await = Some(Instant::now());
                    list
                }
                Err(_) => state.db.list_shared_drives(&acct)?,
            };
            let drives = rows
                .into_iter()
                .map(|r| SharedDriveDto {
                    drive_id: r.drive_id.0,
                    name: r.name,
                    enabled: r.enabled,
                    last_polled_pst: r.last_polled_at.map(format_pst),
                    last_activity_pst: r.last_activity_at.map(format_pst),
                })
                .collect();
            Ok(Response::SharedDrives { drives })
        }
        Request::EnableSharedDrive { drive_id, enabled } => {
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let cfg = load_cfg(&state)?;
            let acct = cfg.account_id.clone().context("account_id missing")?;
            let did = FileId(drive_id.clone());
            let known = |db: &StateDb| -> Result<bool> {
                Ok(db
                    .list_shared_drives(&acct)?
                    .iter()
                    .any(|d| d.drive_id == did))
            };
            if !known(&state.db)? {
                let _ = sync_shared_drives_discovery(
                    &acct,
                    &state.root_folder_id(),
                    Timestamp::now(),
                    &state.db,
                    state.provider.as_ref(),
                )
                .await;
                if !known(&state.db)? {
                    return Err(AgentLocalizedError {
                        text: format!("Shared Drive '{drive_id}' not found"),
                        localized: LocalizedMessage::new("error_shared_drive_not_found")
                            .with_arg("drive_id", &drive_id),
                    }
                    .into());
                }
            }
            if enabled {
                // Metadata first, so the disk-space check below sees what the drive holds.
                let feed = FeedId::SharedDrive(drive_id.clone());
                let _ =
                    poll_feed_changes_into_db(&state, state.provider.as_ref(), &acct, &feed, None)
                        .await;
            }
            // The Folders tab's Save path: free space checked before an include, dirty files
            // before an exclude, and clean local copies held (#197).
            let st = state.clone();
            let change = gdrox_core::FolderSelectionChange {
                folder_id: did.clone(),
                mode: if enabled {
                    gdrox_core::FolderSelectionChangeMode::Include
                } else {
                    gdrox_core::FolderSelectionChangeMode::Exclude
                },
            };
            let outcome = tokio::task::spawn_blocking(move || -> Result<_> {
                let cfg = load_cfg(&st)?;
                let acct = cfg.account_id.as_ref().context("account_id missing")?;
                let root = cfg.sync_root.as_ref().context("sync_root missing")?;
                let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
                Ok(gdrox_core::apply_folder_selection_batch(
                    acct,
                    &st.root_folder_id(),
                    &[change],
                    Timestamp::now(),
                    &st.db,
                    &fs,
                )?)
            })
            .await??;
            if matches!(
                outcome,
                gdrox_core::ApplySelectionBatchOutcome::BlockedDirty { .. }
            ) {
                return selection_outcome_response(&outcome);
            }
            state.db.set_shared_drive_enabled(&acct, &did, enabled)?;
            if enabled {
                let _ = state
                    .db
                    .touch_shared_drive_poll(&acct, &did, Timestamp::now(), true);
                state.sync_trigger.notify_one();
                Ok(Response::localized_message(
                    format!("Enabled Shared Drive '{drive_id}' and queued sync."),
                    LocalizedMessage::new("shared_drive_enabled").with_arg("drive_id", &drive_id),
                ))
            } else {
                let (changes_applied, purged_items, held_items) = match &outcome {
                    gdrox_core::ApplySelectionBatchOutcome::Applied {
                        changes_applied,
                        purged_items,
                        held_items,
                    } => (*changes_applied, *purged_items, *held_items),
                    gdrox_core::ApplySelectionBatchOutcome::BlockedDirty { .. } => (0, 0, 0),
                };
                Ok(Response::localized_message(
                    format!(
                        "Disabled Shared Drive '{drive_id}' (excluded from sync; {}).",
                        outcome.summary()
                    ),
                    LocalizedMessage::new("shared_drive_disabled")
                        .with_arg("drive_id", &drive_id)
                        .with_arg("changes", changes_applied)
                        .with_arg("purged", purged_items)
                        .with_arg("held", held_items),
                ))
            }
        }
        Request::PollSharedDriveNow { drive_id } => {
            let _preempt = PreemptGuard::acquire(state.clone(), true);
            let _guard = state.sync_lock.lock().await;
            let cfg = load_cfg(&state)?;
            let acct = cfg.account_id.clone().context("account_id missing")?;
            let did = FileId(drive_id.clone());
            let feed = FeedId::SharedDrive(drive_id.clone());
            let had_changes =
                poll_feed_changes_into_db(&state, state.provider.as_ref(), &acct, &feed, None)
                    .await?;
            state
                .db
                .touch_shared_drive_poll(&acct, &did, Timestamp::now(), had_changes)?;
            state.sync_trigger.notify_one();
            Ok(Response::localized_message(
                format!("Polled Shared Drive '{drive_id}' now."),
                LocalizedMessage::new("shared_drive_polled").with_arg("drive_id", &drive_id),
            ))
        }
        Request::GetSettings => {
            let cfg = load_cfg(&state)?;
            let tz = cfg
                .timezone
                .unwrap_or_else(|| current_timezone().name().to_string());
            Ok(Response::Settings(ProfileSettingsDto {
                pause_on_metered: cfg.pause_on_metered,
                max_download_bytes_per_sec: cfg.max_download_bytes_per_sec,
                max_upload_bytes_per_sec: cfg.max_upload_bytes_per_sec,
                timezone: Some(tz),
                debug_api_logging: cfg.debug_api_logging,
            }))
        }
        Request::UpdateSettings {
            pause_on_metered,
            max_download_bytes_per_sec,
            max_upload_bytes_per_sec,
            timezone,
            debug_api_logging,
        } => {
            let dl = max_download_bytes_per_sec.filter(|&v| v > 0);
            let ul = max_upload_bytes_per_sec.filter(|&v| v > 0);
            let validated_tz = match timezone.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Some(validate_timezone(raw).map_err(|e| anyhow::anyhow!(e))?),
                None => None,
            };
            let st = state.clone();
            let tz_for_save = validated_tz.clone();
            let (effective_tz, debug_on) = tokio::task::spawn_blocking(move || -> Result<(String, bool)> {
                let mut cfg = load_cfg(&st)?;
                cfg.pause_on_metered = pause_on_metered;
                if let Some(on) = debug_api_logging {
                    cfg.debug_api_logging = on;
                }
                cfg.max_download_bytes_per_sec = dl;
                cfg.max_upload_bytes_per_sec = ul;
                if let Some(tz_name) = tz_for_save {
                    cfg.timezone = Some(tz_name);
                } else if cfg.timezone.is_none() {
                    cfg.timezone = Some(detect_system_timezone());
                }
                let saved_tz = cfg
                    .timezone
                    .clone()
                    .unwrap_or_else(|| current_timezone().name().to_string());
                cfg.updated_at = Timestamp::now();
                st.profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    st.db.record_activity_localized(
                        acct,
                        Timestamp::now(),
                        "settings_updated",
                        None,
                        None,
                        None,
                        "ok",
                        Some(&format!(
                            "pause_on_metered={pause_on_metered}, dl={dl:?}, ul={ul:?}, timezone={saved_tz}, debug_api_logging={}",
                            cfg.debug_api_logging
                        )),
                        Some(&journal_messages::settings_updated(
                            pause_on_metered,
                            dl,
                            ul,
                            &saved_tz,
                            cfg.debug_api_logging,
                        )),
                    )?;
                }
                Ok((saved_tz, cfg.debug_api_logging))
            })
            .await??;
            // Apply live bandwidth caps and display timezone to the running agent immediately!
            state.provider.governor().set_bandwidth_limits(dl, ul);
            set_current_timezone(resolve_timezone(Some(&effective_tz)));
            apply_debug_api_logging(debug_on);
            Ok(Response::Settings(ProfileSettingsDto {
                pause_on_metered,
                max_download_bytes_per_sec: dl,
                max_upload_bytes_per_sec: ul,
                timezone: Some(effective_tz),
                debug_api_logging: debug_on,
            }))
        }
        Request::SetWriteMode { enabled } => {
            let st = state.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut cfg = load_cfg(&st)?;
                if matches!(
                    cfg.sync_mode,
                    ProfileSyncMode::Unconfigured | ProfileSyncMode::DryRunPendingReview
                ) {
                    return Err(AgentLocalizedError {
                        text: "initial dry-run report must be reviewed and approved before changing write mode".into(),
                        localized: LocalizedMessage::new("error_approve_before_write_mode"),
                    }
                    .into());
                }
                cfg.sync_mode = if enabled {
                    ProfileSyncMode::ReadWrite
                } else {
                    ProfileSyncMode::ReadOnly
                };
                cfg.updated_at = Timestamp::now();
                st.profiles.save(&cfg)?;
                if let Some(acct) = &cfg.account_id {
                    st.db.record_activity_localized(
                        acct,
                        Timestamp::now(),
                        "mode_changed",
                        None,
                        None,
                        None,
                        "ok",
                        Some(&format!("sync_mode={:?}", cfg.sync_mode)),
                        Some(&journal_messages::mode_changed(cfg.sync_mode)),
                    )?;
                }
                Ok(())
            })
            .await??;
            if enabled {
                state.sync_trigger.notify_one();
            }
            Ok(Response::Status(build_status_dto(&state).await?))
        }
        Request::BadgeStatus { rel_path } => {
            let st = state.clone();
            let badge =
                tokio::task::spawn_blocking(move || lookup_badge_state(&st, &rel_path)).await??;
            Ok(Response::Badge { state: badge })
        }
        Request::DriveLink { rel_path } => {
            let st = state.clone();
            let url =
                tokio::task::spawn_blocking(move || lookup_drive_link(&st, &rel_path)).await??;
            Ok(Response::DriveLink { url })
        }
        Request::ExportOfflineCopy {
            rel_path,
            format,
            dest_path,
        } => {
            let st = state.clone();
            let rel_clone = rel_path.clone();
            let (acct, file_id, is_exportable) =
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let cfg = load_cfg(&st)?;
                    let acct = cfg.account_id.clone().context("account_id missing")?;
                    let fid = lookup_file_id_by_rel_path(&st, &rel_clone)?;
                    let item = st.db.get_remote_node(&acct, &fid)?;
                    let exportable = item
                        .as_ref()
                        .and_then(|i| StubKind::from_mime_type(&i.mime_type))
                        .is_some_and(|k| !matches!(k, StubKind::Shortcut));
                    Ok((acct, fid, exportable))
                })
                .await??;
            if !is_exportable {
                return Err(AgentLocalizedError {
                    text: format!(
                        "'{rel_path}' is not an exportable Google Workspace document (only Docs, Sheets, Slides, and Drawings can be exported)"
                    ),
                    localized: LocalizedMessage::new("error_not_exportable_document")
                        .with_arg("path", &rel_path),
                }
                .into());
            }
            let kind = match format.to_lowercase().as_str() {
                "pdf" => ExportType::Pdf,
                "docx" => ExportType::Docx,
                "xlsx" => ExportType::Xlsx,
                "pptx" => ExportType::Pptx,
                other => {
                    return Err(AgentLocalizedError {
                        text: format!("unsupported export format '{other}'"),
                        localized: LocalizedMessage::new("error_unsupported_export_format")
                            .with_arg("format", other),
                    }
                    .into());
                }
            };
            let dest = PathBuf::from(&dest_path);
            let parent = dest.parent().unwrap_or_else(|| Path::new("."));
            fs::create_dir_all(parent)?;
            let tmp_dir = parent.join(".gdrox-export-tmp");
            let local_fs =
                MacOsLocalFs::new(parent.to_path_buf(), tmp_dir.clone(), tmp_dir.clone())?;
            let staged = local_fs.open_staging(OpId(Timestamp::now().as_millisecond() as u64))?;
            let bytes = match state
                .provider
                .export(&file_id, kind, &local_fs, &staged)
                .await
            {
                Ok(n) => n,
                Err(e) => {
                    let _ = local_fs.discard_staged(&staged);
                    let _ = fs::remove_dir(&tmp_dir);
                    if matches!(e, gdrox_core::RemoteError::ExportTooLarge(_)) {
                        let url = format!("https://drive.google.com/open?id={}", file_id.0);
                        return Err(AgentLocalizedError {
                            text: format!(
                                "'{rel_path}' is too large for Google Drive to export (over the 10 MB \
                                 limit). Open it in the browser and use File > Download there: {url}"
                            ),
                            localized: LocalizedMessage::new("error_export_too_large")
                                .with_arg("path", &rel_path)
                                .with_arg("url", &url),
                        }
                        .into());
                    }
                    return Err(e.into());
                }
            };
            let name = dest
                .file_name()
                .context("export destination has no file name")?;
            local_fs
                .install_export(&staged, &name.to_string_lossy())
                .map_err(|e| export_install_error(e, &dest))?;
            let _ = fs::remove_dir(&tmp_dir);
            let _ = state.db.record_activity_localized(
                &acct,
                Timestamp::now(),
                "export_offline_copy",
                Some(&file_id),
                Some(&RelPath::new(
                    rel_path
                        .split('/')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                )),
                Some(bytes),
                "ok",
                Some(&format!("exported {format} to {dest_path}")),
                Some(
                    &LocalizedMessage::new(journal_messages::JOURNAL_EXPORT_OFFLINE_COPY)
                        .with_arg("format", &format)
                        .with_arg("dest", &dest_path),
                ),
            );
            Ok(Response::localized_message(
                format!("Exported {bytes} bytes to {dest_path}"),
                LocalizedMessage::new("offline_copy_exported")
                    .with_arg("bytes", bytes)
                    .with_arg("dest_path", &dest_path),
            ))
        }
        Request::Shutdown => {
            state.controller.request_shutdown();
            state.interrupt.notify_waiters();
            state.shutdown.notify_waiters();
            Ok(Response::localized_message(
                "shutting down",
                LocalizedMessage::new("shutting_down"),
            ))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncCycleOutcome {
    IdleOrComplete,
    MoreWorkPending,
}

struct SyncPhaseGuard<'a> {
    state: &'a AgentState,
    clear_on_drop: bool,
}

impl<'a> SyncPhaseGuard<'a> {
    fn begin(state: &'a AgentState, code: &'static str, phase: &'static str) -> Self {
        let g = Self {
            state,
            clear_on_drop: true,
        };
        g.set(code, phase);
        g
    }

    fn set(&self, code: &'static str, phase: &'static str) {
        if let Ok(mut slot) = self.state.sync_phase.lock() {
            *slot = Some((code, phase));
        }
    }

    fn keep_on_drop(&mut self) {
        self.clear_on_drop = false;
    }
}

impl Drop for SyncPhaseGuard<'_> {
    fn drop(&mut self) {
        if self.clear_on_drop
            && let Ok(mut slot) = self.state.sync_phase.lock()
        {
            *slot = None;
        }
    }
}

/// Runs one cycle. A full disk hit by any layer (file writes, SQLite, Keychain) or a revoked
/// Google sign-in, from any step of the cycle, pauses the profile with `disk_full_paused` or
/// `auth_revoked_paused` instead of failing every cycle until the user acts (#122).
async fn run_sync_cycle_checked(
    state: &Arc<AgentState>,
    watcher: Option<&MacOsWatcher>,
) -> Result<SyncCycleOutcome> {
    let err = match run_sync_cycle(state, watcher).await {
        Ok(outcome) => return Ok(outcome),
        Err(e) => e,
    };
    let (reason, detail, message) = if is_disk_full(&err) {
        warn!(error = %err, "disk full; pausing profile");
        (
            "disk_full_paused",
            format!("Disk is full; free up space, then resume ({err})"),
            LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_DISK_FULL)
                .with_arg("error", err.to_string()),
        )
    } else if is_auth_revoked(&err) {
        warn!("OAuth access revoked; pausing profile with zero deletes");
        (
            "auth_revoked_paused",
            "OAuth token revoked (invalid_grant); sign in again to resume".to_string(),
            LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_AUTH_REVOKED),
        )
    } else {
        return Err(err);
    };
    let acct = load_cfg(state)?.account_id.context("account_id missing")?;
    pause_profile_due_to_error(state, &acct, reason, &detail, &message)?;
    Ok(SyncCycleOutcome::IdleOrComplete)
}

/// True when any layer of `err` is a revoked Google sign-in, however it was wrapped.
fn is_auth_revoked(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<gdrox_core::RemoteError>(),
            Some(gdrox_core::RemoteError::AuthRevoked)
        )
    })
}

fn is_disk_full(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(cause.downcast_ref::<gdrox_core::FsError>(), Some(gdrox_core::FsError::DiskFull))
            || matches!(
                cause.downcast_ref::<gdrox_core::RemoteError>(),
                Some(gdrox_core::RemoteError::DiskFull)
            )
            // shortcut: Keychain/host and SQLite errors reach us as text; match ENOSPC's and
            // SQLITE_FULL's fixed messages. Upgrade if a layer starts translating these messages.
            || {
                let text = cause.to_string();
                text.contains("No space left on device") || text.contains("database or disk is full")
            }
    })
}

async fn run_sync_cycle(
    state: &Arc<AgentState>,
    watcher: Option<&MacOsWatcher>,
) -> Result<SyncCycleOutcome> {
    let mut phase =
        SyncPhaseGuard::begin(state.as_ref(), "refreshing_status", "Refreshing status…");
    if state.controller.should_stop() {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }
    let _guard = state.sync_lock.lock().await;
    if state.controller.should_stop() {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }
    let cfg = load_cfg(state)?;
    if cfg.paused || state.controller.should_stop() {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }
    let cond = state.host.conditions();
    if !cond.network_online {
        debug!("host network offline; skipping sync cycle");
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }
    if cfg.pause_on_metered && cond.network_metered {
        debug!(
            "network is metered/Low Data Mode and pause_on_metered is enabled; skipping sync cycle"
        );
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }
    if matches!(
        cfg.sync_mode,
        ProfileSyncMode::Unconfigured | ProfileSyncMode::DryRunPendingReview
    ) {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }

    let root = cfg.sync_root.clone().context("sync_root not configured")?;
    let acct = cfg.account_id.clone().context("account_id missing")?;
    let email = cfg.account_email.clone().unwrap_or_default();

    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let info = match fs.probe(&root) {
        Ok(i) => i,
        Err(e) => {
            warn!(error = %e, "sync root probe failed (unmounted or inaccessible); pausing profile");
            pause_profile_due_to_error(
                state,
                &acct,
                "root_unmounted_paused",
                &e.to_string(),
                &LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_ROOT_UNAVAILABLE)
                    .with_arg("error", e.to_string()),
            )?;
            return Ok(SyncCycleOutcome::IdleOrComplete);
        }
    };
    if let Err(e) = fs.claim_or_verify_marker(&state.profile_id, &acct) {
        warn!(error = %e, "sync root marker verification failed; pausing profile");
        pause_profile_due_to_error(
            state,
            &acct,
            "root_marker_mismatch",
            &e.to_string(),
            &LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_ROOT_MARKER)
                .with_arg("error", e.to_string()),
        )?;
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }

    // Periodic PRAGMA quick_check (every 24h) to catch database corruption early.
    if timer_due(&state.db, "quick_check", SignedDuration::from_hours(24))? {
        if let Err(e) = state.db.quick_check() {
            warn!(error = %e, "periodic SQLite quick_check failed; pausing profile");
            pause_profile_due_to_error(
                state,
                &acct,
                "db_corrupt_paused",
                &e.to_string(),
                &LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_DB_CORRUPT)
                    .with_arg("error", e.to_string()),
            )?;
            return Ok(SyncCycleOutcome::IdleOrComplete);
        }
        state
            .db
            .set_timer_last_run("quick_check", Timestamp::now())?;
    }

    state.db.prune_expired_activity(Timestamp::now())?;

    let resolved_root_id = state.ensure_root_folder_id_resolved().await?;
    let ctx = PlanContext {
        now: Timestamp::now(),
        device_name: gdrox_platform_macos::device_name(),
        account_email: email,
        volume_rules: cfg.volume_rules(info.volume_rules.clone()),
        sync_mode: cfg.sync_mode,
        root_folder_id: resolved_root_id.clone(),
    };

    let remote = InterruptibleProvider {
        inner: state.provider.clone(),
        controller: state.controller.clone(),
        interrupt: state.interrupt.clone(),
    };

    phase.set(
        "checking_interrupted_transfers",
        "Checking interrupted transfers…",
    );
    match recover_on_launch(&ctx, &acct, &state.db, &fs, &remote).await {
        Ok(_) => {}
        Err(gdrox_core::ExecError::Remote(gdrox_core::RemoteError::Interrupted)) => {
            debug!("recovery interrupted cleanly (paused, preempted, or shutting down)");
            return Ok(SyncCycleOutcome::IdleOrComplete);
        }
        Err(gdrox_core::ExecError::Remote(gdrox_core::RemoteError::AuthRevoked)) => {
            warn!("OAuth access revoked during recovery; pausing profile with zero deletes");
            pause_profile_due_to_error(
                state,
                &acct,
                "auth_revoked_paused",
                "OAuth token revoked (invalid_grant); sign in again to resume",
                &LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_AUTH_REVOKED),
            )?;
            return Ok(SyncCycleOutcome::IdleOrComplete);
        }
        Err(e) => return Err(e.into()),
    }

    if state.controller.should_stop() {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }

    // Weekly full listing reconciliation of My Drive and enabled Shared Drives (no inferred
    // deletes). A feed that fails is retried at the next weekly run.
    if timer_due(
        &state.db,
        "full_reconcile",
        SignedDuration::from_hours(7 * 24),
    )? {
        let watcher_tok = watcher.map(|w| w.latest_event_id().to_string());
        let mut feeds = vec![FeedId::MyDrive];
        feeds.extend(
            state
                .db
                .list_shared_drives(&acct)?
                .into_iter()
                .filter(|d| d.enabled)
                .map(|d| FeedId::SharedDrive(d.drive_id.0)),
        );
        for feed in &feeds {
            match rebuild_remote_index_no_deletes(
                &acct,
                feed,
                watcher_tok.as_deref(),
                Timestamp::now(),
                &state.db,
                &remote,
            )
            .await
            {
                Ok(n) => info!(
                    items = n,
                    ?feed,
                    "weekly full remote index reconciliation complete"
                ),
                Err(gdrox_core::ExecError::Remote(gdrox_core::RemoteError::AuthRevoked)) => {
                    pause_profile_due_to_error(
                        state,
                        &acct,
                        "auth_revoked_paused",
                        "OAuth token revoked during weekly reconciliation",
                        &LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_AUTH_REVOKED),
                    )?;
                    return Ok(SyncCycleOutcome::IdleOrComplete);
                }
                Err(gdrox_core::ExecError::Remote(gdrox_core::RemoteError::Interrupted)) => {
                    return Ok(SyncCycleOutcome::IdleOrComplete);
                }
                Err(e) => {
                    warn!(error = %e, ?feed, "weekly reconciliation failed; continuing with changes feed")
                }
            }
        }
        state
            .db
            .set_timer_last_run("full_reconcile", Timestamp::now())?;
    }

    phase.set("checking_drive_changes", "Checking Google Drive changes…");
    let poll_started = Instant::now();
    // A revoked sign-in is turned into a pause by `run_sync_cycle_checked`.
    poll_changes_into_db(state, &remote, &acct, watcher).await?;

    if state.controller.should_stop() {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }

    let poll_ms = poll_started.elapsed().as_millis();
    phase.set(
        "comparing_local_and_drive",
        "Comparing local files with Google Drive…",
    );
    let plan_started = Instant::now();
    // Clear `local_dirty` right BEFORE scanning local disk so any edit arriving during or after
    // the scan re-arms `local_dirty` and triggers a prompt slice yield.
    state.local_dirty.store(false, Ordering::SeqCst);
    // Rescan only what the watcher saw change, unless that might miss something.
    const FULL_SCAN_EVERY: Duration = Duration::from_secs(10 * 60);
    let dirty = watcher.map_or(DirtyScan::Full, |w| w.take_dirty());
    let baseline = state
        .scan_baseline
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .filter(|(_, full_at)| full_at.elapsed() < FULL_SCAN_EVERY);
    let scan_input = match (dirty, baseline) {
        (DirtyScan::Paths(paths), Some((rows, full_at))) => Some((rows, paths, full_at)),
        _ => None,
    };
    let scan_paths = scan_input.as_ref().map(|(_, p, _)| p.len());
    // Run local disk scan & planning on Tokio's blocking pool so Ctrl-C and IPC stay responsive.
    let plan_cfg = cfg.clone();
    let plan_acct = acct.clone();
    let plan_db = state.db.clone();
    let plan_root = root.clone();
    let plan_root_id = state.root_folder_id();
    let plan_info = info.clone();
    let sync_plan = tokio::task::spawn_blocking(move || -> Result<_> {
        let scan_fs = MacOsLocalFs::with_internal_dirs(plan_root)?;
        let (mode, full_at) = match &scan_input {
            Some((rows, paths, full_at)) => (
                ScanMode::Dirty {
                    baseline: rows,
                    paths,
                },
                *full_at,
            ),
            None => (ScanMode::Full, Instant::now()),
        };
        let (plan, rows) = compute_plan_cached(
            &plan_cfg,
            &plan_acct,
            &plan_db,
            &scan_fs,
            &plan_root_id,
            &plan_info,
            mode,
        )?;
        Ok((plan, (rows, full_at)))
    })
    .await??;
    let (sync_plan, new_baseline) = sync_plan;
    if let Ok(mut g) = state.scan_baseline.lock() {
        *g = Some(new_baseline);
    }

    if state.controller.should_stop() {
        return Ok(SyncCycleOutcome::IdleOrComplete);
    }

    let plan_time = plan_started.elapsed();
    if sync_plan.ops.is_empty() {
        state.controller.clear_pending_folders();
    } else {
        phase.set("syncing_changes", "Syncing changes…");
    }

    // Workers sit idle while we re-scan and re-plan, so keep that under ~10% of each cycle.
    const MIN_TRANSFER_SLICE: Duration = Duration::from_secs(15);
    let transfer_slice = MIN_TRANSFER_SLICE.max(plan_time * 10);
    let exec_started = Instant::now();
    let rebuild_active = state.rebuild_in_progress.load(Ordering::SeqCst);
    let exec_opts = ExecOptions {
        crash_at: None,
        preconditions: SafetyPreconditions {
            root_verified: true,
            scan_complete: true,
            account_matches: true,
            rebuild_in_progress: rebuild_active,
        },
        echo: Some(state.echo.as_ref()),
        host: Some((state.host.as_ref(), &state.profile_id)),
        max_concurrent_downloads: gdrox_core::DEFAULT_CONCURRENT_DOWNLOADS,
        max_concurrent_uploads: gdrox_core::DEFAULT_CONCURRENT_UPLOADS,
        yield_after: Some(transfer_slice),
        yield_signal: Some(&state.local_dirty),
    };
    let summary = match execute_plan_with_options(
        &ctx,
        &acct,
        &sync_plan,
        &state.db,
        &fs,
        &remote,
        &state.controller,
        &exec_opts,
    )
    .await
    {
        Ok(s) => s,
        Err(gdrox_core::ExecError::Remote(gdrox_core::RemoteError::AuthRevoked)) => {
            warn!("OAuth access revoked during sync execution; pausing profile");
            pause_profile_due_to_error(
                state,
                &acct,
                "auth_revoked_paused",
                "OAuth token revoked (invalid_grant); sign in again to resume",
                &LocalizedMessage::new(journal_messages::JOURNAL_PAUSE_AUTH_REVOKED),
            )?;
            return Ok(SyncCycleOutcome::IdleOrComplete);
        }
        Err(e) => return Err(e.into()),
    };
    if rebuild_active && !summary.stopped_because_paused && !summary.yielded_for_refresh {
        state.rebuild_in_progress.store(false, Ordering::SeqCst);
    }

    if summary.completed_ops > 0
        || summary.conflicts_recorded > 0
        || summary.stopped_because_paused
        || summary.yielded_for_refresh
    {
        info!(
            completed = summary.completed_ops,
            deferred = summary.deferred_ops,
            conflicts = summary.conflicts_recorded,
            interrupted = summary.stopped_because_paused,
            yielded_for_refresh = summary.yielded_for_refresh,
            local_dirty = state.local_dirty.load(Ordering::SeqCst),
            poll_ms,
            scan_paths = ?scan_paths,
            plan_ms = plan_time.as_millis(),
            exec_ms = exec_started.elapsed().as_millis(),
            slice_s = transfer_slice.as_secs(),
            "sync cycle update"
        );
    } else if summary.deferred_ops > 0 {
        debug!(
            deferred = summary.deferred_ops,
            sync_mode = ?cfg.sync_mode,
            "sync cycle deferred operations (write mode disabled or parent pending)"
        );
    }

    if summary.yielded_for_refresh && !state.controller.should_stop() {
        phase.keep_on_drop();
        return Ok(SyncCycleOutcome::MoreWorkPending);
    }

    if !state.controller.should_stop() {
        let purge_acct = acct.clone();
        let purge_db = state.db.clone();
        let purge_root = root.clone();
        let is_paused = state.controller.is_paused();
        let max_name_bytes = ctx.volume_rules.max_name_bytes;
        // Each check rescans every watched held item, so it runs every 10 minutes rather than
        // every cycle; expiry still never purges an edited item in between (#276).
        let check_edits = timer_due(&state.db, HOLDING_EDIT_CHECK, SignedDuration::from_mins(10))?;
        let purge = tokio::task::spawn_blocking(move || -> Result<_> {
            let pfs = MacOsLocalFs::with_internal_dirs(purge_root)?;
            // Before expiry: an item edited in Holding comes back instead (#276).
            if check_edits {
                let returned = return_edited_held_items(
                    &purge_acct,
                    is_paused,
                    Timestamp::now(),
                    max_name_bytes,
                    &purge_db,
                    &pfs,
                );
                if let Err(e) = returned {
                    warn!(error = %e, "an item edited in Holding could not be brought back");
                }
                purge_db.set_timer_last_run(HOLDING_EDIT_CHECK, Timestamp::now())?;
            }
            Ok(purge_expired_held_items(
                &purge_acct,
                is_paused,
                Timestamp::now(),
                &purge_db,
                &pfs,
            )?)
        })
        .await?;
        // Housekeeping only: a stuck Holding item is retried next time and must not fail a
        // cycle whose sync work already finished (#169).
        if let Err(e) = purge {
            warn!(error = %e, "Holding expiry purge left items behind");
        }
        let now = Timestamp::now();
        *state.last_sync.lock().await = Some(now);
        record_last_sync(&state.db, now)?;
    }
    Ok(SyncCycleOutcome::IdleOrComplete)
}

/// When a sync cycle last completed, kept in the database so a relaunched agent still knows (#579).
const LAST_SYNC: &str = "last_sync";

fn record_last_sync(db: &StateDb, at: Timestamp) -> Result<()> {
    Ok(db.set_timer_last_run(LAST_SYNC, at)?)
}

/// Display only, so a read error doesn't stop the agent from starting.
fn stored_last_sync(db: &StateDb) -> Option<Timestamp> {
    db.timer_last_run(LAST_SYNC).ok().flatten()
}

/// Timer for bringing back items edited in Holding (#276).
const HOLDING_EDIT_CHECK: &str = "holding_edit_check";

/// True when the periodic job `name` last ran at least `every` ago. The first time, it records
/// now and waits a full interval, as the agent always did at startup.
fn timer_due(db: &StateDb, name: &str, every: SignedDuration) -> Result<bool> {
    let now = Timestamp::now();
    match db.timer_last_run(name)? {
        Some(last) => Ok(now.duration_since(last) >= every),
        None => {
            db.set_timer_last_run(name, now)?;
            Ok(false)
        }
    }
}

fn pause_profile_due_to_error(
    state: &AgentState,
    acct: &AccountId,
    action: &str,
    detail: &str,
    message: &LocalizedMessage,
) -> Result<()> {
    state.controller.pause();
    state.interrupt.notify_waiters();
    if let Ok(Some(mut cfg)) = state.profiles.load(&state.profile_id) {
        cfg.paused = true;
        cfg.pause_reason = Some(action.to_string());
        cfg.updated_at = Timestamp::now();
        let _ = state.profiles.save(&cfg);
    }
    let _ = state.db.record_activity_localized(
        acct,
        Timestamp::now(),
        action,
        None,
        None,
        None,
        "paused",
        Some(detail),
        Some(message),
    );
    Ok(())
}

async fn poll_changes_into_db<R: RemoteProvider>(
    state: &AgentState,
    provider: &R,
    acct: &AccountId,
    watcher: Option<&MacOsWatcher>,
) -> Result<()> {
    // 1. Always poll the user's primary My Drive feed.
    let _ = poll_feed_changes_into_db(state, provider, acct, &FeedId::MyDrive, watcher).await?;
    if state.provider.take_drives_changed() {
        // A Shared Drive was added, renamed or removed: discover now (#197).
        *state.last_shared_drive_discovery.lock().await = None;
    }

    // 2. Periodically discover Shared Drives (every 15 min) and poll enabled drives adaptively
    //    (active drives every 30 s, quiet drives every 5 min).
    let should_discover = {
        let g = state.last_shared_drive_discovery.lock().await;
        g.is_none_or(|t| t.elapsed() >= Duration::from_secs(15 * 60))
    };
    if should_discover {
        let root_id = state.root_folder_id();
        match sync_shared_drives_discovery(acct, &root_id, Timestamp::now(), &state.db, provider)
            .await
        {
            Ok(_) => {
                *state.last_shared_drive_discovery.lock().await = Some(Instant::now());
            }
            Err(gdrox_core::ExecError::Remote(gdrox_core::RemoteError::Interrupted)) => {
                return Ok(());
            }
            Err(e) => {
                debug!(error = %e, "shared drives discovery skipped/failed");
            }
        }
    }

    let now = Timestamp::now();
    let drives = state.db.list_shared_drives(acct)?;
    for sd in drives {
        if !should_poll_shared_drive(&sd, now, false) {
            continue;
        }
        let feed = FeedId::SharedDrive(sd.drive_id.0.clone());
        match poll_feed_changes_into_db(state, provider, acct, &feed, None).await {
            Ok(had_changes) => {
                let _ = state.db.touch_shared_drive_poll(
                    acct,
                    &sd.drive_id,
                    Timestamp::now(),
                    had_changes,
                );
            }
            Err(e) if is_auth_revoked(&e) => return Err(e),
            Err(e) => {
                debug!(drive_id = %sd.drive_id.0, error = %e, "shared drive poll error");
            }
        }
    }
    Ok(())
}

async fn poll_feed_changes_into_db<R: RemoteProvider>(
    state: &AgentState,
    provider: &R,
    acct: &AccountId,
    feed: &FeedId,
    watcher: Option<&MacOsWatcher>,
) -> Result<bool> {
    let watcher_tok = watcher.map(|w| w.latest_event_id().to_string());
    let applied = poll_feed_changes(
        acct,
        feed,
        watcher_tok.as_deref(),
        Some(&state.echo),
        Timestamp::now(),
        &state.db,
        provider,
    )
    .await?;
    Ok(applied > 0)
}

async fn build_status_dto(state: &Arc<AgentState>) -> Result<ProfileStatusDto> {
    let last_sync_pst = state.last_sync.lock().await.map(format_pst);
    let st = state.clone();
    tokio::task::spawn_blocking(move || -> Result<ProfileStatusDto> {
        let cfg = load_cfg(&st)?;
        let (open_conflicts, held_count, pending_safety_holds, disambiguated_count) =
            if let Some(acct) = &cfg.account_id {
                (
                    st.db.count_open_conflicts(acct)?,
                    st.db.count_held_items(acct)?,
                    st.db.count_safety_holds(acct, Some("pending"))?,
                    st.db.count_disambiguated_synced_nodes(acct)?,
                )
            } else {
                (0, 0, 0, 0)
            };
        let cond = st.host.conditions();
        let (sync_phase_code, sync_phase) = if st.controller.is_paused() {
            (None, None)
        } else {
            match st.sync_phase.lock().ok().and_then(|g| *g) {
                Some((code, text)) => (Some(code.to_string()), Some(text.to_string())),
                None => (None, None),
            }
        };
        Ok(ProfileStatusDto {
            profile_id: st.profile_id.to_string(),
            account_email: cfg.account_email,
            sync_root: cfg.sync_root.map(|p| p.display().to_string()),
            sync_mode: cfg.sync_mode,
            paused: st.controller.is_paused(),
            pause_reason: cfg.pause_reason.filter(|_| st.controller.is_paused()),
            last_sync_pst,
            queue: {
                let mut q = st.controller.snapshot();
                (q.quota_used_percent, q.rate_limited_secs) = st.provider.governor().status();
                q
            },
            open_conflicts,
            held_count,
            pending_safety_holds,
            disambiguated_count,
            pause_on_metered: cfg.pause_on_metered,
            network_online: cond.network_online,
            network_metered: cond.network_metered,
            on_battery: cond.on_battery,
            sync_phase,
            sync_phase_code,
            agent_version: Some(gdrox_ipc::VERSION.to_string()),
            agent_build: Some(gdrox_ipc::BUILD.to_string()),
        })
    })
    .await?
}

fn lookup_badge_state(state: &AgentState, rel_path: &str) -> Result<BadgeState> {
    if state.controller.is_paused() {
        return Ok(BadgeState::Paused);
    }
    let cfg = load_cfg(state)?;
    let Some(acct) = cfg.account_id.as_ref() else {
        return Ok(BadgeState::Unknown);
    };
    let Some(root) = cfg.sync_root.as_ref() else {
        return Ok(BadgeState::Unknown);
    };
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let rel = RelPath::new(
        rel_path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
    );
    if let Some(entry) = fs.stat(&rel)? {
        if entry
            .item_tag
            .as_ref()
            .map(|t| t.key == "detached")
            .unwrap_or(false)
        {
            return Ok(BadgeState::Detached);
        }
        if state
            .db
            .get_synced_node_by_local_id(acct, &entry.fingerprint.local_file_id)?
            .is_some()
        {
            return Ok(BadgeState::Synced);
        }
    }
    Ok(BadgeState::Unknown)
}

fn lookup_file_id_by_rel_path(state: &AgentState, rel_path: &str) -> Result<FileId> {
    let cfg = load_cfg(state)?;
    let acct = cfg.account_id.as_ref().context("account_id missing")?;
    let root = cfg.sync_root.as_ref().context("sync_root missing")?;
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let rel = RelPath::new(
        rel_path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
    );
    let entry = fs
        .stat(&rel)?
        .with_context(|| format!("file not found locally: {rel_path}"))?;
    state
        .db
        .get_synced_node_by_local_id(acct, &entry.fingerprint.local_file_id)?
        .map(|s| s.file_id)
        .with_context(|| format!("'{rel_path}' is not a synced Drive item"))
}

fn adaptive_poll_delay(
    base_poll_secs: u64,
    cond: &gdrox_core::HostConditions,
    last_activity_at: Instant,
    seq: u64,
) -> Duration {
    let base = if cond.on_battery {
        base_poll_secs.saturating_mul(4).clamp(60, 180)
    } else if last_activity_at.elapsed() < Duration::from_secs(120) {
        base_poll_secs
    } else {
        base_poll_secs.saturating_mul(2).clamp(30, 90)
    };
    // Deterministic small jitter (0..=20% of base) so multiple profiles don't synchronize.
    let jitter_max = (base / 5).max(1);
    let jitter = (seq.wrapping_mul(2654435761) >> 16) % (jitter_max + 1);
    Duration::from_secs(base + jitter)
}

fn lookup_drive_link(state: &AgentState, rel_path: &str) -> Result<String> {
    let file_id = lookup_file_id_by_rel_path(state, rel_path)?;
    let cfg = load_cfg(state)?;
    let acct = cfg.account_id.as_ref().context("account_id missing")?;
    let email = cfg.account_email.as_deref().filter(|s| !s.is_empty());
    if let Some(item) = state.db.get_remote_node(acct, &file_id)? {
        if let Some(kind) = StubKind::from_mime_type(&item.mime_type) {
            return Ok(kind.open_url_with_hints(
                &item.id,
                item.shortcut_target_id.as_ref(),
                email,
                item.resource_key.as_deref(),
            ));
        }
        return Ok(append_google_url_hints(
            &format!("https://drive.google.com/open?id={}", file_id.0),
            email,
            item.resource_key.as_deref(),
        ));
    }
    Ok(append_google_url_hints(
        &format!("https://drive.google.com/open?id={}", file_id.0),
        email,
        None,
    ))
}

/// Resolves the relative local path of a synced node via indexed point queries (`local_node` PK
/// lookup first, falling back to an O(depth) parent walk across `synced_node` / `remote_node`).
fn resolve_synced_rel_path_indexed(
    db: &StateDb,
    acct: &AccountId,
    root_folder_id: &FileId,
    node: &gdrox_core::db::SyncedNodeRow,
) -> Result<Option<RelPath>> {
    if let Some(local) = db.get_local_node_by_id(acct, &node.local_file_id)? {
        return Ok(Some(local.rel_path));
    }
    let mut segments = vec![node.agreed_local_name.clone()];
    let mut cur_parent = node.agreed_parent_file_id.clone();
    let mut visited = std::collections::HashSet::new();
    visited.insert(node.file_id.clone());
    for _ in 0..256 {
        let Some(pid) = cur_parent else {
            break;
        };
        if pid == *root_folder_id || !visited.insert(pid.clone()) {
            break;
        }
        if let Some(parent_synced) = db.get_synced_node(acct, &pid)? {
            segments.push(parent_synced.agreed_local_name);
            cur_parent = parent_synced.agreed_parent_file_id;
        } else if let Some(parent_remote) = db.get_remote_node(acct, &pid)? {
            segments.push(parent_remote.name);
            cur_parent = parent_remote.parent_id;
        } else {
            break;
        }
    }
    segments.reverse();
    Ok(Some(RelPath::new(segments)))
}

fn scan_local_cached(
    acct: &AccountId,
    db: &StateDb,
    fs: &MacOsLocalFs,
    info: &gdrox_core::RootInfo,
    mode: ScanMode<'_>,
) -> Result<Vec<gdrox_core::db::LocalNodeRow>> {
    let started = Instant::now();
    let out = scan_local_cached_into_db(acct, db, fs, info, Timestamp::now(), mode)?;
    debug!(
        entries = out.rows.len(),
        hashed = out.hashed,
        cached = out.cached,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "agent local scan complete"
    );
    Ok(out.rows)
}

fn compute_plan_cached(
    cfg: &ProfileConfig,
    acct: &AccountId,
    db: &StateDb,
    fs: &MacOsLocalFs,
    root_folder_id: &FileId,
    info: &gdrox_core::RootInfo,
    mode: ScanMode<'_>,
) -> Result<(gdrox_core::SyncPlan, Vec<gdrox_core::db::LocalNodeRow>)> {
    let local = scan_local_cached(acct, db, fs, info, mode)?;
    let baseline = local.clone();
    let state = TreeState {
        remote: db.list_remote_nodes(acct)?,
        local,
        synced: db.list_synced_nodes(acct)?,
        selection_rules: db.list_selection_rules(acct)?,
        detached_local_ids: db.list_detached_local_ids(acct)?,
        shared_drive_items: db.list_shared_drive_item_ids(acct)?,
    };
    let ctx = PlanContext {
        now: Timestamp::now(),
        device_name: gdrox_platform_macos::device_name(),
        account_email: cfg.account_email.clone().unwrap_or_default(),
        volume_rules: cfg.volume_rules(info.volume_rules.clone()),
        sync_mode: cfg.sync_mode,
        root_folder_id: root_folder_id.clone(),
    };
    Ok((plan(&ctx, &state), baseline))
}

fn open_db(profiles: &ProfileStore, profile_id: &ProfileId) -> Result<(StateDb, bool)> {
    let db_path = profiles.profile_dir(profile_id).join("state.db");
    Ok(StateDb::open_or_rebuild_union(&db_path)?)
}

fn load_cfg(state: &AgentState) -> Result<ProfileConfig> {
    state
        .profiles
        .load(&state.profile_id)?
        .with_context(|| format!("profile '{}' not found", state.profile_id))
}

static ACTIVE_TIMEZONE: OnceLock<RwLock<DisplayTimeZone>> = OnceLock::new();

fn active_timezone_lock() -> &'static RwLock<DisplayTimeZone> {
    ACTIVE_TIMEZONE.get_or_init(|| RwLock::new(resolve_timezone(None)))
}

fn current_timezone() -> DisplayTimeZone {
    active_timezone_lock()
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| resolve_timezone(None))
}

fn set_current_timezone(tz: DisplayTimeZone) {
    if let Ok(mut g) = active_timezone_lock().write() {
        *g = tz;
    }
}

fn format_pst(ts: Timestamp) -> String {
    current_timezone().format_timestamp(ts)
}

fn folder_node_to_dto(
    n: gdrox_core::FolderTreeNode,
    pending: &FolderPendingSnapshot,
) -> FolderTreeNodeDto {
    let direct_pending = pending
        .pending_by_folder
        .get(&n.folder_id)
        .copied()
        .unwrap_or(0);
    let direct_active = pending.active_folder_id.as_ref() == Some(&n.folder_id);
    let children: Vec<FolderTreeNodeDto> = n
        .children
        .into_iter()
        .map(|c| folder_node_to_dto(c, pending))
        .collect();
    let child_pending: u64 = children.iter().map(|c| c.pending_changes).sum();
    let child_active = children.iter().any(|c| c.active_syncing);
    FolderTreeNodeDto {
        folder_id: n.folder_id.0,
        name: n.name,
        total_files: n.total_files,
        total_bytes: n.total_bytes,
        rule: n.effective_rule.as_str().to_string(),
        has_explicit_rule: n.has_explicit_rule,
        pending_changes: direct_pending.saturating_add(child_pending),
        active_syncing: direct_active || child_active,
        children,
    }
}

struct ConfiguredTzTimer;
impl tracing_subscriber::fmt::time::FormatTime for ConfiguredTzTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(
            w,
            "{}",
            current_timezone().format_timestamp_millis(Timestamp::now())
        )
    }
}

type LogReload =
    tracing_subscriber::reload::Handle<tracing_subscriber::EnvFilter, tracing_subscriber::Registry>;

/// Swaps the log filter at runtime, so the app's Debug API Logging switch needs no restart (#196).
static LOG_RELOAD: std::sync::OnceLock<(LogReload, bool)> = std::sync::OnceLock::new();

fn log_filter(debug: bool) -> tracing_subscriber::EnvFilter {
    let lvl = if debug { "debug" } else { "info" };
    tracing_subscriber::EnvFilter::new(format!(
        "gdrox_agent={lvl},gdrox_drive={lvl},gdrox_core={lvl},gdrox_ipc={lvl}"
    ))
}

fn init_logging(debug_flag: bool) {
    use tracing_subscriber::prelude::*;
    let env_filter = if debug_flag {
        log_filter(true)
    } else {
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| log_filter(false))
    };
    let (filter, handle) = tracing_subscriber::reload::Layer::new(env_filter);
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_timer(ConfiguredTzTimer)
                .with_writer(std::io::stderr),
        )
        .init();
    let _ = LOG_RELOAD.set((handle, debug_flag));
}

/// Applies the profile's Debug API Logging setting. `--debug` on the command line always wins.
fn apply_debug_api_logging(enabled: bool) {
    if let Some((handle, forced)) = LOG_RELOAD.get() {
        let _ = handle.reload(log_filter(enabled || *forced));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdrox_core::{
        FolderTreeNode, HostConditions, LocalFileId, RemoteItem, RevisionId, VolumeRules,
    };
    use std::collections::HashMap;

    #[test]
    fn disk_size_sums_folder_contents_without_following_symlinks() {
        let dir = std::env::temp_dir().join(format!("gdrox-disk-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.bin"), vec![0u8; 1000]).unwrap();
        std::fs::write(dir.join("sub/b.bin"), vec![0u8; 500]).unwrap();
        let big = std::env::temp_dir().join(format!("gdrox-disk-size-big-{}", std::process::id()));
        std::fs::write(&big, vec![0u8; 100_000]).unwrap();
        std::os::unix::fs::symlink(&big, dir.join("link")).unwrap();

        let link_len = std::fs::symlink_metadata(dir.join("link")).unwrap().len();
        assert_eq!(disk_size(&dir), Some(1500 + link_len));
        assert_eq!(disk_size(&dir.join("a.bin")), Some(1000));
        assert_eq!(disk_size(&dir.join("missing")), None);

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_file(&big).unwrap();
    }

    /// #122: a revoked sign-in is found however deep it is wrapped (polling returns it inside
    /// `ExecError::Remote`, inside `anyhow` context).
    #[test]
    fn is_auth_revoked_sees_through_exec_error_and_context() {
        let polled = anyhow::Error::from(gdrox_core::ExecError::Remote(
            gdrox_core::RemoteError::AuthRevoked,
        ))
        .context("polling My Drive");
        assert!(is_auth_revoked(&polled));
        assert!(!is_disk_full(&polled));
        let other = anyhow::Error::from(gdrox_core::ExecError::Remote(
            gdrox_core::RemoteError::Transport("timeout".into()),
        ));
        assert!(!is_auth_revoked(&other));
    }

    /// #579: a relaunched agent reports the last completed sync, not "never synced".
    #[test]
    fn last_sync_is_read_back_from_the_database() {
        let db = StateDb::open_in_memory().unwrap();
        assert_eq!(stored_last_sync(&db), None);
        let at = Timestamp::from_second(1_800_000_000).unwrap();
        record_last_sync(&db, at).unwrap();
        assert_eq!(stored_last_sync(&db), Some(at));
    }

    #[test]
    fn is_disk_full_recognises_every_layer_and_nothing_else() {
        let download = anyhow::Error::from(gdrox_core::ExecError::Remote(
            gdrox_core::RemoteError::DiskFull,
        ));
        assert!(is_disk_full(&download));
        assert!(!is_auth_revoked(&download));
        let fs_err = anyhow::Error::from(gdrox_core::ExecError::Fs(gdrox_core::FsError::DiskFull));
        assert!(is_disk_full(&fs_err));
        let keychain = anyhow::Error::from(gdrox_core::RemoteError::Transport(
            "saving upload session secret: host error: keychain write error: UNIX[No space left on device]".into(),
        ));
        assert!(is_disk_full(&keychain));
        let sqlite = anyhow::anyhow!("database or disk is full").context("recording activity");
        assert!(is_disk_full(&sqlite));
        let other = anyhow::Error::from(gdrox_core::FsError::NotFound).context("probe");
        assert!(!is_disk_full(&other));
    }

    #[test]
    fn resolve_synced_rel_path_indexed_uses_local_pk_parent_walk_and_cycle_guard() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-agent-test".into());
        let root_id = FileId("root".into());
        let rules = VolumeRules::macos_apfs_default();

        // Seed parent folder in synced_node and a grandparent in remote_node.
        db.upsert_remote_node(
            &acct,
            &FeedId::MyDrive,
            &RemoteItem {
                id: FileId("grandparent".into()),
                parent_id: Some(root_id.clone()),
                name: "Projects".into(),
                mime_type: gdrox_core::FOLDER_MIME_TYPE.into(),
                size: None,
                sha256: None,
                md5: None,
                head_revision_id: None,
                version: None,
                trashed: false,
                created_time: None,
                modified_time: None,
                can_trash: true,
                can_edit: true,
                owned_by_me: true,
                resource_key: None,
                shortcut_target_id: None,
            },
            None,
        )
        .unwrap();

        let parent_synced = gdrox_core::db::SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId("parent".into()),
            local_file_id: LocalFileId(vec![1]),
            agreed_parent_file_id: Some(FileId("grandparent".into())),
            agreed_drive_name: "2026".into(),
            agreed_local_name: "2026".into(),
            name_key: gdrox_core::name_key("2026", &rules),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 0,
            mtime_nanos: 0,
        };
        db.upsert_synced_node(&parent_synced).unwrap();

        let child_synced = gdrox_core::db::SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId("leaf".into()),
            local_file_id: LocalFileId(vec![2]),
            agreed_parent_file_id: Some(FileId("parent".into())),
            agreed_drive_name: "spec.md".into(),
            agreed_local_name: "spec.md".into(),
            name_key: gdrox_core::name_key("spec.md", &rules),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: Some(RevisionId("r1".into())),
            size: 42,
            mtime_nanos: 1,
        };
        db.upsert_synced_node(&child_synced).unwrap();

        // 1. Without a local_node entry, walks synced_node -> remote_node up to root.
        let walked = resolve_synced_rel_path_indexed(&db, &acct, &root_id, &child_synced)
            .unwrap()
            .unwrap();
        assert_eq!(walked.to_string(), "Projects/2026/spec.md");

        // 2. Once local_node exists, resolves directly via indexed PK lookup.
        db.upsert_local_nodes_batch(&[gdrox_core::db::LocalNodeRow {
            account_id: acct.clone(),
            local_file_id: LocalFileId(vec![2]),
            volume_id: gdrox_core::VolumeId("vol-1".into()),
            parent_local_id: None,
            rel_path: RelPath::new(vec!["CustomPath".into(), "spec.md".into()]),
            disk_name: "spec.md".into(),
            name_key: gdrox_core::name_key("spec.md", &rules),
            kind: gdrox_core::EntryKind::File,
            size: 42,
            mtime_nanos: 1,
            sha256: None,
            md5: None,
            item_tag: None,
            last_scan_gen: 1,
            disappeared_at: None,
        }])
        .unwrap();
        let direct = resolve_synced_rel_path_indexed(&db, &acct, &root_id, &child_synced)
            .unwrap()
            .unwrap();
        assert_eq!(direct.to_string(), "CustomPath/spec.md");

        // 3. Self-referential parent chain terminates safely via visited cycle guard.
        let cyclic = gdrox_core::db::SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId("cyc-a".into()),
            local_file_id: LocalFileId(vec![99]),
            agreed_parent_file_id: Some(FileId("cyc-a".into())),
            agreed_drive_name: "loop.txt".into(),
            agreed_local_name: "loop.txt".into(),
            name_key: gdrox_core::name_key("loop.txt", &rules),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 0,
            mtime_nanos: 0,
        };
        let cyc_path = resolve_synced_rel_path_indexed(&db, &acct, &root_id, &cyclic)
            .unwrap()
            .unwrap();
        assert_eq!(cyc_path.to_string(), "loop.txt");
    }

    #[test]
    fn folder_node_to_dto_rolls_up_pending_counts_and_active_flag() {
        let tree = FolderTreeNode {
            folder_id: FileId("root-work".into()),
            name: "Work".into(),
            total_files: 12,
            total_bytes: 1200,
            effective_rule: gdrox_core::SelectionMode::Include,
            has_explicit_rule: true,
            children: vec![
                FolderTreeNode {
                    folder_id: FileId("sub-a".into()),
                    name: "Specs".into(),
                    total_files: 5,
                    total_bytes: 500,
                    effective_rule: gdrox_core::SelectionMode::Include,
                    has_explicit_rule: false,
                    children: vec![],
                },
                FolderTreeNode {
                    folder_id: FileId("sub-b".into()),
                    name: "Media".into(),
                    total_files: 7,
                    total_bytes: 700,
                    effective_rule: gdrox_core::SelectionMode::Include,
                    has_explicit_rule: false,
                    children: vec![],
                },
            ],
        };
        let mut pending_by_folder = HashMap::new();
        pending_by_folder.insert(FileId("root-work".into()), 1);
        pending_by_folder.insert(FileId("sub-a".into()), 4);
        pending_by_folder.insert(FileId("sub-b".into()), 2);
        let snap = FolderPendingSnapshot {
            pending_by_folder,
            active_folder_id: Some(FileId("sub-b".into())),
        };

        let dto = folder_node_to_dto(tree, &snap);
        assert_eq!(dto.pending_changes, 7);
        assert!(dto.active_syncing);
        assert_eq!(dto.children[0].pending_changes, 4);
        assert!(!dto.children[0].active_syncing);
        assert_eq!(dto.children[1].pending_changes, 2);
        assert!(dto.children[1].active_syncing);
    }

    #[test]
    fn adaptive_poll_delay_scales_on_battery_and_idle_with_bounded_jitter() {
        let recent = Instant::now();
        let ac_online = HostConditions {
            network_online: true,
            network_metered: false,
            on_battery: false,
        };
        let battery = HostConditions {
            network_online: true,
            network_metered: false,
            on_battery: true,
        };

        let d_active = adaptive_poll_delay(30, &ac_online, recent, 1);
        assert!(
            d_active >= Duration::from_secs(30) && d_active <= Duration::from_secs(36),
            "active AC delay must be in [30s, 36s], got {d_active:?}"
        );

        let d_battery = adaptive_poll_delay(30, &battery, recent, 1);
        assert!(
            d_battery >= Duration::from_secs(120) && d_battery <= Duration::from_secs(144),
            "battery delay must be in [120s, 144s], got {d_battery:?}"
        );
    }

    #[tokio::test]
    async fn unix_ipc_framing_verifies_same_uid_and_roundtrips_ok_and_error() {
        for (req, expect_ok) in [(Request::Ping, true), (Request::Status, false)] {
            let (mut client_stream, mut server_stream) = UnixStream::pair().unwrap();

            let server = tokio::spawn(async move {
                verify_peer_same_uid(&server_stream).unwrap();
                let (r, mut w) = server_stream.split();
                let mut reader = BufReader::new(r);
                let frame: gdrox_ipc::protocol::RequestEnvelope = read_frame(&mut reader)
                    .await
                    .unwrap()
                    .expect("expected request frame");
                let resp = match frame.request {
                    Request::Ping => ResponseEnvelope::ok(Response::Pong {
                        profile_id: "test".into(),
                    }),
                    _ => ResponseEnvelope::err("unsupported in unit test"),
                };
                write_frame(&mut w, &resp).await.unwrap();
            });

            let (cr, mut cw) = client_stream.split();
            let mut client_reader = BufReader::new(cr);
            write_frame(
                &mut cw,
                &gdrox_ipc::protocol::RequestEnvelope {
                    version: PROTOCOL_VERSION,
                    request: req,
                },
            )
            .await
            .unwrap();
            let env: ResponseEnvelope = read_frame(&mut client_reader)
                .await
                .unwrap()
                .expect("expected response frame");
            server.await.unwrap();

            assert_eq!(env.ok, expect_ok);
            if expect_ok {
                assert!(matches!(
                    env.payload,
                    Some(Response::Pong { ref profile_id }) if profile_id == "test"
                ));
            } else {
                assert_eq!(env.error.as_deref(), Some("unsupported in unit test"));
            }
        }
    }

    #[test]
    fn persisted_localized_messages_flow_from_db_through_agent_dtos() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-dto".into());
        let now = Timestamp::from_second(1_800_000_000).unwrap();

        let act_msg = LocalizedMessage::new("act_detail").with_arg("count", 2);
        db.record_activity_localized(
            &acct,
            now,
            "download_new",
            None,
            Some(&gdrox_core::RelPath::new(vec!["doc.txt".into()])),
            Some(12),
            "ok",
            Some("English detail"),
            Some(&act_msg),
        )
        .unwrap();
        db.record_activity(
            &acct,
            now,
            "upload_new",
            None,
            None,
            None,
            "ok",
            Some("Legacy"),
        )
        .unwrap();

        let hold_msg1 = LocalizedMessage::new("hold_reason_1").with_arg("count", 5);
        let hold_msg2 = LocalizedMessage::new("hold_reason_2").with_arg("count", 8);
        let hid = db
            .insert_safety_hold_localized(
                &acct,
                "local_to_remote",
                "Initial reason",
                5,
                50,
                r#"{"sample_paths":["a.txt"]}"#,
                now,
                Some(&hold_msg1),
            )
            .unwrap();
        db.update_safety_hold_contents_localized(
            hid,
            "Updated reason",
            8,
            80,
            r#"{"sample_paths":["b.txt"]}"#,
            Some(&hold_msg2),
        )
        .unwrap();
        db.insert_safety_hold(&acct, "remote_to_local", "Legacy hold", 1, 10, "{}", now)
            .unwrap();

        let held_msg = LocalizedMessage::new("held_reason").with_arg("folder", "Taxes");
        db.record_held_item(&gdrox_core::HeldItemRow {
            id: 0,
            account_id: acct.clone(),
            file_id: None,
            original_rel_path: gdrox_core::RelPath::new(vec!["Taxes".into(), "tmp~".into()]),
            held_path: "/nonexistent/holding/tmp".into(),
            reason: "Temp file".into(),
            reason_message: Some(held_msg.clone()),
            size_bytes: 9,
            held_at: now,
            expires_at: now + SignedDuration::from_hours(24),
            content_stamp: None,
        })
        .unwrap();
        db.record_held_item(&gdrox_core::HeldItemRow {
            id: 0,
            account_id: acct.clone(),
            file_id: None,
            original_rel_path: gdrox_core::RelPath::new(vec!["old.txt".into()]),
            held_path: "/nonexistent/holding/old".into(),
            reason: "replaced_version".into(),
            reason_message: None,
            size_bytes: 4,
            held_at: now,
            expires_at: now + SignedDuration::from_hours(24),
            content_stamp: None,
        })
        .unwrap();

        let activity_dtos: Vec<ActivityItemDto> = db
            .query_activity(&acct, None, None, None, 10)
            .unwrap()
            .into_iter()
            .map(activity_item_dto)
            .collect();
        let hold_dtos: Vec<SafetyHoldDto> = db
            .list_safety_holds(&acct, None)
            .unwrap()
            .into_iter()
            .map(|h| safety_hold_dto(h, Some(gdrox_core::SAMPLE_PATHS)))
            .collect();
        let held_dtos: Vec<HeldItemDto> = db
            .list_held_items(&acct)
            .unwrap()
            .into_iter()
            .map(held_item_dto)
            .collect();

        let act_env: ResponseEnvelope = serde_json::from_str(
            &serde_json::to_string(&ResponseEnvelope::ok(Response::ActivityLog {
                entries: activity_dtos,
            }))
            .unwrap(),
        )
        .unwrap();
        match act_env.payload {
            Some(Response::ActivityLog { entries }) => {
                assert_eq!(entries.len(), 2);
                assert!(
                    entries
                        .iter()
                        .any(|e| e.detail_message == Some(act_msg.clone()))
                );
                assert!(
                    entries.iter().any(
                        |e| e.detail_message.is_none() && e.detail.as_deref() == Some("Legacy")
                    )
                );
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let hold_env: ResponseEnvelope = serde_json::from_str(
            &serde_json::to_string(&ResponseEnvelope::ok(Response::SafetyHolds {
                holds: hold_dtos,
            }))
            .unwrap(),
        )
        .unwrap();
        match hold_env.payload {
            Some(Response::SafetyHolds { holds }) => {
                assert_eq!(holds.len(), 2);
                assert_eq!(holds[1].reason, "Updated reason");
                assert_eq!(holds[1].reason_message, Some(hold_msg2));
                assert_eq!(holds[0].reason, "Legacy hold");
                assert_eq!(holds[0].reason_message, None);
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let held_env: ResponseEnvelope = serde_json::from_str(
            &serde_json::to_string(&ResponseEnvelope::ok(Response::HoldingList {
                items: held_dtos,
            }))
            .unwrap(),
        )
        .unwrap();
        match held_env.payload {
            Some(Response::HoldingList { items }) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[1].reason_message, Some(held_msg));
                assert_eq!(items[0].reason, "replaced_version");
                assert_eq!(items[0].reason_message, None);
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }
}
