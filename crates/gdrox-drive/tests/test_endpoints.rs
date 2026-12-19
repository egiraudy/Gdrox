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

//! With the `test-endpoints` feature, `DriveClient` and `DriveProvider` send every Drive and
//! token request to the loopback URL in `GDROX_TEST_DRIVE_BASE_URL` (#473). Nothing here talks
//! to Google: the listener is a few lines of raw HTTP on 127.0.0.1.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gdrox_core::{
    CaseSensitivity, FeedId, FileId, Host, HostConditions, HostError, LocalFs, Normalization, OpId,
    PageToken, ProfileId, RemoteProvider, RevisionId, VolumeRules,
};
use gdrox_drive::{
    DriveClient, DriveProvider, OAuthTokens, QuotaConfig, QuotaGovernor, TEST_BASE_URL_ENV,
};
use jiff::Timestamp;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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

/// Answers each request by its request line, and records the lines in arrival order.
async fn serve(listener: TcpListener, seen: Arc<Mutex<Vec<String>>>, port: u16) {
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let seen = seen.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            let n = sock.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let line = head.lines().next().unwrap_or("").to_string();
            seen.lock().unwrap().push(line.clone());
            let path = line.split(' ').nth(1).unwrap_or("");
            let (extra, body) = if path.starts_with("/token") {
                (
                    String::new(),
                    r#"{"access_token":"fresh","expires_in":3600}"#.to_string(),
                )
            } else if path.starts_with("/drive/v3/about") {
                (
                    String::new(),
                    r#"{"user":{"emailAddress":"fake@example.test"}}"#.to_string(),
                )
            } else if path.starts_with("/drive/v3/changes") {
                (
                    String::new(),
                    r#"{"changes":[],"newStartPageToken":"2"}"#.to_string(),
                )
            } else if path.starts_with("/upload/drive/v3/files") {
                (
                    format!("Location: http://127.0.0.1:{port}/session/1\r\n"),
                    "{}".to_string(),
                )
            } else if path.starts_with("/drive/v3/files/f1") {
                (String::new(), "hello".to_string())
            } else {
                (String::new(), "{}".to_string())
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

#[tokio::test]
async fn requests_go_to_the_loopback_override() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(serve(listener, seen.clone(), port));
    // The only test in this process, so nothing else reads the environment at the same time.
    unsafe { std::env::set_var(TEST_BASE_URL_ENV, format!("http://127.0.0.1:{port}")) };

    let tokens = OAuthTokens {
        client_id: "cid".into(),
        client_secret: None,
        refresh_token: "rt".into(),
        access_token: "old".into(),
        // Already expired, so the first call refreshes through the token endpoint.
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

    assert_eq!(
        client.about_get().await.unwrap().user.email_address,
        "fake@example.test"
    );
    let provider = DriveProvider::new(
        client.clone(),
        Arc::new(QuotaGovernor::new(QuotaConfig::default())),
    );
    provider
        .changes(&FeedId::MyDrive, &PageToken("1".into()))
        .await
        .unwrap();
    client
        .initiate_resumable_upload(Some(serde_json::json!({"name": "a"})), None, 5, None)
        .await
        .unwrap();

    let fs = gdrox_sim::SimFs::new(VolumeRules {
        case_sensitivity: CaseSensitivity::Sensitive,
        normalization: Normalization::None,
        max_name_bytes: 255,
        disallow_windows_reserved: false,
        slash_maps_to_colon: true,
    });
    let staged = fs.open_staging(OpId(1)).unwrap();
    provider
        .download(
            &FileId("f1".into()),
            &RevisionId("head".into()),
            0,
            &fs,
            &staged,
        )
        .await
        .unwrap();
    assert_eq!(fs.staged_len(&staged).unwrap(), 5);

    let seen = seen.lock().unwrap().join("\n");
    for expected in [
        "POST /token",
        "GET /drive/v3/about",
        "GET /drive/v3/changes",
        "POST /upload/drive/v3/files?uploadType=resumable",
        "GET /drive/v3/files/f1?alt=media",
    ] {
        assert!(seen.contains(expected), "no `{expected}` in:\n{seen}");
    }
}
