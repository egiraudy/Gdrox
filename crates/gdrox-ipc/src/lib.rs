//! Versioned IPC protocol and same-UID Unix domain socket transport for Gdrox.
//!
//! Shared by the Rust CLI (`gdrox`), the SwiftUI menu bar app (`GdroxApp`), and the
//! sandboxed macOS Finder Sync extension (`GdroxFinderSync`) over a single short-path
//! Unix socket (`<= 103` bytes `sun_path`).

pub mod protocol;
pub mod transport;

pub use protocol::{
    ActivityItemDto, BadgeState, ConflictDto, DisambiguatedItemDto, FolderSelectionChangeDto,
    FolderSizeDto, FolderTreeNodeDto, HeldItemDto, PROTOCOL_VERSION, ProfileSettingsDto,
    ProfileStatusDto, Request, Response, ResponseEnvelope, SafetyHoldDto, SharedDriveDto,
};
pub use transport::{IpcError, call_unix_socket, read_frame, verify_peer_same_uid, write_frame};
