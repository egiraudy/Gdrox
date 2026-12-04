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

//! Single-writer advisory profile lock (`flock(LOCK_EX | LOCK_NB)`).
//!
//! Guarantees at most one `gdrox-agent` process owns a profile's SQLite database,
//! sync root, and Unix socket at any time.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use gdrox_core::HostError;

pub struct ProfileLock {
    _file: File,
}

impl ProfileLock {
    pub fn acquire(lock_path: &Path) -> Result<Self, HostError> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| HostError::Other(format!("creating lock dir: {e}")))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| HostError::Other(format!("opening {}: {e}", lock_path.display())))?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(HostError::Other(format!(
                "another gdrox-agent is already running for this profile (lock held on {})",
                lock_path.display()
            )));
        }

        let _ = file.set_len(0);
        let _ = writeln!(file, "pid={}", std::process::id());
        let _ = file.flush();

        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_lock_blocks_second_concurrent_writer() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("agent.lock");
        let _first = ProfileLock::acquire(&lock_path).unwrap();
        assert!(ProfileLock::acquire(&lock_path).is_err());
        drop(_first);
        let _second = ProfileLock::acquire(&lock_path).unwrap();
    }
}
