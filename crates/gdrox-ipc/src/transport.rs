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

use std::os::unix::io::AsRawFd;
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::protocol::{PROTOCOL_VERSION, Request, RequestEnvelope, ResponseEnvelope};

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024; // 32 MiB safety cap per RPC line

#[derive(Debug, Error)]
pub enum IpcError {
    /// No agent is listening: the socket file is missing or nothing accepts on it.
    #[error("agent not running: {0}")]
    NotRunning(String),
    #[error("IPC connection failed: {0}")]
    Connect(String),
    #[error("IPC peer UID mismatch (expected {expected}, got {actual})")]
    UnauthorizedPeer { expected: u32, actual: u32 },
    #[error("IPC protocol error: {0}")]
    Protocol(String),
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Verifies that the connected Unix socket peer belongs to the exact same effective OS user
/// (`getpeereid` on macOS/BSD, `SO_PEERCRED` on Linux). Fails closed on any OS error.
pub fn verify_peer_same_uid(stream: &UnixStream) -> Result<(), IpcError> {
    let fd = stream.as_raw_fd();
    let expected = unsafe { libc::geteuid() };

    #[cfg(target_os = "macos")]
    {
        let mut peer_uid: libc::uid_t = u32::MAX;
        let mut peer_gid: libc::gid_t = u32::MAX;
        let rc = unsafe { libc::getpeereid(fd, &mut peer_uid, &mut peer_gid) };
        if rc != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        if peer_uid != expected {
            return Err(IpcError::UnauthorizedPeer {
                expected,
                actual: peer_uid,
            });
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        if cred.uid != expected {
            return Err(IpcError::UnauthorizedPeer {
                expected,
                actual: cred.uid,
            });
        }
        Ok(())
    }
}

/// Writing to a peer that hung up returns `EPIPE` instead of raising `SIGPIPE`, so a client
/// that quits early can't kill a process that hasn't ignored the signal (#197).
pub fn set_no_sigpipe(stream: &UnixStream) -> Result<(), IpcError> {
    #[cfg(target_os = "macos")]
    {
        let on: libc::c_int = 1;
        let rc = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = stream;
    Ok(())
}

/// Writes a single newline-delimited JSON RPC frame.
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut line =
        serde_json::to_string(msg).map_err(|e| IpcError::Protocol(format!("serialize: {e}")))?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(IpcError::Protocol(
            "outbound IPC frame exceeds limit".into(),
        ));
    }
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single newline-delimited JSON RPC frame. Returns `Ok(None)` on clean EOF.
pub async fn read_frame<R, T>(reader: &mut BufReader<R>) -> Result<Option<T>, IpcError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut line = String::new();
    let n = reader
        .take((MAX_FRAME_BYTES + 1) as u64)
        .read_line(&mut line)
        .await?;
    if n == 0 {
        return Ok(None);
    }
    // The limit is on the JSON; the writer adds a newline after it (#197).
    if line.trim_end_matches('\n').len() > MAX_FRAME_BYTES {
        return Err(IpcError::Protocol("inbound IPC frame exceeds limit".into()));
    }
    let parsed =
        serde_json::from_str(&line).map_err(|e| IpcError::Protocol(format!("deserialize: {e}")))?;
    Ok(Some(parsed))
}

/// Sends a single RPC request to a running `gdrox-agent` Unix socket and returns its response.
pub async fn call_unix_socket(
    socket_path: &Path,
    request: Request,
) -> Result<ResponseEnvelope, IpcError> {
    let stream = UnixStream::connect(socket_path).await.map_err(|e| {
        let msg = format!("{}: {e}", socket_path.display());
        match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                IpcError::NotRunning(msg)
            }
            _ => IpcError::Connect(msg),
        }
    })?;
    verify_peer_same_uid(&stream)?;
    set_no_sigpipe(&stream)?;
    let (read_half, mut write_half) = stream.into_split();
    let env = RequestEnvelope {
        version: PROTOCOL_VERSION,
        request,
    };
    write_frame(&mut write_half, &env).await?;
    let mut reader = BufReader::new(read_half);
    let resp: ResponseEnvelope = read_frame(&mut reader)
        .await?
        .ok_or_else(|| IpcError::Protocol("agent closed connection without response".into()))?;
    check_version(resp.version)?;
    Ok(resp)
}

/// An answer from an agent of another protocol version can't be trusted to mean the same.
fn check_version(version: u32) -> Result<(), IpcError> {
    if version != PROTOCOL_VERSION {
        return Err(IpcError::Protocol(format!(
            "agent speaks protocol version {version}, this client {PROTOCOL_VERSION}; restart the agent after updating"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BadgeState, Response};

    /// #197: a frame of exactly the limit is read (the newline isn't counted); one byte more
    /// is refused.
    #[tokio::test]
    async fn frame_limit_counts_the_json_not_the_newline() {
        let json_of_len = |n: usize| format!("\"{}\"\n", "a".repeat(n - 2));
        let at_limit = json_of_len(MAX_FRAME_BYTES);
        let mut reader = BufReader::new(at_limit.as_bytes());
        let got: Option<String> = read_frame(&mut reader).await.unwrap();
        assert_eq!(got.map(|s| s.len()), Some(MAX_FRAME_BYTES - 2));

        let over = json_of_len(MAX_FRAME_BYTES + 1);
        let mut reader = BufReader::new(over.as_bytes());
        assert!(read_frame::<_, String>(&mut reader).await.is_err());
    }

    /// #197: an answer in another protocol version is refused, not misread.
    #[tokio::test]
    async fn an_answer_from_another_protocol_version_is_refused() {
        let dir = std::env::temp_dir().join(format!("gdrox-ipc-197-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("a.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut r = BufReader::new(r);
            let _: Option<RequestEnvelope> = read_frame(&mut r).await.unwrap();
            let mut resp = ResponseEnvelope::ok(Response::Pong {
                profile_id: "p".into(),
            });
            resp.version = PROTOCOL_VERSION + 1;
            write_frame(&mut w, &resp).await.unwrap();
        });
        let err = call_unix_socket(&sock, Request::Ping).await.unwrap_err();
        assert!(
            matches!(err, IpcError::Protocol(ref m) if m.contains("protocol version")),
            "{err}"
        );
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #197: IPC sockets report a hung-up peer as an error instead of raising SIGPIPE.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn sockets_never_raise_sigpipe() {
        let (a, _b) = UnixStream::pair().unwrap();
        set_no_sigpipe(&a).unwrap();
        let mut on: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                a.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&mut on as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_ne!(on, 0);
    }

    #[tokio::test]
    async fn framed_rpc_roundtrips_over_duplex_stream() {
        let (mut client, server) = tokio::io::duplex(4096);
        let (s_read, mut s_write) = tokio::io::split(server);

        let srv = tokio::spawn(async move {
            let mut reader = BufReader::new(s_read);
            let req: RequestEnvelope = read_frame(&mut reader).await.unwrap().unwrap();
            assert_eq!(req.version, PROTOCOL_VERSION);
            assert!(matches!(req.request, Request::BadgeStatus { .. }));
            let resp = ResponseEnvelope::ok(Response::Badge {
                state: BadgeState::Synced,
            });
            write_frame(&mut s_write, &resp).await.unwrap();
        });

        let req = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request: Request::BadgeStatus {
                rel_path: "Work/spec.md".into(),
            },
        };
        write_frame(&mut client, &req).await.unwrap();
        let mut c_reader = BufReader::new(client);
        let resp: ResponseEnvelope = read_frame(&mut c_reader).await.unwrap().unwrap();
        assert!(resp.ok);
        assert!(matches!(
            resp.payload,
            Some(Response::Badge {
                state: BadgeState::Synced
            })
        ));
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn large_frame_above_8mib_succeeds_within_32mib_cap() {
        let (mut client, server) = tokio::io::duplex(256 * 1024);
        let (s_read, mut s_write) = tokio::io::split(server);

        let large_text = "x".repeat(9 * 1024 * 1024);
        let expected_len = large_text.len();

        let srv = tokio::spawn(async move {
            let mut reader = BufReader::new(s_read);
            let req: RequestEnvelope = read_frame(&mut reader).await.unwrap().unwrap();
            assert!(matches!(req.request, Request::Ping));
            let resp = ResponseEnvelope::ok(Response::Message { text: large_text });
            write_frame(&mut s_write, &resp).await.unwrap();
        });

        let req = RequestEnvelope {
            version: PROTOCOL_VERSION,
            request: Request::Ping,
        };
        write_frame(&mut client, &req).await.unwrap();
        let mut c_reader = BufReader::new(client);
        let resp: ResponseEnvelope = read_frame(&mut c_reader).await.unwrap().unwrap();
        assert!(resp.ok);
        match resp.payload {
            Some(Response::Message { text }) => assert_eq!(text.len(), expected_len),
            other => panic!("unexpected payload: {other:?}"),
        }
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn folder_pending_rpc_roundtrips_with_minimal_payload() {
        let (mut client, server) = tokio::io::duplex(4096);
        let (s_read, mut s_write) = tokio::io::split(server);

        let srv = tokio::spawn(async move {
            let mut reader = BufReader::new(s_read);
            let req: RequestEnvelope = read_frame(&mut reader).await.unwrap().unwrap();
            assert!(matches!(req.request, Request::GetFolderPending));
            let mut map = std::collections::HashMap::new();
            map.insert("folder-a".to_string(), 42);
            let resp = ResponseEnvelope::ok(Response::FolderPending {
                pending_by_folder: map,
                active_folder_id: Some("folder-a".into()),
            });
            write_frame(&mut s_write, &resp).await.unwrap();
        });

        write_frame(
            &mut client,
            &RequestEnvelope {
                version: PROTOCOL_VERSION,
                request: Request::GetFolderPending,
            },
        )
        .await
        .unwrap();
        let mut c_reader = BufReader::new(client);
        let resp: ResponseEnvelope = read_frame(&mut c_reader).await.unwrap().unwrap();
        assert!(resp.ok);
        match resp.payload {
            Some(Response::FolderPending {
                pending_by_folder,
                active_folder_id,
            }) => {
                assert_eq!(pending_by_folder.get("folder-a"), Some(&42));
                assert_eq!(active_folder_id.as_deref(), Some("folder-a"));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        srv.await.unwrap();
    }
}
