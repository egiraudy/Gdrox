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

//! Portable timezone detection and DST-aware timestamp formatting.
//!
//! Supports IANA timezone identifiers (e.g. `America/Los_Angeles`, `Europe/Paris`, `UTC`)
//! via system `TZif` zoneinfo files (`/var/db/timezone/zoneinfo` on macOS,
//! `/usr/share/zoneinfo` on macOS/Linux), as well as explicit fixed UTC offsets
//! (e.g. `-08:00`, `+05:30`, `UTC+2`) and common short aliases (`PST`, `EST`, `CET`, etc.).

use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, FixedOffset, Local, Utc};

const ZONEINFO_DIRS: &[&str] = &["/var/db/timezone/zoneinfo", "/usr/share/zoneinfo"];

/// A resolved display timezone capable of formatting any UTC timestamp with its
/// local offset and abbreviation (including historical DST transitions for IANA zones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTimeZone {
    name: String,
    kind: TimeZoneKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TimeZoneKind {
    Fixed {
        offset_secs: i32,
        abbr: String,
    },
    Tzif {
        transitions: Vec<i64>,
        type_indices: Vec<usize>,
        types: Vec<LocalTimeType>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalTimeType {
    utoff: i32,
    is_dst: bool,
    abbr: String,
}

impl DisplayTimeZone {
    /// Canonical UTC timezone.
    pub fn utc() -> Self {
        Self {
            name: "UTC".into(),
            kind: TimeZoneKind::Fixed {
                offset_secs: 0,
                abbr: "UTC".into(),
            },
        }
    }

    /// Configured timezone identifier (e.g. `"America/Los_Angeles"`, `"UTC"`, `"-08:00"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Parses a timezone specification (IANA identifier, `UTC`/`GMT`, fixed offset like
    /// `+02:00`/`-08:00`/`UTC-8`, or common short alias like `PST`/`EST`/`CET`).
    pub fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("timezone cannot be empty".into());
        }

        if trimmed.eq_ignore_ascii_case("UTC")
            || trimmed.eq_ignore_ascii_case("GMT")
            || trimmed.eq_ignore_ascii_case("Z")
        {
            return Ok(Self::utc());
        }

        // Fixed UTC offset syntax: +HH:MM, -HH:MM, +HHMM, UTC+HH[:MM], GMT-HH[:MM]
        if let Some((offset_secs, label)) = parse_fixed_offset(trimmed) {
            return Ok(Self {
                name: label.clone(),
                kind: TimeZoneKind::Fixed {
                    offset_secs,
                    abbr: label,
                },
            });
        }

        // Common legacy/short abbreviations.
        if let Some((offset_secs, abbr)) = parse_short_alias(trimmed) {
            return Ok(Self {
                name: abbr.to_string(),
                kind: TimeZoneKind::Fixed {
                    offset_secs,
                    abbr: abbr.to_string(),
                },
            });
        }

        // IANA identifier resolved against system zoneinfo TZif database.
        validate_iana_path_syntax(trimmed)?;
        let bytes =
            read_zoneinfo_bytes(trimmed).ok_or_else(|| format!("unknown timezone '{trimmed}'"))?;
        let kind = parse_tzif(&bytes)
            .ok_or_else(|| format!("invalid TZif data for timezone '{trimmed}'"))?;
        Ok(Self {
            name: trimmed.to_string(),
            kind,
        })
    }

    /// Returns `(FixedOffset, abbreviation)` for `ts` in this timezone.
    pub fn offset_and_abbr(&self, ts: DateTime<Utc>) -> (FixedOffset, &str) {
        match &self.kind {
            TimeZoneKind::Fixed { offset_secs, abbr } => {
                let off = FixedOffset::east_opt(*offset_secs)
                    .unwrap_or_else(|| FixedOffset::east_opt(0).expect("valid UTC offset"));
                (off, abbr.as_str())
            }
            TimeZoneKind::Tzif {
                transitions,
                type_indices,
                types,
            } => {
                let idx = if transitions.is_empty() {
                    0
                } else {
                    let pos = transitions.partition_point(|&t| t <= ts.timestamp());
                    if pos == 0 {
                        types.iter().position(|t| !t.is_dst).unwrap_or(0)
                    } else {
                        type_indices.get(pos - 1).copied().unwrap_or(0)
                    }
                };
                let lt = types.get(idx).or_else(|| types.first());
                match lt {
                    Some(t) => {
                        let off = FixedOffset::east_opt(t.utoff)
                            .unwrap_or_else(|| FixedOffset::east_opt(0).expect("valid UTC offset"));
                        (off, t.abbr.as_str())
                    }
                    None => (FixedOffset::east_opt(0).expect("valid UTC offset"), "UTC"),
                }
            }
        }
    }

    /// Formats `ts` as `YYYY-MM-DD HH:MM:SS <ABBR>` in this timezone.
    pub fn format_timestamp(&self, ts: DateTime<Utc>) -> String {
        let (off, abbr) = self.offset_and_abbr(ts);
        format!(
            "{} {}",
            ts.with_timezone(&off).format("%Y-%m-%d %H:%M:%S"),
            abbr
        )
    }

    /// Formats `ts` as `YYYY-MM-DD HH:MM:SS.mmm <ABBR>` in this timezone (for diagnostic logs).
    pub fn format_timestamp_millis(&self, ts: DateTime<Utc>) -> String {
        let (off, abbr) = self.offset_and_abbr(ts);
        format!(
            "{} {}",
            ts.with_timezone(&off).format("%Y-%m-%d %H:%M:%S%.3f"),
            abbr
        )
    }
}

/// Auto-detects the current host's IANA timezone (e.g. `America/Los_Angeles`).
///
/// Checks `TZ`, then `/etc/localtime` symlink target, falling back to the local
/// UTC offset (e.g. `-08:00`) or `UTC`.
pub fn detect_system_timezone() -> String {
    if let Ok(tz_env) = std::env::var("TZ") {
        let cleaned = tz_env.trim().trim_start_matches(':');
        if !cleaned.is_empty() && DisplayTimeZone::parse(cleaned).is_ok() {
            return cleaned.to_string();
        }
    }

    if let Ok(target) = fs::read_link("/etc/localtime")
        && let Some(iana) = extract_iana_from_zoneinfo_path(&target.to_string_lossy())
        && DisplayTimeZone::parse(&iana).is_ok()
    {
        return iana;
    }

    if let Ok(raw) = fs::read_to_string("/etc/timezone") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && DisplayTimeZone::parse(trimmed).is_ok() {
            return trimmed.to_string();
        }
    }

    let offset_secs = Local::now().offset().local_minus_utc();
    if offset_secs == 0 {
        "UTC".into()
    } else {
        format_fixed_offset(offset_secs)
    }
}

/// Resolves an optional configured timezone string into a usable `DisplayTimeZone`,
/// falling back to the auto-detected system timezone and finally `UTC`.
pub fn resolve_timezone(configured: Option<&str>) -> DisplayTimeZone {
    if let Some(raw) = configured
        && let Ok(tz) = DisplayTimeZone::parse(raw)
    {
        return tz;
    }
    DisplayTimeZone::parse(&detect_system_timezone()).unwrap_or_else(|_| DisplayTimeZone::utc())
}

/// Validates a user-supplied timezone string and returns its canonical stored identifier.
pub fn validate_timezone(spec: &str) -> Result<String, String> {
    let tz = DisplayTimeZone::parse(spec)?;
    Ok(tz.name().to_string())
}

fn extract_iana_from_zoneinfo_path(path: &str) -> Option<String> {
    let marker = "zoneinfo/";
    let idx = path.find(marker)?;
    let rest = &path[idx + marker.len()..];
    // Strip optional POSIX/right prefix used by some Linux distros.
    let cleaned = rest
        .strip_prefix("posix/")
        .or_else(|| rest.strip_prefix("right/"))
        .unwrap_or(rest)
        .trim_matches('/');
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn validate_iana_path_syntax(name: &str) -> Result<(), String> {
    if name.starts_with('/') || name.ends_with('/') || name.contains("..") || name.contains('\\') {
        return Err(format!("invalid timezone identifier '{name}'"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+' | '.'))
    {
        return Err(format!(
            "invalid characters in timezone identifier '{name}'"
        ));
    }
    Ok(())
}

fn read_zoneinfo_bytes(iana: &str) -> Option<Vec<u8>> {
    for base in ZONEINFO_DIRS {
        let mut p = PathBuf::from(base);
        p.push(iana);
        if let Ok(bytes) = fs::read(&p) {
            return Some(bytes);
        }
    }
    None
}

fn format_fixed_offset(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let hours = abs / 3600;
    let mins = (abs % 3600) / 60;
    format!("{sign}{hours:02}:{mins:02}")
}

fn parse_fixed_offset(raw: &str) -> Option<(i32, String)> {
    let s = raw
        .strip_prefix("UTC")
        .or_else(|| raw.strip_prefix("utc"))
        .or_else(|| raw.strip_prefix("GMT"))
        .or_else(|| raw.strip_prefix("gmt"))
        .unwrap_or(raw);
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1i32, r)
    } else {
        let r = s.strip_prefix('-')?;
        (-1i32, r)
    };

    let (h_str, m_str) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 && rest.chars().all(|c| c.is_ascii_digit()) {
        (&rest[..2], &rest[2..])
    } else if (1..=2).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_digit()) {
        (rest, "00")
    } else {
        return None;
    };

    let hours: u32 = h_str.parse().ok()?;
    let mins: u32 = m_str.parse().ok()?;
    if hours > 14 || mins >= 60 {
        return None;
    }
    let total = sign * ((hours * 3600 + mins * 60) as i32);
    if total == 0 {
        return Some((0, "UTC".into()));
    }
    let label = format!("UTC{}", format_fixed_offset(total));
    Some((total, label))
}

fn parse_short_alias(raw: &str) -> Option<(i32, &'static str)> {
    match raw.to_ascii_uppercase().as_str() {
        "PST" => Some((-8 * 3600, "PST")),
        "PDT" => Some((-7 * 3600, "PDT")),
        "MST" => Some((-7 * 3600, "MST")),
        "MDT" => Some((-6 * 3600, "MDT")),
        "CST" => Some((-6 * 3600, "CST")),
        "CDT" => Some((-5 * 3600, "CDT")),
        "EST" => Some((-5 * 3600, "EST")),
        "EDT" => Some((-4 * 3600, "EDT")),
        "CET" => Some((3600, "CET")),
        "CEST" => Some((2 * 3600, "CEST")),
        "BST" => Some((3600, "BST")),
        "IST" => Some((5 * 3600 + 1800, "IST")),
        "JST" => Some((9 * 3600, "JST")),
        "AEST" => Some((10 * 3600, "AEST")),
        _ => None,
    }
}

fn read_be_u32(bytes: &[u8], off: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_be_i32(bytes: &[u8], off: usize) -> Option<i32> {
    let slice: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
    Some(i32::from_be_bytes(slice))
}

fn read_be_i64(bytes: &[u8], off: usize) -> Option<i64> {
    let slice: [u8; 8] = bytes.get(off..off + 8)?.try_into().ok()?;
    Some(i64::from_be_bytes(slice))
}

/// Parses an RFC 8536 TZif v1/v2/v3 file into transition timestamps and local time types.
fn parse_tzif(bytes: &[u8]) -> Option<TimeZoneKind> {
    if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
        return None;
    }
    let version = bytes[4];
    let v1_isutcnt = read_be_u32(bytes, 20)? as usize;
    let v1_isstdcnt = read_be_u32(bytes, 24)? as usize;
    let v1_leapcnt = read_be_u32(bytes, 28)? as usize;
    let v1_timecnt = read_be_u32(bytes, 32)? as usize;
    let v1_typecnt = read_be_u32(bytes, 36)? as usize;
    let v1_charcnt = read_be_u32(bytes, 40)? as usize;

    // Prefer the 64-bit v2/v3 data block when present.
    if version >= b'2' {
        let v1_body_len = v1_timecnt
            .checked_mul(4)?
            .checked_add(v1_timecnt)?
            .checked_add(v1_typecnt.checked_mul(6)?)?
            .checked_add(v1_charcnt)?
            .checked_add(v1_leapcnt.checked_mul(8)?)?
            .checked_add(v1_isstdcnt)?
            .checked_add(v1_isutcnt)?;
        let v2_hdr = 44usize.checked_add(v1_body_len)?;
        if bytes.get(v2_hdr..v2_hdr + 4) == Some(b"TZif") {
            return parse_tzif_block(bytes, v2_hdr, true);
        }
    }

    parse_tzif_block(bytes, 0, false)
}

fn parse_tzif_block(bytes: &[u8], hdr_off: usize, is_64bit: bool) -> Option<TimeZoneKind> {
    let timecnt = read_be_u32(bytes, hdr_off + 32)? as usize;
    let typecnt = read_be_u32(bytes, hdr_off + 36)? as usize;
    let charcnt = read_be_u32(bytes, hdr_off + 40)? as usize;
    if typecnt == 0 {
        return None;
    }

    let mut cur = hdr_off + 44;
    let mut transitions = Vec::with_capacity(timecnt);
    if is_64bit {
        for _ in 0..timecnt {
            transitions.push(read_be_i64(bytes, cur)?);
            cur += 8;
        }
    } else {
        for _ in 0..timecnt {
            transitions.push(i64::from(read_be_i32(bytes, cur)?));
            cur += 4;
        }
    }

    let mut type_indices = Vec::with_capacity(timecnt);
    for _ in 0..timecnt {
        let idx = *bytes.get(cur)? as usize;
        if idx >= typecnt {
            return None;
        }
        type_indices.push(idx);
        cur += 1;
    }

    let mut raw_types = Vec::with_capacity(typecnt);
    for _ in 0..typecnt {
        let utoff = read_be_i32(bytes, cur)?;
        let is_dst = *bytes.get(cur + 4)? != 0;
        let desig_idx = *bytes.get(cur + 5)? as usize;
        raw_types.push((utoff, is_dst, desig_idx));
        cur += 6;
    }

    let abbr_table = bytes.get(cur..cur.checked_add(charcnt)?)?;
    let mut types = Vec::with_capacity(typecnt);
    for (utoff, is_dst, desig_idx) in raw_types {
        let abbr = if desig_idx < abbr_table.len() {
            let tail = &abbr_table[desig_idx..];
            let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            String::from_utf8_lossy(&tail[..nul]).to_string()
        } else {
            format_fixed_offset(utoff)
        };
        types.push(LocalTimeType {
            utoff,
            is_dst,
            abbr,
        });
    }

    Some(TimeZoneKind::Tzif {
        transitions,
        type_indices,
        types,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_valid_system_timezone() {
        let detected = detect_system_timezone();
        assert!(!detected.is_empty());
        let parsed = DisplayTimeZone::parse(&detected).expect("detected timezone must parse");
        assert!(!parsed.format_timestamp(Utc::now()).is_empty());
    }

    #[test]
    fn iana_timezones_apply_winter_and_summer_dst_offsets() {
        let la = DisplayTimeZone::parse("America/Los_Angeles").expect("LA timezone");
        let winter = DateTime::parse_from_rfc3339("2026-12-04T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let summer = DateTime::parse_from_rfc3339("2026-07-04T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(la.format_timestamp(winter), "2026-12-04 12:00:00 PST");
        assert_eq!(la.format_timestamp(summer), "2026-07-04 13:00:00 PDT");

        let paris = DisplayTimeZone::parse("Europe/Paris").expect("Paris timezone");
        assert_eq!(paris.format_timestamp(winter), "2026-12-04 21:00:00 CET");
        assert_eq!(paris.format_timestamp(summer), "2026-07-04 22:00:00 CEST");
    }

    #[test]
    fn fixed_offsets_utc_and_rejects_invalid_specs() {
        let ts = DateTime::parse_from_rfc3339("2026-12-04T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            DisplayTimeZone::parse("UTC").unwrap().format_timestamp(ts),
            "2026-12-04 20:00:00 UTC"
        );
        assert_eq!(
            DisplayTimeZone::parse("+05:30")
                .unwrap()
                .format_timestamp(ts),
            "2026-12-05 01:30:00 UTC+05:30"
        );
        assert!(DisplayTimeZone::parse("../../etc/passwd").is_err());
        assert!(DisplayTimeZone::parse("Mars/Olympus_Mons").is_err());
    }
}
