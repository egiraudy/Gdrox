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

//! Single-pass streaming dual hasher computing both SHA-256 and MD5.
//!
//! Older Google Drive files often populate only `md5Checksum` without `sha256Checksum`,
//! while newer files populate both. Computing both in one streaming pass ensures every
//! platform implementation verifies and adopts both old and new Drive items identically.

use md5::Md5;
use sha2::{Digest, Sha256};

pub struct DualHasher {
    sha256: Sha256,
    md5: Md5,
    len: u64,
}

impl DualHasher {
    pub fn new() -> Self {
        Self {
            sha256: Sha256::new(),
            md5: Md5::new(),
            len: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.sha256.update(data);
        self.md5.update(data);
        self.len += data.len() as u64;
    }

    /// Returns `(total_bytes, sha256_hex, md5_hex)` in lowercase hex.
    pub fn finalize(self) -> (u64, String, String) {
        let sha_bytes = self.sha256.finalize();
        let md5_bytes = self.md5.finalize();
        (self.len, hex_lower(&sha_bytes), hex_lower(&md5_bytes))
    }
}

impl Default for DualHasher {
    fn default() -> Self {
        Self::new()
    }
}

pub fn hash_bytes(data: &[u8]) -> (u64, String, String) {
    let mut h = DualHasher::new();
    h.update(data);
    h.finalize()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_test_vectors() {
        let vectors = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
        ];
        for (input, expected_md5) in vectors {
            let (len, _sha, md5) = hash_bytes(input.as_bytes());
            assert_eq!(len, input.len() as u64);
            assert_eq!(md5, expected_md5, "MD5 mismatch for {input:?}");
        }
    }

    #[test]
    fn sha256_matches_fips180_test_vectors() {
        let vectors = [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
        ];
        for (input, expected_sha) in vectors {
            let (_len, sha, _md5) = hash_bytes(input.as_bytes());
            assert_eq!(sha, expected_sha, "SHA-256 mismatch for {input:?}");
        }
    }

    #[test]
    fn dual_hasher_streaming_matches_single_shot() {
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let single = hash_bytes(&payload);
        let mut streaming = DualHasher::new();
        for chunk in payload.chunks(137) {
            streaming.update(chunk);
        }
        assert_eq!(streaming.finalize(), single);
    }
}
