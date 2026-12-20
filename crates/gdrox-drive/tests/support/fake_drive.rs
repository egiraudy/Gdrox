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

//! A local fake of the Drive v3 endpoints Gdrox calls, kept in memory and served over plain HTTP
//! on 127.0.0.1 (#474), so a test can point `GDROX_TEST_DRIVE_BASE_URL` at it (#473).
//!
//! This first slice covers the read side: the token endpoint, `about`, `drives`, `changes`
//! (paged, with `startPageToken`), `files.generateIds`, `files` get and list, revisions,
//! `alt=media` downloads with `Range`, and `export`. Tests seed it with `add_file`,
//! `add_revision` and `set_trashed`; `files` create and patch and resumable uploads come in the
//! next slice of #474. `files.delete` and `emptyTrash` are refused, recorded, and fail the test
//! when the fake drops. Every Drive call needs the fake's bearer token.
//!
//! Simplifications: one user, My Drive only (no Shared Drives), no `md5Checksum` (it reports
//! `sha256Checksum`), `q` supports only `trashed = …`, `'<id>' in parents` and `mimeType = '…'`
//! joined by `and`, and trashing a folder does not mark its children.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const ACCESS_TOKEN: &str = "fake-access-token";
pub const ROOT_ID: &str = "fake-root";
pub const EMAIL: &str = "fake@example.test";
const FOLDER: &str = "application/vnd.google-apps.folder";

pub struct FakeDrive {
    base_url: String,
    state: Arc<Mutex<State>>,
}

impl FakeDrive {
    /// Starts the server on a free loopback port, on its own thread and runtime.
    pub fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::new()));
        let st = state.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = TcpListener::from_std(listener).unwrap();
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(handle(sock, st.clone()));
                }
            });
        });
        FakeDrive { base_url, state }
    }

    /// `http://127.0.0.1:<port>`, the value for `GDROX_TEST_DRIVE_BASE_URL`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Caps every `changes` and `files` page at `n` items, to exercise paging.
    pub fn set_page_size(&self, n: usize) {
        self.state.lock().unwrap().page_size = n.max(1);
    }

    /// Adds a file (one revision holding `data`) or, with the folder MIME type, a folder.
    pub fn add_file(&self, parent: &str, name: &str, mime: &str, data: &[u8]) -> String {
        let mut s = self.state.lock().unwrap();
        let id = s.new_id("file");
        s.insert(id.clone(), name, mime, vec![resolve(parent)], data);
        id
    }

    /// Adds a revision to a file, which becomes its head.
    pub fn add_revision(&self, id: &str, data: &[u8]) {
        let mut s = self.state.lock().unwrap();
        let (rev, now) = (s.new_id("rev"), s.now());
        let f = s.files.get_mut(id).unwrap();
        f.revisions.push(Revision {
            id: rev,
            modified: now.clone(),
            data: data.to_vec(),
        });
        s.changed(id, now);
    }

    /// Moves an item to or out of the trash, as another device would.
    pub fn set_trashed(&self, id: &str, trashed: bool) {
        let mut s = self.state.lock().unwrap();
        let now = s.now();
        s.files.get_mut(id).unwrap().trashed = trashed;
        s.changed(id, now);
    }

    /// The head content of a file, if it exists.
    pub fn content(&self, id: &str) -> Option<Vec<u8>> {
        let s = self.state.lock().unwrap();
        s.files.get(id)?.revisions.last().map(|r| r.data.clone())
    }

    /// Request lines (`METHOD /path`) in arrival order, without query strings.
    pub fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Returns and clears the recorded `files.delete` / `emptyTrash` calls.
    pub fn take_forbidden_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().forbidden)
    }
}

impl Drop for FakeDrive {
    fn drop(&mut self) {
        let forbidden = self.take_forbidden_calls();
        if !forbidden.is_empty() && !std::thread::panicking() {
            panic!("Gdrox must never call files.delete or emptyTrash, but called: {forbidden:?}");
        }
    }
}

struct Revision {
    id: String,
    modified: String,
    data: Vec<u8>,
}

struct File {
    name: String,
    mime: String,
    parents: Vec<String>,
    trashed: bool,
    created: String,
    modified: String,
    version: u64,
    revisions: Vec<Revision>,
}

struct State {
    files: BTreeMap<String, File>,
    /// One entry per change, holding the file id; a page token is an index into it.
    changes: Vec<String>,
    next: u64,
    page_size: usize,
    requests: Vec<String>,
    forbidden: Vec<String>,
}

impl State {
    fn new() -> Self {
        let mut s = State {
            files: BTreeMap::new(),
            changes: Vec::new(),
            next: 0,
            page_size: 1000,
            requests: Vec::new(),
            forbidden: Vec::new(),
        };
        s.insert(ROOT_ID.into(), "My Drive", FOLDER, vec![], b"");
        s.changes.clear();
        s
    }

    fn new_id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{}", self.next)
    }

    /// A fixed clock that ticks once per call, so timestamps are distinct and repeatable.
    fn now(&mut self) -> String {
        self.next += 1;
        jiff::Timestamp::from_second(1_767_225_600 + self.next as i64)
            .unwrap()
            .to_string()
    }

    fn insert(&mut self, id: String, name: &str, mime: &str, parents: Vec<String>, data: &[u8]) {
        let now = self.now();
        let revisions = if mime == FOLDER {
            vec![]
        } else {
            vec![Revision {
                id: self.new_id("rev"),
                modified: now.clone(),
                data: data.to_vec(),
            }]
        };
        let file = File {
            name: name.into(),
            mime: mime.into(),
            parents,
            trashed: false,
            created: now.clone(),
            modified: now,
            version: 1,
            revisions,
        };
        self.files.insert(id.clone(), file);
        self.changes.push(id);
    }

    /// Bumps the version and modified time, and records a change.
    fn changed(&mut self, id: &str, now: String) {
        let f = self.files.get_mut(id).unwrap();
        f.version += 1;
        f.modified = now;
        self.changes.push(id.into());
    }

    fn file_json(&self, id: &str) -> Value {
        let f = &self.files[id];
        let mut v = json!({
            "id": id, "name": f.name, "mimeType": f.mime, "trashed": f.trashed,
            "version": f.version.to_string(), "createdTime": f.created,
            "modifiedTime": f.modified, "ownedByMe": true,
            "capabilities": {"canTrash": id != ROOT_ID, "canEdit": true},
        });
        if !f.parents.is_empty() {
            v["parents"] = json!(f.parents);
        }
        if let Some(head) = f.revisions.last() {
            v["size"] = json!(head.data.len().to_string());
            v["sha256Checksum"] = json!(hex_sha256(&head.data));
            v["headRevisionId"] = json!(head.id);
        }
        v
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
}

impl Request {
    fn q(&self, key: &str) -> Option<&str> {
        self.query.get(key).map(String::as_str)
    }
    fn header(&self, key: &str) -> Option<&str> {
        self.headers.get(key).map(String::as_str)
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn ok(v: Value) -> Response {
    Response {
        status: 200,
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: v.to_string().into_bytes(),
    }
}

/// A Google-style error envelope, which the client turns into a `RemoteError`.
fn error(status: u16, reason: &str, message: &str) -> Response {
    let mut r = ok(json!({"error": {"code": status, "message": message,
        "errors": [{"reason": reason, "message": message}]}}));
    r.status = status;
    r
}

/// Drive's `root` alias for the My Drive folder.
fn resolve(id: &str) -> String {
    if id == "root" { ROOT_ID } else { id }.to_string()
}

fn hex_sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn handle(mut sock: TcpStream, state: Arc<Mutex<State>>) {
    let Some(req) = read_request(&mut sock).await else {
        return;
    };
    let resp = {
        let mut s = state.lock().unwrap();
        s.requests.push(format!("{} {}", req.method, req.path));
        route(&mut s, &req)
    };
    let mut head = format!("HTTP/1.1 {} Fake\r\n", resp.status);
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        resp.body.len()
    ));
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(&resp.body).await;
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 16 * 1024];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = sock.read(&mut tmp).await.ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_string(), first.next()?);
    let url = url::Url::parse(&format!("http://fake{target}")).ok()?;
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[end + 4..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut tmp).await.ok().filter(|n| *n > 0)?;
        body.extend_from_slice(&tmp[..n]);
    }
    // The body is read so the connection closes cleanly; no read endpoint uses it.
    Some(Request {
        method,
        path: url.path().to_string(),
        query: url.query_pairs().into_owned().collect(),
        headers,
    })
}

fn route(s: &mut State, req: &Request) -> Response {
    let seg: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let m = req.method.as_str();
    if m == "DELETE" || req.path.contains("emptyTrash") {
        s.forbidden.push(format!("{m} {}", req.path));
        return error(
            403,
            "forbiddenByGdrox",
            "Gdrox never deletes; it only trashes",
        );
    }
    if seg == ["token"] {
        return ok(
            json!({"access_token": ACCESS_TOKEN, "expires_in": 3600, "token_type": "Bearer"}),
        );
    }
    if req.header("authorization") != Some(format!("Bearer {ACCESS_TOKEN}").as_str()) {
        return error(401, "authError", "missing or wrong access token");
    }
    let id = |i: usize| resolve(seg[i]);
    match (m, &seg[..]) {
        ("GET", ["drive", "v3", "about"]) => ok(json!({"user": {"emailAddress": EMAIL,
            "displayName": "Fake User", "permissionId": "perm-1"}})),
        ("GET", ["drive", "v3", "drives"]) => ok(json!({"drives": []})),
        ("GET", ["drive", "v3", "changes", "startPageToken"]) => {
            ok(json!({"startPageToken": s.changes.len().to_string()}))
        }
        ("GET", ["drive", "v3", "changes"]) => list_changes(s, req),
        ("GET", ["drive", "v3", "files", "generateIds"]) => {
            let count = req.q("count").and_then(|c| c.parse().ok()).unwrap_or(10);
            let ids: Vec<String> = (0..count).map(|_| s.new_id("gen")).collect();
            ok(json!({"ids": ids, "space": "drive"}))
        }
        ("GET", ["drive", "v3", "files"]) => list_files(s, req),
        ("GET", ["drive", "v3", "files", _]) => match s.files.get(&id(3)) {
            None => error(404, "notFound", "file not found"),
            Some(_) if req.q("alt") == Some("media") => media(s, &id(3), None, req),
            Some(_) => ok(s.file_json(&id(3))),
        },
        ("GET", ["drive", "v3", "files", _, "export"]) => match s.files.get(&id(3)) {
            Some(f) if f.mime.starts_with("application/vnd.google-apps.") && f.mime != FOLDER => {
                let mime = req.q("mimeType").unwrap_or("");
                bytes(200, format!("{} exported as {mime}", f.name).into_bytes())
            }
            Some(_) => error(403, "fileNotExportable", "only Google Docs files export"),
            None => error(404, "notFound", "file not found"),
        },
        ("GET", ["drive", "v3", "files", _, "revisions"]) => match s.files.get(&id(3)) {
            None => error(404, "notFound", "file not found"),
            Some(f) => ok(json!({"revisions": f.revisions.iter().map(|r| json!({
                "id": r.id, "modifiedTime": r.modified, "size": r.data.len().to_string(),
                "keepForever": false})).collect::<Vec<_>>()})),
        },
        ("GET", ["drive", "v3", "files", _, "revisions", rev]) => {
            if req.q("alt") != Some("media") {
                return error(
                    400,
                    "badRequest",
                    "only alt=media is supported for revisions.get",
                );
            }
            media(s, &id(3), Some(rev), req)
        }
        _ => error(
            404,
            "notFound",
            &format!("the fake has no {m} {}", req.path),
        ),
    }
}

fn bytes(status: u16, body: Vec<u8>) -> Response {
    Response {
        status,
        headers: vec![("Content-Type".into(), "application/octet-stream".into())],
        body,
    }
}

fn list_changes(s: &State, req: &Request) -> Response {
    let Some(start) = req.q("pageToken").and_then(|t| t.parse::<usize>().ok()) else {
        return error(400, "invalid", "bad page token");
    };
    if start > s.changes.len() {
        return error(410, "invalid", "page token is no longer valid");
    }
    let size = req
        .q("pageSize")
        .and_then(|n| n.parse().ok())
        .unwrap_or(100)
        .min(s.page_size);
    let end = (start + size).min(s.changes.len());
    let changes: Vec<Value> = s.changes[start..end]
        .iter()
        .map(|id| json!({"changeType": "file", "fileId": id, "removed": false, "file": s.file_json(id)}))
        .collect();
    let mut v = json!({"changes": changes});
    if end < s.changes.len() {
        v["nextPageToken"] = json!(end.to_string());
    } else {
        v["newStartPageToken"] = json!(end.to_string());
    }
    ok(v)
}

fn list_files(s: &State, req: &Request) -> Response {
    let mut clauses = Vec::new();
    for clause in req
        .q("q")
        .unwrap_or("")
        .split(" and ")
        .filter(|c| !c.trim().is_empty())
    {
        let c = clause.trim();
        let quoted = |prefix: &str, suffix: &str| {
            c.strip_prefix(prefix)?
                .strip_suffix(suffix)
                .map(str::to_string)
        };
        let test: Box<dyn Fn(&File) -> bool> = if c == "trashed = false" || c == "trashed = true" {
            let want = c.ends_with("true");
            Box::new(move |f| f.trashed == want)
        } else if let Some(p) = quoted("'", "' in parents") {
            let p = resolve(&p);
            Box::new(move |f| f.parents.contains(&p))
        } else if let Some(mime) = quoted("mimeType = '", "'") {
            Box::new(move |f| f.mime == mime)
        } else {
            return error(
                400,
                "invalidQuery",
                &format!("the fake does not support `{c}`"),
            );
        };
        clauses.push(test);
    }
    let ids: Vec<&String> = s
        .files
        .iter()
        .filter(|(id, f)| *id != ROOT_ID && clauses.iter().all(|t| t(f)))
        .map(|(id, _)| id)
        .collect();
    let start = req
        .q("pageToken")
        .and_then(|t| t.parse().ok())
        .unwrap_or(0)
        .min(ids.len());
    let size = req
        .q("pageSize")
        .and_then(|n| n.parse().ok())
        .unwrap_or(100)
        .min(s.page_size);
    let end = (start + size).min(ids.len());
    let files: Vec<Value> = ids[start..end].iter().map(|id| s.file_json(id)).collect();
    let mut v = json!({"files": files, "incompleteSearch": false});
    if end < ids.len() {
        v["nextPageToken"] = json!(end.to_string());
    }
    ok(v)
}

/// Serves a revision's bytes (the head when `rev` is `None`), honouring `Range: bytes=a-[b]`.
fn media(s: &State, id: &str, rev: Option<&str>, req: &Request) -> Response {
    let Some(f) = s.files.get(id) else {
        return error(404, "notFound", "file not found");
    };
    let found = match rev {
        Some(rev) => f.revisions.iter().find(|r| r.id == rev),
        None => f.revisions.last(),
    };
    let Some(r) = found else {
        return error(404, "notFound", "revision not found or not downloadable");
    };
    let len = r.data.len();
    let Some(range) = req.header("range").and_then(|v| v.strip_prefix("bytes=")) else {
        return bytes(200, r.data.clone());
    };
    let (a, b) = range.split_once('-').unwrap_or((range, ""));
    let a: usize = a.parse().unwrap_or(0);
    let b: usize = b.parse().map(|b: usize| b + 1).unwrap_or(len).min(len);
    if a >= b {
        return error(
            416,
            "requestedRangeNotSatisfiable",
            "range starts past the end",
        );
    }
    let mut resp = bytes(206, r.data[a..b].to_vec());
    resp.headers
        .push(("Content-Range".into(), format!("bytes {a}-{}/{len}", b - 1)));
    resp
}
