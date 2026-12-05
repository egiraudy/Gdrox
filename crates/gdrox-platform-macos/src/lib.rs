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

//! macOS platform integration for Gdrox: Keychain secret store, App Group short-path
//! socket layout, validated URL launching, and profile metadata store.

pub mod bridge;
pub mod host;
pub mod local_fs;
pub mod lock;
pub mod profile_store;
pub mod watcher;

pub use host::{MACOS_SUN_PATH_MAX, MacOsHost, device_name, validate_google_url};
pub use local_fs::{
    CachedFileHash, LocalScanOutput, MacOsLocalFs, ScanMode, scan_local_cached_into_db,
};
pub use lock::ProfileLock;
pub use profile_store::ProfileStore;
pub use watcher::{DirtyScan, MacOsWatcher};
