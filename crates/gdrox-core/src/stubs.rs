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

//! Google Workspace stub pointer classification and JSON serialization.
//!
//! Workspace native documents (`application/vnd.google-apps.*`) have no raw downloadable
//! bytes or checksums. Gdrox materializes them as tiny JSON pointer files and never syncs
//! edits to the JSON back to Drive.

use serde::{Deserialize, Serialize};

use crate::types::FileId;

pub const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";
pub const SHORTCUT_MIME_TYPE: &str = "application/vnd.google-apps.shortcut";
const WORKSPACE_PREFIX: &str = "application/vnd.google-apps.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StubKind {
    Document,
    Spreadsheet,
    Presentation,
    Drawing,
    Form,
    Site,
    Map,
    Shortcut,
    OtherLink,
}

impl StubKind {
    /// Classifies a Drive MIME type. Returns `None` for real binary files and real folders.
    pub fn from_mime_type(mime_type: &str) -> Option<Self> {
        if mime_type == FOLDER_MIME_TYPE || !mime_type.starts_with(WORKSPACE_PREFIX) {
            return None;
        }
        Some(match mime_type {
            "application/vnd.google-apps.document" => Self::Document,
            "application/vnd.google-apps.spreadsheet" => Self::Spreadsheet,
            "application/vnd.google-apps.presentation" => Self::Presentation,
            "application/vnd.google-apps.drawing" => Self::Drawing,
            "application/vnd.google-apps.form" => Self::Form,
            "application/vnd.google-apps.site" => Self::Site,
            "application/vnd.google-apps.map" => Self::Map,
            SHORTCUT_MIME_TYPE => Self::Shortcut,
            _ => Self::OtherLink,
        })
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Document => ".gdoc",
            Self::Spreadsheet => ".gsheet",
            Self::Presentation => ".gslides",
            Self::Drawing => ".gdraw",
            Self::Form => ".gform",
            Self::Site => ".gsite",
            Self::Map => ".gmap",
            Self::Shortcut => ".gshortcut",
            Self::OtherLink => ".glink",
        }
    }

    pub fn from_filename(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".gdoc") {
            Some(Self::Document)
        } else if lower.ends_with(".gsheet") {
            Some(Self::Spreadsheet)
        } else if lower.ends_with(".gslides") {
            Some(Self::Presentation)
        } else if lower.ends_with(".gdraw") {
            Some(Self::Drawing)
        } else if lower.ends_with(".gform") {
            Some(Self::Form)
        } else if lower.ends_with(".gsite") {
            Some(Self::Site)
        } else if lower.ends_with(".gmap") {
            Some(Self::Map)
        } else if lower.ends_with(".gshortcut") {
            Some(Self::Shortcut)
        } else if lower.ends_with(".glink") {
            Some(Self::OtherLink)
        } else {
            None
        }
    }

    pub fn open_url(self, file_id: &FileId, shortcut_target_id: Option<&FileId>) -> String {
        let id = file_id.0.as_str();
        match self {
            Self::Document => format!("https://docs.google.com/document/d/{id}/edit"),
            Self::Spreadsheet => format!("https://docs.google.com/spreadsheets/d/{id}/edit"),
            Self::Presentation => format!("https://docs.google.com/presentation/d/{id}/edit"),
            Self::Drawing => format!("https://docs.google.com/drawings/d/{id}/edit"),
            Self::Form => format!("https://docs.google.com/forms/d/{id}/edit"),
            Self::Site => format!("https://sites.google.com/d/{id}/edit"),
            Self::Map => format!("https://mymaps.google.com/maps/d/edit?mid={id}"),
            Self::Shortcut => {
                let target = shortcut_target_id.map(|t| t.0.as_str()).unwrap_or(id);
                format!("https://drive.google.com/open?id={target}")
            }
            Self::OtherLink => format!("https://drive.google.com/open?id={id}"),
        }
    }

    /// Appends `authuser` and `resourcekey` hints to the canonical Google URL when present.
    pub fn open_url_with_hints(
        self,
        file_id: &FileId,
        shortcut_target_id: Option<&FileId>,
        email: Option<&str>,
        resource_key: Option<&str>,
    ) -> String {
        append_google_url_hints(
            &self.open_url(file_id, shortcut_target_id),
            email,
            resource_key,
        )
    }
}

/// Appends percent-encoded `authuser` and `resourcekey` query parameters to a Google URL.
pub fn append_google_url_hints(
    base_url: &str,
    email: Option<&str>,
    resource_key: Option<&str>,
) -> String {
    let mut out = base_url.to_string();
    let mut has_query = out.contains('?');
    let mut push_param = |k: &str, v: &str| {
        if v.is_empty() {
            return;
        }
        out.push(if has_query { '&' } else { '?' });
        has_query = true;
        out.push_str(k);
        out.push('=');
        for b in v.as_bytes() {
            match *b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(*b as char);
                }
                byte => {
                    use std::fmt::Write as _;
                    let _ = write!(&mut out, "%{byte:02X}");
                }
            }
        }
    };
    if let Some(em) = email {
        push_param("authuser", em);
    }
    if let Some(rk) = resource_key {
        push_param("resourcekey", rk);
    }
    out
}

pub fn is_drive_folder(mime_type: &str) -> bool {
    mime_type == FOLDER_MIME_TYPE
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StubPayload {
    pub doc_id: String,
    pub url: String,
    pub resource_key: String,
    pub email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
}

impl StubPayload {
    pub fn build(
        kind: StubKind,
        file_id: &FileId,
        resource_key: Option<&str>,
        email: &str,
        shortcut_target_id: Option<&FileId>,
    ) -> Self {
        Self {
            doc_id: file_id.0.clone(),
            url: kind.open_url(file_id, shortcut_target_id),
            resource_key: resource_key.unwrap_or_default().to_string(),
            email: email.to_string(),
            target_id: shortcut_target_id.map(|t| t.0.clone()),
        }
    }

    pub fn open_url_with_hints(&self) -> String {
        append_google_url_hints(
            &self.url,
            (!self.email.is_empty()).then_some(self.email.as_str()),
            (!self.resource_key.is_empty()).then_some(self.resource_key.as_str()),
        )
    }

    pub fn to_json_bytes(&self) -> Vec<u8> {
        // Deterministic pretty JSON with trailing newline.
        let mut s = serde_json::to_string_pretty(self).expect("StubPayload serialization");
        s.push('\n');
        s.into_bytes()
    }
}

/// Strips the stub extension when projecting a local stub rename back to Drive.
/// Callers must ONLY invoke this when `synced_node.is_stub == true`.
pub fn strip_stub_extension(local_name: &str, kind: StubKind) -> &str {
    // Case-insensitive, like `from_filename`: `Notes.GDOC` is still a Doc named `Notes` (#194).
    let ext = kind.extension();
    match local_name.len().checked_sub(ext.len()) {
        Some(cut)
            if local_name.is_char_boundary(cut) && local_name[cut..].eq_ignore_ascii_case(ext) =>
        {
            &local_name[..cut]
        }
        _ => local_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_workspace_mime_types_and_excludes_folders_and_binaries() {
        assert_eq!(StubKind::from_mime_type(FOLDER_MIME_TYPE), None);
        assert_eq!(StubKind::from_mime_type("application/pdf"), None);
        assert_eq!(
            StubKind::from_mime_type("application/vnd.google-apps.document"),
            Some(StubKind::Document)
        );
        assert_eq!(
            StubKind::from_mime_type("application/vnd.google-apps.spreadsheet"),
            Some(StubKind::Spreadsheet)
        );
        assert_eq!(
            StubKind::from_mime_type("application/vnd.google-apps.presentation"),
            Some(StubKind::Presentation)
        );
        assert_eq!(
            StubKind::from_mime_type(SHORTCUT_MIME_TYPE),
            Some(StubKind::Shortcut)
        );
        assert_eq!(
            StubKind::from_mime_type("application/vnd.google-apps.vid"),
            Some(StubKind::OtherLink)
        );
    }

    #[test]
    fn stub_json_roundtrips_and_strips_extension() {
        let id = FileId("1AbCdef".into());
        let payload =
            StubPayload::build(StubKind::Document, &id, Some("rk1"), "u@example.com", None);
        let bytes = payload.to_json_bytes();
        let parsed: StubPayload = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed, payload);
        assert_eq!(
            parsed.url,
            "https://docs.google.com/document/d/1AbCdef/edit"
        );
        assert_eq!(
            strip_stub_extension("Notes.gdoc", StubKind::Document),
            "Notes"
        );
        assert_eq!(
            strip_stub_extension("Notes.gdoc.gdoc", StubKind::Document),
            "Notes.gdoc"
        );
        assert_eq!(
            strip_stub_extension("Notes.GDOC", StubKind::Document),
            "Notes"
        );
        assert_eq!(strip_stub_extension("é.gDoc", StubKind::Document), "é");
        assert_eq!(strip_stub_extension("doc", StubKind::Document), "doc");
    }
}
