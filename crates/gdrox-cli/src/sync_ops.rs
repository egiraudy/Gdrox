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

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use gdrox_core::{
    AccountId, ConflictResolution, ExportType, FeedId, FileId, LocalFs, OpId, PlanContext,
    PlannedOp, ProfileConfig, ProfileId, ProfileSyncMode, RelPath, RemoteProvider, RootInfo,
    SafetyGate, SafetyHoldManifest, SelectionMode, StateDb, SyncController, SyncPlan,
    SyncPlanReport, TreeState, UncheckOutcome, build_folder_tree, compute_top_level_folder_sizes,
    delete_held_item, detach_folder, empty_holding, execute_plan, plan, poll_feed_changes,
    purge_expired_held_items, recheck_folder_preview, recover_on_launch, resolve_conflict,
    resolve_conflict_paths, resolve_folder_rel_path, resolve_timezone, restore_held_item,
    uncheck_folder,
};
use gdrox_drive::oauth::load_credentials;
use gdrox_drive::{DriveClient, DriveProvider, QuotaConfig, QuotaGovernor};
use gdrox_platform_macos::{
    MacOsHost, MacOsLocalFs, ProfileStore, ScanMode, scan_local_cached_into_db,
};
use tracing::debug;

pub fn open_profile_db(profiles: &ProfileStore, profile_id: &ProfileId) -> Result<StateDb> {
    let db_path = profiles.profile_dir(profile_id).join("state.db");
    StateDb::open(&db_path).with_context(|| format!("opening state db {}", db_path.display()))
}

pub fn build_drive_provider_with_limits(
    http: &reqwest::Client,
    host: &Arc<MacOsHost>,
    profile_id: &ProfileId,
    download_limit_kbps: Option<u64>,
    upload_limit_kbps: Option<u64>,
) -> Result<DriveProvider> {
    let Some(credentials) = load_credentials(host.as_ref(), profile_id)? else {
        bail!(
            "profile '{}' is not signed in; run `gdrox auth login --profile {}` first",
            profile_id,
            profile_id
        );
    };
    let client = Arc::new(DriveClient::new(
        http.clone(),
        host.clone(),
        profile_id.clone(),
        credentials,
    ));
    let quota_cfg = QuotaConfig {
        max_download_bytes_per_sec: download_limit_kbps.map(|k| k.saturating_mul(1024)),
        max_upload_bytes_per_sec: upload_limit_kbps.map(|k| k.saturating_mul(1024)),
        ..QuotaConfig::default()
    };
    let governor = Arc::new(QuotaGovernor::new(quota_cfg));
    Ok(DriveProvider::new(client, governor))
}

pub fn build_drive_provider(
    http: &reqwest::Client,
    host: &Arc<MacOsHost>,
    profile_id: &ProfileId,
    download_limit_kbps: Option<u64>,
) -> Result<DriveProvider> {
    build_drive_provider_with_limits(http, host, profile_id, download_limit_kbps, None)
}

pub fn handle_conflicts_list(profiles: &ProfileStore, cfg: &ProfileConfig) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile has no account_id")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let fs = cfg
        .sync_root
        .as_ref()
        .map(|r| MacOsLocalFs::with_internal_dirs(r.clone()))
        .transpose()?;
    let conflicts = db.list_conflicts(acct, None)?;
    if conflicts.is_empty() {
        println!("No conflicts recorded for profile '{}'.", cfg.profile_id);
        return Ok(());
    }
    println!("Conflicts ({}):", conflicts.len());
    for c in conflicts {
        let (orig, copy) = if let Some(ref local_fs) = fs {
            match resolve_conflict_paths(acct, &c, &db, local_fs) {
                Ok(p) => (
                    p.original_path
                        .map(|x| x.to_string())
                        .unwrap_or_else(|| "-".into()),
                    p.conflicted_copy_path
                        .map(|x| x.to_string())
                        .unwrap_or_else(|| "-".into()),
                ),
                Err(_) => ("-".into(), "-".into()),
            }
        } else {
            ("-".into(), "-".into())
        };
        println!(
            "  #{} [{}] {}  detected={}  orig={}  copy={}",
            c.id,
            c.status,
            c.kind,
            format_ts(c.detected_at, cfg.timezone.as_deref()),
            orig,
            copy
        );
    }
    Ok(())
}

pub async fn handle_conflicts_resolve(
    provider: &DriveProvider,
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
    id: i64,
    resolution_str: &str,
) -> Result<()> {
    let res = ConflictResolution::parse(resolution_str).with_context(|| {
        format!(
            "unsupported resolution '{resolution_str}'; use keep-both, keep-remote, or keep-local"
        )
    })?;
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile has no account_id")?;
    let root = cfg
        .sync_root
        .as_ref()
        .context("profile has no sync_root configured")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let msg = resolve_conflict(
        acct,
        id,
        res,
        cfg.sync_mode,
        gdrox_core::SafetyPreconditions::default(),
        Utc::now(),
        &db,
        &fs,
        provider,
    )
    .await?;
    println!("{msg}");
    Ok(())
}

/// Fetches a full remote index (`start_token` BEFORE flat `files.list`) and persists into `StateDb`.
pub async fn refresh_remote_index(
    provider: &DriveProvider,
    db: &StateDb,
    account_id: &AccountId,
) -> Result<(FileId, usize)> {
    let root_id = provider
        .resolve_my_drive_root_id()
        .await
        .context("resolving My Drive root ID")?;

    // Invariant: ALWAYS fetch startPageToken BEFORE listing so nothing slips in between.
    let start_tok = provider
        .start_token(&FeedId::MyDrive)
        .await
        .context("fetching changes startPageToken")?;

    let listing_gen = Utc::now().timestamp();
    let mut page_tok = None;
    let mut total_items = 0usize;

    loop {
        let page = provider
            .list(&FeedId::MyDrive, page_tok.as_ref())
            .await
            .context("listing Drive files")?;
        if page.incomplete_search {
            bail!("Drive returned incompleteSearch=true; refusing partial listing");
        }
        total_items += db.upsert_remote_nodes_batch(
            account_id,
            &FeedId::MyDrive,
            &page.items,
            Some(listing_gen),
        )?;
        if let Some(next) = page.next_page_token {
            page_tok = Some(next);
        } else {
            break;
        }
    }

    db.save_cursor(account_id, &FeedId::MyDrive, &start_tok, None)?;
    Ok((root_id, total_items))
}

/// Pulls incremental Drive `changes.list` from the saved cursor for My Drive and all enabled
/// Shared Drives, delegating to [`gdrox_core::poll_feed_changes`] so CLI and agent share the
/// exact same change-feed and invalid-token rebuild behavior.
pub async fn poll_remote_changes(
    provider: &DriveProvider,
    db: &StateDb,
    account_id: &AccountId,
) -> Result<usize> {
    let mut applied = poll_feed_changes(
        account_id,
        &FeedId::MyDrive,
        None,
        None,
        Utc::now(),
        db,
        provider,
    )
    .await?;

    for sd in db.list_shared_drives(account_id)? {
        if !sd.enabled {
            continue;
        }
        let feed = FeedId::SharedDrive(sd.drive_id.0.clone());
        match poll_feed_changes(account_id, &feed, None, None, Utc::now(), db, provider).await {
            Ok(sd_applied) => {
                let _ = db.touch_shared_drive_poll(
                    account_id,
                    &sd.drive_id,
                    Utc::now(),
                    sd_applied > 0,
                );
                applied += sd_applied;
            }
            Err(e) => {
                eprintln!(
                    "Warning: Shared Drive '{}' ({}) poll failed: {e}",
                    sd.name, sd.drive_id.0
                );
            }
        }
    }

    Ok(applied)
}

/// Configures a profile's local directory (may be non-empty) and Drive folder selection,
/// forces `DryRunPendingReview` mode with sync paused, and, when `index_drive` is set, indexes
/// Drive and returns the initial diff report without writing. Without it only the folder is
/// saved (fast); the report is generated later by running this again with `index_drive`.
pub async fn configure_profile(
    provider: &DriveProvider,
    profiles: &ProfileStore,
    cfg: &mut ProfileConfig,
    root_path: &Path,
    include_folder_ids: &[String],
    exclude_folder_ids: &[String],
    index_drive: bool,
) -> Result<Option<SyncPlan>> {
    let account_id = cfg
        .account_id
        .clone()
        .context("profile has no verified account_id; re-run `gdrox auth login`")?;
    let email = cfg.account_email.clone().unwrap_or_default();

    if let Some((other, their_root)) = profiles.overlapping_root(&cfg.profile_id, root_path)? {
        anyhow::bail!(
            "{} overlaps the sync folder of account '{}' ({}); choose a folder outside it",
            root_path.display(),
            other.as_str(),
            their_root.display()
        );
    }
    let fs = MacOsLocalFs::with_internal_dirs(root_path.to_path_buf())?;
    let root_info = fs.probe(root_path).context("probing local sync root")?;
    fs.claim_or_verify_marker(&cfg.profile_id, &account_id)
        .context("claiming sync root marker")?;

    let db = open_profile_db(profiles, &cfg.profile_id)?;
    db.quick_check()?;

    // Discard any stale planned/staging journal ops from a prior configuration.
    for staging_path in db.discard_uninstalled_journal_ops(&account_id)? {
        let _ = std::fs::remove_file(staging_path);
    }

    // A new folder starts from scratch: files of the old folder missing here are not deletions.
    if cfg.sync_root.as_deref().is_some_and(|old| old != root_path) {
        db.reset_local_sync_state(&account_id)?;
    }

    // A (re)configured account never starts syncing on its own: the user resumes it.
    cfg.paused = true;
    cfg.sync_root = Some(root_path.to_path_buf());
    cfg.sync_mode = ProfileSyncMode::DryRunPendingReview;
    cfg.updated_at = Utc::now();

    if !index_drive {
        profiles.save(cfg)?;
        record_config_saved(cfg, &db, &account_id, &email, &root_info, root_path)?;
        return Ok(None);
    }

    // Pull full remote index & scan existing (possibly non-empty) local directory.
    let (root_folder_id, remote_count) = refresh_remote_index(provider, &db, &account_id).await?;
    cfg.root_folder_id = Some(root_folder_id.clone());
    println!("Indexed {remote_count} items from Google Drive.");

    // Save selective sync rules cleanly, only when the caller gives some, so regenerating the
    // report keeps the folders picked in the app.
    // If `--include` is provided, exclude `root_folder_id` itself so loose root files and
    // unselected (including future) top-level folders are never synced; only included folders
    // and their descendants are synced.
    if !include_folder_ids.is_empty() || !exclude_folder_ids.is_empty() {
        db.clear_selection_rules(&account_id)?;
    }
    if !include_folder_ids.is_empty() {
        let top_folders = provider.list_top_level_folders().await?;
        db.set_selection_rule(&account_id, &root_folder_id, SelectionMode::Exclude, None)?;
        for target in include_folder_ids {
            // Accept either an exact folder ID or a top-level folder name.
            let resolved_id = top_folders
                .iter()
                .find(|f| f.id.0 == *target || f.name == *target)
                .map(|f| f.id.clone())
                .unwrap_or_else(|| FileId(target.clone()));
            db.set_selection_rule(&account_id, &resolved_id, SelectionMode::Include, None)?;
        }
    }
    for ex in exclude_folder_ids {
        db.set_selection_rule(
            &account_id,
            &FileId(ex.clone()),
            SelectionMode::Exclude,
            None,
        )?;
    }

    let local_rows = scan_local_with_cache(&account_id, &db, &fs, &root_info)?;

    // Persist profile in DryRunPendingReview so ZERO writes occur before user review.
    profiles.save(cfg)?;
    record_config_saved(cfg, &db, &account_id, &email, &root_info, root_path)?;

    compute_plan_with_local(cfg, &db, root_folder_id, &root_info, local_rows).map(Some)
}

fn record_config_saved(
    cfg: &ProfileConfig,
    db: &StateDb,
    account_id: &AccountId,
    email: &str,
    root_info: &RootInfo,
    root_path: &Path,
) -> Result<()> {
    db.set_profile_meta(
        account_id,
        email,
        cfg.sync_mode,
        cfg.paused,
        Some(&root_info.volume_id),
        Some(&root_info.root_file_id),
    )?;
    db.record_activity(
        account_id,
        Utc::now(),
        "config_saved",
        None,
        None,
        None,
        "dry_run_pending_review",
        Some(&format!("root={}", root_path.display())),
    )?;
    Ok(())
}

fn scan_local_with_cache(
    account_id: &AccountId,
    db: &StateDb,
    fs: &MacOsLocalFs,
    root_info: &RootInfo,
) -> Result<Vec<gdrox_core::db::LocalNodeRow>> {
    let started = Instant::now();
    let out = scan_local_cached_into_db(account_id, db, fs, root_info, Utc::now(), ScanMode::Full)?;
    debug!(
        entries = out.rows.len(),
        hashed = out.hashed,
        cached = out.cached,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "local scan complete"
    );
    Ok(out.rows)
}

pub fn compute_plan(
    cfg: &ProfileConfig,
    db: &StateDb,
    fs: &MacOsLocalFs,
    root_folder_id: FileId,
    root_info: &RootInfo,
) -> Result<SyncPlan> {
    let account_id = cfg
        .account_id
        .clone()
        .context("profile missing account_id")?;
    let local_rows = scan_local_with_cache(&account_id, db, fs, root_info)?;
    compute_plan_with_local(cfg, db, root_folder_id, root_info, local_rows)
}

fn compute_plan_with_local(
    cfg: &ProfileConfig,
    db: &StateDb,
    root_folder_id: FileId,
    root_info: &RootInfo,
    local_rows: Vec<gdrox_core::db::LocalNodeRow>,
) -> Result<SyncPlan> {
    let started = Instant::now();
    let account_id = cfg
        .account_id
        .clone()
        .context("profile missing account_id")?;
    let email = cfg.account_email.clone().unwrap_or_default();

    let state = TreeState {
        remote: db.list_remote_nodes(&account_id)?,
        local: local_rows,
        synced: db.list_synced_nodes(&account_id)?,
        selection_rules: db.list_selection_rules(&account_id)?,
    };

    let ctx = PlanContext {
        now: Utc::now(),
        device_name: gdrox_platform_macos::device_name(),
        account_email: email,
        volume_rules: root_info.volume_rules.clone(),
        sync_mode: cfg.sync_mode,
        root_folder_id,
    };

    let result = plan(&ctx, &state);
    debug!(
        remote_nodes = state.remote.len(),
        local_nodes = state.local.len(),
        synced_nodes = state.synced.len(),
        planned_ops = result.ops.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "plan complete"
    );
    Ok(result)
}

pub async fn run_read_only_sync_once(
    provider: &DriveProvider,
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
) -> Result<()> {
    if cfg.paused {
        println!(
            "Profile '{}' is paused. Run `gdrox resume --profile {}` to continue.",
            cfg.profile_id, cfg.profile_id
        );
        return Ok(());
    }
    if matches!(
        cfg.sync_mode,
        ProfileSyncMode::Unconfigured | ProfileSyncMode::DryRunPendingReview
    ) {
        bail!(
            "profile '{}' is in {:?} mode; review `gdrox report --profile {}` and run `gdrox approve --profile {}` first",
            cfg.profile_id,
            cfg.sync_mode,
            cfg.profile_id,
            cfg.profile_id
        );
    }

    let root_path = cfg
        .sync_root
        .as_ref()
        .context("profile has no sync_root configured")?;
    let account_id = cfg
        .account_id
        .clone()
        .context("profile missing account_id")?;
    let email = cfg.account_email.clone().unwrap_or_default();

    let fs = MacOsLocalFs::with_internal_dirs(root_path.clone())?;
    let root_info = fs.probe(root_path)?;
    fs.claim_or_verify_marker(&cfg.profile_id, &account_id)?;

    let db = open_profile_db(profiles, &cfg.profile_id)?;
    db.quick_check()?;
    db.prune_expired_activity(Utc::now())?;

    let root_folder_id = match cfg.root_folder_id.clone() {
        Some(id) => id,
        None => provider.resolve_my_drive_root_id().await?,
    };
    let ctx = PlanContext {
        now: Utc::now(),
        device_name: gdrox_platform_macos::device_name(),
        account_email: email,
        volume_rules: root_info.volume_rules.clone(),
        sync_mode: cfg.sync_mode,
        root_folder_id: root_folder_id.clone(),
    };

    // Crash recovery on launch before any new planning.
    let recovered = recover_on_launch(&ctx, &account_id, &db, &fs, provider).await?;
    if recovered > 0 {
        println!("Recovered {recovered} unfinished journaled operation(s) from previous run.");
    }

    let changed = poll_remote_changes(provider, &db, &account_id).await?;
    println!("Applied {changed} remote metadata change(s).");

    let sync_plan = compute_plan(cfg, &db, &fs, root_folder_id, &root_info)?;
    let exec_started = Instant::now();
    let ctrl = SyncController::new();
    let summary = execute_plan(
        &ctx,
        &account_id,
        &sync_plan,
        &db,
        &fs,
        provider,
        &ctrl,
        None,
    )
    .await?;
    debug!(
        completed = summary.completed_ops,
        deferred = summary.deferred_ops,
        elapsed_ms = exec_started.elapsed().as_millis() as u64,
        "execute complete"
    );

    let expired_purged = purge_expired_held_items(&account_id, cfg.paused, Utc::now(), &db, &fs)?;
    db.set_clean_shutdown(true)?;
    println!(
        "Sync pass complete: completed={}, deferred={}, conflicts={}, expired_holding_purged={}",
        summary.completed_ops, summary.deferred_ops, summary.conflicts_recorded, expired_purged
    );
    if let Some(hold_id) = summary.safety_hold_id {
        println!(
            "WARNING: Safety Gate held {} local deletion(s) as hold #{hold_id} (non-destructive sync continued).\n\
             Run `gdrox safety list --profile {}` to review, approve, or restore.",
            summary.safety_held_deletes, cfg.profile_id
        );
    }
    Ok(())
}

pub async fn print_folders_with_sizes(
    provider: &DriveProvider,
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let root_id = provider.resolve_my_drive_root_id().await?;
    let remote = db.list_remote_nodes(acct)?;
    if remote.is_empty() {
        println!("No cached Drive metadata yet. Run `gdrox config` first or omit `--sizes`.");
        return Ok(());
    }
    let rules = db.list_selection_rules(acct)?;
    let summaries = compute_top_level_folder_sizes(&remote, &root_id, &rules);
    println!(
        "Top-level folders from cached metadata ({}):",
        summaries.len()
    );
    println!(
        "  {:<36}  {:<10}  {:>8}  {:>10}  NAME",
        "FOLDER ID", "RULE", "FILES", "SIZE"
    );
    for s in summaries {
        println!(
            "  {:<36}  {:<10}  {:>8}  {:>10}  {}",
            s.folder_id.0,
            s.effective_rule.as_str(),
            s.total_files,
            format_bytes(s.total_bytes),
            s.name
        );
    }
    Ok(())
}

pub async fn print_folder_tree(
    provider: &DriveProvider,
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
    max_depth: Option<usize>,
) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let root_id = provider.resolve_my_drive_root_id().await?;
    let remote = db.list_remote_nodes(acct)?;
    if remote.is_empty() {
        println!("No cached Drive metadata yet. Run `gdrox config` first.");
        return Ok(());
    }
    let rules = db.list_selection_rules(acct)?;
    let root_rule = rules
        .get(&root_id)
        .copied()
        .unwrap_or(SelectionMode::Include);
    let nodes = build_folder_tree(&remote, &root_id, &rules);
    println!("My Drive [{}] (* = explicit rule)", root_rule.as_str());
    print_tree_nodes(&nodes, "", 1, max_depth);
    Ok(())
}

fn print_tree_nodes(
    nodes: &[gdrox_core::FolderTreeNode],
    prefix: &str,
    depth: usize,
    max_depth: Option<usize>,
) {
    let len = nodes.len();
    for (idx, n) in nodes.iter().enumerate() {
        let is_last = idx + 1 == len;
        let branch = if is_last { "└── " } else { "├── " };
        let marker = if n.has_explicit_rule { "*" } else { "" };
        println!(
            "{prefix}{branch}{}  [{}{marker}]  ({} files, {})  id={}",
            n.name,
            n.effective_rule.as_str(),
            n.total_files,
            format_bytes(n.total_bytes),
            n.folder_id.0
        );
        let can_descend = max_depth.map(|m| depth < m).unwrap_or(true);
        if can_descend && !n.children.is_empty() {
            let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
            print_tree_nodes(&n.children, &next_prefix, depth + 1, max_depth);
        }
    }
}

pub async fn handle_select_action(
    provider: &DriveProvider,
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
    action: &str,
    folder_target: &str,
    apply_include: bool,
) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let root = cfg
        .sync_root
        .as_ref()
        .context("profile has no sync_root configured")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let info = fs.probe(root)?;

    let remote = db.list_remote_nodes(acct)?;
    let synced = db.list_synced_nodes(acct)?;
    let root_id = provider.resolve_my_drive_root_id().await?;
    let folder = remote
        .iter()
        .find(|r| r.id.0 == folder_target || r.name == folder_target)
        .with_context(|| format!("folder '{folder_target}' not found in cached Drive metadata"))?;
    let rel_path = resolve_folder_rel_path(&remote, &synced, &root_id, &folder.id)
        .unwrap_or_else(|| RelPath::new(vec![folder.name.clone()]));
    let now = Utc::now();

    match action {
        "exclude" => match uncheck_folder(acct, &folder.id, &rel_path, now, &db, &fs, None)? {
            UncheckOutcome::ExcludedAndPurged { purged_items } => {
                println!(
                    "Excluded '{}' ({}) and cleanly removed {} local item(s). Drive copy untouched.",
                    folder.name, folder.id.0, purged_items
                );
            }
            UncheckOutcome::ExcludedAlreadyAbsent => {
                println!(
                    "Excluded '{}' ({}) (no local copy was present).",
                    folder.name, folder.id.0
                );
            }
            UncheckOutcome::ExcludedAndKeptInHolding { changed_paths } => {
                println!(
                    "Excluded '{}' ({}). These changed during the exclude, so the local folder was moved to Holding instead of being deleted:",
                    folder.name, folder.id.0
                );
                for p in changed_paths {
                    println!("  - {p}");
                }
            }
            UncheckOutcome::BlockedDirty { dirty_paths } => {
                println!(
                    "Cannot exclude '{}': local dirty/unsynced files exist (kept safely on disk):",
                    folder.name
                );
                for p in dirty_paths {
                    println!("  - {p}");
                }
                println!(
                    "Use `gdrox select detach {} --profile {}` to stop syncing while keeping local files.",
                    folder.id.0, cfg.profile_id
                );
            }
        },
        "detach" => {
            let out = detach_folder(&cfg.profile_id, acct, &folder.id, &rel_path, now, &db, &fs)?;
            if let Some(tag) = out.tag_value {
                println!(
                    "Detached '{}' ({}) at {}: kept all local copies in place, stopped syncing, tagged with com.gdrox.detached={}.",
                    folder.name, out.folder_id.0, out.rel_path, tag
                );
            } else {
                eprintln!(
                    "Warning: no local folder found at '{}' — marked '{}' ({}) as detached (stopped syncing).",
                    out.rel_path, folder.name, out.folder_id.0
                );
            }
        }
        "include" => {
            let local_rows = scan_local_with_cache(acct, &db, &fs, &info)?;
            let ctx = PlanContext {
                now,
                device_name: gdrox_platform_macos::device_name(),
                account_email: cfg.account_email.clone().unwrap_or_default(),
                volume_rules: info.volume_rules,
                sync_mode: ProfileSyncMode::DryRunPendingReview,
                root_folder_id: root_id.clone(),
            };
            let preview = recheck_folder_preview(&ctx, acct, &folder.id, local_rows, &db)?;
            print_plan_report(&preview, 30);
            if apply_include {
                gdrox_core::check_selection_fits(
                    acct,
                    &root_id,
                    &[gdrox_core::FolderSelectionChange {
                        folder_id: folder.id.clone(),
                        mode: gdrox_core::FolderSelectionChangeMode::Include,
                    }],
                    &db,
                    &fs,
                )?;
                db.set_selection_rule(acct, &folder.id, SelectionMode::Include, None)?;
                db.record_activity(
                    acct,
                    now,
                    "selective_include",
                    Some(&folder.id),
                    Some(&rel_path),
                    None,
                    "ok",
                    Some("folder included via union merge"),
                )?;
                println!(
                    "\nApplied SelectionMode::Include for '{}' ({}). Run `gdrox sync --profile {}` to sync.",
                    folder.name, folder.id.0, cfg.profile_id
                );
            } else {
                println!(
                    "\nPreview only (no changes made). Re-run with `--apply` to include '{}'.",
                    folder.name
                );
            }
        }
        "inherit" => {
            db.delete_selection_rule(acct, &folder.id)?;
            db.record_activity(
                acct,
                now,
                "selective_inherit",
                Some(&folder.id),
                Some(&rel_path),
                None,
                "ok",
                Some("cleared explicit rule; inheriting from parent"),
            )?;
            println!(
                "Cleared explicit selection rule for '{}' ({}); now inherits from parent.",
                folder.name, folder.id.0
            );
        }
        other => bail!("unknown select action '{other}'"),
    }
    Ok(())
}

pub fn handle_holding_list(profiles: &ProfileStore, cfg: &ProfileConfig) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let items = db.list_held_items(acct)?;
    if items.is_empty() {
        println!("Holding area is empty.");
        return Ok(());
    }
    println!("=== 30-Day Local Holding Area ({}) ===", items.len());
    for h in items {
        println!(
            "  #{:<5} {:>10}  held={}  expires={}  reason={}  path={}",
            h.id,
            format_bytes(h.size_bytes),
            format_ts(h.held_at, cfg.timezone.as_deref()),
            format_ts(h.expires_at, cfg.timezone.as_deref()),
            h.reason,
            h.original_rel_path
        );
    }
    Ok(())
}

pub fn handle_holding_restore(
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
    held_id: i64,
) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let root = cfg
        .sync_root
        .as_ref()
        .context("profile has no sync_root configured")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let restored_rel = restore_held_item(acct, held_id, Utc::now(), 255, &db, &fs)?;
    println!("Restored held item #{held_id} to {}", restored_rel);
    Ok(())
}

pub fn handle_holding_delete(
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
    held_id: i64,
) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let root = cfg
        .sync_root
        .as_ref()
        .context("profile has no sync_root configured")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let deleted = delete_held_item(acct, held_id, Utc::now(), &db, &fs)?;
    println!(
        "Permanently deleted held item #{held_id} ({}).",
        deleted.original_rel_path
    );
    Ok(())
}

pub fn handle_holding_empty(profiles: &ProfileStore, cfg: &ProfileConfig) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let root = cfg
        .sync_root
        .as_ref()
        .context("profile has no sync_root configured")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let fs = MacOsLocalFs::with_internal_dirs(root.clone())?;
    let items = empty_holding(acct, Utc::now(), &db, &fs)?;
    println!("Emptied holding: permanently deleted {items} item(s).");
    Ok(())
}

pub fn handle_safety_list(profiles: &ProfileStore, cfg: &ProfileConfig) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    let holds = db.list_safety_holds(acct, None)?;
    if holds.is_empty() {
        println!("No safety-gate holds recorded.");
        return Ok(());
    }
    println!("=== Safety Gate Holds ===");
    for h in holds {
        println!(
            "  #{:<4} [{:<8}] dir={}  items={}  size={}  created={}  reason={}",
            h.id,
            h.status,
            h.direction,
            h.item_count,
            format_bytes(h.total_bytes),
            format_ts(h.created_at, cfg.timezone.as_deref()),
            h.reason
        );
        if let Ok(manifest) = serde_json::from_str::<SafetyHoldManifest>(&h.manifest_json) {
            for sample in manifest.sample_paths.iter().take(5) {
                println!("         - {sample}");
            }
        }
    }
    Ok(())
}

pub fn handle_safety_decision(
    profiles: &ProfileStore,
    cfg: &ProfileConfig,
    hold_id: i64,
    approve: bool,
) -> Result<()> {
    let acct = cfg
        .account_id
        .as_ref()
        .context("profile missing account_id")?;
    let db = open_profile_db(profiles, &cfg.profile_id)?;
    if approve {
        SafetyGate::approve_hold(&db, acct, hold_id, Utc::now())?;
        println!(
            "Approved safety hold #{hold_id} for its exact manifest. Run `gdrox sync --profile {}` to proceed.",
            cfg.profile_id
        );
    } else {
        SafetyGate::restore_hold(&db, acct, hold_id, Utc::now())?;
        println!("Rejected safety hold #{hold_id}; files will be kept.");
    }
    Ok(())
}

pub async fn handle_export_offline_copy(
    provider: &DriveProvider,
    cfg: &ProfileConfig,
    file_id: &str,
    format: &str,
    out_path: &Path,
) -> Result<()> {
    let kind = match format.to_lowercase().as_str() {
        "pdf" => ExportType::Pdf,
        "docx" => ExportType::Docx,
        "xlsx" => ExportType::Xlsx,
        "pptx" => ExportType::Pptx,
        other => bail!("unsupported export format '{other}' (use pdf, docx, xlsx, or pptx)"),
    };

    if let Some(root) = &cfg.sync_root
        && out_path.starts_with(root)
    {
        println!(
            "Note: destination {} is inside your sync root; an exported copy never updates the original Google Doc.",
            out_path.display()
        );
    }

    let parent_dir = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent_dir)?;
    let staging_dir = parent_dir.join(".gdrox-export-tmp");
    let fs = MacOsLocalFs::new(
        parent_dir.to_path_buf(),
        staging_dir.clone(),
        staging_dir.clone(),
    )?;
    let staged = fs.open_staging(OpId(Utc::now().timestamp_millis() as u64))?;
    let bytes = provider
        .export(&FileId(file_id.into()), kind, &fs, &staged)
        .await
        .context("Drive export failed (note: files.export caps output at 10 MB)")?;
    std::fs::rename(&staged.path, out_path)?;
    let _ = std::fs::remove_dir(&staging_dir);
    println!(
        "Saved offline copy ({}) to {} (exports are one-time snapshots; comments/history are not preserved).",
        format_bytes(bytes),
        out_path.display()
    );
    Ok(())
}

pub fn print_plan_report_summary(r: &SyncPlanReport) {
    println!("=== Gdrox Dry-Run Synchronization Plan Report ===");
    println!("  Adopt existing identical files/dirs: {}", r.adopt_count);
    println!(
        "  Download from Drive:                 {} items ({})",
        r.download_count,
        format_bytes(r.download_bytes)
    );
    println!(
        "  Local-only (pending Write Mode):     {} items ({})",
        r.upload_count,
        format_bytes(r.upload_bytes)
    );
    println!(
        "  Initial conflicts (both preserved):  {}",
        r.conflict_count
    );
    println!(
        "  Name disambiguations:                {}",
        r.disambiguation_count
    );
    println!("  Ignored / skipped items:             {}", r.skipped_count);
}

pub fn print_plan_report(plan: &SyncPlan, sample_limit: usize) {
    print_plan_report_summary(&plan.report);

    if !plan.ops.is_empty() && sample_limit > 0 {
        println!("\nPlanned actions (showing up to {sample_limit}):");
        for op in plan.ops.iter().take(sample_limit) {
            match op {
                PlannedOp::AdoptDir { rel_path, .. } => println!("  [ADOPT DIR]  {rel_path}"),
                PlannedOp::AdoptFile { rel_path, size, .. } => {
                    println!("  [ADOPT]      {rel_path} ({})", format_bytes(*size))
                }
                PlannedOp::CreateLocalDir { rel_path, .. } => println!("  [MKDIR]      {rel_path}"),
                PlannedOp::WriteLocalStub { rel_path, .. } => println!("  [STUB]       {rel_path}"),
                PlannedOp::DownloadNew { rel_path, size, .. } => {
                    println!("  [DOWNLOAD]   {rel_path} ({})", format_bytes(*size))
                }
                PlannedOp::DownloadReplace { rel_path, size, .. } => {
                    println!("  [UPDATE]     {rel_path} ({})", format_bytes(*size))
                }
                PlannedOp::ResolveInitialConflict {
                    rel_path,
                    conflicted_copy_path,
                    ..
                } => println!("  [CONFLICT]   {rel_path} (local kept as {conflicted_copy_path})"),
                PlannedOp::RenameLocal { from, to, .. } => {
                    println!("  [RENAME]     {from} -> {to}")
                }
                PlannedOp::HoldLocal { rel_path, .. } => {
                    println!("  [HOLD 30d]   {rel_path}")
                }
                PlannedOp::TrashRemote { rel_path, .. } => {
                    println!("  [TRASH REM*] {rel_path} (move to Google Drive Trash)")
                }
                PlannedOp::CreateRemoteDir { rel_path, .. } => {
                    println!("  [MKDIR REM*] {rel_path}")
                }
                PlannedOp::UploadNew { rel_path, size, .. } => {
                    println!("  [UPLOAD*]    {rel_path} ({})", format_bytes(*size))
                }
                PlannedOp::UploadUpdate { rel_path, size, .. } => {
                    println!("  [UP-EDIT*]   {rel_path} ({})", format_bytes(*size))
                }
                PlannedOp::MoveOrRenameRemote {
                    rel_path,
                    old_drive_name,
                    new_drive_name,
                    ..
                } => {
                    println!("  [MV REM*]    {rel_path} ({old_drive_name} -> {new_drive_name})")
                }
                PlannedOp::ResolveEditConflict {
                    rel_path,
                    conflicted_copy_path,
                    ..
                } => println!(
                    "  [CONFLICT]   {rel_path} (both edited; local kept as {conflicted_copy_path})"
                ),
                PlannedOp::ResolveEditVsDelete { rel_path, .. } => {
                    println!("  [EDIT>DEL*]  {rel_path} (local edit wins over remote delete)")
                }
                PlannedOp::SkipSymlink { rel_path } => println!("  [SKIP LINK]  {rel_path}"),
                PlannedOp::MergeIntoExcluded {
                    rel_path,
                    same_name_files,
                    ..
                } => println!(
                    "  [MERGE]      {rel_path} (into excluded Drive folder; {same_name_files} same-name file(s))"
                ),
                PlannedOp::PruneOrphanSynced { file_id } => {
                    println!("  [PRUNE DB]   stale synced record {}", file_id.0)
                }
            }
        }
        if plan.ops.len() > sample_limit {
            println!(
                "  ... and {} more action(s).",
                plan.ops.len() - sample_limit
            );
        }
    }
}

pub fn print_activity_log(
    db: &StateDb,
    account_id: &AccountId,
    days: i64,
    action_filter: Option<&str>,
    limit: usize,
    timezone: Option<&str>,
) -> Result<()> {
    let since = Utc::now() - Duration::days(days.clamp(1, 45));
    let entries = db.query_activity(account_id, Some(since), action_filter, limit)?;
    if entries.is_empty() {
        println!("No journal entries found in the last {days} day(s).");
        return Ok(());
    }
    let tz = resolve_timezone(timezone);
    println!("=== Gdrox Sync Journal (last {days} days, max 45-day retention) ===");
    for e in entries {
        let path = e
            .rel_path
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "-".into());
        let size = e.bytes.map(format_bytes).unwrap_or_else(|| "-".into());
        let detail = e.detail.as_deref().unwrap_or("");
        println!(
            "{}  {:<18} {:<10} {:>10}  {}  {}",
            tz.format_timestamp(e.timestamp),
            e.action,
            e.outcome,
            size,
            path,
            detail
        );
    }
    Ok(())
}

pub fn format_ts(ts: DateTime<Utc>, timezone: Option<&str>) -> String {
    resolve_timezone(timezone).format_timestamp(ts)
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
