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
//! via `jiff`'s TZDB/TZif support (including post-2037 POSIX footer rules), as well as
//! explicit fixed UTC offsets (e.g. `-08:00`, `+05:30`, `UTC+2`) and common short aliases
//! (`PST`, `EST`, `CET`, etc.).

use std::fs;

use jiff::Timestamp;
use jiff::tz::{Offset, TimeZone};

/// A resolved display timezone capable of formatting any UTC timestamp with its
/// local offset and abbreviation (including historical and future DST transitions for IANA zones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTimeZone {
    name: String,
    kind: TimeZoneKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TimeZoneKind {
    Fixed { offset: Offset, abbr: String },
    Iana(TimeZone),
}

impl DisplayTimeZone {
    /// Canonical UTC timezone.
    pub fn utc() -> Self {
        Self {
            name: "UTC".into(),
            kind: TimeZoneKind::Fixed {
                offset: Offset::UTC,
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
        if let Some((offset_secs, label)) = parse_fixed_offset(trimmed)
            && let Ok(offset) = Offset::from_seconds(offset_secs)
        {
            return Ok(Self {
                name: label.clone(),
                kind: TimeZoneKind::Fixed {
                    offset,
                    abbr: label,
                },
            });
        }

        // Common legacy/short abbreviations.
        if let Some((offset_secs, abbr)) = parse_short_alias(trimmed)
            && let Ok(offset) = Offset::from_seconds(offset_secs)
        {
            return Ok(Self {
                name: abbr.to_string(),
                kind: TimeZoneKind::Fixed {
                    offset,
                    abbr: abbr.to_string(),
                },
            });
        }

        // IANA identifier resolved via jiff's timezone database.
        validate_iana_path_syntax(trimmed)?;
        let tz = TimeZone::get(trimmed).map_err(|_| format!("unknown timezone '{trimmed}'"))?;
        Ok(Self {
            name: trimmed.to_string(),
            kind: TimeZoneKind::Iana(tz),
        })
    }

    /// Returns `(Offset, abbreviation)` for `ts` in this timezone.
    pub fn offset_and_abbr(&self, ts: Timestamp) -> (Offset, String) {
        match &self.kind {
            TimeZoneKind::Fixed { offset, abbr } => (*offset, abbr.clone()),
            TimeZoneKind::Iana(tz) => {
                let info = tz.to_offset_info(ts);
                (info.offset(), info.abbreviation().to_string())
            }
        }
    }

    /// Formats `ts` as `YYYY-MM-DD HH:MM:SS <ABBR>` in this timezone.
    pub fn format_timestamp(&self, ts: Timestamp) -> String {
        let (off, abbr) = self.offset_and_abbr(ts);
        let dt = off.to_datetime(ts);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            abbr
        )
    }

    /// Formats `ts` as `YYYY-MM-DD HH:MM:SS.mmm <ABBR>` in this timezone (for diagnostic logs).
    pub fn format_timestamp_millis(&self, ts: Timestamp) -> String {
        let (off, abbr) = self.offset_and_abbr(ts);
        let dt = off.to_datetime(ts);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            dt.subsec_nanosecond() / 1_000_000,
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

    let offset_secs = TimeZone::system().to_offset(Timestamp::now()).seconds();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_valid_system_timezone() {
        let detected = detect_system_timezone();
        assert!(!detected.is_empty());
        let parsed = DisplayTimeZone::parse(&detected).expect("detected timezone must parse");
        assert!(!parsed.format_timestamp(Timestamp::now()).is_empty());
    }

    #[test]
    fn iana_timezones_apply_winter_and_summer_dst_offsets() {
        let la = DisplayTimeZone::parse("America/Los_Angeles").expect("LA timezone");
        let winter: Timestamp = "2026-12-04T20:00:00Z".parse().unwrap();
        let summer: Timestamp = "2026-07-04T20:00:00Z".parse().unwrap();
        assert_eq!(la.format_timestamp(winter), "2026-12-04 12:00:00 PST");
        assert_eq!(la.format_timestamp(summer), "2026-07-04 13:00:00 PDT");

        let paris = DisplayTimeZone::parse("Europe/Paris").expect("Paris timezone");
        assert_eq!(paris.format_timestamp(winter), "2026-12-04 21:00:00 CET");
        assert_eq!(paris.format_timestamp(summer), "2026-07-04 22:00:00 CEST");
    }

    /// #197: past the file's last transition (2037 here) the footer rule still gives DST.
    #[test]
    fn dst_continues_after_the_last_listed_transition() {
        let at = |s: &str| s.parse::<Timestamp>().unwrap();
        let paris = DisplayTimeZone::parse("Europe/Paris").expect("Paris timezone");
        assert_eq!(
            paris.format_timestamp(at("2050-07-04T20:00:00Z")),
            "2050-07-04 22:00:00 CEST"
        );
        assert_eq!(
            paris.format_timestamp(at("2050-12-04T20:00:00Z")),
            "2050-12-04 21:00:00 CET"
        );
        // Last Sunday of March 2050 is the 27th; the switch is at 01:00 UTC.
        assert_eq!(
            paris.format_timestamp(at("2050-03-27T00:59:59Z")),
            "2050-03-27 01:59:59 CET"
        );
        assert_eq!(
            paris.format_timestamp(at("2050-03-27T01:00:00Z")),
            "2050-03-27 03:00:00 CEST"
        );
        let sydney = DisplayTimeZone::parse("Australia/Sydney").expect("Sydney timezone");
        assert_eq!(
            sydney.format_timestamp(at("2050-01-04T00:00:00Z")),
            "2050-01-04 11:00:00 AEDT"
        );
        assert_eq!(
            sydney.format_timestamp(at("2050-07-04T00:00:00Z")),
            "2050-07-04 10:00:00 AEST"
        );
    }

    #[test]
    fn fixed_offsets_utc_millis_and_rejects_invalid_specs() {
        let ts: Timestamp = "2026-12-04T20:00:00.042900Z".parse().unwrap();
        assert_eq!(
            DisplayTimeZone::parse("UTC").unwrap().format_timestamp(ts),
            "2026-12-04 20:00:00 UTC"
        );
        assert_eq!(
            DisplayTimeZone::parse("UTC")
                .unwrap()
                .format_timestamp_millis(ts),
            "2026-12-04 20:00:00.042 UTC"
        );
        assert_eq!(
            DisplayTimeZone::parse("+05:30")
                .unwrap()
                .format_timestamp(ts),
            "2026-12-05 01:30:00 UTC+05:30"
        );
        assert_eq!(
            DisplayTimeZone::parse("PST").unwrap().format_timestamp(ts),
            "2026-12-04 12:00:00 PST"
        );
        assert!(DisplayTimeZone::parse("../../etc/passwd").is_err());
        assert!(DisplayTimeZone::parse("Mars/Olympus_Mons").is_err());
    }
}
