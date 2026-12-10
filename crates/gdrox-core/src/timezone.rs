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

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, Utc};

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
        /// The v2+ footer rule, for times after the last listed transition (#197).
        footer: Option<PosixTz>,
    },
}

/// A POSIX TZ rule such as `CET-1CEST,M3.5.0,M10.5.0/3` (RFC 8536 section 3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PosixTz {
    std: LocalTimeType,
    /// Daylight time and its start and end: (type, start rule, start time, end rule, end time).
    dst: Option<(LocalTimeType, PosixDate, i32, PosixDate, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PosixDate {
    /// `Mm.w.d`: day `d` (0 = Sunday) of week `w` (5 = last) of month `m`.
    Month { m: u32, w: u32, d: u32 },
    /// `Jn`: day 1..=365, never counting February 29.
    Julian(u32),
    /// `n`: day 0..=365, counting February 29.
    Ordinal(u32),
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
                footer,
            } => {
                if let Some(rule) = footer
                    && transitions
                        .last()
                        .is_none_or(|&last| ts.timestamp() >= last)
                {
                    let t = rule.local_type_at(ts.timestamp());
                    let off = FixedOffset::east_opt(t.utoff)
                        .unwrap_or_else(|| FixedOffset::east_opt(0).expect("valid UTC offset"));
                    return (off, t.abbr.as_str());
                }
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
            let (mut kind, end) = parse_tzif_block(bytes, v2_hdr, true)?;
            // The footer is `\n<POSIX TZ>\n` right after the 64-bit block. One that doesn't
            // parse is ignored, as before (#197).
            if let TimeZoneKind::Tzif { footer, .. } = &mut kind
                && bytes.get(end) == Some(&b'\n')
                && let Some(len) = bytes[end + 1..].iter().position(|&b| b == b'\n')
            {
                *footer = std::str::from_utf8(&bytes[end + 1..end + 1 + len])
                    .ok()
                    .and_then(PosixTz::parse);
            }
            return Some(kind);
        }
    }

    parse_tzif_block(bytes, 0, false).map(|(kind, _)| kind)
}

impl PosixTz {
    fn parse(s: &str) -> Option<Self> {
        let mut rest = s;
        let std_abbr = take_tz_abbr(&mut rest)?;
        // POSIX offsets are hours west of UTC.
        let std_off = -take_tz_time(&mut rest)?;
        let std = LocalTimeType {
            utoff: std_off,
            is_dst: false,
            abbr: std_abbr,
        };
        if rest.is_empty() {
            return Some(Self { std, dst: None });
        }
        let dst_abbr = take_tz_abbr(&mut rest)?;
        let dst_off = if rest.starts_with(',') {
            std_off + 3600
        } else {
            -take_tz_time(&mut rest)?
        };
        let mut rule = || -> Option<(PosixDate, i32)> {
            rest = rest.strip_prefix(',')?;
            let date = take_posix_date(&mut rest)?;
            let time = if let Some(r) = rest.strip_prefix('/') {
                rest = r;
                take_tz_time(&mut rest)?
            } else {
                2 * 3600
            };
            Some((date, time))
        };
        let (start, start_t) = rule()?;
        let (end, end_t) = rule()?;
        if !rest.is_empty() {
            return None;
        }
        let dst = LocalTimeType {
            utoff: dst_off,
            is_dst: true,
            abbr: dst_abbr,
        };
        Some(Self {
            std,
            dst: Some((dst, start, start_t, end, end_t)),
        })
    }

    fn local_type_at(&self, ts: i64) -> &LocalTimeType {
        let Some((dst, start, start_t, end, end_t)) = &self.dst else {
            return &self.std;
        };
        let Some(year) =
            DateTime::from_timestamp(ts + i64::from(self.std.utoff), 0).map(|d| d.year())
        else {
            return &self.std;
        };
        // Start is given in standard local time, end in daylight local time.
        let (Some(on), Some(off)) = (
            start.utc_at(year, *start_t, self.std.utoff),
            end.utc_at(year, *end_t, dst.utoff),
        ) else {
            return &self.std;
        };
        let in_dst = if on < off {
            ts >= on && ts < off
        } else {
            // Southern hemisphere: daylight time spans the new year.
            !(ts >= off && ts < on)
        };
        if in_dst { dst } else { &self.std }
    }
}

impl PosixDate {
    /// The UTC timestamp of this date in `year` at local `time` (seconds) with offset `utoff`.
    fn utc_at(self, year: i32, time: i32, utoff: i32) -> Option<i64> {
        let date = match self {
            PosixDate::Month { m, w, d } => {
                let first = NaiveDate::from_ymd_opt(year, m, 1)?;
                let first_wd = first.weekday().num_days_from_sunday();
                let mut day = 1 + (d + 7 - first_wd) % 7 + (w - 1) * 7;
                while NaiveDate::from_ymd_opt(year, m, day).is_none() {
                    day -= 7; // week 5 means the last such weekday
                }
                NaiveDate::from_ymd_opt(year, m, day)?
            }
            PosixDate::Julian(n) => {
                let leap = NaiveDate::from_ymd_opt(year, 2, 29).is_some();
                NaiveDate::from_yo_opt(year, if leap && n >= 60 { n + 1 } else { n })?
            }
            PosixDate::Ordinal(n) => NaiveDate::from_yo_opt(year, n + 1)?,
        };
        let midnight = date.and_hms_opt(0, 0, 0)?.and_utc().timestamp();
        Some(midnight + i64::from(time) - i64::from(utoff))
    }
}

/// `std`/`dst` designation: 3+ letters, or `<...>` (e.g. `<+03>`).
fn take_tz_abbr(rest: &mut &str) -> Option<String> {
    let (abbr, tail) = if let Some(r) = rest.strip_prefix('<') {
        let close = r.find('>')?;
        (&r[..close], &r[close + 1..])
    } else {
        let n = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        (&rest[..n], &rest[n..])
    };
    if abbr.len() < 3 {
        return None;
    }
    *rest = tail;
    Some(abbr.to_string())
}

/// `[+-]hh[:mm[:ss]]` in seconds (hours up to 167, as RFC 8536 allows for rule times).
fn take_tz_time(rest: &mut &str) -> Option<i32> {
    let (sign, body) = match rest.as_bytes().first()? {
        b'-' => (-1, &rest[1..]),
        b'+' => (1, &rest[1..]),
        _ => (1, *rest),
    };
    let n = body
        .find(|c: char| !c.is_ascii_digit() && c != ':')
        .unwrap_or(body.len());
    let mut secs = 0i32;
    let parts: Vec<&str> = body[..n].split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    for (i, p) in parts.iter().enumerate() {
        let v: i32 = p.parse().ok()?;
        if (i == 0 && v > 167) || (i > 0 && v > 59) {
            return None;
        }
        secs += v * [3600, 60, 1][i];
    }
    *rest = &body[n..];
    Some(sign * secs)
}

fn take_posix_date(rest: &mut &str) -> Option<PosixDate> {
    let n = rest.find([',', '/']).unwrap_or(rest.len());
    let (tok, tail) = rest.split_at(n);
    let date = if let Some(m) = tok.strip_prefix('M') {
        let v: Vec<u32> = m
            .split('.')
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        let [m, w, d] = v[..] else { return None };
        if !(1..=12).contains(&m) || !(1..=5).contains(&w) || d > 6 {
            return None;
        }
        PosixDate::Month { m, w, d }
    } else if let Some(j) = tok.strip_prefix('J') {
        let n: u32 = j.parse().ok()?;
        if !(1..=365).contains(&n) {
            return None;
        }
        PosixDate::Julian(n)
    } else {
        let n: u32 = tok.parse().ok()?;
        if n > 365 {
            return None;
        }
        PosixDate::Ordinal(n)
    };
    *rest = tail;
    Some(date)
}

/// One data block, and the offset just past it (where a v2+ footer starts).
fn parse_tzif_block(bytes: &[u8], hdr_off: usize, is_64bit: bool) -> Option<(TimeZoneKind, usize)> {
    let isutcnt = read_be_u32(bytes, hdr_off + 20)? as usize;
    let isstdcnt = read_be_u32(bytes, hdr_off + 24)? as usize;
    let leapcnt = read_be_u32(bytes, hdr_off + 28)? as usize;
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

    let leap_size = if is_64bit { 12 } else { 8 };
    let end = cur
        .checked_add(charcnt)?
        .checked_add(leapcnt.checked_mul(leap_size)?)?
        .checked_add(isstdcnt)?
        .checked_add(isutcnt)?;
    Some((
        TimeZoneKind::Tzif {
            transitions,
            type_indices,
            types,
            footer: None,
        },
        end,
    ))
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

    /// #197: past the file's last transition (2037 here) the footer rule still gives DST.
    #[test]
    fn dst_continues_after_the_last_listed_transition() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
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
    fn posix_rules_parse() {
        let r = PosixTz::parse("<+0330>-3:30").unwrap();
        assert_eq!(
            (r.std.utoff, r.std.abbr.as_str(), r.dst.is_none()),
            (12600, "+0330", true)
        );
        let r = PosixTz::parse("EST5EDT,M3.2.0,M11.1.0").unwrap();
        assert_eq!(r.std.utoff, -18000);
        assert_eq!(r.dst.as_ref().unwrap().0.utoff, -14400);
        assert!(PosixTz::parse("EST5EDT,M13.2.0,M11.1.0").is_none());
        assert!(PosixTz::parse("E5").is_none());
        assert!(PosixTz::parse("").is_none());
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
