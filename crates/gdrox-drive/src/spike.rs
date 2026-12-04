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

use chrono::Utc;
use gdrox_core::RemoteError;
use sha2::{Digest, Sha256};

use crate::client::{DriveClient, RawChange};

#[derive(Debug, Clone)]
pub struct SpikeReport {
    pub markdown: String,
    pub sandbox_folder_id: String,
    pub trashed_on_cleanup: bool,
}

/// Runs the Phase 0 empirical Google Drive v3 verification spike inside an isolated
/// temporary folder (`gdrox-phase0-spike-<timestamp>`) in My Drive.
///
/// Tests:
/// 1. `about.get` account + quota verification
/// 2. `files.generateIds` + duplicate `files.create` (`409 Conflict` idempotency)
/// 3. `changes.list` descendant behavior when moving a non-empty folder
/// 4. `changes.list` descendant behavior when trashing a non-empty folder
/// 5. `revisions.list` + `version` + `sha256Checksum` across two revisions
/// 6. HTTP `Range` download support on `revisions.get?alt=media` and `files.get?alt=media`
///
/// Cleanup only calls `set_trashed(true)` on the sandbox folder (never `files.delete`).
pub async fn run_drive_v3_spike(
    client: &DriveClient,
    keep_sandbox: bool,
) -> Result<SpikeReport, RemoteError> {
    let ts = Utc::now().format("%Y%m%d-%H%M%SZ");
    let mut md = String::new();
    md.push_str("# Google Drive API v3 — Phase 0 Verified Behavior\n\n");
    md.push_str(&format!("- Verified at: `{}`\n", Utc::now().to_rfc3339()));

    // 1. Account verification
    let about = client.about_get().await?;
    md.push_str(&format!(
        "- Account: `{}` (permissionId: `{}`)\n",
        about.user.email_address,
        about.user.permission_id.as_deref().unwrap_or("none")
    ));
    if let Some(q) = &about.storage_quota {
        md.push_str(&format!(
            "- Storage quota: usage=`{}` / limit=`{}`\n",
            q.usage.as_deref().unwrap_or("?"),
            q.limit.as_deref().unwrap_or("unlimited")
        ));
    }
    md.push('\n');

    // 2. Idempotent create via files.generateIds
    md.push_str("## 1. Idempotent Create (`files.generateIds` + Retry)\n\n");
    let ids = client.generate_ids(2).await?;
    let sandbox_id = ids
        .first()
        .ok_or_else(|| RemoteError::Transport("generateIds returned empty list".into()))?
        .clone();
    let sandbox_name = format!("gdrox-phase0-spike-{ts}");
    let sandbox = client
        .create_folder(Some(&sandbox_id), None, &sandbox_name)
        .await?;
    assert_eq!(sandbox.id, sandbox_id);

    let retry_result = client
        .create_folder(Some(&sandbox_id), None, &sandbox_name)
        .await;
    match retry_result {
        Err(RemoteError::Conflict(msg)) => {
            md.push_str(&format!(
                "- **Result:** PASS — Duplicate create with pre-generated ID `{sandbox_id}` returned `409 Conflict` (`{msg}`).\n\n"
            ));
        }
        Err(other) => {
            md.push_str(&format!(
                "- **Result:** UNEXPECTED ERROR — Duplicate create returned `{other}`.\n\n"
            ));
        }
        Ok(dup) => {
            md.push_str(&format!(
                "- **Result:** WARNING — Duplicate create succeeded instead of 409 (returned id `{}`).\n\n",
                dup.id
            ));
        }
    }

    // Create sub-structure for change-feed tests
    let dest_parent = client
        .create_folder(None, Some(&sandbox.id), "dest-parent")
        .await?;
    let moving_folder = client
        .create_folder(None, Some(&sandbox.id), "moving-folder")
        .await?;
    let child_a = client
        .create_file_multipart(
            None,
            &moving_folder.id,
            "child-a.txt",
            "text/plain",
            b"alpha",
        )
        .await?;
    let child_b = client
        .create_file_multipart(
            None,
            &moving_folder.id,
            "child-b.txt",
            "text/plain",
            b"beta",
        )
        .await?;

    // 3. Move folder and inspect changes.list
    md.push_str("## 2. `changes.list` on Folder Move\n\n");
    let token_before_move = client.get_start_page_token().await?;
    client
        .move_file(&moving_folder.id, &dest_parent.id, &sandbox.id)
        .await?;
    let move_changes = collect_changes(client, &token_before_move).await?;
    let moved_seen = move_changes
        .iter()
        .any(|c| c.file_id.as_deref() == Some(moving_folder.id.as_str()));
    let child_a_seen = move_changes
        .iter()
        .any(|c| c.file_id.as_deref() == Some(child_a.id.as_str()));
    let child_b_seen = move_changes
        .iter()
        .any(|c| c.file_id.as_deref() == Some(child_b.id.as_str()));
    md.push_str(&format!(
        "- Moved folder emitted change: `{moved_seen}`\n- Child A emitted change: `{child_a_seen}`\n- Child B emitted change: `{child_b_seen}`\n- Total change entries observed: `{}`\n\n",
        move_changes.len()
    ));

    // 4. Trash folder and inspect changes.list
    md.push_str("## 3. `changes.list` on Folder Trash\n\n");
    let token_before_trash = client.get_start_page_token().await?;
    client.set_trashed(&moving_folder.id, true).await?;
    let trash_changes = collect_changes(client, &token_before_trash).await?;
    let trashed_folder_seen = trash_changes
        .iter()
        .any(|c| c.file_id.as_deref() == Some(moving_folder.id.as_str()));
    let trash_child_a_seen = trash_changes
        .iter()
        .any(|c| c.file_id.as_deref() == Some(child_a.id.as_str()));
    let trash_child_b_seen = trash_changes
        .iter()
        .any(|c| c.file_id.as_deref() == Some(child_b.id.as_str()));
    md.push_str(&format!(
        "- Trashed folder emitted change: `{trashed_folder_seen}`\n- Child A emitted change: `{trash_child_a_seen}`\n- Child B emitted change: `{trash_child_b_seen}`\n- Total change entries observed: `{}`\n\n",
        trash_changes.len()
    ));

    // 5. Revisions + checksums + Range downloads
    md.push_str("## 4. Revisions, Checksums & HTTP `Range` Downloads\n\n");
    let payload_v1: Vec<u8> = (0..16384u32).map(|i| (i % 251) as u8).collect();
    let payload_v2: Vec<u8> = (0..16384u32).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let expected_v2_sha256 = hex_lower(&Sha256::digest(&payload_v2));

    let rev_file_v1 = client
        .create_file_multipart(
            ids.get(1).map(String::as_str),
            &sandbox.id,
            "revision-test.bin",
            "application/octet-stream",
            &payload_v1,
        )
        .await?;
    let rev_file_v2 = client
        .update_file_media(&rev_file_v1.id, "application/octet-stream", &payload_v2)
        .await?;
    let revisions = client.list_revisions(&rev_file_v1.id).await?;

    md.push_str(&format!(
        "- v1: `headRevisionId={:?}`, `version={:?}`, `sha256Checksum={:?}`, `md5Checksum={:?}`\n",
        rev_file_v1.head_revision_id,
        rev_file_v1.version,
        rev_file_v1.sha256_checksum,
        rev_file_v1.md5_checksum
    ));
    md.push_str(&format!(
        "- v2: `headRevisionId={:?}`, `version={:?}`, `sha256Checksum={:?}`, `md5Checksum={:?}`\n",
        rev_file_v2.head_revision_id,
        rev_file_v2.version,
        rev_file_v2.sha256_checksum,
        rev_file_v2.md5_checksum
    ));
    md.push_str(&format!(
        "- `sha256Checksum` matches local SHA-256: `{}`\n",
        rev_file_v2.sha256_checksum.as_deref() == Some(expected_v2_sha256.as_str())
    ));
    md.push_str(&format!(
        "- `revisions.list` count: `{}` (ids: `{:?}`)\n",
        revisions.len(),
        revisions.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
    ));

    // Test revisions.get?alt=media with HTTP Range
    if let Some(rev2_id) = rev_file_v2.head_revision_id.as_deref() {
        match (
            client
                .download_revision_range(&rev_file_v1.id, rev2_id, 0, 4095)
                .await,
            client
                .download_revision_range(&rev_file_v1.id, rev2_id, 4096, 16383)
                .await,
        ) {
            (Ok((s1, part1)), Ok((s2, part2))) => {
                let mut combined = Vec::with_capacity(part1.len() + part2.len());
                combined.extend_from_slice(&part1);
                combined.extend_from_slice(&part2);
                let exact = combined == payload_v2;
                md.push_str(&format!(
                    "- `revisions.get?alt=media` Range: part1=`HTTP {s1}` ({} B), part2=`HTTP {s2}` ({} B), exact_match=`{exact}`\n",
                    part1.len(),
                    part2.len()
                ));
            }
            (Err(e), _) | (_, Err(e)) => {
                md.push_str(&format!(
                    "- `revisions.get?alt=media` Range: FAILED (`{e}`)\n"
                ));
            }
        }
    }

    // Test files.get?alt=media with HTTP Range
    match (
        client.download_file_range(&rev_file_v1.id, 0, 4095).await,
        client
            .download_file_range(&rev_file_v1.id, 4096, 16383)
            .await,
    ) {
        (Ok((s1, part1)), Ok((s2, part2))) => {
            let mut combined = Vec::with_capacity(part1.len() + part2.len());
            combined.extend_from_slice(&part1);
            combined.extend_from_slice(&part2);
            let exact = combined == payload_v2;
            md.push_str(&format!(
                "- `files.get?alt=media` Range: part1=`HTTP {s1}` ({} B), part2=`HTTP {s2}` ({} B), exact_match=`{exact}`\n\n",
                part1.len(),
                part2.len()
            ));
        }
        (Err(e), _) | (_, Err(e)) => {
            md.push_str(&format!(
                "- `files.get?alt=media` Range: FAILED (`{e}`)\n\n"
            ));
        }
    }

    // Cleanup: trash sandbox folder only (never permanent delete)
    let mut trashed_on_cleanup = false;
    if !keep_sandbox {
        client.set_trashed(&sandbox.id, true).await?;
        trashed_on_cleanup = true;
        md.push_str(&format!(
            "## Cleanup\n\n- Sandbox folder `{sandbox_name}` (`{}`) moved to Drive Trash (`trashed=true`).\n",
            sandbox.id
        ));
    } else {
        md.push_str(&format!(
            "## Cleanup\n\n- Sandbox folder `{sandbox_name}` (`{}`) retained (`--keep`).\n",
            sandbox.id
        ));
    }

    Ok(SpikeReport {
        markdown: md,
        sandbox_folder_id: sandbox.id,
        trashed_on_cleanup,
    })
}

async fn collect_changes(
    client: &DriveClient,
    start_token: &str,
) -> Result<Vec<RawChange>, RemoteError> {
    let mut token = start_token.to_string();
    let mut all = Vec::new();
    loop {
        let page = client.list_changes(&token).await?;
        all.extend(page.changes);
        if let Some(next) = page.next_page_token {
            token = next;
        } else {
            break;
        }
    }
    Ok(all)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
