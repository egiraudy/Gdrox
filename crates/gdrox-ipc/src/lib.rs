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

//! Versioned IPC protocol and same-UID Unix domain socket transport for Gdrox.
//!
//! Shared by the Rust CLI (`gdrox`), the SwiftUI menu bar app (`GdroxApp`), and the
//! sandboxed macOS Finder Sync extension (`GdroxFinderSync`) over a single short-path
//! Unix socket (`<= 103` bytes `sun_path`).

pub mod protocol;
pub mod transport;

pub use protocol::{
    ACTIVITY_ACTIONS, ACTIVITY_OUTCOMES, AGENT_MESSAGE_CODES, ActivityItemDto, BUILD, BadgeState,
    CONFLICT_KINDS, ConflictDto, DisambiguatedItemDto, FolderSelectionChangeDto, FolderTreeNodeDto,
    HELD_ITEM_REASONS, HeldItemDto, LocalizedMessage, PERSISTED_MESSAGE_CODES, PROTOCOL_VERSION,
    ProfileSettingsDto, ProfileStatusDto, Request, Response, ResponseEnvelope,
    SAFETY_HOLD_STATUSES, SYNC_PHASE_CODES, SafetyHoldDto, SharedDriveDto, VERSION, VERSION_LINE,
};
pub use transport::{
    IpcError, call_unix_socket, read_frame, set_no_sigpipe, verify_peer_same_uid, write_frame,
};
