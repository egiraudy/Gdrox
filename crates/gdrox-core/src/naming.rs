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

//! Portable Drive-to-local naming policy, Unicode/case key normalization,
//! deterministic sibling collision disambiguation, and ignore classification.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::stubs::StubKind;
use crate::types::{CaseSensitivity, FileId, Normalization, VolumeRules};

/// Look-alike modifier letter colon (U+A789) used to project literal `:` in Drive names
/// on macOS (where on-disk `:` is displayed as `/` by Finder).
pub const LOOKALIKE_COLON: char = '\u{A789}';

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

impl VolumeRules {
    pub fn macos_apfs_default() -> Self {
        Self {
            case_sensitivity: CaseSensitivity::Insensitive,
            normalization: Normalization::Nfd,
            max_name_bytes: 255,
            disallow_windows_reserved: false,
            slash_maps_to_colon: true,
        }
    }

    /// macOS rules plus Windows-safe names, for roots that may be copied to Windows.
    pub fn portable_strict() -> Self {
        Self {
            case_sensitivity: CaseSensitivity::Insensitive,
            normalization: Normalization::Nfd,
            max_name_bytes: 255,
            disallow_windows_reserved: true,
            slash_maps_to_colon: true,
        }
    }
}

/// Computes the collision-detection key for a filename under the volume's case & normalization rules.
pub fn name_key(name: &str, rules: &VolumeRules) -> String {
    let normalized: String = match rules.normalization {
        Normalization::Nfd => name.nfd().collect(),
        Normalization::Nfc => name.nfc().collect(),
        Normalization::None => name.to_string(),
    };
    match rules.case_sensitivity {
        CaseSensitivity::Insensitive => normalized.to_lowercase(),
        CaseSensitivity::Sensitive => normalized,
    }
}

/// Normalizes a newly created local filename to NFC when projecting upward to Drive.
pub fn local_name_to_drive_name(
    local_name: &str,
    stub_kind: Option<StubKind>,
    rules: &VolumeRules,
) -> String {
    let without_stub = match stub_kind {
        Some(kind) => crate::stubs::strip_stub_extension(local_name, kind),
        None => local_name,
    };
    // On macOS, a local `:` represents a `/` in Finder.
    let unmapped: String = if rules.slash_maps_to_colon {
        without_stub.replace(':', "/")
    } else {
        without_stub.to_string()
    };
    unmapped.nfc().collect()
}

/// Sanitizes a single Drive filename into a valid base local filename (before sibling disambiguation).
pub fn sanitize_drive_name(
    drive_name: &str,
    stub_kind: Option<StubKind>,
    file_id: &FileId,
    rules: &VolumeRules,
) -> String {
    let mut out = String::with_capacity(drive_name.len());
    for ch in drive_name.chars() {
        match ch {
            // macOS stores `:` on disk, which Finder displays as `/`; Windows forbids `:`.
            '/' if rules.slash_maps_to_colon && !rules.disallow_windows_reserved => out.push(':'),
            '/' => out.push('_'),
            // `:` is the on-disk `/` on macOS and is reserved on Windows.
            ':' if rules.slash_maps_to_colon || rules.disallow_windows_reserved => {
                out.push(LOOKALIKE_COLON)
            }
            '\0'..='\x1f' | '\x7f' => out.push('_'),
            '<' | '>' | '"' | '\\' | '|' | '?' | '*' if rules.disallow_windows_reserved => {
                out.push('_')
            }
            _ => out.push(ch),
        }
    }

    if rules.disallow_windows_reserved {
        let trimmed_len = out.trim_end_matches([' ', '.']).len();
        if trimmed_len < out.len() {
            let tail_count = out[trimmed_len..].chars().count();
            out.truncate(trimmed_len);
            for _ in 0..tail_count {
                out.push('_');
            }
        }
    }

    if out.is_empty() || out == "." || out == ".." {
        out = "_".to_string();
    }

    if rules.disallow_windows_reserved && is_windows_reserved_device_name(&out) {
        out.insert(0, '_');
    }

    if let Some(kind) = stub_kind {
        out.push_str(kind.extension());
    }

    if out.len() > rules.max_name_bytes {
        let hash = short_id_hash(file_id, 4);
        out = truncate_with_suffix(&out, &format!(" ({hash})"), rules.max_name_bytes);
    }

    out
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

pub fn short_id_hash(file_id: &FileId, hex_len: usize) -> String {
    let digest = Sha256::digest(file_id.0.as_bytes());
    let mut hex = String::with_capacity(hex_len);
    for b in digest {
        if hex.len() >= hex_len {
            break;
        }
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex.truncate(hex_len);
    hex
}

/// Splits a filename into `(stem, ext_with_dot)` while respecting dotfiles like `.gitignore`.
fn split_stem_and_ext(name: &str) -> (&str, &str) {
    if let Some(dot_idx) = name.rfind('.')
        && dot_idx > 0
        && dot_idx + 1 < name.len()
        && name.len() - dot_idx <= 16
    {
        return (&name[..dot_idx], &name[dot_idx..]);
    }
    (name, "")
}

/// Inserts `suffix` before the extension and ensures the resulting UTF-8 byte length <= `max_bytes`.
pub fn truncate_with_suffix(name: &str, suffix: &str, max_bytes: usize) -> String {
    let (stem, ext) = split_stem_and_ext(name);
    let reserved = suffix.len() + ext.len();
    if reserved >= max_bytes {
        // Extreme edge case: extension alone exceeds budget; truncate whole name.
        let budget = max_bytes.saturating_sub(suffix.len());
        let mut head = truncate_utf8_boundary(name, budget).to_string();
        head.push_str(suffix);
        return head;
    }
    let stem_budget = max_bytes - reserved;
    let head = truncate_utf8_boundary(stem, stem_budget);
    format!("{head}{suffix}{ext}")
}

fn truncate_utf8_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[derive(Debug, Clone)]
pub struct SiblingCandidate {
    pub file_id: FileId,
    pub drive_name: String,
    pub stub_kind: Option<StubKind>,
    pub created_time: Option<Timestamp>,
    /// Existing local name from `synced_node`, kept stable if the Drive name has not changed.
    pub existing_local_name: Option<String>,
    pub existing_drive_name: Option<String>,
    /// Renamed away on this Mac while Drive kept its name: the rename is about to be pushed, so
    /// the name is as good as free for a sibling that Drive renamed into it (#298).
    pub renamed_locally: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignedName {
    pub local_name: String,
    pub name_key: String,
    pub was_disambiguated: bool,
}

/// Assigns deterministic, collision-free local names to all siblings inside one folder.
///
/// Guarantees:
/// - Existing assignments stay stable when a sibling's Drive name hasn't changed and doesn't collide.
/// - Among newly assigned colliding items, oldest `created_time` (then smallest `file_id`) wins the base name.
/// - Disambiguated items receive ` (<short_id_hash>)` before the extension, lengthening on hash collision.
pub fn resolve_sibling_names(
    candidates: &[SiblingCandidate],
    rules: &VolumeRules,
) -> HashMap<FileId, AssignedName> {
    let mut used_keys: HashSet<String> = HashSet::new();
    let mut result: HashMap<FileId, AssignedName> = HashMap::new();
    let mut remaining: Vec<&SiblingCandidate> = Vec::new();

    // Pass 1: preserve stable existing assignments whose Drive name did not change.
    let mut pinned: Vec<&SiblingCandidate> = candidates
        .iter()
        .filter(|c| {
            !c.renamed_locally
                && c.existing_local_name.is_some()
                && c.existing_drive_name.as_deref() == Some(c.drive_name.as_str())
        })
        .collect();
    pinned.sort_by(|a, b| a.file_id.cmp(&b.file_id));

    for c in pinned {
        let existing = c.existing_local_name.as_ref().unwrap();
        let key = name_key(existing, rules);
        if used_keys.insert(key.clone()) {
            let base = sanitize_drive_name(&c.drive_name, c.stub_kind, &c.file_id, rules);
            let was_disambiguated = existing != &base;
            result.insert(
                c.file_id.clone(),
                AssignedName {
                    local_name: existing.clone(),
                    name_key: key,
                    was_disambiguated,
                },
            );
        } else {
            remaining.push(c);
        }
    }

    for c in candidates {
        if !result.contains_key(&c.file_id) && !remaining.iter().any(|r| r.file_id == c.file_id) {
            remaining.push(c);
        }
    }

    // Pass 2: sort remaining deterministically: oldest created_time first, then file_id.
    // A sibling renamed away on this Mac yields the base name to the others.
    remaining.sort_by(|a, b| {
        a.renamed_locally.cmp(&b.renamed_locally).then_with(|| {
            match (a.created_time, b.created_time) {
                (Some(ta), Some(tb)) => ta.cmp(&tb).then_with(|| a.file_id.cmp(&b.file_id)),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.file_id.cmp(&b.file_id),
            }
        })
    });

    for c in remaining {
        let base = sanitize_drive_name(&c.drive_name, c.stub_kind, &c.file_id, rules);
        let base_key = name_key(&base, rules);
        if used_keys.insert(base_key.clone()) {
            result.insert(
                c.file_id.clone(),
                AssignedName {
                    local_name: base,
                    name_key: base_key,
                    was_disambiguated: false,
                },
            );
            continue;
        }

        // Collision: append short hash of file_id, lengthening if needed.
        let mut chosen = None;
        for hex_len in [4usize, 6, 8, 12, 16] {
            let suffix = format!(" ({})", short_id_hash(&c.file_id, hex_len));
            let candidate_name = truncate_with_suffix(&base, &suffix, rules.max_name_bytes);
            let key = name_key(&candidate_name, rules);
            if used_keys.insert(key.clone()) {
                chosen = Some((candidate_name, key));
                break;
            }
        }

        let (local_name, key) = chosen.expect("16-hex-char SHA-256 prefix must be unique");
        result.insert(
            c.file_id.clone(),
            AssignedName {
                local_name,
                name_key: key,
                was_disambiguated: true,
            },
        );
    }

    result
}

/// Classification of ignored local filenames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreKind {
    NotIgnored,
    /// OS-generated metadata junk (`.DS_Store`, `._*`, `Icon\r`, `Thumbs.db`) that
    /// should not block selective-sync unchecking of an otherwise clean folder.
    DisposableOsMetadata,
    /// Editor swap/lock/temp files or internal Gdrox directories that are never uploaded
    /// and never silently deleted.
    TempOrInternal,
}

/// Prefix of the temporary names the planner uses to untangle local rename cycles. A name left
/// by a crash is never uploaded, and a synced file found under one is moved on, not renamed on
/// Drive (#170).
pub const CYCLE_TEMP_PREFIX: &str = ".gdrox-cycle-";

pub fn classify_ignore(name: &str) -> IgnoreKind {
    if name == ".DS_Store"
        || name.starts_with("._")
        || name == "Icon\r"
        || name.eq_ignore_ascii_case("Thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
    {
        return IgnoreKind::DisposableOsMetadata;
    }

    if name == ".gdrox-internal"
        || name == ".gdrox-marker"
        || name.starts_with(CYCLE_TEMP_PREFIX)
        || name.starts_with("~$")
        || name.starts_with(".~lock.")
        || name.starts_with(".#")
        || name.ends_with(".swp")
        || name.ends_with(".swo")
        || name.ends_with(".tmp")
        || name.ends_with(".part")
        || name.ends_with(".crdownload")
        || (name.ends_with('~') && name.len() > 1)
    {
        return IgnoreKind::TempOrInternal;
    }

    IgnoreKind::NotIgnored
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(secs).unwrap()
    }

    #[test]
    fn resolves_duplicate_case_and_unicode_normalization_collisions() {
        let rules = VolumeRules::macos_apfs_default();
        let candidates = vec![
            SiblingCandidate {
                file_id: FileId("id-newer".into()),
                drive_name: "Report.pdf".into(),
                stub_kind: None,
                created_time: Some(ts(200)),
                existing_local_name: None,
                existing_drive_name: None,
                renamed_locally: false,
            },
            SiblingCandidate {
                file_id: FileId("id-older".into()),
                drive_name: "report.pdf".into(),
                stub_kind: None,
                created_time: Some(ts(100)),
                existing_local_name: None,
                existing_drive_name: None,
                renamed_locally: false,
            },
            // NFC "Cafe\u{00e9}" vs NFD "Cafe\u{0301}"
            SiblingCandidate {
                file_id: FileId("id-nfc".into()),
                drive_name: "Caf\u{00e9}.txt".into(),
                stub_kind: None,
                created_time: Some(ts(100)),
                existing_local_name: None,
                existing_drive_name: None,
                renamed_locally: false,
            },
            SiblingCandidate {
                file_id: FileId("id-nfd".into()),
                drive_name: "Cafe\u{0301}.txt".into(),
                stub_kind: None,
                created_time: Some(ts(200)),
                existing_local_name: None,
                existing_drive_name: None,
                renamed_locally: false,
            },
        ];

        let assigned = resolve_sibling_names(&candidates, &rules);
        assert_eq!(
            assigned[&FileId("id-older".into())].local_name,
            "report.pdf"
        );
        assert!(!assigned[&FileId("id-older".into())].was_disambiguated);

        let newer = &assigned[&FileId("id-newer".into())];
        assert!(newer.was_disambiguated);
        assert!(newer.local_name.starts_with("Report ("));
        assert!(newer.local_name.ends_with(").pdf"));

        assert_eq!(
            assigned[&FileId("id-nfc".into())].local_name,
            "Caf\u{00e9}.txt"
        );
        assert!(assigned[&FileId("id-nfd".into())].was_disambiguated);
        // All name keys are strictly distinct
        let keys: HashSet<_> = assigned.values().map(|a| &a.name_key).collect();
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn preserves_stable_assignment_when_oldest_disappears() {
        let rules = VolumeRules::macos_apfs_default();
        let candidates = vec![SiblingCandidate {
            file_id: FileId("id-b".into()),
            drive_name: "Budget.pdf".into(),
            stub_kind: None,
            created_time: Some(ts(200)),
            existing_local_name: Some("Budget (a3f9).pdf".into()),
            existing_drive_name: Some("Budget.pdf".into()),
            renamed_locally: false,
        }];
        let assigned = resolve_sibling_names(&candidates, &rules);
        assert_eq!(
            assigned[&FileId("id-b".into())].local_name,
            "Budget (a3f9).pdf"
        );
        assert!(assigned[&FileId("id-b".into())].was_disambiguated);
    }

    #[test]
    fn sanitizes_slashes_colons_windows_reserved_and_overlong_utf8() {
        let mac = VolumeRules::macos_apfs_default();
        let id = FileId("file-123".into());
        assert_eq!(
            sanitize_drive_name("Q1/Q2:2026", None, &id, &mac),
            "Q1:Q2\u{A789}2026"
        );
        assert_eq!(sanitize_drive_name("..", None, &id, &mac), "_");
        assert_eq!(
            sanitize_drive_name("Notes", Some(StubKind::Document), &id, &mac),
            "Notes.gdoc"
        );

        let strict = VolumeRules::portable_strict();
        assert_eq!(
            sanitize_drive_name("CON.txt", None, &id, &strict),
            "_CON.txt"
        );
        // #197: Windows-safe names on a Mac: no on-disk `:`, yet a Finder `/` (on-disk `:`)
        // still goes back to Drive as `/`.
        assert_eq!(
            sanitize_drive_name("Q1/Q2:2026", None, &id, &strict),
            "Q1_Q2\u{A789}2026"
        );
        assert_eq!(local_name_to_drive_name("a:b", None, &strict), "a/b");
        // #197: a volume without the macOS mapping (Linux) keeps `:` and turns `/` into `_`.
        let linux = VolumeRules {
            slash_maps_to_colon: false,
            ..VolumeRules::macos_apfs_default()
        };
        assert_eq!(
            sanitize_drive_name("Q1/Q2:2026", None, &id, &linux),
            "Q1_Q2:2026"
        );
        assert_eq!(local_name_to_drive_name("a:b", None, &linux), "a:b");
        assert_eq!(sanitize_drive_name("hello.", None, &id, &strict), "hello_");

        let long_name = format!("{}.txt", "é".repeat(200)); // 400 UTF-8 bytes
        let truncated = sanitize_drive_name(&long_name, None, &id, &mac);
        assert!(truncated.len() <= 255);
        assert!(truncated.ends_with(").txt"));
    }

    #[test]
    fn real_gdoc_file_and_google_doc_coexist() {
        let rules = VolumeRules::macos_apfs_default();
        let candidates = vec![
            SiblingCandidate {
                file_id: FileId("real-bin".into()),
                drive_name: "Notes.gdoc".into(),
                stub_kind: None,
                created_time: Some(ts(100)),
                existing_local_name: None,
                existing_drive_name: None,
                renamed_locally: false,
            },
            SiblingCandidate {
                file_id: FileId("google-doc".into()),
                drive_name: "Notes".into(),
                stub_kind: Some(StubKind::Document),
                created_time: Some(ts(200)),
                existing_local_name: None,
                existing_drive_name: None,
                renamed_locally: false,
            },
        ];
        let assigned = resolve_sibling_names(&candidates, &rules);
        assert_eq!(
            assigned[&FileId("real-bin".into())].local_name,
            "Notes.gdoc"
        );
        let doc = &assigned[&FileId("google-doc".into())];
        assert!(doc.was_disambiguated);
        assert!(doc.local_name.ends_with(").gdoc"));
    }

    /// #228: duplicates get different suffixes of the requested length.
    #[test]
    fn short_id_hashes_differ_per_file() {
        let a = short_id_hash(&FileId("file-a".into()), 4);
        let b = short_id_hash(&FileId("file-b".into()), 4);
        assert_eq!(a.len(), 4);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_eq!(short_id_hash(&FileId("file-a".into()), 8).len(), 8);
    }

    #[test]
    fn ignore_classification_separates_os_junk_from_temp_files() {
        // #228: every pattern on its own.
        for os in [
            "Icon\r",
            "Thumbs.db",
            "THUMBS.DB",
            "desktop.ini",
            "Desktop.ini",
        ] {
            assert_eq!(
                classify_ignore(os),
                IgnoreKind::DisposableOsMetadata,
                "{os:?}"
            );
        }
        for temp in [
            ".gdrox-internal",
            ".gdrox-marker",
            "~$report.docx",
            ".~lock.sheet.ods#",
            ".#notes.txt",
            "notes.txt.swp",
            "notes.txt.swo",
            "upload.tmp",
            "video.mp4.part",
            "video.mp4.crdownload",
            "notes.txt~",
        ] {
            assert_eq!(
                classify_ignore(temp),
                IgnoreKind::TempOrInternal,
                "{temp:?}"
            );
        }
        assert_ne!(
            classify_ignore("~"),
            IgnoreKind::TempOrInternal,
            "a file named ~"
        );
        assert_eq!(
            classify_ignore(".DS_Store"),
            IgnoreKind::DisposableOsMetadata
        );
        assert_eq!(
            classify_ignore("._photo.jpg"),
            IgnoreKind::DisposableOsMetadata
        );
        assert_eq!(classify_ignore("Icon\r"), IgnoreKind::DisposableOsMetadata);
        assert_eq!(classify_ignore("~$Budget.xlsx"), IgnoreKind::TempOrInternal);
        assert_eq!(
            classify_ignore(".gdrox-internal"),
            IgnoreKind::TempOrInternal
        );
        assert_eq!(
            classify_ignore(".gdrox-cycle-0-abc"),
            IgnoreKind::TempOrInternal
        );
        assert_eq!(classify_ignore("report.pdf"), IgnoreKind::NotIgnored);
    }
}
