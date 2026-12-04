//! macOS platform integration for Gdrox: Keychain secret store, App Group short-path
//! socket layout, validated URL launching, and profile metadata store.

pub mod bridge;
pub mod host;
pub mod local_fs;
pub mod lock;
pub mod profile_store;
pub mod watcher;

pub use host::{MACOS_SUN_PATH_MAX, MacOsHost, validate_google_url};
pub use local_fs::{CachedFileHash, MacOsLocalFs};
pub use lock::ProfileLock;
pub use profile_store::ProfileStore;
pub use watcher::MacOsWatcher;
