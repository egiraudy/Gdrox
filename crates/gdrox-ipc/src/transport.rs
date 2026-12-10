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
    if line.len() > MAX_FRAME_BYTES {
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
    let (read_half, mut write_half) = stream.into_split();
    let env = RequestEnvelope {
        version: PROTOCOL_VERSION,
        request,
    };
    write_frame(&mut write_half, &env).await?;
    let mut reader = BufReader::new(read_half);
    read_frame(&mut reader)
        .await?
        .ok_or_else(|| IpcError::Protocol("agent closed connection without response".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BadgeState, Response};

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
