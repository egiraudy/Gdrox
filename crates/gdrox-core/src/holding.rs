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

use jiff::Timestamp;
use thiserror::Error;

use crate::db::{DbError, HeldItemRow, StateDb};
use crate::naming::{IgnoreKind, classify_ignore, truncate_with_suffix};
use crate::safety::SafetyGate;
use crate::traits::{FsError, LocalFs, ancestor_dir_items};
use crate::types::{
    AccountId, DurableItem, Entry, EntryKind, Held, LocalizedMessage, OpId, RelPath,
};

// Journal detail codes written here (#366). The English `detail` stays what the CLI prints; the
// macOS app renders the code in the active language. Keep this list, the `gdrox-ipc` registry
// and the Swift renderer in step (a parity test checks all three).
pub const JOURNAL_HOLDING_RESTORED: &str = "journal_holding_restored";
pub const JOURNAL_HOLDING_DELETED: &str = "journal_holding_deleted";
pub const JOURNAL_HOLDING_RETURNED_EDIT: &str = "journal_holding_returned_edit";

/// Every persisted message code written by `holding.rs` (#366).
pub const HOLDING_PERSISTED_MESSAGE_CODES: &[&str] = &[
    JOURNAL_HOLDING_RESTORED,
    JOURNAL_HOLDING_DELETED,
    JOURNAL_HOLDING_RETURNED_EDIT,
];

/// Detail of the conflict activity when an item edited in Holding comes back (#276).
const RETURNED_DETAIL: &str =
    "edited in Holding after it was deleted on Google Drive: brought back so the edit isn't lost";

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
    now: Timestamp,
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
    let mut dirs = ancestor_dir_items(&dest);
    dirs.push(DurableItem::HoldingDir);
    dirs.push(DurableItem::StagingDir);
    fs.make_durable(&dirs)?;
    db.delete_held_item(held_id)?;

    db.append_audit_log(
        account_id,
        now,
        "holding_restored",
        row.file_id.as_ref(),
        Some(&dest),
        &format!("restored held_item #{held_id}"),
    )?;
    db.record_activity_localized(
        account_id,
        now,
        "holding_restored",
        row.file_id.as_ref(),
        Some(&dest),
        Some(row.size_bytes),
        "ok",
        Some(&format!("from holding #{held_id}")),
        Some(&LocalizedMessage::new(JOURNAL_HOLDING_RESTORED).with_arg("id", held_id)),
    )?;

    Ok(dest)
}

/// Permanently deletes a single user-selected entry from the 30-day holding area through
/// [`SafetyGate::mint_for_user_holding_delete`], logging to both `audit_log` and `activity_log`.
pub fn delete_held_item(
    account_id: &AccountId,
    held_id: i64,
    now: Timestamp,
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
    fs.make_durable(&[DurableItem::HoldingDir])?;
    db.delete_held_item(held_id)?;

    db.append_audit_log(
        account_id,
        now,
        "holding_deleted_by_user",
        row.file_id.as_ref(),
        Some(&row.original_rel_path),
        &format!("user deleted held_item #{held_id}"),
    )?;
    db.record_activity_localized(
        account_id,
        now,
        "holding_delete",
        row.file_id.as_ref(),
        Some(&row.original_rel_path),
        Some(row.size_bytes),
        "ok",
        Some(&format!("deleted holding #{held_id}")),
        Some(&LocalizedMessage::new(JOURNAL_HOLDING_DELETED).with_arg("id", held_id)),
    )?;

    Ok(row)
}

/// Permanently deletes every item in the holding area (user "Empty Holding"), one
/// [`delete_held_item`] each so every deletion is gated and logged. Returns the item count.
pub fn empty_holding(
    account_id: &AccountId,
    now: Timestamp,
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
    now: Timestamp,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, HoldingError> {
    if paused || db.has_pending_safety_holds(account_id)? {
        return Ok(0);
    }

    let expired = db.list_expired_held_items(account_id, now)?;
    let mut purged_rows = Vec::new();
    let mut first_error = None;
    for row in expired {
        // An item edited since its hold (or that can't be read to tell) is never purged (#276).
        if let Some(stamp) = &row.content_stamp {
            match held_stamp(fs, &held_of(&row)) {
                Ok(Some(s)) if s == *stamp => {}
                Err(FsError::NotFound) => {}
                Ok(_) => continue,
                Err(e) => {
                    first_error.get_or_insert(e);
                    continue;
                }
            }
        }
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
        purged_rows.push(row);
    }

    let mut purged = 0u64;
    if !purged_rows.is_empty() {
        fs.make_durable(&[DurableItem::HoldingDir])?;
        for row in purged_rows {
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
    }

    match first_error {
        Some(e) => Err(HoldingError::Fs(e)),
        None => Ok(purged),
    }
}

/// What a held item holds: every file's path, kind, identity, size and modification time, and
/// every folder's path, hashed. `None` if part of it can't be read. Stored when an item deleted
/// on Drive is held, and compared after each sync, so an app that keeps saving into Holding is
/// noticed (#276). Names sync ignores (`.DS_Store`, `~$` lock files, editor temps) and folders'
/// own sizes and times are left out: Finder or an app closing must not count as an edit.
pub fn held_stamp(fs: &dyn LocalFs, held: &Held) -> Result<Option<String>, FsError> {
    let scan = fs.scan_held(held)?;
    Ok(scan.complete.then(|| stamp_entries(&scan.entries)))
}

fn stamp_entries(entries: &[Entry]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .filter(|e| {
            e.rel_path
                .segments()
                .iter()
                .all(|s| classify_ignore(s) == IgnoreKind::NotIgnored)
        })
        .map(|e| match e.kind {
            EntryKind::Directory => format!("{}\t{:?}", e.rel_path, e.kind),
            _ => format!(
                "{}\t{:?}\t{:?}\t{}\t{}",
                e.rel_path,
                e.kind,
                e.fingerprint.local_file_id,
                e.fingerprint.size,
                e.fingerprint.mtime_nanos
            ),
        })
        .collect();
    lines.sort();
    crate::hash::hash_bytes(lines.join("\n").as_bytes()).1
}

/// Brings back every item held because it was deleted on Drive that changed after its hold:
/// an app kept the document open and saved into Holding. The edit wins, as in any edit-vs-delete
/// conflict: the item goes back to its path (or a `(restored …)` name beside it), the next
/// cycle uploads it as a new Drive file (Write Mode only), and the conflict is recorded (#276).
///
/// Changes nothing while sync is paused. An item that can't be read or brought back stays held,
/// is never purged by expiry, and doesn't stop the others; the first such error is returned.
pub fn return_edited_held_items(
    account_id: &AccountId,
    paused: bool,
    now: Timestamp,
    max_name_bytes: usize,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<u64, HoldingError> {
    if paused {
        return Ok(0);
    }
    let mut returned = 0u64;
    let mut first_error = None;
    for row in db.list_held_items(account_id)? {
        let Some(stamp) = &row.content_stamp else {
            continue;
        };
        let held = held_of(&row);
        let result = match held_stamp(fs, &held) {
            Ok(Some(s)) if s != *stamp => {
                return_edited(account_id, &row, &held, now, max_name_bytes, db, fs)
            }
            Ok(_) | Err(FsError::NotFound) => continue,
            Err(e) => Err(e.into()),
        };
        match result {
            Ok(()) => returned += 1,
            Err(HoldingError::Fs(e)) => {
                first_error.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
    }
    match first_error {
        Some(e) => Err(HoldingError::Fs(e)),
        None => Ok(returned),
    }
}

fn return_edited(
    account_id: &AccountId,
    row: &HeldItemRow,
    held: &Held,
    now: Timestamp,
    max_name_bytes: usize,
    db: &StateDb,
    fs: &dyn LocalFs,
) -> Result<(), HoldingError> {
    let dest = choose_non_clobbering_dest(&row.original_rel_path, now, max_name_bytes, fs)?;
    fs.restore(held, &dest)?;
    let mut dirs = ancestor_dir_items(&dest);
    dirs.push(DurableItem::HoldingDir);
    fs.make_durable(&dirs)?;
    db.delete_held_item(row.id)?;
    // The item is back whatever this read does: record the conflict either way (without a local
    // id if the read failed), then report the failure (#310).
    let stat = fs.stat(&dest);
    let local_id = stat
        .as_ref()
        .ok()
        .and_then(|e| e.as_ref())
        .map(|e| e.fingerprint.local_file_id.clone());
    if let Some(file_id) = &row.file_id {
        db.record_conflict_full(
            account_id,
            file_id,
            None,
            local_id.as_ref(),
            "edit_vs_delete",
            None,
            None,
            None,
            now,
        )?;
    }
    db.append_audit_log(
        account_id,
        now,
        "holding_returned_edit",
        row.file_id.as_ref(),
        Some(&dest),
        &format!("held_item #{} changed after its hold; restored", row.id),
    )?;
    db.record_activity_localized(
        account_id,
        now,
        "conflict_edit_vs_delete",
        row.file_id.as_ref(),
        Some(&dest),
        Some(row.size_bytes),
        "conflict",
        Some(RETURNED_DETAIL),
        Some(&LocalizedMessage::new(JOURNAL_HOLDING_RETURNED_EDIT)),
    )?;
    stat?;
    Ok(())
}

fn held_of(row: &HeldItemRow) -> Held {
    Held {
        op: OpId(row.id as u64),
        path: PathBuf::from(&row.held_path),
        original_path: row.original_rel_path.clone(),
    }
}

fn choose_non_clobbering_dest(
    original: &RelPath,
    now: Timestamp,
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
    let date = jiff::tz::TimeZone::UTC.to_datetime(now).date();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Fingerprint, LocalFileId};

    fn entry(path: &[&str], kind: EntryKind, id: u8, size: u64, mtime: i128) -> Entry {
        Entry {
            rel_path: RelPath::new(path.iter().map(|s| s.to_string()).collect()),
            kind,
            fingerprint: Fingerprint {
                local_file_id: LocalFileId(vec![id]),
                size,
                mtime_nanos: mtime,
            },
            item_tag: None,
        }
    }

    /// #276: a held folder's stamp follows its files, not its folders' own size and time, which
    /// change when Finder drops a `.DS_Store` into a subfolder.
    #[test]
    fn a_held_stamp_ignores_folder_times_and_junk_but_not_file_edits() {
        let held = |sub_mtime, junk: bool, a_size| {
            let mut e = vec![
                entry(&["F", "Sub"], EntryKind::Directory, 1, 64, sub_mtime),
                entry(&["F", "Sub", "a.txt"], EntryKind::File, 2, a_size, 10),
            ];
            if junk {
                e.push(entry(&["F", "Sub", ".DS_Store"], EntryKind::File, 3, 6, 30));
            }
            stamp_entries(&e)
        };
        let base = held(10, false, 1);
        assert_eq!(held(20, false, 1), base, "a folder's mtime is not an edit");
        assert_eq!(held(20, true, 1), base, "a .DS_Store is not an edit");
        assert_ne!(held(10, false, 2), base, "a file edit is");
    }
}
