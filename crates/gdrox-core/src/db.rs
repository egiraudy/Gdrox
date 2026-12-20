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

//! SQLite state database in WAL mode with `synchronous=FULL` and `fullfsync=ON`.
//!
//! Holds the three sync trees (`remote_node`, `local_node`, `synced_node`), selective-sync
//! rules, conflicts, crash-recovery `op_journal`, change-feed `cursor`, 30-day `held_item`
//! inventory, 45-day user-facing `activity_log`, append-only `audit_log`, and persisted
//! safety-gate holds / delete ledgers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use crate::profile::ProfileSyncMode;
use crate::types::{
    AccountId, ActivityLogEntry, ChangeEntry, EntryKind, FeedId, FileId, LocalFileId,
    LocalizedMessage, PageToken, RelPath, RemoteItem, RevisionId, VolumeId,
};

pub const CURRENT_SCHEMA_VERSION: i64 = 4;

/// Idempotent additions applied on every open, so existing databases get them without a migration.
const ENSURE_EXTRAS: &str = "CREATE TABLE IF NOT EXISTS op_seq (id INTEGER PRIMARY KEY AUTOINCREMENT);
CREATE INDEX IF NOT EXISTS idx_synced_disambiguated ON synced_node(account_id) WHERE was_disambiguated != 0;
CREATE TABLE IF NOT EXISTS agent_timer (name TEXT PRIMARY KEY, last_run_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_safety_hold_status ON safety_hold(account_id, status);
CREATE INDEX IF NOT EXISTS idx_activity_ts ON activity_log(timestamp_unix);
CREATE INDEX IF NOT EXISTS idx_activity_file ON activity_log(account_id, file_id);";
pub const ACTIVITY_LOG_RETENTION_DAYS: i64 = 45;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("database integrity check failed: {0}")]
    Corrupt(String),
    #[error("backup failed before migration: {0}")]
    BackupFailed(String),
    #[error("invalid stored value: {0}")]
    InvalidData(String),
    #[error(
        "database schema version {0} is newer than this Gdrox understands ({CURRENT_SCHEMA_VERSION}); install the newer Gdrox again"
    )]
    NewerSchema(i64),
}

impl DbError {
    /// True only when the file itself is damaged. Busy, permission, disk-full or version errors
    /// must never trigger a rebuild: a fresh database loses selection rules, holds and conflicts.
    pub fn is_corruption(&self) -> bool {
        match self {
            Self::Corrupt(_) => true,
            Self::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    Include,
    Exclude,
    Detached,
}

impl SelectionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Include => "include",
            Self::Exclude => "exclude",
            Self::Detached => "detached",
        }
    }

    pub fn parse(s: &str) -> Result<Self, DbError> {
        match s {
            "include" => Ok(Self::Include),
            "exclude" => Ok(Self::Exclude),
            "detached" => Ok(Self::Detached),
            other => Err(DbError::InvalidData(format!("selection rule '{other}'"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNodeRow {
    pub account_id: AccountId,
    pub local_file_id: LocalFileId,
    pub volume_id: VolumeId,
    pub parent_local_id: Option<LocalFileId>,
    pub rel_path: RelPath,
    pub disk_name: String,
    pub name_key: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_nanos: i128,
    pub sha256: Option<String>,
    pub md5: Option<String>,
    pub item_tag: Option<String>,
    pub last_scan_gen: i64,
    pub disappeared_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedNodeRow {
    pub account_id: AccountId,
    pub file_id: FileId,
    pub local_file_id: LocalFileId,
    pub agreed_parent_file_id: Option<FileId>,
    pub agreed_drive_name: String,
    pub agreed_local_name: String,
    pub name_key: String,
    pub is_stub: bool,
    pub was_disambiguated: bool,
    pub content_sha256: Option<String>,
    pub content_md5: Option<String>,
    pub revision_id: Option<RevisionId>,
    pub size: u64,
    pub mtime_nanos: i128,
}

/// One adoption (`AdoptDir` / `AdoptFile`) entry committed together in a single SQLite transaction.
#[derive(Debug, Clone)]
pub struct AdoptionBatchItem {
    pub synced: SyncedNodeRow,
    pub action: &'static str,
    pub rel_path: RelPath,
    pub bytes: Option<u64>,
}

/// One locally created folder committed together in a single SQLite transaction after its parent
/// folder has been made durable.
#[derive(Debug, Clone)]
pub struct CreatedDirBatchItem {
    pub synced: SyncedNodeRow,
    pub rel_path: RelPath,
}

/// One finished download (`synced_node` upsert, `op_journal` removal, and `activity_log` row)
/// committed together in a single SQLite transaction after its affected folders are durable.
#[derive(Debug, Clone)]
pub struct DownloadCommitBatchItem {
    pub synced: SyncedNodeRow,
    pub op_id: i64,
    pub action: &'static str,
    pub rel_path: RelPath,
    pub size: u64,
    pub detail: Option<&'static str>,
    pub detail_message: Option<LocalizedMessage>,
}

/// Returns `true` when `next` differs from the previously persisted `LocalNodeRow` in any
/// semantically meaningful field (ignoring `last_scan_gen`), so incremental scans only write
/// changed/new rows to SQLite instead of rewriting the entire table on every single edit.
pub fn local_node_needs_upsert(prev: Option<&LocalNodeRow>, next: &LocalNodeRow) -> bool {
    let Some(p) = prev else {
        return true;
    };
    p.volume_id != next.volume_id
        || p.parent_local_id != next.parent_local_id
        || p.rel_path != next.rel_path
        || p.disk_name != next.disk_name
        || p.name_key != next.name_key
        || p.kind != next.kind
        || p.size != next.size
        || p.mtime_nanos != next.mtime_nanos
        || p.sha256 != next.sha256
        || p.md5 != next.md5
        || p.item_tag != next.item_tag
        || p.disappeared_at != next.disappeared_at
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpJournalRow {
    pub op_id: i64,
    pub account_id: AccountId,
    pub op_type: String,
    pub file_id: Option<FileId>,
    pub state: String,
    pub preconditions_json: String,
    pub reserved_file_id: Option<FileId>,
    /// Resumable upload session URI (#82); the column keeps its pre-#82 name `upload_session_key`.
    pub upload_session_uri: Option<String>,
    pub staging_path: Option<String>,
    pub updated_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldItemRow {
    pub id: i64,
    pub account_id: AccountId,
    pub file_id: Option<FileId>,
    pub original_rel_path: RelPath,
    pub held_path: String,
    pub reason: String,
    pub reason_message: Option<LocalizedMessage>,
    pub size_bytes: u64,
    pub held_at: Timestamp,
    pub expires_at: Timestamp,
    /// What the item held when it was held (`holding::held_stamp`), for holds made because the
    /// item was deleted on Drive. `None`: not watched for edits made in Holding.
    pub content_stamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictRow {
    pub id: i64,
    pub account_id: AccountId,
    pub file_id: FileId,
    pub conflicted_copy_file_id: Option<FileId>,
    pub conflicted_copy_local_id: Option<LocalFileId>,
    pub kind: String,
    pub base_revision: Option<RevisionId>,
    pub local_revision: Option<RevisionId>,
    pub remote_revision: Option<RevisionId>,
    pub detected_at: Timestamp,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDriveRow {
    pub account_id: AccountId,
    pub drive_id: FileId,
    pub name: String,
    pub enabled: bool,
    pub last_polled_at: Option<Timestamp>,
    pub last_activity_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyHoldRow {
    pub id: i64,
    pub account_id: AccountId,
    pub direction: String,
    pub reason: String,
    pub reason_message: Option<LocalizedMessage>,
    pub item_count: u64,
    pub total_bytes: u64,
    pub manifest_json: String,
    pub created_at: Timestamp,
    pub status: String,
}

pub struct StateDb {
    conn: Mutex<Connection>,
}

/// Renames a database and its `-wal`/`-shm` sidecars to `backup` (same suffixes), so a WAL
/// that SQLite didn't checkpoint stays readable with its database instead of being deleted.
fn move_db_aside(path: &Path, backup: &Path) -> Result<(), DbError> {
    for suffix in ["", "-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", path.display()));
        if from.exists() {
            let to = PathBuf::from(format!("{}{suffix}", backup.display()));
            std::fs::rename(&from, &to)
                .map_err(|e| DbError::BackupFailed(format!("{}: {e}", to.display())))?;
        }
    }
    Ok(())
}

impl StateDb {
    fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("StateDb mutex poisoned")
    }

    /// Opens (or creates) a profile state database on disk with full durability pragmas
    /// and backs up the database file before applying any schema migration.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let existed = path.exists();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| DbError::BackupFailed(format!("creating db dir: {e}")))?;
        }
        let conn = Connection::open(path)?;
        let mut db = Self {
            conn: Mutex::new(conn),
        };
        db.configure_pragmas()?;
        db.migrate_if_needed(if existed { Some(path) } else { None })?;
        Ok(db)
    }

    /// Opens an existing database and verifies it with `PRAGMA quick_check`. Only if the file is
    /// corrupt does it move the database and its `-wal`/`-shm` sidecars aside together
    /// (`<path>.corrupt.<ts>`, kept for recovery) and open a fresh database, returning
    /// `(db, true)` so the caller runs a union-mode rebuild with zero deletes. Every other error
    /// (busy, permissions, disk full, newer schema) is returned with the database untouched.
    pub fn open_or_rebuild_union(path: &Path) -> Result<(Self, bool), DbError> {
        let existed = path.exists();
        match Self::open(path).and_then(|db| db.quick_check().map(|()| db)) {
            Ok(db) => Ok((db, false)),
            Err(e) if existed && e.is_corruption() => {
                let ts = Timestamp::now().as_second();
                move_db_aside(path, &path.with_extension(format!("db.corrupt.{ts}")))?;
                let fresh = Self::open(path)?;
                Ok((fresh, true))
            }
            Err(e) => Err(e),
        }
    }

    /// Opens an in-memory SQLite database for deterministic simulation and unit tests.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        let mut db = Self {
            conn: Mutex::new(conn),
        };
        db.configure_pragmas()?;
        db.migrate_if_needed(None)?;
        Ok(db)
    }

    fn configure_pragmas(&self) -> Result<(), DbError> {
        self.lock_conn().execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA fullfsync = ON;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        Ok(())
    }

    pub fn quick_check(&self) -> Result<(), DbError> {
        let result: String = self
            .lock_conn()
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if result != "ok" {
            return Err(DbError::Corrupt(result));
        }
        Ok(())
    }

    fn migrate_if_needed(&mut self, disk_path: Option<&Path>) -> Result<(), DbError> {
        let conn = self.conn.get_mut().expect("StateDb mutex poisoned");
        let current_ver: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;

        if current_ver == CURRENT_SCHEMA_VERSION {
            conn.execute_batch(ENSURE_EXTRAS)?;
            return Ok(());
        }
        if current_ver > CURRENT_SCHEMA_VERSION {
            return Err(DbError::NewerSchema(current_ver));
        }

        if current_ver > 0
            && let Some(path) = disk_path
        {
            // VACUUM INTO writes a consistent copy that includes pages still in the WAL file.
            // Write to a temporary sibling and rename over any previous backup so a failed
            // VACUUM never destroys the last good backup.
            let backup_path = path.with_extension(format!("v{current_ver}.bak"));
            let tmp_backup_path = path.with_extension(format!("v{current_ver}.bak.tmp"));
            let backup_err = |e: &dyn std::fmt::Display| {
                DbError::BackupFailed(format!("{}: {e}", backup_path.display()))
            };
            if tmp_backup_path.exists() {
                std::fs::remove_file(&tmp_backup_path).map_err(|e| backup_err(&e))?;
            }
            let tmp_str = tmp_backup_path
                .to_str()
                .ok_or_else(|| backup_err(&"non-UTF-8 path"))?;
            if let Err(e) = conn.execute("VACUUM INTO ?1", [tmp_str]) {
                let _ = std::fs::remove_file(&tmp_backup_path);
                return Err(backup_err(&e));
            }
            std::fs::rename(&tmp_backup_path, &backup_path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp_backup_path);
                backup_err(&e)
            })?;
        }

        let tx = conn.transaction()?;
        const MIGRATIONS: [(i64, &str); 4] = [
            (1, SCHEMA_V1),
            (2, SCHEMA_V2),
            (3, SCHEMA_V3),
            (4, SCHEMA_V4),
        ];
        for (version, sql) in MIGRATIONS {
            if current_ver < version {
                tx.execute_batch(sql)?;
            }
        }
        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        tx.commit()?;
        conn.execute_batch(ENSURE_EXTRAS)?;
        Ok(())
    }

    pub fn set_profile_meta(
        &self,
        account_id: &AccountId,
        email: &str,
        sync_mode: ProfileSyncMode,
        paused: bool,
        root_volume_id: Option<&VolumeId>,
        root_file_id: Option<&LocalFileId>,
    ) -> Result<(), DbError> {
        let mode_str =
            serde_json::to_string(&sync_mode).map_err(|e| DbError::InvalidData(e.to_string()))?;
        self.lock_conn().execute(
            "INSERT INTO profile_meta (id, account_id, email, sync_mode, paused, root_volume_id, root_file_id, clean_shutdown)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, 0)
             ON CONFLICT(id) DO UPDATE SET
               account_id = excluded.account_id,
               email = excluded.email,
               sync_mode = excluded.sync_mode,
               paused = excluded.paused,
               root_volume_id = excluded.root_volume_id,
               root_file_id = excluded.root_file_id",
            params![
                account_id.0,
                email,
                mode_str,
                i64::from(paused),
                root_volume_id.map(|v| v.0.as_slice()),
                root_file_id.map(|v| v.0.as_slice()),
            ],
        )?;
        Ok(())
    }

    /// When a periodic job (`quick_check`, `full_reconcile`) last ran, so its schedule survives
    /// agent restarts.
    pub fn timer_last_run(&self, name: &str) -> Result<Option<Timestamp>, DbError> {
        let secs: Option<i64> = self
            .lock_conn()
            .query_row(
                "SELECT last_run_at FROM agent_timer WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        Ok(secs.and_then(|s| Timestamp::from_second(s).ok()))
    }

    pub fn set_timer_last_run(&self, name: &str, at: Timestamp) -> Result<(), DbError> {
        self.lock_conn().execute(
            "INSERT INTO agent_timer (name, last_run_at) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET last_run_at = excluded.last_run_at",
            params![name, at.as_second()],
        )?;
        Ok(())
    }

    pub fn set_clean_shutdown(&self, clean: bool) -> Result<(), DbError> {
        self.lock_conn().execute(
            "UPDATE profile_meta SET clean_shutdown = ?1 WHERE id = 1",
            params![i64::from(clean)],
        )?;
        Ok(())
    }

    pub fn upsert_remote_node(
        &self,
        account_id: &AccountId,
        feed_id: &FeedId,
        item: &RemoteItem,
        full_listing_gen: Option<i64>,
    ) -> Result<(), DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(UPSERT_REMOTE_NODE_SQL)?;
        exec_upsert_remote_node(
            &mut stmt,
            account_id,
            &feed_key(feed_id),
            item,
            full_listing_gen,
        )?;
        Ok(())
    }

    /// Upserts a batch of `remote_node` rows inside ONE SQLite transaction (avoiding N `fullfsync`
    /// commits during full remote listings).
    pub fn upsert_remote_nodes_batch(
        &self,
        account_id: &AccountId,
        feed_id: &FeedId,
        items: &[RemoteItem],
        full_listing_gen: Option<i64>,
    ) -> Result<usize, DbError> {
        if items.is_empty() {
            return Ok(0);
        }
        let fk = feed_key(feed_id);
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(UPSERT_REMOTE_NODE_SQL)?;
            for item in items {
                exec_upsert_remote_node(&mut stmt, account_id, &fk, item, full_listing_gen)?;
            }
        }
        tx.commit()?;
        Ok(items.len())
    }

    /// Records that we trashed `file_id` on Drive, so the next plan doesn't treat it as live before
    /// `changes.list` reports the trash.
    pub fn mark_remote_node_trashed(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "UPDATE remote_node SET trashed = 1 WHERE account_id = ?1 AND file_id = ?2",
            params![account_id.0, file_id.0],
        )?;
        Ok(())
    }

    pub fn get_remote_node(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<Option<RemoteItem>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT file_id, parent_id, drive_name, mime_type, sha256, md5, size,
                        head_revision_id, version, trashed, created_time, modified_time,
                        can_trash, can_edit, owned_by_me, resource_key, shortcut_target_id
                 FROM remote_node WHERE account_id = ?1 AND file_id = ?2",
                params![account_id.0, file_id.0],
                row_to_remote_item,
            )
            .optional()
            .map_err(DbError::from)
    }

    /// Indexed PK lookup returning `Ok(None)` if `file_id` is absent from `remote_node`, or
    /// `Ok(Some(parent_id))` when present.
    pub fn get_remote_parent_id(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<Option<Option<FileId>>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT parent_id FROM remote_node WHERE account_id = ?1 AND file_id = ?2",
                params![account_id.0, file_id.0],
                |row| Ok(row.get::<_, Option<String>>(0)?.map(FileId)),
            )
            .optional()
            .map_err(DbError::from)
    }

    /// Every byte size a Drive file of this account has: a local file of any other size cannot
    /// match one by content, so it needs no hash to be planned.
    pub fn remote_file_sizes(
        &self,
        account_id: &AccountId,
    ) -> Result<std::collections::HashSet<u64>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT size FROM remote_node WHERE account_id = ?1 AND size IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![account_id.0], |r| r.get::<_, i64>(0))?;
        let mut out = std::collections::HashSet::new();
        for r in rows {
            out.insert(r?.max(0) as u64);
        }
        Ok(out)
    }

    pub fn list_remote_nodes(&self, account_id: &AccountId) -> Result<Vec<RemoteItem>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT file_id, parent_id, drive_name, mime_type, sha256, md5, size,
                    head_revision_id, version, trashed, created_time, modified_time,
                    can_trash, can_edit, owned_by_me, resource_key, shortcut_target_id
             FROM remote_node WHERE account_id = ?1",
        )?;
        let rows = stmt.query_map(params![account_id.0], row_to_remote_item)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_local_node(&self, row: &LocalNodeRow) -> Result<(), DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(UPSERT_LOCAL_NODE_SQL)?;
        exec_upsert_local_node(&mut stmt, row)?;
        Ok(())
    }

    /// Upserts a batch of `local_node` rows inside ONE SQLite transaction.
    pub fn upsert_local_nodes_batch(&self, rows: &[LocalNodeRow]) -> Result<usize, DbError> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(UPSERT_LOCAL_NODE_SQL)?;
            for row in rows {
                exec_upsert_local_node(&mut stmt, row)?;
            }
        }
        tx.commit()?;
        Ok(rows.len())
    }

    /// Atomically commits a batch of finished downloads (`synced_node` upsert, `op_journal`
    /// removal, and `activity_log` record) inside ONE SQLite transaction.
    pub fn commit_downloads_batch(
        &self,
        account_id: &AccountId,
        timestamp: Timestamp,
        items: &[DownloadCommitBatchItem],
    ) -> Result<(), DbError> {
        if items.is_empty() {
            return Ok(());
        }
        let ts_unix = timestamp.as_second();
        let ts_iso = format_rfc3339_utc(timestamp);
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        {
            let mut synced_stmt = tx.prepare_cached(UPSERT_SYNCED_NODE_SQL)?;
            let mut del_stmt = tx.prepare_cached("DELETE FROM op_journal WHERE op_id = ?1")?;
            let mut act_stmt = tx.prepare_cached(
                "INSERT INTO activity_log (account_id, timestamp_unix, timestamp_iso, action, file_id, rel_path_json, bytes, outcome, detail, detail_message_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'ok', ?8, ?9)",
            )?;
            for item in items {
                exec_upsert_synced_node(&mut synced_stmt, &item.synced)?;
                del_stmt.execute(params![item.op_id])?;
                let rel_json = serde_json::to_string(item.rel_path.segments())
                    .map_err(|e| DbError::InvalidData(e.to_string()))?;
                let detail_msg_json = encode_localized_message(item.detail_message.as_ref())?;
                act_stmt.execute(params![
                    account_id.0,
                    ts_unix,
                    ts_iso,
                    item.action,
                    item.synced.file_id.0,
                    rel_json,
                    item.size as i64,
                    item.detail,
                    detail_msg_json,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically commits a batch of locally created directories (`synced_node` upsert and
    /// `create_dir` activity rows) inside ONE SQLite transaction.
    pub fn commit_created_dirs_batch(
        &self,
        account_id: &AccountId,
        timestamp: Timestamp,
        items: &[CreatedDirBatchItem],
    ) -> Result<(), DbError> {
        if items.is_empty() {
            return Ok(());
        }
        let ts_unix = timestamp.as_second();
        let ts_iso = format_rfc3339_utc(timestamp);
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        {
            let mut synced_stmt = tx.prepare_cached(UPSERT_SYNCED_NODE_SQL)?;
            let mut act_stmt = tx.prepare_cached(
                "INSERT INTO activity_log (account_id, timestamp_unix, timestamp_iso, action, file_id, rel_path_json, bytes, outcome, detail)
                 VALUES (?1, ?2, ?3, 'create_dir', ?4, ?5, NULL, 'ok', NULL)",
            )?;
            for item in items {
                exec_upsert_synced_node(&mut synced_stmt, &item.synced)?;
                let rel_json = serde_json::to_string(item.rel_path.segments())
                    .map_err(|e| DbError::InvalidData(e.to_string()))?;
                act_stmt.execute(params![
                    account_id.0,
                    ts_unix,
                    ts_iso,
                    item.synced.file_id.0,
                    rel_json,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_synced_node(&self, row: &SyncedNodeRow) -> Result<(), DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(UPSERT_SYNCED_NODE_SQL)?;
        exec_upsert_synced_node(&mut stmt, row)?;
        Ok(())
    }

    /// Atomically commits a batch of `AdoptDir`/`AdoptFile` operations (both `synced_node` upserts
    /// and `activity_log` records) inside ONE SQLite transaction. Returns how many were committed
    /// and the indexes of the ones held back: those whose name is still held by a synced item
    /// outside the batch, which a later op of the plan may free (#296).
    pub fn commit_adoptions_batch(
        &self,
        account_id: &AccountId,
        timestamp: Timestamp,
        items: &[AdoptionBatchItem],
    ) -> Result<(usize, Vec<usize>), DbError> {
        if items.is_empty() {
            return Ok((0, Vec::new()));
        }
        let ts_unix = timestamp.as_second();
        let ts_iso = format_rfc3339_utc(timestamp);
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let index_of: HashMap<&str, usize> = items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.synced.file_id.0.as_str(), i))
            .collect();
        let mut holders = Vec::with_capacity(items.len());
        {
            let mut holder_stmt = tx.prepare_cached(
                "SELECT file_id FROM synced_node
                 WHERE account_id = ?1 AND agreed_parent_file_id = ?2 AND name_key = ?3",
            )?;
            for item in items {
                let holder: Option<String> = match &item.synced.agreed_parent_file_id {
                    Some(parent) => holder_stmt
                        .query_row(
                            params![account_id.0, parent.0, item.synced.name_key],
                            |row| row.get(0),
                        )
                        .optional()?,
                    None => None,
                };
                holders.push(holder);
            }
        }
        // Held: the name's holder is outside the batch, or is itself held, so its key stays taken.
        let mut is_held = vec![false; items.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for (i, holder) in holders.iter().enumerate() {
                let Some(h) = holder else { continue };
                if !is_held[i] && index_of.get(h.as_str()).is_none_or(|&j| is_held[j]) {
                    is_held[i] = true;
                    changed = true;
                }
            }
        }
        let held: Vec<usize> = (0..items.len()).filter(|&i| is_held[i]).collect();
        let ready: Vec<&AdoptionBatchItem> = items
            .iter()
            .zip(&is_held)
            .filter(|(_, h)| !**h)
            .map(|(item, _)| item)
            .collect();
        let items = ready;
        {
            // Adoptions may trade names (an alike swap, or one taking a name another frees): free
            // every adopted row's name key first, so no step in between shares a key (#294). A
            // name key never holds '/', so the placeholder can't clash with a real one.
            // shortcut: only rows in this batch are freed; a trade split across two batches of
            // ADOPT_BATCH_LIMIT (2,000) would still clash. Fine while adoptions trade in pairs.
            let mut free_stmt = tx.prepare_cached(
                "UPDATE synced_node SET name_key = '/adopting/' || file_id
                 WHERE account_id = ?1 AND file_id = ?2",
            )?;
            for &item in &items {
                free_stmt.execute(params![account_id.0, item.synced.file_id.0])?;
            }
            let mut synced_stmt = tx.prepare_cached(UPSERT_SYNCED_NODE_SQL)?;
            let mut act_stmt = tx.prepare_cached(
                "INSERT INTO activity_log (account_id, timestamp_unix, timestamp_iso, action, file_id, rel_path_json, bytes, outcome, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'ok', NULL)",
            )?;
            for &item in &items {
                exec_upsert_synced_node(&mut synced_stmt, &item.synced)?;
                let rel_json = serde_json::to_string(item.rel_path.segments())
                    .map_err(|e| DbError::InvalidData(e.to_string()))?;
                act_stmt.execute(params![
                    account_id.0,
                    ts_unix,
                    ts_iso,
                    item.action,
                    item.synced.file_id.0,
                    rel_json,
                    item.bytes.map(|b| b as i64),
                ])?;
            }
        }
        tx.commit()?;
        Ok((items.len(), held))
    }

    pub fn set_selection_rule(
        &self,
        account_id: &AccountId,
        folder_id: &FileId,
        mode: SelectionMode,
        detached_local_file_id: Option<&LocalFileId>,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "INSERT INTO selection_rule (account_id, folder_id, mode, detached_local_file_id)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, folder_id) DO UPDATE SET
               mode = excluded.mode,
               detached_local_file_id = excluded.detached_local_file_id",
            params![
                account_id.0,
                folder_id.0,
                mode.as_str(),
                detached_local_file_id.map(|v| v.0.as_slice()),
            ],
        )?;
        Ok(())
    }

    /// Sets (`Some`) or removes (`None`) several folders' rules in one transaction, so a failure
    /// leaves every rule as it was (#189).
    pub fn apply_selection_rules(
        &self,
        account_id: &AccountId,
        changes: &[(FileId, Option<SelectionMode>)],
    ) -> Result<(), DbError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        {
            let mut set = tx.prepare_cached(
                "INSERT INTO selection_rule (account_id, folder_id, mode, detached_local_file_id)
                 VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT(account_id, folder_id) DO UPDATE SET
                   mode = excluded.mode,
                   detached_local_file_id = NULL",
            )?;
            let mut del = tx.prepare_cached(
                "DELETE FROM selection_rule WHERE account_id = ?1 AND folder_id = ?2",
            )?;
            for (folder_id, mode) in changes {
                match mode {
                    Some(m) => set.execute(params![account_id.0, folder_id.0, m.as_str()])?,
                    None => del.execute(params![account_id.0, folder_id.0])?,
                };
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_selection_rules(&self, account_id: &AccountId) -> Result<(), DbError> {
        self.lock_conn().execute(
            "DELETE FROM selection_rule WHERE account_id = ?1",
            params![account_id.0],
        )?;
        Ok(())
    }

    pub fn delete_selection_rule(
        &self,
        account_id: &AccountId,
        folder_id: &FileId,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "DELETE FROM selection_rule WHERE account_id = ?1 AND folder_id = ?2",
            params![account_id.0, folder_id.0],
        )?;
        Ok(())
    }

    /// Removes unfinished `planned` or `staging` journal rows (never touches `swapped` rows),
    /// returning their staging paths so callers can discard temporary staging files.
    pub fn discard_uninstalled_journal_ops(
        &self,
        account_id: &AccountId,
    ) -> Result<Vec<String>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT staging_path FROM op_journal
             WHERE account_id = ?1 AND state IN ('planned', 'staging')",
        )?;
        let paths: Vec<String> = stmt
            .query_map(params![account_id.0], |row| row.get::<_, Option<String>>(0))?
            .filter_map(|r| r.ok().flatten())
            .collect();
        drop(stmt);
        conn.execute(
            "DELETE FROM op_journal
             WHERE account_id = ?1 AND state IN ('planned', 'staging')",
            params![account_id.0],
        )?;
        Ok(paths)
    }

    pub fn save_cursor(
        &self,
        account_id: &AccountId,
        feed_id: &FeedId,
        change_token: &PageToken,
        watcher_token: Option<&str>,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "INSERT INTO cursor (account_id, feed_id, change_token, watcher_token)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id, feed_id) DO UPDATE SET
               change_token = excluded.change_token,
               watcher_token = COALESCE(excluded.watcher_token, cursor.watcher_token)",
            params![
                account_id.0,
                feed_key(feed_id),
                change_token.0,
                watcher_token
            ],
        )?;
        Ok(())
    }

    /// Applies an entire `changes.list` page (including `removed=true` entries whose `item`
    /// payload is `None`) AND persists the next cursor token in ONE atomic SQLite transaction.
    pub fn apply_change_page_tx(
        &self,
        account_id: &AccountId,
        feed_id: &FeedId,
        changes: &[ChangeEntry],
        next_token: Option<&PageToken>,
        watcher_token: Option<&str>,
    ) -> Result<usize, DbError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let fk = feed_key(feed_id);
        let mut applied = 0usize;

        {
            let mut upsert_stmt = tx.prepare_cached(UPSERT_REMOTE_NODE_SQL)?;
            let mut trash_stmt = tx.prepare_cached(
                "UPDATE remote_node SET trashed = 1 WHERE account_id = ?1 AND file_id = ?2",
            )?;
            for ch in changes {
                if let Some(item) = &ch.item {
                    if ch.removed && !item.trashed {
                        let mut trashed_item = item.clone();
                        trashed_item.trashed = true;
                        exec_upsert_remote_node(
                            &mut upsert_stmt,
                            account_id,
                            &fk,
                            &trashed_item,
                            None,
                        )?;
                    } else {
                        exec_upsert_remote_node(&mut upsert_stmt, account_id, &fk, item, None)?;
                    }
                    applied += 1;
                } else if ch.removed {
                    // Drive `changes.list` returns `removed: true` with `file: null` when access
                    // to a shared item is revoked or a file is permanently purged.
                    let updated = trash_stmt.execute(params![account_id.0, ch.file_id.0])?;
                    if updated > 0 {
                        applied += 1;
                    }
                }
            }
        }

        if let Some(tok) = next_token {
            tx.execute(
                "INSERT INTO cursor (account_id, feed_id, change_token, watcher_token)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id, feed_id) DO UPDATE SET
                   change_token = excluded.change_token,
                   watcher_token = COALESCE(excluded.watcher_token, cursor.watcher_token)",
                params![account_id.0, fk, tok.0, watcher_token],
            )?;
        }

        tx.commit()?;
        Ok(applied)
    }

    pub fn upsert_shared_drive(
        &self,
        account_id: &AccountId,
        drive_id: &FileId,
        name: &str,
        default_enabled: bool,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "INSERT INTO shared_drive (account_id, drive_id, name, enabled, last_polled_at, last_activity_at)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL)
             ON CONFLICT(account_id, drive_id) DO UPDATE SET
               name = excluded.name",
            params![account_id.0, drive_id.0, name, i64::from(default_enabled)],
        )?;
        Ok(())
    }

    pub fn set_shared_drive_enabled(
        &self,
        account_id: &AccountId,
        drive_id: &FileId,
        enabled: bool,
    ) -> Result<bool, DbError> {
        let updated = self.lock_conn().execute(
            "UPDATE shared_drive SET enabled = ?1 WHERE account_id = ?2 AND drive_id = ?3",
            params![i64::from(enabled), account_id.0, drive_id.0],
        )?;
        Ok(updated > 0)
    }

    pub fn touch_shared_drive_poll(
        &self,
        account_id: &AccountId,
        drive_id: &FileId,
        polled_at: Timestamp,
        had_changes: bool,
    ) -> Result<(), DbError> {
        let ts = format_rfc3339_utc(polled_at);
        if had_changes {
            self.lock_conn().execute(
                "UPDATE shared_drive SET last_polled_at = ?1, last_activity_at = ?1
                 WHERE account_id = ?2 AND drive_id = ?3",
                params![ts, account_id.0, drive_id.0],
            )?;
        } else {
            self.lock_conn().execute(
                "UPDATE shared_drive SET last_polled_at = ?1
                 WHERE account_id = ?2 AND drive_id = ?3",
                params![ts, account_id.0, drive_id.0],
            )?;
        }
        Ok(())
    }

    pub fn list_shared_drives(
        &self,
        account_id: &AccountId,
    ) -> Result<Vec<SharedDriveRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT drive_id, name, enabled, last_polled_at, last_activity_at
             FROM shared_drive WHERE account_id = ?1 ORDER BY name ASC",
        )?;
        let rows = stmt
            .query_map(params![account_id.0], |row| {
                let polled: Option<String> = row.get(3)?;
                let activity: Option<String> = row.get(4)?;
                Ok(SharedDriveRow {
                    account_id: account_id.clone(),
                    drive_id: FileId(row.get(0)?),
                    name: row.get(1)?,
                    enabled: row.get::<_, i64>(2)? != 0,
                    last_polled_at: polled.as_deref().and_then(parse_rfc3339_utc),
                    last_activity_at: activity.as_deref().and_then(parse_rfc3339_utc),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// IDs of the indexed items that live in a Shared Drive, for `TreeState`.
    pub fn list_shared_drive_item_ids(
        &self,
        account_id: &AccountId,
    ) -> Result<std::collections::HashSet<FileId>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT file_id FROM remote_node WHERE account_id = ?1 AND feed_id LIKE 'shared:%'",
        )?;
        let ids = stmt
            .query_map(params![account_id.0], |row| {
                row.get::<_, String>(0).map(FileId)
            })?
            .collect::<Result<_, _>>()?;
        Ok(ids)
    }

    /// Returns the stored `FeedId` for `file_id`, if present in `remote_node`.
    pub fn get_remote_feed_id(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<Option<FeedId>, DbError> {
        let raw: Option<String> = self
            .lock_conn()
            .query_row(
                "SELECT feed_id FROM remote_node WHERE account_id = ?1 AND file_id = ?2",
                params![account_id.0, file_id.0],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.as_deref().map(parse_feed_key))
    }

    /// Resolves the `FeedId` for `file_id`, falling back to `parent_id`'s feed and finally `FeedId::MyDrive`.
    pub fn resolve_remote_feed_id(
        &self,
        account_id: &AccountId,
        file_id: Option<&FileId>,
        parent_id: Option<&FileId>,
    ) -> Result<FeedId, DbError> {
        if let Some(fid) = file_id
            && let Some(feed) = self.get_remote_feed_id(account_id, fid)?
        {
            return Ok(feed);
        }
        if let Some(pid) = parent_id
            && let Some(feed) = self.get_remote_feed_id(account_id, pid)?
        {
            return Ok(feed);
        }
        Ok(FeedId::MyDrive)
    }

    /// Marks all remote_node entries belonging to a Shared Drive feed as trashed/removed
    /// (used when the account loses access to a Shared Drive so the planner quarantines local
    /// copies with `shared_access_revoked` instead of silently unlinking).
    pub fn mark_shared_drive_revoked(
        &self,
        account_id: &AccountId,
        drive_id: &FileId,
    ) -> Result<usize, DbError> {
        let fk = feed_key(&FeedId::SharedDrive(drive_id.0.clone()));
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let affected = tx.execute(
            "UPDATE remote_node SET trashed = 1, owned_by_me = 0
             WHERE account_id = ?1 AND feed_id = ?2 AND trashed = 0",
            params![account_id.0, fk],
        )?;
        tx.execute(
            "UPDATE shared_drive SET enabled = 0 WHERE account_id = ?1 AND drive_id = ?2",
            params![account_id.0, drive_id.0],
        )?;
        tx.commit()?;
        Ok(affected)
    }

    pub fn load_cursor(
        &self,
        account_id: &AccountId,
        feed_id: &FeedId,
    ) -> Result<Option<(PageToken, Option<String>)>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT change_token, watcher_token FROM cursor WHERE account_id = ?1 AND feed_id = ?2",
                params![account_id.0, feed_key(feed_id)],
                |row| Ok((PageToken(row.get(0)?), row.get(1)?)),
            )
            .optional()
            .map_err(DbError::from)
    }

    /// Appends an entry to the user-facing 45-day synchronization action journal.
    #[allow(clippy::too_many_arguments)]
    pub fn record_activity(
        &self,
        account_id: &AccountId,
        timestamp: Timestamp,
        action: &str,
        file_id: Option<&FileId>,
        rel_path: Option<&RelPath>,
        bytes: Option<u64>,
        outcome: &str,
        detail: Option<&str>,
    ) -> Result<i64, DbError> {
        self.record_activity_localized(
            account_id, timestamp, action, file_id, rel_path, bytes, outcome, detail, None,
        )
    }

    /// Appends an entry with an optional localizable detail message to the 45-day journal.
    #[allow(clippy::too_many_arguments)]
    pub fn record_activity_localized(
        &self,
        account_id: &AccountId,
        timestamp: Timestamp,
        action: &str,
        file_id: Option<&FileId>,
        rel_path: Option<&RelPath>,
        bytes: Option<u64>,
        outcome: &str,
        detail: Option<&str>,
        detail_message: Option<&LocalizedMessage>,
    ) -> Result<i64, DbError> {
        let rel_json = rel_path
            .map(|p| serde_json::to_string(p.segments()))
            .transpose()
            .map_err(|e| DbError::InvalidData(e.to_string()))?;
        let detail_msg_json = encode_localized_message(detail_message)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO activity_log (account_id, timestamp_unix, timestamp_iso, action, file_id, rel_path_json, bytes, outcome, detail, detail_message_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                account_id.0,
                timestamp.as_second(),
                format_rfc3339_utc(timestamp),
                action,
                file_id.map(|f| f.0.as_str()),
                rel_json,
                bytes.map(|b| b as i64),
                outcome,
                detail,
                detail_msg_json,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// The newest activity entry for `file_id`, as `(action, outcome, detail)`. Uses
    /// `idx_activity_file`, so it stays a lookup on a full 45-day log.
    pub fn latest_activity_for_file(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<Option<(String, String, Option<String>)>, DbError> {
        Ok(self
            .lock_conn()
            .query_row(
                "SELECT action, outcome, detail FROM activity_log
                 WHERE account_id = ?1 AND file_id = ?2 ORDER BY id DESC LIMIT 1",
                params![account_id.0, file_id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }

    /// Queries the user-facing sync journal ordered newest-first.
    /// Newest first, at most `limit` entries. `contains` keeps only entries whose path, detail
    /// or action contains it (ignoring ASCII case); it is matched while reading, so older matches
    /// are found however many newer rows don't match (#171).
    pub fn query_activity(
        &self,
        account_id: &AccountId,
        since: Option<Timestamp>,
        action_filter: Option<&str>,
        contains: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ActivityLogEntry>, DbError> {
        let since_unix = since.map(|t| t.as_second()).unwrap_or(i64::MIN);
        let needle = contains
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        // SQLite reads a negative LIMIT as no limit: the needle is applied below.
        let sql_limit = if needle.is_some() { -1 } else { limit as i64 };
        // Coarse SQL pre-filter, so a search doesn't parse every row of the period. It can only
        // over-match; the exact check below decides. A path is stored as a JSON array, so
        // "taxes/2026" becomes LIKE '%taxes%2026%' (pieces stay in order, `/` never appears inside
        // a segment). LIKE ignores ASCII case, as the exact check does.
        let like = |piece: &str| {
            piece
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        };
        let text_pattern = needle.as_deref().map(|q| format!("%{}%", like(q)));
        let path_pattern = needle.as_deref().map(|q| {
            if q.contains('"') || q.contains('\\') || q.chars().any(char::is_control) {
                // JSON escapes these, so the stored form differs: don't pre-filter the path.
                "%".to_string()
            } else {
                let pieces: Vec<String> = q.split('/').map(like).collect();
                format!("%{}%", pieces.join("%"))
            }
        });
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, timestamp_iso, action, file_id, rel_path_json, bytes, outcome, detail, detail_message_json
             FROM activity_log
             WHERE account_id = ?1
               AND timestamp_unix >= ?2
               AND (?3 IS NULL OR action = ?3)
               AND (?5 IS NULL
                    OR rel_path_json LIKE ?5 ESCAPE '\\'
                    OR detail LIKE ?6 ESCAPE '\\'
                    OR action LIKE ?6 ESCAPE '\\')
             ORDER BY timestamp_unix DESC, id DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                account_id.0,
                since_unix,
                action_filter,
                sql_limit,
                path_pattern,
                text_pattern
            ],
            |row| {
                let ts_str: String = row.get(1)?;
                let rel_json: Option<String> = row.get(4)?;
                let rel_path = rel_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
                    .map(RelPath::new);
                let timestamp = parse_rfc3339_utc(&ts_str).unwrap_or_else(Timestamp::now);
                Ok(ActivityLogEntry {
                    id: row.get(0)?,
                    timestamp,
                    action: row.get(2)?,
                    file_id: row.get::<_, Option<String>>(3)?.map(FileId),
                    rel_path,
                    bytes: row.get::<_, Option<i64>>(5)?.map(|b| b as u64),
                    outcome: row.get(6)?,
                    detail: row.get(7)?,
                    detail_message: decode_localized_message(row.get(8)?),
                })
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            if out.len() >= limit {
                break;
            }
            let entry = r?;
            let keep = needle.as_deref().is_none_or(|q| {
                entry
                    .rel_path
                    .as_ref()
                    .is_some_and(|p| p.to_string().to_ascii_lowercase().contains(q))
                    || entry
                        .detail
                        .as_ref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(q))
                    || entry.action.to_ascii_lowercase().contains(q)
            });
            if keep {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Prunes activity_log entries strictly older than `ACTIVITY_LOG_RETENTION_DAYS` (45 days).
    pub fn prune_expired_activity(&self, now: Timestamp) -> Result<usize, DbError> {
        let cutoff =
            (now - SignedDuration::from_hours(ACTIVITY_LOG_RETENTION_DAYS * 24)).as_second();
        let deleted = self.lock_conn().execute(
            "DELETE FROM activity_log WHERE timestamp_unix < ?1",
            params![cutoff],
        )?;
        Ok(deleted)
    }

    /// Appends an immutable audit entry for destructive operations (holds, remote trash, purges).
    pub fn append_audit_log(
        &self,
        account_id: &AccountId,
        timestamp: Timestamp,
        operation: &str,
        file_id: Option<&FileId>,
        rel_path: Option<&RelPath>,
        cause: &str,
    ) -> Result<i64, DbError> {
        let rel_str = rel_path.map(ToString::to_string);
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO audit_log (account_id, timestamp_iso, operation, file_id, rel_path, cause)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                account_id.0,
                format_rfc3339_utc(timestamp),
                operation,
                file_id.map(|f| f.0.as_str()),
                rel_str,
                cause,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn insert_journal_op(&self, op: &OpJournalRow) -> Result<(), DbError> {
        self.lock_conn().execute(
            "INSERT INTO op_journal (
                op_id, account_id, op_type, file_id, state, preconditions_json,
                reserved_file_id, upload_session_key, staging_path, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(op_id) DO UPDATE SET
                state = excluded.state,
                preconditions_json = excluded.preconditions_json,
                reserved_file_id = excluded.reserved_file_id,
                upload_session_key = excluded.upload_session_key,
                staging_path = excluded.staging_path,
                updated_at = excluded.updated_at",
            params![
                op.op_id,
                op.account_id.0,
                op.op_type,
                op.file_id.as_ref().map(|f| f.0.as_str()),
                op.state,
                op.preconditions_json,
                op.reserved_file_id.as_ref().map(|f| f.0.as_str()),
                op.upload_session_uri,
                op.staging_path,
                format_rfc3339_utc(op.updated_at),
            ],
        )?;
        Ok(())
    }

    pub fn remove_journal_op(&self, op_id: i64) -> Result<(), DbError> {
        self.lock_conn()
            .execute("DELETE FROM op_journal WHERE op_id = ?1", params![op_id])?;
        Ok(())
    }

    pub fn list_pending_journal_ops(
        &self,
        account_id: &AccountId,
    ) -> Result<Vec<OpJournalRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT op_id, account_id, op_type, file_id, state, preconditions_json,
                    reserved_file_id, upload_session_key, staging_path, updated_at
             FROM op_journal WHERE account_id = ?1 ORDER BY op_id ASC",
        )?;
        let rows = stmt.query_map(params![account_id.0], |row| {
            let ts: String = row.get(9)?;
            let updated_at = parse_rfc3339_utc(&ts).unwrap_or_else(Timestamp::now);
            Ok(OpJournalRow {
                op_id: row.get(0)?,
                account_id: AccountId(row.get(1)?),
                op_type: row.get(2)?,
                file_id: row.get::<_, Option<String>>(3)?.map(FileId),
                state: row.get(4)?,
                preconditions_json: row.get(5)?,
                reserved_file_id: row.get::<_, Option<String>>(6)?.map(FileId),
                upload_session_uri: row.get(7)?,
                staging_path: row.get(8)?,
                updated_at,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_held_item(&self, item: &HeldItemRow) -> Result<i64, DbError> {
        let rel_json = serde_json::to_string(item.original_rel_path.segments())
            .map_err(|e| DbError::InvalidData(e.to_string()))?;
        let reason_msg_json = encode_localized_message(item.reason_message.as_ref())?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO held_item (
                account_id, file_id, original_rel_path_json, held_path, reason,
                size_bytes, held_at, expires_at, content_stamp, reason_message_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                item.account_id.0,
                item.file_id.as_ref().map(|f| f.0.as_str()),
                rel_json,
                item.held_path,
                item.reason,
                item.size_bytes as i64,
                format_rfc3339_utc(item.held_at),
                format_rfc3339_utc(item.expires_at),
                item.content_stamp,
                reason_msg_json,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_local_node_by_id(
        &self,
        account_id: &AccountId,
        local_file_id: &LocalFileId,
    ) -> Result<Option<LocalNodeRow>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT local_file_id, volume_id, parent_local_id, rel_path_json, disk_name,
                        name_key, kind, size, mtime_nanos, sha256, md5, item_tag,
                        last_scan_gen, disappeared_at
                 FROM local_node WHERE account_id = ?1 AND local_file_id = ?2",
                params![account_id.0, local_file_id.0],
                |row| row_to_local_node(account_id, row),
            )
            .optional()
            .map_err(DbError::from)
    }

    pub fn list_local_nodes(&self, account_id: &AccountId) -> Result<Vec<LocalNodeRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT local_file_id, volume_id, parent_local_id, rel_path_json, disk_name,
                    name_key, kind, size, mtime_nanos, sha256, md5, item_tag,
                    last_scan_gen, disappeared_at
             FROM local_node WHERE account_id = ?1",
        )?;
        let rows = stmt.query_map(params![account_id.0], |row| {
            row_to_local_node(account_id, row)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_synced_node(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<Option<SyncedNodeRow>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT file_id, local_file_id, agreed_parent_file_id, agreed_drive_name,
                        agreed_local_name, name_key, is_stub, was_disambiguated,
                        content_sha256, content_md5, revision_id, size, mtime_nanos
                 FROM synced_node WHERE account_id = ?1 AND file_id = ?2",
                params![account_id.0, file_id.0],
                |row| row_to_synced_node(account_id, row),
            )
            .optional()
            .map_err(DbError::from)
    }

    /// The synced item holding `name_key` under `parent`, via the table's unique key (#197).
    pub fn synced_slot_holder(
        &self,
        account_id: &AccountId,
        parent: &FileId,
        name_key: &str,
    ) -> Result<Option<FileId>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT file_id FROM synced_node
                 WHERE account_id = ?1 AND agreed_parent_file_id = ?2 AND name_key = ?3",
                params![account_id.0, parent.0, name_key],
                |row| Ok(FileId(row.get(0)?)),
            )
            .optional()
            .map_err(DbError::from)
    }

    /// Whether a Drive folder still has a child that isn't trashed, via `idx_remote_parent`.
    pub fn has_live_remote_child(
        &self,
        account_id: &AccountId,
        parent: &FileId,
    ) -> Result<bool, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM remote_node
                 WHERE account_id = ?1 AND parent_id = ?2 AND trashed = 0)",
                params![account_id.0, parent.0],
                |row| row.get(0),
            )
            .map_err(DbError::from)
    }

    /// Indexed lookup via `idx_synced_local_id(account_id, local_file_id)`.
    pub fn get_synced_node_by_local_id(
        &self,
        account_id: &AccountId,
        local_file_id: &LocalFileId,
    ) -> Result<Option<SyncedNodeRow>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT file_id, local_file_id, agreed_parent_file_id, agreed_drive_name,
                        agreed_local_name, name_key, is_stub, was_disambiguated,
                        content_sha256, content_md5, revision_id, size, mtime_nanos
                 FROM synced_node WHERE account_id = ?1 AND local_file_id = ?2 LIMIT 1",
                params![account_id.0, local_file_id.0],
                |row| row_to_synced_node(account_id, row),
            )
            .optional()
            .map_err(DbError::from)
    }

    /// The item whose synced row holds `name_key` in `parent`, if any.
    pub fn synced_name_holder(
        &self,
        account_id: &AccountId,
        parent: &FileId,
        name_key: &str,
    ) -> Result<Option<FileId>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT file_id FROM synced_node
                 WHERE account_id = ?1 AND agreed_parent_file_id = ?2 AND name_key = ?3",
                params![account_id.0, parent.0, name_key],
                |row| row.get(0).map(FileId),
            )
            .optional()
            .map_err(DbError::from)
    }

    pub fn count_disambiguated_synced_nodes(&self, account_id: &AccountId) -> Result<u64, DbError> {
        let count: i64 = self.lock_conn().query_row(
            "SELECT COUNT(*) FROM synced_node WHERE account_id = ?1 AND was_disambiguated != 0",
            params![account_id.0],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    pub fn list_disambiguated_synced_nodes(
        &self,
        account_id: &AccountId,
    ) -> Result<Vec<SyncedNodeRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT file_id, local_file_id, agreed_parent_file_id, agreed_drive_name,
                    agreed_local_name, name_key, is_stub, was_disambiguated,
                    content_sha256, content_md5, revision_id, size, mtime_nanos
             FROM synced_node WHERE account_id = ?1 AND was_disambiguated != 0",
        )?;
        let rows = stmt.query_map(params![account_id.0], |row| {
            row_to_synced_node(account_id, row)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_synced_nodes(&self, account_id: &AccountId) -> Result<Vec<SyncedNodeRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT file_id, local_file_id, agreed_parent_file_id, agreed_drive_name,
                    agreed_local_name, name_key, is_stub, was_disambiguated,
                    content_sha256, content_md5, revision_id, size, mtime_nanos
             FROM synced_node WHERE account_id = ?1",
        )?;
        let rows = stmt.query_map(params![account_id.0], |row| {
            row_to_synced_node(account_id, row)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Forgets what was synced and scanned for an account, so a new sync root is adopted like a
    /// first setup: files missing from the new folder are not taken as local deletions.
    pub fn reset_local_sync_state(&self, account_id: &AccountId) -> Result<(), DbError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM synced_node WHERE account_id = ?1",
            params![account_id.0],
        )?;
        tx.execute(
            "DELETE FROM local_node WHERE account_id = ?1",
            params![account_id.0],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_synced_node(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "DELETE FROM synced_node WHERE account_id = ?1 AND file_id = ?2",
            params![account_id.0, file_id.0],
        )?;
        Ok(())
    }

    /// Deletes a batch of `synced_node` rows inside ONE SQLite transaction, returning the number
    /// of deleted rows.
    pub fn delete_synced_nodes_batch(
        &self,
        account_id: &AccountId,
        file_ids: &[FileId],
    ) -> Result<usize, DbError> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM synced_node WHERE account_id = ?1 AND file_id = ?2")?;
            for fid in file_ids {
                deleted += stmt.execute(params![account_id.0, fid.0])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn list_selection_rules(
        &self,
        account_id: &AccountId,
    ) -> Result<std::collections::HashMap<FileId, SelectionMode>, DbError> {
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare("SELECT folder_id, mode FROM selection_rule WHERE account_id = ?1")?;
        let rows = stmt.query_map(params![account_id.0], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = std::collections::HashMap::new();
        for r in rows {
            let (folder_id, mode_str) = r?;
            map.insert(FileId(folder_id), SelectionMode::parse(&mode_str)?);
        }
        Ok(map)
    }

    /// Returns the recorded `detached_local_file_id` for each `Detached` selection rule that has
    /// one, so the planner and selective-sync helpers can follow a detached folder across local
    /// renames/moves or missing xattrs (#221).
    pub fn list_detached_local_ids(
        &self,
        account_id: &AccountId,
    ) -> Result<std::collections::HashMap<FileId, LocalFileId>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT folder_id, detached_local_file_id FROM selection_rule
             WHERE account_id = ?1 AND mode = 'detached' AND detached_local_file_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![account_id.0], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut map = std::collections::HashMap::new();
        for r in rows {
            let (folder_id, local_id) = r?;
            map.insert(FileId(folder_id), LocalFileId(local_id));
        }
        Ok(map)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_conflict_full(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
        conflicted_copy_file_id: Option<&FileId>,
        conflicted_copy_local_id: Option<&LocalFileId>,
        kind: &str,
        base_rev: Option<&RevisionId>,
        local_rev: Option<&RevisionId>,
        remote_rev: Option<&RevisionId>,
        detected_at: Timestamp,
    ) -> Result<i64, DbError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO conflict (
                account_id, file_id, conflicted_copy_file_id, conflicted_copy_local_id,
                kind, base_revision, local_revision, remote_revision, detected_at, status
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open')",
            params![
                account_id.0,
                file_id.0,
                conflicted_copy_file_id.map(|v| v.0.as_str()),
                conflicted_copy_local_id.map(|v| v.0.as_slice()),
                kind,
                base_rev.map(|r| r.0.as_str()),
                local_rev.map(|r| r.0.as_str()),
                remote_rev.map(|r| r.0.as_str()),
                format_rfc3339_utc(detected_at),
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_conflict(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
        conflicted_copy_local_id: Option<&LocalFileId>,
        kind: &str,
        base_rev: Option<&RevisionId>,
        remote_rev: Option<&RevisionId>,
        detected_at: Timestamp,
    ) -> Result<i64, DbError> {
        self.record_conflict_full(
            account_id,
            file_id,
            None,
            conflicted_copy_local_id,
            kind,
            base_rev,
            None,
            remote_rev,
            detected_at,
        )
    }

    pub fn list_conflicts(
        &self,
        account_id: &AccountId,
        status_filter: Option<&str>,
    ) -> Result<Vec<ConflictRow>, DbError> {
        let conn = self.lock_conn();
        let sql = if status_filter.is_some() {
            "SELECT id, account_id, file_id, conflicted_copy_file_id, conflicted_copy_local_id,
                    kind, base_revision, local_revision, remote_revision, detected_at, status
             FROM conflict WHERE account_id = ?1 AND status = ?2 ORDER BY id DESC"
        } else {
            "SELECT id, account_id, file_id, conflicted_copy_file_id, conflicted_copy_local_id,
                    kind, base_revision, local_revision, remote_revision, detected_at, status
             FROM conflict WHERE account_id = ?1 ORDER BY id DESC"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut out = Vec::new();
        if let Some(st) = status_filter {
            let rows = stmt.query_map(params![account_id.0, st], row_to_conflict)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let rows = stmt.query_map(params![account_id.0], row_to_conflict)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn get_conflict(&self, id: i64) -> Result<Option<ConflictRow>, DbError> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT id, account_id, file_id, conflicted_copy_file_id, conflicted_copy_local_id,
                    kind, base_revision, local_revision, remote_revision, detected_at, status
             FROM conflict WHERE id = ?1",
            params![id],
            row_to_conflict,
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn update_conflict_status(&self, id: i64, status: &str) -> Result<(), DbError> {
        self.lock_conn().execute(
            "UPDATE conflict SET status = ?2 WHERE id = ?1",
            params![id, status],
        )?;
        Ok(())
    }

    /// True when an open conflict of `kind` exists for `file_id` (one `EXISTS` lookup, no list scan).
    pub fn has_open_conflict(
        &self,
        account_id: &AccountId,
        file_id: &FileId,
        kind: &str,
    ) -> Result<bool, DbError> {
        Ok(self.lock_conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM conflict
             WHERE account_id = ?1 AND file_id = ?2 AND kind = ?3 AND status = 'open')",
            params![account_id.0, file_id.0, kind],
            |row| row.get(0),
        )?)
    }

    pub fn count_open_conflicts(&self, account_id: &AccountId) -> Result<u64, DbError> {
        let count: i64 = self.lock_conn().query_row(
            "SELECT COUNT(*) FROM conflict WHERE account_id = ?1 AND status = 'open'",
            params![account_id.0],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    pub fn count_held_items(&self, account_id: &AccountId) -> Result<u64, DbError> {
        let count: i64 = self.lock_conn().query_row(
            "SELECT COUNT(*) FROM held_item WHERE account_id = ?1",
            params![account_id.0],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    pub fn count_safety_holds(
        &self,
        account_id: &AccountId,
        status_filter: Option<&str>,
    ) -> Result<u64, DbError> {
        let count: i64 = self.lock_conn().query_row(
            "SELECT COUNT(*) FROM safety_hold
             WHERE account_id = ?1 AND (?2 IS NULL OR status = ?2)",
            params![account_id.0, status_filter],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    pub fn list_held_items(&self, account_id: &AccountId) -> Result<Vec<HeldItemRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, account_id, file_id, original_rel_path_json, held_path, reason, size_bytes, held_at, expires_at, content_stamp, reason_message_json
             FROM held_item WHERE account_id = ?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![account_id.0], row_to_held_item)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Allocates a strictly monotonic, persistent operation ID that is never reused even
    /// after `op_journal` rows are pruned.
    pub fn next_op_id(&self) -> Result<i64, DbError> {
        let conn = self.lock_conn();
        conn.execute("INSERT INTO op_seq DEFAULT VALUES", [])?;
        Ok(conn.last_insert_rowid())
    }

    pub fn count_synced_items(&self, account_id: &AccountId) -> Result<u64, DbError> {
        let c: i64 = self.lock_conn().query_row(
            "SELECT COUNT(*) FROM synced_node WHERE account_id = ?1",
            params![account_id.0],
            |r| r.get(0),
        )?;
        Ok(c as u64)
    }

    pub fn get_held_item(&self, id: i64) -> Result<Option<HeldItemRow>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT id, account_id, file_id, original_rel_path_json, held_path, reason, size_bytes, held_at, expires_at, content_stamp, reason_message_json
                 FROM held_item WHERE id = ?1",
                params![id],
                row_to_held_item,
            )
            .optional()
            .map_err(DbError::from)
    }

    pub fn delete_held_item(&self, id: i64) -> Result<(), DbError> {
        self.lock_conn()
            .execute("DELETE FROM held_item WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn list_expired_held_items(
        &self,
        account_id: &AccountId,
        now: Timestamp,
    ) -> Result<Vec<HeldItemRow>, DbError> {
        // `expires_at` is always written with `format_rfc3339_utc()` in UTC, so text order is time
        // order and the comparison can use `idx_held_expires` (#194).
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, account_id, file_id, original_rel_path_json, held_path, reason, size_bytes, held_at, expires_at, content_stamp, reason_message_json
             FROM held_item WHERE account_id = ?1 AND expires_at <= ?2 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(
            params![account_id.0, format_rfc3339_utc(now)],
            row_to_held_item,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_safety_hold(
        &self,
        account_id: &AccountId,
        direction: &str,
        reason: &str,
        item_count: u64,
        total_bytes: u64,
        manifest_json: &str,
        created_at: Timestamp,
    ) -> Result<i64, DbError> {
        self.insert_safety_hold_localized(
            account_id,
            direction,
            reason,
            item_count,
            total_bytes,
            manifest_json,
            created_at,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_safety_hold_localized(
        &self,
        account_id: &AccountId,
        direction: &str,
        reason: &str,
        item_count: u64,
        total_bytes: u64,
        manifest_json: &str,
        created_at: Timestamp,
        reason_message: Option<&LocalizedMessage>,
    ) -> Result<i64, DbError> {
        let reason_msg_json = encode_localized_message(reason_message)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO safety_hold (account_id, direction, reason, item_count, total_bytes, manifest_json, created_at, status, reason_message_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
            params![
                account_id.0,
                direction,
                reason,
                item_count as i64,
                total_bytes as i64,
                manifest_json,
                format_rfc3339_utc(created_at),
                reason_msg_json,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_safety_holds(
        &self,
        account_id: &AccountId,
        status_filter: Option<&str>,
    ) -> Result<Vec<SafetyHoldRow>, DbError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT id, account_id, direction, reason, item_count, total_bytes, manifest_json, created_at, status, reason_message_json
             FROM safety_hold
             WHERE account_id = ?1 AND (?2 IS NULL OR status = ?2)
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![account_id.0, status_filter], row_to_safety_hold)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_safety_hold(&self, id: i64) -> Result<Option<SafetyHoldRow>, DbError> {
        self.lock_conn()
            .query_row(
                "SELECT id, account_id, direction, reason, item_count, total_bytes, manifest_json, created_at, status, reason_message_json
                 FROM safety_hold WHERE id = ?1",
                params![id],
                row_to_safety_hold,
            )
            .optional()
            .map_err(DbError::from)
    }

    /// Replaces a pending hold's contents with the current batch (same hold id, same review card).
    pub fn update_safety_hold_contents(
        &self,
        id: i64,
        reason: &str,
        item_count: u64,
        total_bytes: u64,
        manifest_json: &str,
    ) -> Result<(), DbError> {
        self.update_safety_hold_contents_localized(
            id,
            reason,
            item_count,
            total_bytes,
            manifest_json,
            None,
        )
    }

    /// Replaces a pending hold's contents and optional localized reason message.
    pub fn update_safety_hold_contents_localized(
        &self,
        id: i64,
        reason: &str,
        item_count: u64,
        total_bytes: u64,
        manifest_json: &str,
        reason_message: Option<&LocalizedMessage>,
    ) -> Result<(), DbError> {
        let reason_msg_json = encode_localized_message(reason_message)?;
        self.lock_conn().execute(
            "UPDATE safety_hold SET reason = ?2, item_count = ?3, total_bytes = ?4, manifest_json = ?5, reason_message_json = ?6
             WHERE id = ?1 AND status = 'pending'",
            params![
                id,
                reason,
                item_count as i64,
                total_bytes as i64,
                manifest_json,
                reason_msg_json,
            ],
        )?;
        Ok(())
    }

    pub fn update_safety_hold_status(&self, id: i64, status: &str) -> Result<(), DbError> {
        self.lock_conn().execute(
            "UPDATE safety_hold SET status = ?2 WHERE id = ?1",
            params![id, status],
        )?;
        Ok(())
    }

    pub fn has_pending_safety_holds(&self, account_id: &AccountId) -> Result<bool, DbError> {
        let c: i64 = self.lock_conn().query_row(
            "SELECT COUNT(*) FROM safety_hold WHERE account_id = ?1 AND status = 'pending'",
            params![account_id.0],
            |r| r.get(0),
        )?;
        Ok(c > 0)
    }

    pub fn record_delete_ledger(
        &self,
        account_id: &AccountId,
        direction: &str,
        timestamp: Timestamp,
        item_count: u64,
        total_bytes: u64,
    ) -> Result<(), DbError> {
        self.lock_conn().execute(
            "INSERT INTO delete_ledger (account_id, direction, timestamp_unix, item_count, total_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                account_id.0,
                direction,
                timestamp.as_second(),
                item_count as i64,
                total_bytes as i64,
            ],
        )?;
        Ok(())
    }

    pub fn sum_delete_ledger(
        &self,
        account_id: &AccountId,
        direction: &str,
        since: Timestamp,
    ) -> Result<(u64, u64), DbError> {
        let (items, bytes): (Option<i64>, Option<i64>) = self.lock_conn().query_row(
            "SELECT SUM(item_count), SUM(total_bytes)
             FROM delete_ledger
             WHERE account_id = ?1 AND direction = ?2 AND timestamp_unix >= ?3",
            params![account_id.0, direction, since.as_second()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((items.unwrap_or(0) as u64, bytes.unwrap_or(0) as u64))
    }
}

fn feed_key(feed: &FeedId) -> String {
    match feed {
        FeedId::MyDrive => "my_drive".to_string(),
        FeedId::SharedDrive(id) => format!("shared:{id}"),
    }
}

fn parse_feed_key(raw: &str) -> FeedId {
    if let Some(id) = raw.strip_prefix("shared:") {
        FeedId::SharedDrive(id.to_string())
    } else {
        FeedId::MyDrive
    }
}

const UPSERT_REMOTE_NODE_SQL: &str = "INSERT INTO remote_node (
    account_id, file_id, parent_id, drive_name, mime_type,
    sha256, md5, size, head_revision_id, version, trashed,
    created_time, modified_time, can_trash, can_edit, owned_by_me,
    resource_key, shortcut_target_id, feed_id, last_full_listing_gen
 ) VALUES (
    ?1, ?2, ?3, ?4, ?5,
    ?6, ?7, ?8, ?9, ?10, ?11,
    ?12, ?13, ?14, ?15, ?16,
    ?17, ?18, ?19, ?20
 )
 ON CONFLICT(account_id, file_id) DO UPDATE SET
    parent_id = excluded.parent_id,
    drive_name = excluded.drive_name,
    mime_type = excluded.mime_type,
    sha256 = excluded.sha256,
    md5 = excluded.md5,
    size = excluded.size,
    head_revision_id = excluded.head_revision_id,
    version = excluded.version,
    trashed = excluded.trashed,
    created_time = excluded.created_time,
    modified_time = excluded.modified_time,
    can_trash = excluded.can_trash,
    can_edit = excluded.can_edit,
    owned_by_me = excluded.owned_by_me,
    resource_key = excluded.resource_key,
    shortcut_target_id = excluded.shortcut_target_id,
    feed_id = excluded.feed_id,
    last_full_listing_gen = COALESCE(excluded.last_full_listing_gen, remote_node.last_full_listing_gen)";

const UPSERT_LOCAL_NODE_SQL: &str = "INSERT INTO local_node (
    account_id, local_file_id, volume_id, parent_local_id, rel_path_json,
    disk_name, name_key, kind, size, mtime_nanos, sha256, md5,
    item_tag, last_scan_gen, disappeared_at
 ) VALUES (
    ?1, ?2, ?3, ?4, ?5,
    ?6, ?7, ?8, ?9, ?10, ?11, ?12,
    ?13, ?14, ?15
 )
 ON CONFLICT(account_id, local_file_id) DO UPDATE SET
    volume_id = excluded.volume_id,
    parent_local_id = excluded.parent_local_id,
    rel_path_json = excluded.rel_path_json,
    disk_name = excluded.disk_name,
    name_key = excluded.name_key,
    kind = excluded.kind,
    size = excluded.size,
    mtime_nanos = excluded.mtime_nanos,
    sha256 = excluded.sha256,
    md5 = excluded.md5,
    item_tag = excluded.item_tag,
    last_scan_gen = excluded.last_scan_gen,
    disappeared_at = excluded.disappeared_at";

const UPSERT_SYNCED_NODE_SQL: &str = "INSERT INTO synced_node (
    account_id, file_id, local_file_id, agreed_parent_file_id,
    agreed_drive_name, agreed_local_name, name_key, is_stub,
    was_disambiguated, content_sha256, content_md5, revision_id,
    size, mtime_nanos
 ) VALUES (
    ?1, ?2, ?3, ?4,
    ?5, ?6, ?7, ?8,
    ?9, ?10, ?11, ?12,
    ?13, ?14
 )
 ON CONFLICT(account_id, file_id) DO UPDATE SET
    local_file_id = excluded.local_file_id,
    agreed_parent_file_id = excluded.agreed_parent_file_id,
    agreed_drive_name = excluded.agreed_drive_name,
    agreed_local_name = excluded.agreed_local_name,
    name_key = excluded.name_key,
    is_stub = excluded.is_stub,
    was_disambiguated = excluded.was_disambiguated,
    content_sha256 = excluded.content_sha256,
    content_md5 = excluded.content_md5,
    revision_id = excluded.revision_id,
    size = excluded.size,
    mtime_nanos = excluded.mtime_nanos";

fn exec_upsert_remote_node(
    stmt: &mut rusqlite::CachedStatement<'_>,
    account_id: &AccountId,
    feed_key: &str,
    item: &RemoteItem,
    full_listing_gen: Option<i64>,
) -> Result<(), DbError> {
    stmt.execute(params![
        account_id.0,
        item.id.0,
        item.parent_id.as_ref().map(|p| p.0.as_str()),
        item.name,
        item.mime_type,
        item.sha256,
        item.md5,
        item.size.map(|s| s as i64),
        item.head_revision_id.as_ref().map(|r| r.0.as_str()),
        item.version,
        i64::from(item.trashed),
        item.created_time.map(format_rfc3339_utc),
        item.modified_time.map(format_rfc3339_utc),
        i64::from(item.can_trash),
        i64::from(item.can_edit),
        i64::from(item.owned_by_me),
        item.resource_key,
        item.shortcut_target_id.as_ref().map(|s| s.0.as_str()),
        feed_key,
        full_listing_gen,
    ])?;
    Ok(())
}

fn exec_upsert_local_node(
    stmt: &mut rusqlite::CachedStatement<'_>,
    row: &LocalNodeRow,
) -> Result<(), DbError> {
    let rel_json = serde_json::to_string(row.rel_path.segments())
        .map_err(|e| DbError::InvalidData(e.to_string()))?;
    let kind_str = match row.kind {
        EntryKind::File => "file",
        EntryKind::Directory => "dir",
        EntryKind::Symlink => "symlink",
        EntryKind::Package => "package",
    };
    stmt.execute(params![
        row.account_id.0,
        row.local_file_id.0,
        row.volume_id.0,
        row.parent_local_id.as_ref().map(|p| p.0.as_slice()),
        rel_json,
        row.disk_name,
        row.name_key,
        kind_str,
        row.size as i64,
        row.mtime_nanos.to_string(),
        row.sha256,
        row.md5,
        row.item_tag,
        row.last_scan_gen,
        row.disappeared_at.map(format_rfc3339_utc),
    ])?;
    Ok(())
}

fn exec_upsert_synced_node(
    stmt: &mut rusqlite::CachedStatement<'_>,
    row: &SyncedNodeRow,
) -> Result<(), DbError> {
    stmt.execute(params![
        row.account_id.0,
        row.file_id.0,
        row.local_file_id.0,
        row.agreed_parent_file_id.as_ref().map(|p| p.0.as_str()),
        row.agreed_drive_name,
        row.agreed_local_name,
        row.name_key,
        i64::from(row.is_stub),
        i64::from(row.was_disambiguated),
        row.content_sha256,
        row.content_md5,
        row.revision_id.as_ref().map(|r| r.0.as_str()),
        row.size as i64,
        row.mtime_nanos.to_string(),
    ])?;
    Ok(())
}

fn row_to_remote_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteItem> {
    let created_raw: Option<String> = row.get(10)?;
    let modified_raw: Option<String> = row.get(11)?;
    Ok(RemoteItem {
        id: FileId(row.get(0)?),
        parent_id: row.get::<_, Option<String>>(1)?.map(FileId),
        name: row.get(2)?,
        mime_type: row.get(3)?,
        sha256: row.get(4)?,
        md5: row.get(5)?,
        size: row.get::<_, Option<i64>>(6)?.map(|s| s as u64),
        head_revision_id: row.get::<_, Option<String>>(7)?.map(RevisionId),
        version: row.get(8)?,
        trashed: row.get::<_, i64>(9)? != 0,
        created_time: created_raw.as_deref().and_then(parse_rfc3339_utc),
        modified_time: modified_raw.as_deref().and_then(parse_rfc3339_utc),
        can_trash: row.get::<_, i64>(12)? != 0,
        can_edit: row.get::<_, i64>(13)? != 0,
        owned_by_me: row.get::<_, i64>(14)? != 0,
        resource_key: row.get(15)?,
        shortcut_target_id: row.get::<_, Option<String>>(16)?.map(FileId),
    })
}

fn row_to_local_node(
    account_id: &AccountId,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<LocalNodeRow> {
    let rel_json: String = row.get(3)?;
    let segments: Vec<String> = serde_json::from_str(&rel_json).unwrap_or_default();
    let kind_str: String = row.get(6)?;
    let kind = match kind_str.as_str() {
        "dir" => EntryKind::Directory,
        "symlink" => EntryKind::Symlink,
        "package" => EntryKind::Package,
        _ => EntryKind::File,
    };
    let mtime_str: String = row.get(8)?;
    let disappeared_raw: Option<String> = row.get(13)?;
    Ok(LocalNodeRow {
        account_id: account_id.clone(),
        local_file_id: LocalFileId(row.get(0)?),
        volume_id: VolumeId(row.get(1)?),
        parent_local_id: row.get::<_, Option<Vec<u8>>>(2)?.map(LocalFileId),
        rel_path: RelPath::new(segments),
        disk_name: row.get(4)?,
        name_key: row.get(5)?,
        kind,
        size: row.get::<_, i64>(7)? as u64,
        mtime_nanos: mtime_str.parse::<i128>().unwrap_or(0),
        sha256: row.get(9)?,
        md5: row.get(10)?,
        item_tag: row.get(11)?,
        last_scan_gen: row.get(12)?,
        disappeared_at: disappeared_raw.as_deref().and_then(parse_rfc3339_utc),
    })
}

fn row_to_synced_node(
    account_id: &AccountId,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<SyncedNodeRow> {
    let mtime_str: String = row.get(12)?;
    Ok(SyncedNodeRow {
        account_id: account_id.clone(),
        file_id: FileId(row.get(0)?),
        local_file_id: LocalFileId(row.get(1)?),
        agreed_parent_file_id: row.get::<_, Option<String>>(2)?.map(FileId),
        agreed_drive_name: row.get(3)?,
        agreed_local_name: row.get(4)?,
        name_key: row.get(5)?,
        is_stub: row.get::<_, i64>(6)? != 0,
        was_disambiguated: row.get::<_, i64>(7)? != 0,
        content_sha256: row.get(8)?,
        content_md5: row.get(9)?,
        revision_id: row.get::<_, Option<String>>(10)?.map(RevisionId),
        size: row.get::<_, i64>(11)? as u64,
        mtime_nanos: mtime_str.parse::<i128>().unwrap_or(0),
    })
}

fn row_to_conflict(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConflictRow> {
    let det_str: String = row.get(9)?;
    Ok(ConflictRow {
        id: row.get(0)?,
        account_id: AccountId(row.get(1)?),
        file_id: FileId(row.get(2)?),
        conflicted_copy_file_id: row.get::<_, Option<String>>(3)?.map(FileId),
        conflicted_copy_local_id: row.get::<_, Option<Vec<u8>>>(4)?.map(LocalFileId),
        kind: row.get(5)?,
        base_revision: row.get::<_, Option<String>>(6)?.map(RevisionId),
        local_revision: row.get::<_, Option<String>>(7)?.map(RevisionId),
        remote_revision: row.get::<_, Option<String>>(8)?.map(RevisionId),
        detected_at: parse_rfc3339_utc(&det_str).unwrap_or_else(Timestamp::now),
        status: row.get(10)?,
    })
}

fn encode_localized_message(msg: Option<&LocalizedMessage>) -> Result<Option<String>, DbError> {
    msg.map(serde_json::to_string)
        .transpose()
        .map_err(|e| DbError::InvalidData(e.to_string()))
}

fn decode_localized_message(raw: Option<String>) -> Option<LocalizedMessage> {
    raw.as_deref()
        .and_then(|json| serde_json::from_str::<LocalizedMessage>(json).ok())
}

fn row_to_held_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<HeldItemRow> {
    let rel_json: String = row.get(3)?;
    let segments: Vec<String> = serde_json::from_str(&rel_json).unwrap_or_default();
    let held_str: String = row.get(7)?;
    let exp_str: String = row.get(8)?;
    Ok(HeldItemRow {
        id: row.get(0)?,
        account_id: AccountId(row.get(1)?),
        file_id: row.get::<_, Option<String>>(2)?.map(FileId),
        original_rel_path: RelPath::new(segments),
        held_path: row.get(4)?,
        reason: row.get(5)?,
        reason_message: decode_localized_message(row.get(10)?),
        size_bytes: row.get::<_, i64>(6)? as u64,
        held_at: parse_rfc3339_utc(&held_str).unwrap_or_else(Timestamp::now),
        expires_at: parse_rfc3339_utc(&exp_str).unwrap_or_else(Timestamp::now),
        content_stamp: row.get(9)?,
    })
}

fn row_to_safety_hold(row: &rusqlite::Row<'_>) -> rusqlite::Result<SafetyHoldRow> {
    let ts: String = row.get(7)?;
    Ok(SafetyHoldRow {
        id: row.get(0)?,
        account_id: AccountId(row.get(1)?),
        direction: row.get(2)?,
        reason: row.get(3)?,
        reason_message: decode_localized_message(row.get(9)?),
        item_count: row.get::<_, i64>(4)? as u64,
        total_bytes: row.get::<_, i64>(5)? as u64,
        manifest_json: row.get(6)?,
        created_at: parse_rfc3339_utc(&ts).unwrap_or_else(Timestamp::now),
        status: row.get(8)?,
    })
}

/// Formats a UTC timestamp in the exact RFC 3339 form `chrono::DateTime::to_rfc3339()` wrote
/// (`+00:00` with 0/3/6/9 subsecond digits), so SQLite text comparisons (`expires_at <= ?`)
/// preserve chronological order across both new and existing rows (#194, #344).
fn format_rfc3339_utc(ts: Timestamp) -> String {
    let dt = jiff::tz::TimeZone::UTC.to_datetime(ts);
    let nanos = dt.subsec_nanosecond();
    let base = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    );
    if nanos == 0 {
        format!("{base}+00:00")
    } else if nanos % 1_000_000 == 0 {
        format!("{base}.{:03}+00:00", nanos / 1_000_000)
    } else if nanos % 1_000 == 0 {
        format!("{base}.{:06}+00:00", nanos / 1_000)
    } else {
        format!("{base}.{:09}+00:00", nanos)
    }
}

fn parse_rfc3339_utc(s: &str) -> Option<Timestamp> {
    s.parse::<Timestamp>().ok()
}

const SCHEMA_V1: &str = "
CREATE TABLE profile_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    account_id TEXT NOT NULL,
    email TEXT NOT NULL,
    sync_mode TEXT NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0,
    root_volume_id BLOB,
    root_file_id BLOB,
    clean_shutdown INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE remote_node (
    account_id TEXT NOT NULL,
    file_id TEXT NOT NULL,
    parent_id TEXT,
    drive_name TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    sha256 TEXT,
    md5 TEXT,
    size INTEGER,
    head_revision_id TEXT,
    version INTEGER,
    trashed INTEGER NOT NULL DEFAULT 0,
    created_time TEXT,
    modified_time TEXT,
    can_trash INTEGER NOT NULL DEFAULT 1,
    can_edit INTEGER NOT NULL DEFAULT 1,
    owned_by_me INTEGER NOT NULL DEFAULT 1,
    resource_key TEXT,
    shortcut_target_id TEXT,
    feed_id TEXT NOT NULL,
    last_full_listing_gen INTEGER,
    PRIMARY KEY (account_id, file_id)
);
CREATE INDEX idx_remote_parent ON remote_node(account_id, parent_id);

CREATE TABLE local_node (
    account_id TEXT NOT NULL,
    local_file_id BLOB NOT NULL,
    volume_id BLOB NOT NULL,
    parent_local_id BLOB,
    rel_path_json TEXT NOT NULL,
    disk_name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_nanos TEXT NOT NULL,
    sha256 TEXT,
    md5 TEXT,
    item_tag TEXT,
    last_scan_gen INTEGER NOT NULL,
    disappeared_at TEXT,
    PRIMARY KEY (account_id, local_file_id)
);
CREATE INDEX idx_local_parent_key ON local_node(account_id, parent_local_id, name_key);

CREATE TABLE synced_node (
    account_id TEXT NOT NULL,
    file_id TEXT NOT NULL,
    local_file_id BLOB NOT NULL,
    agreed_parent_file_id TEXT,
    agreed_drive_name TEXT NOT NULL,
    agreed_local_name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    is_stub INTEGER NOT NULL DEFAULT 0,
    was_disambiguated INTEGER NOT NULL DEFAULT 0,
    content_sha256 TEXT,
    content_md5 TEXT,
    revision_id TEXT,
    size INTEGER NOT NULL,
    mtime_nanos TEXT NOT NULL,
    PRIMARY KEY (account_id, file_id),
    UNIQUE (account_id, agreed_parent_file_id, name_key)
);
CREATE INDEX idx_synced_local_id ON synced_node(account_id, local_file_id);

CREATE TABLE selection_rule (
    account_id TEXT NOT NULL,
    folder_id TEXT NOT NULL,
    mode TEXT NOT NULL,
    detached_local_file_id BLOB,
    PRIMARY KEY (account_id, folder_id)
);

CREATE TABLE conflict (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    file_id TEXT NOT NULL,
    conflicted_copy_file_id TEXT,
    conflicted_copy_local_id BLOB,
    kind TEXT NOT NULL,
    base_revision TEXT,
    local_revision TEXT,
    remote_revision TEXT,
    detected_at TEXT NOT NULL,
    status TEXT NOT NULL
);
CREATE INDEX idx_conflict_account_status ON conflict(account_id, status);

CREATE TABLE op_journal (
    op_id INTEGER PRIMARY KEY,
    account_id TEXT NOT NULL,
    op_type TEXT NOT NULL,
    file_id TEXT,
    state TEXT NOT NULL,
    preconditions_json TEXT NOT NULL,
    reserved_file_id TEXT,
    upload_session_key TEXT,
    staging_path TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE cursor (
    account_id TEXT NOT NULL,
    feed_id TEXT NOT NULL,
    change_token TEXT NOT NULL,
    watcher_token TEXT,
    PRIMARY KEY (account_id, feed_id)
);

CREATE TABLE held_item (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    file_id TEXT,
    original_rel_path_json TEXT NOT NULL,
    held_path TEXT NOT NULL,
    reason TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    held_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX idx_held_expires ON held_item(account_id, expires_at);

CREATE TABLE activity_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    timestamp_unix INTEGER NOT NULL,
    timestamp_iso TEXT NOT NULL,
    action TEXT NOT NULL,
    file_id TEXT,
    rel_path_json TEXT,
    bytes INTEGER,
    outcome TEXT NOT NULL,
    detail TEXT
);
CREATE INDEX idx_activity_account_ts ON activity_log(account_id, timestamp_unix DESC);

CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    timestamp_iso TEXT NOT NULL,
    operation TEXT NOT NULL,
    file_id TEXT,
    rel_path TEXT,
    cause TEXT NOT NULL
);

CREATE TABLE safety_hold (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    direction TEXT NOT NULL,
    reason TEXT NOT NULL,
    item_count INTEGER NOT NULL,
    total_bytes INTEGER NOT NULL,
    manifest_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    status TEXT NOT NULL
);

CREATE TABLE delete_ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    direction TEXT NOT NULL,
    timestamp_unix INTEGER NOT NULL,
    item_count INTEGER NOT NULL,
    total_bytes INTEGER NOT NULL
);
CREATE INDEX idx_delete_ledger_ts ON delete_ledger(account_id, direction, timestamp_unix);

CREATE TABLE op_seq (
    id INTEGER PRIMARY KEY AUTOINCREMENT
);
";

const SCHEMA_V2: &str = "
CREATE TABLE IF NOT EXISTS shared_drive (
    account_id TEXT NOT NULL,
    drive_id TEXT NOT NULL,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0,
    last_polled_at TEXT,
    last_activity_at TEXT,
    PRIMARY KEY (account_id, drive_id)
);
";

/// #276: what a Drive-deletion hold held, so an edit saved into Holding afterwards is seen.
const SCHEMA_V3: &str = "ALTER TABLE held_item ADD COLUMN content_stamp TEXT;";

/// #363: optional structured `{code, args}` JSON alongside the English text on Journal
/// entries, Safety Gate holds and Holding items for UI localization.
const SCHEMA_V4: &str = "
ALTER TABLE activity_log ADD COLUMN detail_message_json TEXT;
ALTER TABLE safety_hold ADD COLUMN reason_message_json TEXT;
ALTER TABLE held_item ADD COLUMN reason_message_json TEXT;
";

#[cfg(test)]
mod tests {
    use super::*;

    /// #465: the open-conflict lookup matches account, file, kind and open status only.
    #[test]
    fn has_open_conflict_matches_file_kind_and_open_status() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("a".into());
        let f1 = FileId("f1".into());
        let id = db
            .record_conflict_full(
                &acct,
                &f1,
                None,
                None,
                "edit_vs_delete",
                None,
                None,
                None,
                Timestamp::UNIX_EPOCH,
            )
            .unwrap();
        assert!(db.has_open_conflict(&acct, &f1, "edit_vs_delete").unwrap());
        assert!(!db.has_open_conflict(&acct, &f1, "edit_vs_edit").unwrap());
        assert!(
            !db.has_open_conflict(&acct, &FileId("f2".into()), "edit_vs_delete")
                .unwrap()
        );
        assert!(
            !db.has_open_conflict(&AccountId("b".into()), &f1, "edit_vs_delete")
                .unwrap()
        );
        db.update_conflict_status(id, "resolved").unwrap();
        assert!(!db.has_open_conflict(&acct, &f1, "edit_vs_delete").unwrap());
    }

    /// #197: the recovery slot check finds who holds a name under a parent, by key.
    #[test]
    fn synced_slot_holder_finds_the_name_under_its_parent() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("a".into());
        db.upsert_synced_node(&SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId("f1".into()),
            local_file_id: LocalFileId("l1".into()),
            agreed_parent_file_id: Some(FileId("dir".into())),
            agreed_drive_name: "Notes".into(),
            agreed_local_name: "Notes".into(),
            name_key: "notes".into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 0,
            mtime_nanos: 0,
        })
        .unwrap();
        let holder = |parent: &str, key: &str| {
            db.synced_slot_holder(&acct, &FileId(parent.into()), key)
                .unwrap()
        };
        assert_eq!(holder("dir", "notes"), Some(FileId("f1".into())));
        assert_eq!(holder("dir", "other"), None);
        assert_eq!(holder("elsewhere", "notes"), None);
    }

    /// #194: the queries run every cycle use an index, not a table scan.
    #[test]
    fn per_cycle_queries_use_an_index() {
        let db = StateDb::open_in_memory().unwrap();
        let plan_of = |sql: &str| -> String {
            let conn = db.lock_conn();
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>();
            rows.join("; ")
        };
        for (sql, index) in [
            (
                "SELECT id FROM held_item WHERE account_id = 'a' AND expires_at <= 'z'",
                "idx_held_expires",
            ),
            (
                "SELECT COUNT(*) FROM safety_hold WHERE account_id = 'a' AND status = 'pending'",
                "idx_safety_hold_status",
            ),
            (
                "DELETE FROM activity_log WHERE timestamp_unix < 5",
                "idx_activity_ts",
            ),
        ] {
            let p = plan_of(sql);
            assert!(p.contains(index), "{sql}\n  -> {p}");
        }
    }

    /// #194: expiry is decided in SQL; text order of `to_rfc3339()` matches time order,
    /// fractional seconds included.
    #[test]
    fn expired_held_items_are_selected_by_time() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("a".into());
        let base: Timestamp = "2026-05-01T10:00:00Z".parse().unwrap();
        for (i, offset_ms) in [-1500i64, 0, 500, 60_000].into_iter().enumerate() {
            db.record_held_item(&HeldItemRow {
                id: 0,
                account_id: acct.clone(),
                file_id: None,
                original_rel_path: RelPath::new(vec![format!("f{i}")]),
                held_path: format!("/h/{i}"),
                reason: "test".into(),
                reason_message: None,
                size_bytes: 1,
                held_at: base,
                expires_at: base + SignedDuration::from_millis(offset_ms),
                content_stamp: None,
            })
            .unwrap();
        }
        let now = base + SignedDuration::from_millis(200);
        let mut names: Vec<String> = db
            .list_expired_held_items(&acct, now)
            .unwrap()
            .into_iter()
            .map(|h| h.original_rel_path.to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["f0", "f1"]);
    }

    #[test]
    fn rfc3339_utc_formatting_preserves_sqlite_text_order_and_precision() {
        let t0 = Timestamp::from_second(1_777_629_600).unwrap();
        let t_ms = t0 + SignedDuration::from_millis(200);
        let t_us = t0 + SignedDuration::from_micros(200_500);
        let t_ns = t0 + SignedDuration::from_nanos(200_500_007);

        let s0 = format_rfc3339_utc(t0);
        let s_ms = format_rfc3339_utc(t_ms);
        let s_us = format_rfc3339_utc(t_us);
        let s_ns = format_rfc3339_utc(t_ns);

        assert_eq!(s0, "2026-05-01T10:00:00+00:00");
        assert_eq!(s_ms, "2026-05-01T10:00:00.200+00:00");
        assert_eq!(s_us, "2026-05-01T10:00:00.200500+00:00");
        assert_eq!(s_ns, "2026-05-01T10:00:00.200500007+00:00");
        assert!(s0 < s_ms && s_ms < s_us && s_us < s_ns);
        assert_eq!(parse_rfc3339_utc(&s0), Some(t0));
        assert_eq!(parse_rfc3339_utc(&s_ns), Some(t_ns));
        assert_eq!(parse_rfc3339_utc("2026-05-01T10:00:00Z"), Some(t0));
    }

    #[test]
    fn shared_drive_poll_and_audit_log_persist_timestamps() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("a".into());
        let drive = FileId("sd1".into());
        let t1 = Timestamp::from_second(1_800_000_000).unwrap();
        let t2 = t1 + SignedDuration::from_secs(60);

        db.upsert_shared_drive(&acct, &drive, "Team", true).unwrap();
        db.touch_shared_drive_poll(&acct, &drive, t1, false)
            .unwrap();
        let rows = db.list_shared_drives(&acct).unwrap();
        assert_eq!(rows[0].last_polled_at, Some(t1));
        assert_eq!(rows[0].last_activity_at, None);

        db.touch_shared_drive_poll(&acct, &drive, t2, true).unwrap();
        let rows = db.list_shared_drives(&acct).unwrap();
        assert_eq!(rows[0].last_polled_at, Some(t2));
        assert_eq!(rows[0].last_activity_at, Some(t2));

        let id1 = db
            .append_audit_log(&acct, t1, "op_a", Some(&drive), None, "cause_a")
            .unwrap();
        let id2 = db
            .append_audit_log(&acct, t2, "op_b", None, None, "cause_b")
            .unwrap();
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        let stored_ts: String = db
            .lock_conn()
            .query_row(
                "SELECT timestamp_iso FROM audit_log WHERE id = ?1",
                params![id2],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parse_rfc3339_utc(&stored_ts), Some(t2));
    }

    /// #189: a batch of rule changes is all or nothing.
    #[test]
    fn selection_rule_batch_is_all_or_nothing() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("a".into());
        let id = |s: &str| FileId(s.into());
        db.set_selection_rule(&acct, &id("f1"), SelectionMode::Exclude, None)
            .unwrap();
        db.lock_conn()
            .execute_batch(
                "CREATE TRIGGER fail_third BEFORE INSERT ON selection_rule
                 WHEN NEW.folder_id = 'f3' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();
        let changes = [
            (id("f1"), None),
            (id("f2"), Some(SelectionMode::Include)),
            (id("f3"), Some(SelectionMode::Exclude)),
            (id("f4"), Some(SelectionMode::Include)),
            (id("f5"), None),
        ];
        assert!(db.apply_selection_rules(&acct, &changes).is_err());
        let rules = db.list_selection_rules(&acct).unwrap();
        assert_eq!(rules.len(), 1, "{rules:?}");
        assert_eq!(rules.get(&id("f1")), Some(&SelectionMode::Exclude));

        db.lock_conn()
            .execute_batch("DROP TRIGGER fail_third;")
            .unwrap();
        db.apply_selection_rules(&acct, &changes).unwrap();
        let rules = db.list_selection_rules(&acct).unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules.get(&id("f3")), Some(&SelectionMode::Exclude));
    }

    /// #221: `list_detached_local_ids` returns only `Detached` rows with a recorded local ID.
    #[test]
    fn list_detached_local_ids_filters_and_clears_on_rule_change() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("a".into());
        let id = |s: &str| FileId(s.into());
        let lid1 = LocalFileId(vec![1, 2, 3, 4]);
        let lid2 = LocalFileId(vec![5, 6, 7, 8]);

        db.set_selection_rule(
            &acct,
            &id("det-with-id"),
            SelectionMode::Detached,
            Some(&lid1),
        )
        .unwrap();
        db.set_selection_rule(&acct, &id("det-absent"), SelectionMode::Detached, None)
            .unwrap();
        db.set_selection_rule(&acct, &id("inc"), SelectionMode::Include, Some(&lid2))
            .unwrap();
        db.set_selection_rule(&acct, &id("exc"), SelectionMode::Exclude, None)
            .unwrap();

        let map = db.list_detached_local_ids(&acct).unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&id("det-with-id")), Some(&lid1));

        // Switching the detached rule to Include clears `detached_local_file_id`.
        db.apply_selection_rules(&acct, &[(id("det-with-id"), Some(SelectionMode::Include))])
            .unwrap();
        assert!(db.list_detached_local_ids(&acct).unwrap().is_empty());
    }

    fn rule_count(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM selection_rule", [], |r| r.get(0))
            .unwrap()
    }

    fn has_corrupt_copy(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().contains("corrupt"))
    }

    fn db_with_one_rule(path: &Path) {
        let db = StateDb::open(path).unwrap();
        db.set_selection_rule(
            &AccountId("a".into()),
            &FileId("f".into()),
            SelectionMode::Exclude,
            None,
        )
        .unwrap();
    }

    /// #121: periodic job times survive closing and reopening the database (an agent restart).
    #[test]
    fn timer_last_run_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let at = Timestamp::from_second(1_800_000_000).unwrap();
        {
            let db = StateDb::open(&path).unwrap();
            assert_eq!(db.timer_last_run("full_reconcile").unwrap(), None);
            db.set_timer_last_run("full_reconcile", at - SignedDuration::from_hours(24))
                .unwrap();
            db.set_timer_last_run("full_reconcile", at).unwrap();
        }
        let db = StateDb::open(&path).unwrap();
        assert_eq!(db.timer_last_run("full_reconcile").unwrap(), Some(at));
        assert_eq!(db.timer_last_run("quick_check").unwrap(), None);
    }

    /// #118: a database from a newer Gdrox is refused, never rebuilt or downgraded.
    #[test]
    fn newer_schema_is_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        db_with_one_rule(&path);
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();

        let err = StateDb::open_or_rebuild_union(&path)
            .err()
            .expect("must refuse");
        assert!(matches!(err, DbError::NewerSchema(v) if v == CURRENT_SCHEMA_VERSION + 1));
        assert!(!has_corrupt_copy(dir.path()));
        assert_eq!(rule_count(&path), 1);
    }

    /// #118: an error that isn't corruption (here: no permission) returns the error and keeps
    /// the database, instead of replacing it with an empty one.
    #[test]
    fn unreadable_database_is_not_rebuilt() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        db_with_one_rule(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let res = StateDb::open_or_rebuild_union(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = res.err().expect("must return the error");
        assert!(!err.is_corruption(), "got {err:?}");
        assert!(!has_corrupt_copy(dir.path()));
        assert_eq!(rule_count(&path), 1);
    }

    /// #118: a corrupt database is moved aside together with its WAL file, never deleting it.
    #[test]
    fn corrupt_database_moves_its_wal_beside_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        std::fs::write(&path, b"db").unwrap();
        std::fs::write(dir.path().join("state.db-wal"), b"wal").unwrap();
        let backup = dir.path().join("state.db.corrupt.1");

        move_db_aside(&path, &backup).unwrap();
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"db");
        assert_eq!(
            std::fs::read(dir.path().join("state.db.corrupt.1-wal")).unwrap(),
            b"wal"
        );
        assert!(!dir.path().join("state.db.corrupt.1-shm").exists());
    }

    /// #118: the pre-migration backup includes rows still in the WAL file.
    #[test]
    fn migration_backup_includes_uncheckpointed_wal_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        writer.execute_batch(SCHEMA_V1).unwrap();
        writer.pragma_update(None, "user_version", 1).unwrap();
        writer
            .execute(
                "INSERT INTO selection_rule (account_id, folder_id, mode) VALUES ('a', 'f', 'exclude')",
                [],
            )
            .unwrap();

        // `writer` stays open, so the row is only in the WAL file when the migration backs up.
        StateDb::open(&path).unwrap();
        assert_eq!(rule_count(&path.with_extension("v1.bak")), 1);
        drop(writer);
    }

    #[test]
    fn opens_on_disk_with_wal_full_sync_and_passes_quick_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = StateDb::open(&path).unwrap();
        db.quick_check().unwrap();
        let mode: String = db
            .lock_conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn reset_local_sync_state_forgets_only_that_accounts_synced_nodes() {
        let db = StateDb::open_in_memory().unwrap();
        let row = |acct: &str| SyncedNodeRow {
            account_id: AccountId(acct.into()),
            file_id: FileId("f1".into()),
            local_file_id: LocalFileId(vec![1]),
            agreed_parent_file_id: Some(FileId("root".into())),
            agreed_drive_name: "a.txt".into(),
            agreed_local_name: "a.txt".into(),
            name_key: "a.txt".into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 1,
            mtime_nanos: 1,
        };
        db.upsert_synced_node(&row("a")).unwrap();
        db.upsert_synced_node(&row("b")).unwrap();
        db.reset_local_sync_state(&AccountId("a".into())).unwrap();
        assert!(
            db.list_synced_nodes(&AccountId("a".into()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.list_synced_nodes(&AccountId("b".into())).unwrap().len(),
            1
        );
    }

    #[test]
    fn synced_node_enforces_unique_parent_and_name_key() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct1".into());
        let row1 = SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId("f1".into()),
            local_file_id: LocalFileId(vec![1]),
            agreed_parent_file_id: Some(FileId("root".into())),
            agreed_drive_name: "Report.pdf".into(),
            agreed_local_name: "Report.pdf".into(),
            name_key: "report.pdf".into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: Some("abc".into()),
            content_md5: None,
            revision_id: Some(RevisionId("r1".into())),
            size: 10,
            mtime_nanos: 1000,
        };
        let mut row2 = row1.clone();
        row2.file_id = FileId("f2".into());
        row2.local_file_id = LocalFileId(vec![2]);

        db.upsert_synced_node(&row1).unwrap();
        assert!(db.upsert_synced_node(&row2).is_err());
    }

    /// #294: two adoptions in one batch that trade names are recorded, not refused by the
    /// unique key half-way through.
    #[test]
    fn an_adoption_batch_may_swap_two_names() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct1".into());
        let row = |fid: &str, local: u8, name: &str| SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId(fid.into()),
            local_file_id: LocalFileId(vec![local]),
            agreed_parent_file_id: Some(FileId("root".into())),
            agreed_drive_name: name.into(),
            agreed_local_name: name.into(),
            name_key: name.into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 1,
            mtime_nanos: 1,
        };
        db.upsert_synced_node(&row("fa", 1, "a.txt")).unwrap();
        db.upsert_synced_node(&row("fb", 2, "b.txt")).unwrap();
        let adopt = |synced: SyncedNodeRow| AdoptionBatchItem {
            rel_path: RelPath::new(vec![synced.agreed_local_name.clone()]),
            synced,
            action: "adopt_file",
            bytes: Some(1),
        };
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let (committed, held) = db
            .commit_adoptions_batch(
                &acct,
                now,
                &[adopt(row("fa", 1, "b.txt")), adopt(row("fb", 2, "a.txt"))],
            )
            .unwrap();
        assert_eq!((committed, held.len()), (2, 0));

        let mut names: Vec<(String, String)> = db
            .list_synced_nodes(&acct)
            .unwrap()
            .into_iter()
            .map(|r| (r.file_id.0, r.name_key))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [("fa".into(), "b.txt".into()), ("fb".into(), "a.txt".into())]
        );
    }

    /// #296: an adoption whose name a synced item outside the batch still holds is held back, and
    /// so is one taking the name a held adoption keeps.
    #[test]
    fn an_adoption_batch_holds_back_names_still_taken() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct1".into());
        let row = |fid: &str, local: u8, name: &str| SyncedNodeRow {
            account_id: acct.clone(),
            file_id: FileId(fid.into()),
            local_file_id: LocalFileId(vec![local]),
            agreed_parent_file_id: Some(FileId("root".into())),
            agreed_drive_name: name.into(),
            agreed_local_name: name.into(),
            name_key: name.into(),
            is_stub: false,
            was_disambiguated: false,
            content_sha256: None,
            content_md5: None,
            revision_id: None,
            size: 1,
            mtime_nanos: 1,
        };
        db.upsert_synced_node(&row("fx", 1, "c.txt")).unwrap();
        db.upsert_synced_node(&row("fa", 2, "a.txt")).unwrap();
        db.upsert_synced_node(&row("fb", 3, "b.txt")).unwrap();
        db.upsert_synced_node(&row("fd", 4, "d.txt")).unwrap();
        let adopt = |synced: SyncedNodeRow| AdoptionBatchItem {
            rel_path: RelPath::new(vec![synced.agreed_local_name.clone()]),
            synced,
            action: "adopt_file",
            bytes: Some(1),
        };
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        // fa wants fx's name; fb wants fa's; fd takes a free name.
        let (committed, held) = db
            .commit_adoptions_batch(
                &acct,
                now,
                &[
                    adopt(row("fa", 2, "c.txt")),
                    adopt(row("fb", 3, "a.txt")),
                    adopt(row("fd", 4, "e.txt")),
                ],
            )
            .unwrap();
        assert_eq!((committed, held), (1, vec![0, 1]));
        let key = |fid: &str| {
            db.get_synced_node(&acct, &FileId(fid.into()))
                .unwrap()
                .unwrap()
                .name_key
        };
        assert_eq!(
            [key("fa"), key("fb"), key("fd")],
            ["a.txt", "b.txt", "e.txt"]
        );
    }

    #[test]
    fn activity_log_retains_45_days_and_prunes_older_entries() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct1".into());
        let now = Timestamp::from_second(1_800_000_000).unwrap();

        // 46 days old -> must be pruned
        db.record_activity(
            &acct,
            now - SignedDuration::from_hours(46 * 24),
            "download",
            Some(&FileId("old".into())),
            Some(&RelPath::new(vec!["old.txt".into()])),
            Some(128),
            "ok",
            None,
        )
        .unwrap();

        // 44 days old -> must survive
        db.record_activity(
            &acct,
            now - SignedDuration::from_hours(44 * 24),
            "download",
            Some(&FileId("recent".into())),
            Some(&RelPath::new(vec!["recent.txt".into()])),
            Some(256),
            "ok",
            None,
        )
        .unwrap();

        let pruned = db.prune_expired_activity(now).unwrap();
        assert_eq!(pruned, 1);

        let entries = db.query_activity(&acct, None, None, None, 10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_id, Some(FileId("recent".into())));
        assert_eq!(entries[0].bytes, Some(256));
    }

    /// #171: a path search finds an older match behind any number of newer non-matching
    /// entries, and stops at `limit` matches.
    #[test]
    fn activity_search_finds_old_matches_behind_many_newer_rows() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct1".into());
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let rec = |at: Timestamp, path: &[&str]| {
            db.record_activity(
                &acct,
                at,
                "download",
                None,
                Some(&RelPath::new(path.iter().map(|s| s.to_string()).collect())),
                None,
                "ok",
                None,
            )
            .unwrap();
        };
        rec(
            now - SignedDuration::from_hours(3 * 24),
            &["Taxes", "2026.pdf"],
        );
        rec(
            now - SignedDuration::from_hours(2 * 24),
            &["Taxes", "old.pdf"],
        );
        for i in 0..600 {
            rec(
                now - SignedDuration::from_hours(1),
                &["Photos", &format!("{i}.jpg")],
            );
        }
        let since = Some(now - SignedDuration::from_hours(7 * 24));

        let hits = db
            .query_activity(&acct, since, None, Some("taxes/2026"), 50)
            .unwrap();
        assert_eq!(hits.len(), 1, "matched across segments, case ignored");
        let all_taxes = db
            .query_activity(&acct, since, None, Some("Taxes"), 1)
            .unwrap();
        assert_eq!(all_taxes.len(), 1, "limit applies to matches");
        assert_eq!(
            all_taxes[0].rel_path.as_ref().unwrap().to_string(),
            "Taxes/old.pdf",
            "newest match first"
        );
        assert_eq!(
            db.query_activity(&acct, since, None, None, 10)
                .unwrap()
                .len(),
            10
        );

        // LIKE wildcards in the search are literal, and characters JSON escapes still match.
        rec(
            now - SignedDuration::from_hours(4 * 24),
            &["Notes", "100%_done.txt"],
        );
        rec(
            now - SignedDuration::from_hours(4 * 24),
            &["Notes", "say \"hi\".txt"],
        );
        rec(
            now - SignedDuration::from_hours(4 * 24),
            &["Notes", "100xxdone.txt"],
        );
        let pct = db
            .query_activity(&acct, since, None, Some("100%_"), 50)
            .unwrap();
        assert_eq!(pct.len(), 1, "% and _ are literal");
        let quoted = db
            .query_activity(&acct, since, None, Some("y \"hi"), 50)
            .unwrap();
        assert_eq!(quoted.len(), 1, "a quote in the search still finds the row");
    }

    #[test]
    fn concurrent_next_op_id_and_inserts_never_collide() {
        use std::collections::HashSet;
        use std::sync::{Arc, Barrier};

        let db = Arc::new(StateDb::open_in_memory().unwrap());
        let acct = AccountId("acct-race".into());
        let threads = 8usize;
        let iters = 250usize;
        let barrier = Arc::new(Barrier::new(threads));

        let mut handles = Vec::new();
        for t in 0..threads {
            let db = Arc::clone(&db);
            let acct = acct.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let mut op_ids = Vec::with_capacity(iters);
                let mut hold_ids = Vec::with_capacity(iters);
                for i in 0..iters {
                    let op_id = db.next_op_id().unwrap();
                    op_ids.push(op_id);
                    if i % 4 == 0 {
                        let hid = db
                            .insert_safety_hold(
                                &acct,
                                "remote_to_local",
                                "test",
                                1,
                                10,
                                "{}",
                                Timestamp::now(),
                            )
                            .unwrap();
                        hold_ids.push(hid);
                    }
                    let _ = db
                        .record_activity(
                            &acct,
                            Timestamp::now(),
                            "test_op",
                            None,
                            None,
                            Some((t * iters + i) as u64),
                            "ok",
                            None,
                        )
                        .unwrap();
                }
                (op_ids, hold_ids)
            }));
        }

        let mut all_op_ids = HashSet::new();
        let mut all_hold_ids = HashSet::new();
        let mut total_ops = 0usize;
        let mut total_holds = 0usize;
        for h in handles {
            let (ops, holds) = h.join().unwrap();
            total_ops += ops.len();
            total_holds += holds.len();
            all_op_ids.extend(ops);
            all_hold_ids.extend(holds);
        }
        assert_eq!(
            all_op_ids.len(),
            total_ops,
            "duplicate OpId returned under concurrent inserts"
        );
        assert_eq!(
            all_hold_ids.len(),
            total_holds,
            "duplicate safety_hold rowid returned under concurrent inserts"
        );
    }

    #[test]
    fn batch_upserts_deletes_and_point_lookups_work_in_single_transactions() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDb::open(&dir.path().join("batch.db")).unwrap();
        let acct = AccountId("acct-batch".into());
        let vol = VolumeId(vec![7]);
        let now = Timestamp::now();

        let remotes: Vec<RemoteItem> = (0..500u64)
            .map(|i| RemoteItem {
                id: FileId(format!("f-{i}")),
                parent_id: Some(FileId(if i == 0 {
                    "root".into()
                } else {
                    format!("f-{}", i - 1)
                })),
                name: format!("file-{i}.txt"),
                mime_type: "text/plain".into(),
                sha256: Some(format!("sha-{i}")),
                md5: None,
                size: Some(i * 10),
                head_revision_id: Some(RevisionId(format!("r-{i}"))),
                version: Some(1),
                trashed: false,
                created_time: Some(now),
                modified_time: Some(now),
                can_trash: true,
                can_edit: true,
                owned_by_me: true,
                resource_key: None,
                shortcut_target_id: None,
            })
            .collect();

        assert_eq!(
            db.upsert_remote_nodes_batch(&acct, &FeedId::MyDrive, &remotes, Some(42))
                .unwrap(),
            500
        );
        assert_eq!(
            db.get_remote_parent_id(&acct, &FileId("f-250".into()))
                .unwrap(),
            Some(Some(FileId("f-249".into())))
        );
        assert_eq!(
            db.get_remote_parent_id(&acct, &FileId("missing".into()))
                .unwrap(),
            None
        );
        assert_eq!(
            db.get_remote_node(&acct, &FileId("f-10".into()))
                .unwrap()
                .unwrap()
                .name,
            "file-10.txt"
        );

        let locals: Vec<LocalNodeRow> = (0..200u64)
            .map(|i| LocalNodeRow {
                account_id: acct.clone(),
                local_file_id: LocalFileId(i.to_be_bytes().to_vec()),
                volume_id: vol.clone(),
                parent_local_id: None,
                rel_path: RelPath::new(vec![format!("file-{i}.txt")]),
                disk_name: format!("file-{i}.txt"),
                name_key: format!("file-{i}.txt"),
                kind: EntryKind::File,
                size: i * 10,
                mtime_nanos: 1_000 + i as i128,
                sha256: Some(format!("sha-{i}")),
                md5: None,
                item_tag: None,
                last_scan_gen: 1,
                disappeared_at: None,
            })
            .collect();
        assert_eq!(db.upsert_local_nodes_batch(&locals).unwrap(), 200);
        let fetched_local = db
            .get_local_node_by_id(&acct, &LocalFileId(42u64.to_be_bytes().to_vec()))
            .unwrap()
            .unwrap();
        assert_eq!(fetched_local.disk_name, "file-42.txt");

        // local_node_needs_upsert ignores last_scan_gen but detects content/metadata changes
        let mut same_new_gen = fetched_local.clone();
        same_new_gen.last_scan_gen = 99;
        assert!(!local_node_needs_upsert(
            Some(&fetched_local),
            &same_new_gen
        ));
        let mut changed_size = fetched_local.clone();
        changed_size.size += 1;
        assert!(local_node_needs_upsert(Some(&fetched_local), &changed_size));
        assert!(local_node_needs_upsert(None, &fetched_local));

        // Commit adoptions (synced_node + activity_log) in ONE transaction
        let adoptions: Vec<AdoptionBatchItem> = (0..100u64)
            .map(|i| AdoptionBatchItem {
                synced: SyncedNodeRow {
                    account_id: acct.clone(),
                    file_id: FileId(format!("f-{i}")),
                    local_file_id: LocalFileId(i.to_be_bytes().to_vec()),
                    agreed_parent_file_id: Some(FileId("root".into())),
                    agreed_drive_name: format!("file-{i}.txt"),
                    agreed_local_name: format!("file-{i}.txt"),
                    name_key: format!("file-{i}.txt"),
                    is_stub: false,
                    was_disambiguated: i % 10 == 0,
                    content_sha256: Some(format!("sha-{i}")),
                    content_md5: None,
                    revision_id: Some(RevisionId(format!("r-{i}"))),
                    size: i * 10,
                    mtime_nanos: 1_000 + i as i128,
                },
                action: "adopt_file",
                rel_path: RelPath::new(vec![format!("file-{i}.txt")]),
                bytes: Some(i * 10),
            })
            .collect();
        assert_eq!(
            db.commit_adoptions_batch(&acct, now, &adoptions).unwrap().0,
            100
        );
        assert_eq!(db.count_disambiguated_synced_nodes(&acct).unwrap(), 10);
        assert_eq!(db.list_disambiguated_synced_nodes(&acct).unwrap().len(), 10);
        assert_eq!(
            db.get_synced_node(&acct, &FileId("f-55".into()))
                .unwrap()
                .unwrap()
                .agreed_local_name,
            "file-55.txt"
        );
        assert_eq!(
            db.get_synced_node_by_local_id(&acct, &LocalFileId(55u64.to_be_bytes().to_vec()))
                .unwrap()
                .unwrap()
                .file_id,
            FileId("f-55".into())
        );
        assert_eq!(
            db.query_activity(&acct, None, Some("adopt_file"), None, 200)
                .unwrap()
                .len(),
            100
        );

        let to_delete: Vec<FileId> = (0..50).map(|i| FileId(format!("f-{i}"))).collect();
        assert_eq!(db.delete_synced_nodes_batch(&acct, &to_delete).unwrap(), 50);
        assert_eq!(db.list_synced_nodes(&acct).unwrap().len(), 50);
    }

    /// #309: a v1 or v2 database (no `content_stamp`, no `reason_message_json`) upgrades to
    /// the current schema and keeps its Holding rows; reopening is stable.
    #[test]
    fn v1_and_v2_databases_upgrade_and_keep_held_rows() {
        for from_version in [1_i64, 2] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.db");
            let acct = AccountId("acct-old".into());
            let ts_iso = format_rfc3339_utc(Timestamp::from_second(1_800_000_000).unwrap());
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(SCHEMA_V1).unwrap();
                if from_version >= 2 {
                    conn.execute_batch(SCHEMA_V2).unwrap();
                }
                conn.pragma_update(None, "user_version", from_version)
                    .unwrap();
                conn.execute(
                    "INSERT INTO held_item (account_id, file_id, original_rel_path_json, held_path, reason, size_bytes, held_at, expires_at)
                     VALUES (?1, 'f1', '[\"Old.txt\"]', '/holding/Old.txt', 'remote_deleted_or_excluded', 512, ?2, ?2)",
                    params![acct.0, ts_iso],
                )
                .unwrap();
            }

            for _ in 0..2 {
                let db = StateDb::open(&path).unwrap();
                db.quick_check().unwrap();
                let ver: i64 = db
                    .lock_conn()
                    .query_row("PRAGMA user_version", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(ver, CURRENT_SCHEMA_VERSION, "from v{from_version}");
                let held = db.list_held_items(&acct).unwrap();
                assert_eq!(held.len(), 1, "from v{from_version}");
                assert_eq!(held[0].held_path, "/holding/Old.txt");
                assert_eq!(held[0].size_bytes, 512);
                assert_eq!(held[0].content_stamp, None);
                assert_eq!(held[0].reason_message, None);
            }
        }
    }

    #[test]
    fn schema_v3_migrates_to_v4_preserving_existing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let acct = AccountId("acct-v3".into());
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let ts_iso = format_rfc3339_utc(now);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch(SCHEMA_V2).unwrap();
            conn.execute_batch(SCHEMA_V3).unwrap();
            conn.pragma_update(None, "user_version", 3).unwrap();

            conn.execute(
                "INSERT INTO activity_log (account_id, timestamp_unix, timestamp_iso, action, file_id, rel_path_json, bytes, outcome, detail)
                 VALUES (?1, ?2, ?3, 'download_new', 'f1', '[\"Report.pdf\"]', 1024, 'ok', 'Restored from Read Only mode')",
                params![acct.0, now.as_second(), ts_iso],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO safety_hold (account_id, direction, reason, item_count, total_bytes, manifest_json, created_at, status)
                 VALUES (?1, 'local_to_remote', '10-minute delete threshold exceeded', 5, 2048, '{\"sample_paths\":[\"a.txt\"]}', ?2, 'pending')",
                params![acct.0, ts_iso],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO held_item (account_id, file_id, original_rel_path_json, held_path, reason, size_bytes, held_at, expires_at, content_stamp)
                 VALUES (?1, 'f2', '[\"Old.txt\"]', '/holding/Old.txt', 'remote_deleted_or_excluded', 512, ?2, ?2, 'stamp-1')",
                params![acct.0, ts_iso],
            )
            .unwrap();
        }

        let db = StateDb::open(&path).unwrap();
        db.quick_check().unwrap();
        assert!(path.with_extension("v3.bak").exists());
        let ver: i64 = db
            .lock_conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 4);

        let entries = db.query_activity(&acct, None, None, None, 10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].detail.as_deref(),
            Some("Restored from Read Only mode")
        );
        assert_eq!(entries[0].detail_message, None);

        let holds = db.list_safety_holds(&acct, None).unwrap();
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0].reason, "10-minute delete threshold exceeded");
        assert_eq!(holds[0].reason_message, None);

        let held = db.list_held_items(&acct).unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].reason, "remote_deleted_or_excluded");
        assert_eq!(held[0].reason_message, None);
        assert_eq!(held[0].content_stamp.as_deref(), Some("stamp-1"));

        // Writing new rows with LocalizedMessage works cleanly after migration.
        let msg = LocalizedMessage::new("test_code").with_arg("count", 2);
        db.record_activity_localized(
            &acct,
            now,
            "download_new",
            None,
            None,
            None,
            "ok",
            Some("New entry"),
            Some(&msg),
        )
        .unwrap();
        let all_entries = db.query_activity(&acct, None, None, None, 10).unwrap();
        assert_eq!(all_entries.len(), 2);
        assert_eq!(all_entries[0].detail_message, Some(msg));
    }

    #[test]
    fn localized_messages_round_trip_and_hold_update_replaces_message() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-l10n".into());
        let now = Timestamp::from_second(1_800_000_000).unwrap();

        let act_msg = LocalizedMessage::new("act_detail").with_arg("n", 7);
        let id_plain = db
            .record_activity(
                &acct,
                now,
                "upload_new",
                None,
                None,
                None,
                "ok",
                Some("Plain detail"),
            )
            .unwrap();
        let id_loc = db
            .record_activity_localized(
                &acct,
                now + SignedDuration::from_secs(1),
                "upload_update",
                None,
                None,
                None,
                "ok",
                Some("Localized detail"),
                Some(&act_msg),
            )
            .unwrap();
        assert_ne!(id_plain, id_loc);

        // Batch download commit writes both localized and plain activity rows.
        let dl_msg = LocalizedMessage::new("dl_restore").with_arg("mode", "read_only");
        let op1 = db.next_op_id().unwrap();
        let op2 = db.next_op_id().unwrap();
        db.commit_downloads_batch(
            &acct,
            now + SignedDuration::from_secs(2),
            &[
                DownloadCommitBatchItem {
                    synced: SyncedNodeRow {
                        account_id: acct.clone(),
                        file_id: FileId("dl-1".into()),
                        local_file_id: LocalFileId(vec![1]),
                        agreed_parent_file_id: Some(FileId("root".into())),
                        agreed_drive_name: "a.txt".into(),
                        agreed_local_name: "a.txt".into(),
                        name_key: "a.txt".into(),
                        is_stub: false,
                        was_disambiguated: false,
                        content_sha256: None,
                        content_md5: None,
                        revision_id: None,
                        size: 10,
                        mtime_nanos: 1,
                    },
                    op_id: op1,
                    action: "restore_deleted",
                    rel_path: RelPath::new(vec!["a.txt".into()]),
                    size: 10,
                    detail: Some("Restored"),
                    detail_message: Some(dl_msg.clone()),
                },
                DownloadCommitBatchItem {
                    synced: SyncedNodeRow {
                        account_id: acct.clone(),
                        file_id: FileId("dl-2".into()),
                        local_file_id: LocalFileId(vec![2]),
                        agreed_parent_file_id: Some(FileId("root".into())),
                        agreed_drive_name: "b.txt".into(),
                        agreed_local_name: "b.txt".into(),
                        name_key: "b.txt".into(),
                        is_stub: false,
                        was_disambiguated: false,
                        content_sha256: None,
                        content_md5: None,
                        revision_id: None,
                        size: 20,
                        mtime_nanos: 2,
                    },
                    op_id: op2,
                    action: "download_new",
                    rel_path: RelPath::new(vec!["b.txt".into()]),
                    size: 20,
                    detail: None,
                    detail_message: None,
                },
            ],
        )
        .unwrap();

        let activities = db.query_activity(&acct, None, None, None, 10).unwrap();
        assert_eq!(activities.len(), 4);
        let by_id: HashMap<i64, ActivityLogEntry> =
            activities.into_iter().map(|e| (e.id, e)).collect();
        assert_eq!(by_id[&id_plain].detail_message, None);
        assert_eq!(by_id[&id_loc].detail.as_deref(), Some("Localized detail"));
        assert_eq!(by_id[&id_loc].detail_message, Some(act_msg));
        let dl1 = by_id
            .values()
            .find(|e| e.file_id == Some(FileId("dl-1".into())))
            .unwrap();
        assert_eq!(dl1.detail_message, Some(dl_msg));
        let dl2 = by_id
            .values()
            .find(|e| e.file_id == Some(FileId("dl-2".into())))
            .unwrap();
        assert_eq!(dl2.detail_message, None);

        // Corrupt JSON in detail_message_json falls back to None while keeping detail text.
        db.lock_conn()
            .execute(
                "UPDATE activity_log SET detail_message_json = 'not json' WHERE id = ?1",
                params![id_loc],
            )
            .unwrap();
        let after_corrupt = db.query_activity(&acct, None, None, None, 10).unwrap();
        let corrupted = after_corrupt.iter().find(|e| e.id == id_loc).unwrap();
        assert_eq!(corrupted.detail.as_deref(), Some("Localized detail"));
        assert_eq!(corrupted.detail_message, None);

        // HeldItemRow round-trips through get, list, and list_expired.
        let held_msg = LocalizedMessage::new("held_msg").with_arg("folder", "Taxes");
        let held_with_msg = db
            .record_held_item(&HeldItemRow {
                id: 0,
                account_id: acct.clone(),
                file_id: None,
                original_rel_path: RelPath::new(vec!["Taxes".into(), "tmp~".into()]),
                held_path: "/holding/tmp".into(),
                reason: "Temp file".into(),
                reason_message: Some(held_msg.clone()),
                size_bytes: 5,
                held_at: now - SignedDuration::from_hours(48),
                expires_at: now - SignedDuration::from_hours(1),
                content_stamp: None,
            })
            .unwrap();
        let held_plain = db
            .record_held_item(&HeldItemRow {
                id: 0,
                account_id: acct.clone(),
                file_id: None,
                original_rel_path: RelPath::new(vec!["b.txt".into()]),
                held_path: "/holding/b".into(),
                reason: "replaced_version".into(),
                reason_message: None,
                size_bytes: 6,
                held_at: now,
                expires_at: now + SignedDuration::from_hours(24),
                content_stamp: None,
            })
            .unwrap();
        assert_eq!(
            db.get_held_item(held_with_msg)
                .unwrap()
                .unwrap()
                .reason_message,
            Some(held_msg.clone())
        );
        assert_eq!(
            db.get_held_item(held_plain)
                .unwrap()
                .unwrap()
                .reason_message,
            None
        );
        let listed_held = db.list_held_items(&acct).unwrap();
        assert_eq!(listed_held.len(), 2);
        let expired = db.list_expired_held_items(&acct, now).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, held_with_msg);
        assert_eq!(expired[0].reason_message, Some(held_msg));

        // SafetyHoldRow insert, list, get, update_localized, and update (clearing message).
        let hold_msg1 = LocalizedMessage::new("hold_reason_1").with_arg("count", 10);
        let hold_msg2 = LocalizedMessage::new("hold_reason_2").with_arg("count", 25);
        let hid_plain = db
            .insert_safety_hold(&acct, "local_to_remote", "plain reason", 3, 30, "{}", now)
            .unwrap();
        let hid_loc = db
            .insert_safety_hold_localized(
                &acct,
                "local_to_remote",
                "first reason",
                10,
                100,
                "{}",
                now,
                Some(&hold_msg1),
            )
            .unwrap();
        assert_ne!(hid_plain, hid_loc);
        assert_eq!(
            db.get_safety_hold(hid_plain)
                .unwrap()
                .unwrap()
                .reason_message,
            None
        );
        assert_eq!(
            db.get_safety_hold(hid_loc).unwrap().unwrap().reason_message,
            Some(hold_msg1)
        );
        assert_eq!(db.list_safety_holds(&acct, None).unwrap().len(), 2);

        db.update_safety_hold_contents_localized(
            hid_loc,
            "second reason",
            25,
            250,
            "{\"k\":1}",
            Some(&hold_msg2),
        )
        .unwrap();
        let updated = db.get_safety_hold(hid_loc).unwrap().unwrap();
        assert_eq!(updated.reason, "second reason");
        assert_eq!(updated.reason_message, Some(hold_msg2.clone()));

        // Updating without a localized message clears reason_message instead of keeping stale JSON.
        db.update_safety_hold_contents(hid_loc, "fallback only", 30, 300, "{}")
            .unwrap();
        let cleared = db.get_safety_hold(hid_loc).unwrap().unwrap();
        assert_eq!(cleared.reason, "fallback only");
        assert_eq!(cleared.reason_message, None);

        // Re-apply localized message, approve the hold, and verify non-pending holds are untouched.
        db.update_safety_hold_contents_localized(
            hid_loc,
            "final pending",
            31,
            310,
            "{}",
            Some(&hold_msg2),
        )
        .unwrap();
        db.update_safety_hold_status(hid_loc, "approved").unwrap();
        db.update_safety_hold_contents_localized(
            hid_loc,
            "should not overwrite",
            99,
            999,
            "{}",
            None,
        )
        .unwrap();
        let approved = db.get_safety_hold(hid_loc).unwrap().unwrap();
        assert_eq!(approved.reason, "final pending");
        assert_eq!(approved.reason_message, Some(hold_msg2));
    }

    #[test]
    fn mark_shared_drive_revoked_ignores_already_trashed_rows() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-rev".into());
        let drive_id = FileId("sd-1".into());
        let feed = FeedId::SharedDrive(drive_id.0.clone());
        db.set_profile_meta(
            &acct,
            "u@e.com",
            ProfileSyncMode::ReadWrite,
            false,
            None,
            None,
        )
        .unwrap();
        db.upsert_shared_drive(&acct, &drive_id, "Team", true)
            .unwrap();
        db.upsert_remote_node(
            &acct,
            &feed,
            &RemoteItem {
                id: FileId("f1".into()),
                parent_id: Some(drive_id.clone()),
                name: "a.txt".into(),
                mime_type: "text/plain".into(),
                sha256: None,
                md5: None,
                size: Some(1),
                head_revision_id: Some(RevisionId("r1".into())),
                version: None,
                trashed: false,
                created_time: None,
                modified_time: Some(Timestamp::from_second(10).unwrap()),
                can_trash: true,
                can_edit: true,
                owned_by_me: true,
                resource_key: None,
                shortcut_target_id: None,
            },
            None,
        )
        .unwrap();
        db.upsert_remote_node(
            &acct,
            &feed,
            &RemoteItem {
                id: FileId("f2".into()),
                parent_id: Some(drive_id.clone()),
                name: "b.txt".into(),
                mime_type: "text/plain".into(),
                sha256: None,
                md5: None,
                size: Some(1),
                head_revision_id: Some(RevisionId("r1".into())),
                version: None,
                trashed: true,
                created_time: None,
                modified_time: Some(Timestamp::from_second(10).unwrap()),
                can_trash: true,
                can_edit: true,
                owned_by_me: false,
                resource_key: None,
                shortcut_target_id: None,
            },
            None,
        )
        .unwrap();

        assert_eq!(db.mark_shared_drive_revoked(&acct, &drive_id).unwrap(), 1);
        assert_eq!(db.mark_shared_drive_revoked(&acct, &drive_id).unwrap(), 0);
    }

    #[test]
    fn migration_backup_replaces_existing_atomically_and_preserves_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let bak_path = db_path.with_extension("v1.bak");
        let tmp_path = db_path.with_extension("v1.bak.tmp");

        // Create a v1 database and a pre-existing backup file.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        }
        std::fs::write(&bak_path, b"old-backup").unwrap();

        // Successful migration replaces the backup and leaves no .bak.tmp behind.
        {
            let db = StateDb::open(&db_path).unwrap();
            assert!(db.quick_check().is_ok());
        }
        assert!(bak_path.exists());
        assert!(!tmp_path.exists());
        assert_ne!(std::fs::read(&bak_path).unwrap(), b"old-backup");

        // If the temp path is a directory, backup fails without deleting the old backup.
        let db_path2 = dir.path().join("state2.db");
        let bak_path2 = db_path2.with_extension("v1.bak");
        let tmp_path2 = db_path2.with_extension("v1.bak.tmp");
        {
            let conn = Connection::open(&db_path2).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        }
        std::fs::write(&bak_path2, b"keep-me").unwrap();
        std::fs::create_dir(&tmp_path2).unwrap();
        assert!(matches!(
            StateDb::open(&db_path2),
            Err(DbError::BackupFailed(_))
        ));
        assert_eq!(std::fs::read(&bak_path2).unwrap(), b"keep-me");
    }
    #[test]
    fn profile_meta_and_clean_shutdown_are_stored() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-meta".into());
        let read = |db: &StateDb| -> (String, String, i64, i64) {
            db.lock_conn()
                .query_row(
                    "SELECT account_id, email, paused, clean_shutdown FROM profile_meta WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap()
        };
        db.set_profile_meta(
            &acct,
            "u@e.com",
            ProfileSyncMode::ReadWrite,
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(read(&db), ("acct-meta".into(), "u@e.com".into(), 1, 0));
        db.set_clean_shutdown(true).unwrap();
        assert_eq!(read(&db).3, 1, "a clean shutdown is recorded");
        db.set_clean_shutdown(false).unwrap();
        assert_eq!(read(&db).3, 0, "and cleared again");
    }

    #[test]
    fn query_activity_search_finds_json_escaped_paths_and_each_text_field() {
        let db = StateDb::open_in_memory().unwrap();
        let acct = AccountId("acct-search".into());
        let at = Timestamp::from_second(1_000_000).unwrap();
        let rec = |action: &str, path: Option<&[&str]>, detail: Option<&str>| {
            let p = path.map(|p| RelPath::new(p.iter().map(|s| s.to_string()).collect()));
            db.record_activity(&acct, at, action, None, p.as_ref(), None, "ok", detail)
                .unwrap();
        };
        let count = |q: &str| {
            db.query_activity(&acct, None, None, Some(q), 50)
                .unwrap()
                .len()
        };

        // The path is stored as JSON, which escapes each of these on its own.
        rec("download", Some(&["N", "a\\b.txt"]), None);
        rec("download", Some(&["N", "tab\there.txt"]), None);
        assert_eq!(count("a\\b"), 1, "a backslash alone still finds the row");
        assert_eq!(
            count("tab\there"),
            1,
            "a control character alone still finds the row"
        );

        // Each of path, detail and action matches on its own, and a miss matches nothing.
        rec("plain", Some(&["Docs", "pathonly.txt"]), None);
        rec("plain", None, Some("detailonly reason"));
        rec("actiononly", None, None);
        assert_eq!(count("pathonly"), 1);
        assert_eq!(count("detailonly"), 1);
        assert_eq!(count("actiononly"), 1);
        assert_eq!(count("nowhere-to-be-found"), 0);
    }
}
