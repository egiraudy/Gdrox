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

//! 30-day local holding-area management: user-triggered Restore and pause-aware expiration purge.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use thiserror::Error;

use crate::db::{DbError, HeldItemRow, StateDb};
use crate::naming::truncate_with_suffix;
use crate::safety::SafetyGate;
use crate::traits::{FsError, LocalFs};
use crate::types::{AccountId, Held, OpId, RelPath};

#[derive(Debug, Error)]
pub enum HoldingError {
    #[error("held item #{0} not found")]
    NotFound(i64),
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("filesystem error: {0}")]
    Fs(#[from] FsError),
}

/// Restores an item from the 30-day holding area back to its original path (or a non-clobbering
/// `(restored)` path if another file now occupies the original location).
pub fn restore_held_item(
    account_id: &AccountId,
    held_id: i64,
    now: DateTime<Utc>,
    max_name_bytes: usize,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<RelPath, HoldingError> {
    let row = db
        .get_held_item(held_id)?
        .filter(|r| &r.account_id == account_id)
        .ok_or(HoldingError::NotFound(held_id))?;

    let held = Held {
        op: OpId(held_id as u64),
        path: PathBuf::from(&row.held_path),
        original_path: row.original_rel_path.clone(),
    };

    let dest = choose_non_clobbering_dest(&row.original_rel_path, now, max_name_bytes, fs)?;
    fs.restore(&held, &dest)?;
    db.delete_held_item(held_id)?;

    db.append_audit_log(
        account_id,
        now,
        "holding_restored",
        row.file_id.as_ref(),
        Some(&dest),
        &format!("restored held_item #{held_id}"),
    )?;
    db.record_activity(
        account_id,
        now,
        "holding_restored",
        row.file_id.as_ref(),
        Some(&dest),
        Some(row.size_bytes),
        "ok",
        Some(&format!("from holding #{held_id}")),
    )?;

    Ok(dest)
}

/// Permanently deletes a single user-selected entry from the 30-day holding area through
/// [`SafetyGate::mint_for_user_holding_delete`], logging to both `audit_log` and `activity_log`.
pub fn delete_held_item(
    account_id: &AccountId,
    held_id: i64,
    now: DateTime<Utc>,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<HeldItemRow, HoldingError> {
    let row = db
        .get_held_item(held_id)?
        .filter(|r| &r.account_id == account_id)
        .ok_or(HoldingError::NotFound(held_id))?;

    let permit = SafetyGate::mint_for_user_holding_delete(db, account_id, held_id)?
        .ok_or(HoldingError::NotFound(held_id))?;
    let held = Held {
        op: OpId(held_id as u64),
        path: PathBuf::from(&row.held_path),
        original_path: row.original_rel_path.clone(),
    };

    match fs.purge(&held, permit) {
        Ok(()) | Err(FsError::NotFound) => {}
        Err(e) => return Err(HoldingError::Fs(e)),
    }
    db.delete_held_item(held_id)?;

    db.append_audit_log(
        account_id,
        now,
        "holding_deleted_by_user",
        row.file_id.as_ref(),
        Some(&row.original_rel_path),
        &format!("user deleted held_item #{held_id}"),
    )?;
    db.record_activity(
        account_id,
        now,
        "holding_delete",
        row.file_id.as_ref(),
        Some(&row.original_rel_path),
        Some(row.size_bytes),
        "ok",
        Some(&format!("deleted holding #{held_id}")),
    )?;

    Ok(row)
}

/// Permanently deletes every item in the holding area (user "Empty Holding"), one
/// [`delete_held_item`] each so every deletion is gated and logged. Returns the item count.
pub fn empty_holding(
    account_id: &AccountId,
    now: DateTime<Utc>,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, HoldingError> {
    let mut items = 0u64;
    for row in db.list_held_items(account_id)? {
        delete_held_item(account_id, row.id, now, db, fs)?;
        items += 1;
    }
    Ok(items)
}

/// Purges holding-area items older than 30 days through [`SafetyGate`].
///
/// Invariant: purges ZERO items while `paused == true` or while any pending `safety_hold` exists.
///
/// An item already gone from disk counts as purged. One that can't be removed stays listed and
/// doesn't stop the others; the first such error is returned after the pass (#169).
pub fn purge_expired_held_items(
    account_id: &AccountId,
    paused: bool,
    now: DateTime<Utc>,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, HoldingError> {
    if paused || db.has_pending_safety_holds(account_id)? {
        return Ok(0);
    }

    let expired = db.list_expired_held_items(account_id, now)?;
    let mut purged = 0u64;
    let mut first_error = None;
    for row in expired {
        let Some(permit) = SafetyGate::mint_for_expired_holding(db, account_id, &row, paused, now)?
        else {
            continue;
        };
        let held = Held {
            op: OpId(row.id as u64),
            path: PathBuf::from(&row.held_path),
            original_path: row.original_rel_path.clone(),
        };
        match fs.purge(&held, permit) {
            Ok(()) | Err(FsError::NotFound) => {}
            Err(e) => {
                first_error.get_or_insert(e);
                continue;
            }
        }
        db.delete_held_item(row.id)?;
        db.append_audit_log(
            account_id,
            now,
            "holding_expired_purge",
            row.file_id.as_ref(),
            Some(&row.original_rel_path),
            &format!("expired after 30d retention (held_id={})", row.id),
        )?;
        purged += 1;
    }

    match first_error {
        Some(e) => Err(HoldingError::Fs(e)),
        None => Ok(purged),
    }
}

fn choose_non_clobbering_dest(
    original: &RelPath,
    now: DateTime<Utc>,
    max_name_bytes: usize,
    fs: &dyn LocalFs,
) -> Result<RelPath, FsError> {
    if fs.stat(original)?.is_none() {
        return Ok(original.clone());
    }
    let segs = original.segments();
    let Some((last, prefix)) = segs.split_last() else {
        return Ok(original.clone());
    };
    let date = now.format("%Y-%m-%d");
    for idx in 0..100u32 {
        let suffix = if idx == 0 {
            format!(" (restored {date})")
        } else {
            format!(" (restored {date} {idx})")
        };
        let candidate_name = truncate_with_suffix(last, &suffix, max_name_bytes);
        let mut out = prefix.to_vec();
        out.push(candidate_name);
        let candidate = RelPath::new(out);
        if fs.stat(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    Err(FsError::AlreadyExists)
}
