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

//! The real `DriveClient` and `DriveProvider` against the local fake Drive (#474), over HTTP on
//! 127.0.0.1, through the `test-endpoints` override (#473). No network, no credentials.
#![cfg(feature = "test-endpoints")]

#[path = "support/fake_drive.rs"]
mod fake_drive;

use std::path::PathBuf;
use std::sync::Arc;

use fake_drive::{ACCESS_TOKEN, EMAIL, FakeDrive, ROOT_ID};
use gdrox_core::{
    CaseSensitivity, ExportType, FeedId, FileId, Host, HostConditions, HostError, LocalFs,
    Normalization, OpId, PageToken, ProfileId, RemoteError, RemoteProvider, RevisionId,
    VolumeRules,
};
use gdrox_drive::client::ResumableChunkOutcome;
use gdrox_drive::{
    DriveClient, DriveProvider, OAuthTokens, QuotaConfig, QuotaGovernor, TEST_BASE_URL_ENV,
};
use jiff::Timestamp;
use serde_json::json;
use tokio::sync::{Mutex, MutexGuard};

struct TestHost;
impl Host for TestHost {
    fn get_secret(&self, _: &ProfileId, _: &str) -> Result<Option<String>, HostError> {
        Ok(None)
    }
    fn set_secret(&self, _: &ProfileId, _: &str, _: &str) -> Result<(), HostError> {
        Ok(())
    }
    fn delete_secret(&self, _: &ProfileId, _: &str) -> Result<(), HostError> {
        Ok(())
    }
    fn data_dir(&self) -> Result<PathBuf, HostError> {
        Ok(PathBuf::from("/nonexistent"))
    }
    fn socket_path(&self, _: &ProfileId) -> Result<PathBuf, HostError> {
        Ok(PathBuf::from("/nonexistent/sock"))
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

/// The override is one process-wide variable, so tests that use it take turns.
static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct Setup {
    drive: FakeDrive,
    client: Arc<DriveClient>,
    provider: DriveProvider,
    _turn: MutexGuard<'static, ()>,
}

async fn setup() -> Setup {
    let turn = ENV_LOCK.lock().await;
    let drive = FakeDrive::start();
    unsafe { std::env::set_var(TEST_BASE_URL_ENV, drive.base_url()) };
    let tokens = OAuthTokens {
        client_id: "cid".into(),
        client_secret: None,
        refresh_token: "rt".into(),
        access_token: "expired".into(),
        // Expired, so the first call goes through the fake's token endpoint.
        expires_at: Timestamp::UNIX_EPOCH,
        scope: None,
    };
    let http = gdrox_drive::http_client_builder().build().unwrap();
    let client = Arc::new(DriveClient::new(
        http,
        Arc::new(TestHost),
        ProfileId::new("test").unwrap(),
        tokens,
    ));
    let provider = DriveProvider::new(
        client.clone(),
        Arc::new(QuotaGovernor::new(QuotaConfig::default())),
    );
    Setup {
        drive,
        client,
        provider,
        _turn: turn,
    }
}

fn sim_fs() -> gdrox_sim::SimFs {
    gdrox_sim::SimFs::new(VolumeRules {
        case_sensitivity: CaseSensitivity::Sensitive,
        normalization: Normalization::None,
        max_name_bytes: 255,
        disallow_windows_reserved: false,
        slash_maps_to_colon: true,
    })
}

const FOLDER: &str = "application/vnd.google-apps.folder";

#[tokio::test]
async fn token_about_and_paged_listing() {
    let t = setup().await;
    assert_eq!(
        t.client.about_get().await.unwrap().user.email_address,
        EMAIL
    );
    assert!(t.drive.requests().contains(&"POST /token".to_string()));
    assert!(t.provider.list_shared_drives().await.unwrap().is_empty());
    assert_eq!(
        t.provider.resolve_my_drive_root_id().await.unwrap().0,
        ROOT_ID
    );
    assert_eq!(t.provider.reserve_ids(3).await.unwrap().len(), 3);

    let a = t.drive.add_file("root", "A", FOLDER, b"");
    t.drive.add_file(ROOT_ID, "B", FOLDER, b"");
    t.drive.add_file(&a, "inside.txt", "text/plain", b"x");
    let item = t.provider.metadata(&FileId(a.clone())).await.unwrap();
    assert_eq!(item.parent_id, Some(FileId(ROOT_ID.into())));
    let missing = t.provider.metadata(&FileId("nope".into())).await;
    assert!(
        matches!(missing, Err(RemoteError::NotFound(_))),
        "{missing:?}"
    );

    t.drive.set_page_size(1);
    let top = t.provider.list_top_level_folders().await.unwrap();
    assert_eq!(names(&top), ["A", "B"]);
    let mut all = Vec::new();
    let mut page = None;
    loop {
        let p = t
            .provider
            .list(&FeedId::MyDrive, page.as_ref())
            .await
            .unwrap();
        assert_eq!(p.items.len(), 1);
        all.extend(p.items);
        match p.next_page_token {
            Some(next) => page = Some(next),
            None => break,
        }
    }
    assert_eq!(names(&all), ["A", "B", "inside.txt"]);
}

fn names(items: &[gdrox_core::RemoteItem]) -> Vec<&str> {
    items.iter().map(|i| i.name.as_str()).collect()
}

#[tokio::test]
async fn changes_page_through_and_downloads_take_a_range() {
    let t = setup().await;
    let feed = FeedId::MyDrive;
    let start = t.provider.start_token(&feed).await.unwrap();
    let folder = t.drive.add_file(ROOT_ID, "Docs", FOLDER, b"");
    let file = t
        .drive
        .add_file(&folder, "notes.txt", "text/plain", b"hello, drive");

    // Read the feed one change per page until it hands out the next start token.
    t.drive.set_page_size(1);
    let (mut token, mut seen) = (start, Vec::new());
    let end = loop {
        let page = t.provider.changes(&feed, &token).await.unwrap();
        seen.extend(page.changes.into_iter().map(|c| c.item.unwrap()));
        match (page.next_page_token, page.new_start_page_token) {
            (Some(next), _) => token = next,
            (None, Some(end)) => break end,
            (None, None) => panic!("a last page needs a new start token"),
        }
    };
    assert_eq!(names(&seen), ["Docs", "notes.txt"]);
    assert_eq!(seen[1].size, Some(12));
    assert!(
        t.provider
            .changes(&feed, &end)
            .await
            .unwrap()
            .changes
            .is_empty()
    );
    let gone = t.provider.changes(&feed, &PageToken("999".into())).await;
    assert!(
        matches!(gone, Err(RemoteError::InvalidChangeToken)),
        "{gone:?}"
    );

    // The head revision by range, then the whole file resumed from byte 7.
    let head = seen[1].head_revision_id.clone().unwrap().0;
    let (status, part) = t
        .client
        .download_revision_range(&file, &head, 0, 4)
        .await
        .unwrap();
    assert_eq!((status, &part[..]), (206, &b"hello"[..]));
    let fs = sim_fs();
    let staged = fs.open_staging(OpId(1)).unwrap();
    fs.write_staged(&staged, 0, b"hello, ").unwrap();
    let id = FileId(file);
    let n = t
        .provider
        .download(&id, &RevisionId("head".into()), 7, &fs, &staged)
        .await
        .unwrap();
    assert_eq!(n, 5);
    let (len, sha256, _) = fs.hash_staged(&staged).unwrap();
    assert_eq!((len, Some(sha256)), (12, seen[1].sha256.clone()));
}

#[tokio::test]
async fn revisions_and_trash_from_another_device() {
    let t = setup().await;
    let file = t.drive.add_file(ROOT_ID, "draft.txt", "text/plain", b"one");
    t.drive.add_revision(&file, b"two");
    let id = FileId(file.clone());
    let revs = t.provider.revisions(&id).await.unwrap();
    assert_eq!(
        revs.iter().map(|r| r.size).collect::<Vec<_>>(),
        [Some(3), Some(3)]
    );
    let (_, old) = t
        .client
        .download_revision_range(&file, &revs[0].id.0, 0, 2)
        .await
        .unwrap();
    assert_eq!(&old[..], b"one");
    assert_eq!(t.drive.content(&file).unwrap(), b"two");

    let start = t.provider.start_token(&FeedId::MyDrive).await.unwrap();
    t.drive.set_trashed(&file, true);
    let page = t.provider.changes(&FeedId::MyDrive, &start).await.unwrap();
    assert!(page.changes[0].item.as_ref().unwrap().trashed);
    let listed = t.provider.list(&FeedId::MyDrive, None).await.unwrap();
    assert!(listed.items.is_empty());
    assert!(t.drive.take_forbidden_calls().is_empty());
}

#[tokio::test]
async fn google_docs_export() {
    let t = setup().await;
    let doc = t
        .drive
        .add_file(ROOT_ID, "Plan", "application/vnd.google-apps.document", b"");
    let fs = sim_fs();
    let staged = fs.open_staging(OpId(1)).unwrap();
    let n = t
        .provider
        .export(&FileId(doc), ExportType::Pdf, &fs, &staged)
        .await
        .unwrap();
    assert_eq!(n, b"Plan exported as application/pdf".len() as u64);
}

/// Raw calls, without the client: the fake refuses deletes and requests without a token.
async fn raw(drive: &FakeDrive, method: reqwest::Method, path: &str, token: bool) -> u16 {
    let http = gdrox_drive::http_client_builder().build().unwrap();
    let mut req = http.request(method, format!("{}{path}", drive.base_url()));
    if token {
        req = req.bearer_auth(ACCESS_TOKEN);
    }
    req.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn delete_and_empty_trash_are_refused_and_recorded() {
    let drive = FakeDrive::start();
    let id = drive.add_file(ROOT_ID, "keep.txt", "text/plain", b"x");
    let del = reqwest::Method::DELETE;
    assert_eq!(
        raw(&drive, del.clone(), &format!("/drive/v3/files/{id}"), true).await,
        403
    );
    assert_eq!(raw(&drive, del, "/drive/v3/files/trash", true).await, 403);
    assert_eq!(
        raw(
            &drive,
            reqwest::Method::POST,
            "/drive/v3/files/emptyTrash",
            true
        )
        .await,
        403
    );
    assert_eq!(drive.take_forbidden_calls().len(), 3);
    assert_eq!(drive.content(&id).unwrap(), b"x");
    assert_eq!(
        raw(&drive, reqwest::Method::GET, "/drive/v3/about", false).await,
        401
    );
}

#[tokio::test]
#[should_panic(expected = "must never call files.delete or emptyTrash")]
async fn a_delete_call_fails_the_test_that_made_it() {
    let drive = FakeDrive::start();
    // The caller ignores the 403, but dropping the fake still fails the test.
    raw(&drive, reqwest::Method::DELETE, "/drive/v3/files/x", true).await;
}

async fn upload_new(t: &Setup, parent: &str, name: &str, data: &[u8]) -> String {
    let id = t.provider.reserve_ids(1).await.unwrap().remove(0).0;
    let meta = json!({"id": id, "name": name, "parents": [parent]});
    let uri = t
        .client
        .initiate_resumable_upload(Some(meta), None, data.len() as u64, Some("text/plain"))
        .await
        .unwrap();
    let total = data.len() as u64;
    match t
        .client
        .upload_resumable_chunk(&uri, 0, total, data.to_vec())
        .await
    {
        Ok(ResumableChunkOutcome::Complete(raw)) => assert_eq!(raw.id, id),
        other => panic!("upload did not complete: {other:?}"),
    }
    id
}

#[tokio::test]
async fn upload_shows_in_changes_and_downloads_by_range() {
    let t = setup().await;
    let feed = FeedId::MyDrive;
    let start = t.provider.start_token(&feed).await.unwrap();
    let folder = t.provider.reserve_ids(1).await.unwrap().remove(0);
    t.provider
        .create_folder(&folder, &FileId(ROOT_ID.into()), "Docs")
        .await
        .unwrap();
    let file = upload_new(&t, &folder.0, "notes.txt", b"hello, drive").await;

    // Read the feed one change per page until it hands out the next start token.
    t.drive.set_page_size(1);
    let (mut token, mut seen) = (start, Vec::new());
    let end = loop {
        let page = t.provider.changes(&feed, &token).await.unwrap();
        seen.extend(page.changes.into_iter().map(|c| c.item.unwrap()));
        match (page.next_page_token, page.new_start_page_token) {
            (Some(next), _) => token = next,
            (None, Some(end)) => break end,
            (None, None) => panic!("a last page needs a new start token"),
        }
    };
    assert_eq!(
        seen.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
        ["Docs", "notes.txt"]
    );
    assert_eq!(seen[1].size, Some(12));
    assert!(
        t.provider
            .changes(&feed, &end)
            .await
            .unwrap()
            .changes
            .is_empty()
    );
    let gone = t.provider.changes(&feed, &PageToken("999".into())).await;
    assert!(
        matches!(gone, Err(RemoteError::InvalidChangeToken)),
        "{gone:?}"
    );

    // The head revision by range, then the whole file resumed from byte 7.
    let head = t
        .client
        .get_metadata(&file)
        .await
        .unwrap()
        .head_revision_id
        .unwrap();
    let (status, part) = t
        .client
        .download_revision_range(&file, &head, 0, 4)
        .await
        .unwrap();
    assert_eq!((status, &part[..]), (206, &b"hello"[..]));
    let fs = sim_fs();
    let staged = fs.open_staging(OpId(1)).unwrap();
    fs.write_staged(&staged, 0, b"hello, ").unwrap();
    let id = FileId(file.clone());
    let n = t
        .provider
        .download(&id, &RevisionId("head".into()), 7, &fs, &staged)
        .await
        .unwrap();
    assert_eq!(n, 5);
    let (len, sha256, _) = fs.hash_staged(&staged).unwrap();
    assert_eq!((len, Some(sha256)), (12, seen[1].sha256.clone()));
}

#[tokio::test]
async fn rename_move_trash_and_revisions() {
    let t = setup().await;
    let file = upload_new(&t, "root", "draft.txt", b"one").await;
    let target = t.drive.add_file(
        ROOT_ID,
        "Archive",
        "application/vnd.google-apps.folder",
        b"",
    );

    // A new revision through an update session.
    let uri = t
        .client
        .initiate_resumable_upload(None, Some(&file), 3, None)
        .await
        .unwrap();
    t.client
        .upload_resumable_chunk(&uri, 0, 3, b"two".to_vec())
        .await
        .unwrap();
    let revs = t.provider.revisions(&FileId(file.clone())).await.unwrap();
    assert_eq!(revs.len(), 2);
    let (_, old) = t
        .client
        .download_revision_range(&file, &revs[0].id.0, 0, 2)
        .await
        .unwrap();
    assert_eq!(&old[..], b"one");
    assert_eq!(t.drive.content(&file).unwrap(), b"two");

    let moved = t
        .client
        .update_file_metadata(&file, Some("final.txt"), Some(&target), Some(ROOT_ID))
        .await
        .unwrap();
    assert_eq!(moved.name.as_deref(), Some("final.txt"));
    assert_eq!(moved.parents, Some(vec![target.clone()]));

    let trashed = t.client.set_trashed(&file, true).await.unwrap();
    assert_eq!(trashed.trashed, Some(true));
    let listed = t.provider.list(&FeedId::MyDrive, None).await.unwrap();
    assert_eq!(
        listed
            .items
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>(),
        ["Archive"]
    );
    assert!(t.drive.take_forbidden_calls().is_empty());
}

#[tokio::test]
async fn interrupted_upload_resumes_from_the_committed_offset() {
    let t = setup().await;
    let id = t.provider.reserve_ids(1).await.unwrap().remove(0).0;
    let meta = json!({"id": id, "name": "big.bin", "parents": ["root"]});
    let uri = t
        .client
        .initiate_resumable_upload(Some(meta), None, 10, None)
        .await
        .unwrap();
    let first = t
        .client
        .upload_resumable_chunk(&uri, 0, 10, b"0123".to_vec())
        .await
        .unwrap();
    assert!(
        matches!(first, ResumableChunkOutcome::Incomplete { next_offset: 4 }),
        "{first:?}"
    );

    // After the interruption, ask where to go on, then send the rest.
    let status = t
        .client
        .query_resumable_upload_offset(&uri, 10)
        .await
        .unwrap();
    assert!(
        matches!(status, ResumableChunkOutcome::Incomplete { next_offset: 4 }),
        "{status:?}"
    );
    let rest = t
        .client
        .upload_resumable_chunk(&uri, 4, 10, b"456789".to_vec())
        .await
        .unwrap();
    assert!(
        matches!(rest, ResumableChunkOutcome::Complete(_)),
        "{rest:?}"
    );
    assert_eq!(t.drive.content(&id).unwrap(), b"0123456789");
    let done = t
        .client
        .query_resumable_upload_offset(&uri, 10)
        .await
        .unwrap();
    assert!(matches!(done, ResumableChunkOutcome::Complete(raw) if raw.id == id));

    // An empty file finishes with one empty PUT.
    let uri = t
        .client
        .initiate_resumable_upload(Some(json!({"name": "e"})), None, 0, None)
        .await;
    let empty = t
        .client
        .upload_resumable_chunk(&uri.unwrap(), 0, 0, vec![])
        .await
        .unwrap();
    assert!(
        matches!(empty, ResumableChunkOutcome::Complete(raw) if raw.size.as_deref() == Some("0"))
    );
}
