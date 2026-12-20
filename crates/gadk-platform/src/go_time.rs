// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! Time parsing and formatting shared by the gadk crates: RFC 3339 parsing
//! ([`go_parse_rfc3339`], [`go_parse_rfc3339_unix`]) and formatting ([`go_format_rfc3339_nano`],
//! [`go_format_rfc3339_nano_offset`]), a signed nanosecond duration ([`GoDuration`]),
//! duration-string parsing ([`go_parse_duration`]) and formatting ([`go_format_duration`]).

use std::fmt;

use jiff::{Timestamp, civil, tz::Offset};

use crate::{time_text, time_unix};

/// A duration as signed nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoDuration(pub i64);

impl GoDuration {
    /// One nanosecond.
    pub const NANOSECOND: GoDuration = GoDuration(1);
    /// One microsecond.
    pub const MICROSECOND: GoDuration = GoDuration(1_000);
    /// One millisecond.
    pub const MILLISECOND: GoDuration = GoDuration(1_000_000);
    /// One second.
    pub const SECOND: GoDuration = GoDuration(1_000_000_000);
    /// One minute.
    pub const MINUTE: GoDuration = GoDuration(60 * 1_000_000_000);
    /// One hour.
    pub const HOUR: GoDuration = GoDuration(3600 * 1_000_000_000);

    /// `s` seconds, saturating at the `i64` range.
    pub const fn from_secs(s: i64) -> GoDuration {
        GoDuration(s.saturating_mul(1_000_000_000))
    }

    /// `None` for a negative duration.
    pub fn to_std(self) -> Option<std::time::Duration> {
        u64::try_from(self.0)
            .ok()
            .map(std::time::Duration::from_nanos)
    }

    /// Saturates at `i64::MAX` nanoseconds.
    pub fn from_std(d: std::time::Duration) -> GoDuration {
        GoDuration(i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
    }
}

/// Displays as [`go_format_duration`] (e.g. `1m30s`).
impl fmt::Display for GoDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&go_format_duration(*self))
    }
}

/// Parses a duration string: a possibly signed sequence of decimal numbers, each with an
/// optional fraction and a unit suffix (`ns`, `us`/`µs`/`μs`, `ms`, `s`, `m`, `h`), such as
/// `"300ms"`, `"-1.5h"` or `"2h45m"`. `Err` is the message, e.g. `invalid duration "x"`,
/// `missing unit in duration "1"`, `unknown unit "d" in duration "1d"`.
pub fn go_parse_duration(s: &str) -> Result<GoDuration, String> {
    parse_duration_bytes(s.as_bytes())
}

const LIMIT: u64 = 1 << 63;

/// The error message for a malformed duration: `{message} "<quoted input>"`.
fn duration_error(message: &str, orig: &[u8]) -> String {
    format!("{message} {}", time_quote(orig))
}

/// Parses a duration over bytes (which need not be UTF-8).
fn parse_duration_bytes(orig: &[u8]) -> Result<GoDuration, String> {
    let invalid = || duration_error("invalid duration", orig);
    let mut s = orig;
    let mut neg = false;
    if let Some(&c) = s.first()
        && (c == b'-' || c == b'+')
    {
        neg = c == b'-';
        s = &s[1..];
    }
    if s == b"0" {
        return Ok(GoDuration(0));
    }
    if s.is_empty() {
        return Err(invalid());
    }
    let mut d: u64 = 0;
    while let Some(&first) = s.first() {
        if !(first == b'.' || first.is_ascii_digit()) {
            return Err(invalid());
        }
        // Consume `[0-9]*`.
        let before = s.len();
        let mut v: u64 = 0;
        while let Some(&c) = s.first() {
            if !c.is_ascii_digit() {
                break;
            }
            if v > LIMIT / 10 {
                return Err(invalid());
            }
            v = v * 10 + u64::from(c - b'0');
            if v > LIMIT {
                return Err(invalid());
            }
            s = &s[1..];
        }
        let pre = before != s.len();
        // Consume `(\.[0-9]*)?`.
        let mut f: u64 = 0;
        let mut scale: f64 = 1.0;
        let mut post = false;
        if s.first() == Some(&b'.') {
            s = &s[1..];
            let before = s.len();
            let mut overflow = false;
            while let Some(&c) = s.first() {
                if !c.is_ascii_digit() {
                    break;
                }
                s = &s[1..];
                if overflow {
                    continue;
                }
                if f > (LIMIT - 1) / 10 {
                    overflow = true;
                    continue;
                }
                let y = f * 10 + u64::from(c - b'0');
                if y > LIMIT {
                    overflow = true;
                    continue;
                }
                f = y;
                scale *= 10.0;
            }
            post = before != s.len();
        }
        if !pre && !post {
            // No digits (e.g. ".s" or "-.s").
            return Err(invalid());
        }
        // Consume the unit.
        let i = s
            .iter()
            .position(|&c| c == b'.' || c.is_ascii_digit())
            .unwrap_or(s.len());
        if i == 0 {
            return Err(duration_error("missing unit in duration", orig));
        }
        let (u, rest) = s.split_at(i);
        s = rest;
        let unit: u64 = match u {
            b"ns" => 1,
            // "us", "µs" (U+00B5 micro sign), "μs" (U+03BC Greek mu).
            b"us" | b"\xc2\xb5s" | b"\xce\xbcs" => 1_000,
            b"ms" => 1_000_000,
            b"s" => 1_000_000_000,
            b"m" => 60 * 1_000_000_000,
            b"h" => 3600 * 1_000_000_000,
            _ => {
                let message = format!("unknown unit {} in duration", time_quote(u));
                return Err(duration_error(&message, orig));
            }
        };
        if v > LIMIT / unit {
            return Err(invalid());
        }
        v *= unit;
        if f > 0 {
            // `v += (f as f64 * (unit / scale)) as u64`, a truncating conversion;
            // the addend is at most 3.6e12 (ns per hour), so neither cast loses range.
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            let frac = (f as f64 * (unit as f64 / scale)) as u64;
            v += frac;
            if v > LIMIT {
                return Err(invalid());
            }
        }
        // The u64 addition wraps: both terms are at most 2^63, so only 2^63 + 2^63 wraps,
        // to 0, which then passes the check (`"9223372036854775808ns"` parses twice as 0).
        d = d.wrapping_add(v);
        if d > LIMIT {
            return Err(invalid());
        }
    }
    if neg {
        // Negation wraps 2^63 to `i64::MIN`.
        return Ok(GoDuration(0i64.wrapping_sub_unsigned(d)));
    }
    i64::try_from(d).map(GoDuration).map_err(|_| invalid())
}

/// Quotes `s` in double quotes, `"` and `\` backslash-escaped, and every byte of a control
/// character or a non-ASCII character written as `\xNN` (an invalid byte is one character of
/// width 1; an encoded U+FFFD is three bytes).
fn time_quote(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut i = 0;
    while i < s.len() {
        let (c, width) = decode_rune(&s[i..]);
        if !(' '..'\u{80}').contains(&c) {
            for b in &s[i..i + width] {
                out.push_str(&format!("\\x{b:02x}"));
            }
        } else {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
        i += width;
    }
    out.push('"');
    out
}

/// The first character of `s` and its byte width; an invalid byte is U+FFFD of width 1. `s`
/// must not be empty.
fn decode_rune(s: &[u8]) -> (char, usize) {
    let valid = s
        .utf8_chunks()
        .next()
        .map(|chunk| chunk.valid())
        .unwrap_or_default();
    match valid.chars().next() {
        Some(c) => (c, c.len_utf8()),
        None => (char::REPLACEMENT_CHARACTER, 1),
    }
}

/// Formats a duration: `"0s"`; under one second the largest of ns, µs and ms that keeps an
/// integer part (`"1.5µs"`, `"500ms"`); from one second up `[Nh][Nm]S[.fff]s` with hours and
/// minutes written once a larger unit is present (`"1m0s"`, `"1h0m0s"`); a leading `-` for a
/// negative duration.
pub fn go_format_duration(d: GoDuration) -> String {
    let mut u = d.0.unsigned_abs();
    let mut out = String::new();
    if u < 1_000_000_000 {
        let (unit, prec) = match u {
            0 => return "0s".to_string(),
            1..1_000 => ("ns", 0),
            1_000..1_000_000 => ("µs", 3),
            _ => ("ms", 6),
        };
        let frac = fmt_frac(&mut u, prec);
        out.push_str(&format!("{u}{frac}{unit}"));
    } else {
        let frac = fmt_frac(&mut u, 9);
        let secs = u % 60;
        u /= 60;
        if u > 0 {
            let mins = u % 60;
            u /= 60;
            if u > 0 {
                out.push_str(&format!("{u}h"));
            }
            out.push_str(&format!("{mins}m"));
        }
        out.push_str(&format!("{secs}{frac}s"));
    }
    if d.0 < 0 {
        out.insert(0, '-');
    }
    out
}

/// Divides `v` by `10^prec` and returns the fraction as `.ddd` with trailing zeros dropped
/// (empty, without the point, when the fraction is zero).
fn fmt_frac(v: &mut u64, prec: u32) -> String {
    let p = 10u64.pow(prec);
    let frac = *v % p;
    *v /= p;
    if frac == 0 {
        return String::new();
    }
    let digits = format!("{frac:0width$}", width = prec as usize);
    format!(".{}", digits.trim_end_matches('0'))
}

/// Parses an RFC 3339 timestamp (`YYYY-MM-DDThh:mm:ss`, optional fraction, then `Z` or an
/// offset), reduced to the instant.
/// The accepted forms are:
/// - exactly four year digits and two month and day digits, with the day checked against the
///   month (leap years included);
/// - a one- or two-digit hour (0-23), and two-digit minutes and seconds (0-59, so a leap
///   second fails);
/// - an optional fraction after '.' or ',' (digits past the ninth are dropped);
/// - 'Z', or ±hh:mm with hh ≤ 24 and mm ≤ 60. 'T' and 'Z' are case-sensitive, and nothing may
///   follow the zone.
///
/// Returns Unix seconds and nanoseconds, so it also reads instants past `Timestamp::MAX`.
pub fn go_parse_rfc3339_unix(s: &str) -> Option<(i64, u32)> {
    let s = s.as_bytes();
    let digits = |at: usize, n: usize| -> Option<u32> {
        s.get(at..at + n)?.iter().try_fold(0u32, |acc, &b| {
            b.is_ascii_digit().then(|| acc * 10 + u32::from(b - b'0'))
        })
    };
    let literal = |at: usize, want: u8| (s.get(at) == Some(&want)).then_some(());

    let year = digits(0, 4)?;
    literal(4, b'-')?;
    let month = digits(5, 2)?;
    literal(7, b'-')?;
    let day = digits(8, 2)?;
    literal(10, b'T')?;
    let hour_len = if s.get(12).is_some_and(u8::is_ascii_digit) {
        2
    } else {
        1
    };
    let hour = digits(11, hour_len)?;
    let mut i = 11 + hour_len;
    literal(i, b':')?;
    let min = digits(i + 1, 2)?;
    literal(i + 3, b':')?;
    let sec = digits(i + 4, 2)?;
    i += 6;

    let mut nanos = 0u32;
    if matches!(s.get(i), Some(b'.' | b',')) && s.get(i + 1).is_some_and(u8::is_ascii_digit) {
        let start = i + 1;
        let mut end = start;
        while s.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        let used = &s[start..end.min(start + 9)];
        nanos = used
            .iter()
            .fold(0, |acc, &b| acc * 10 + u32::from(b - b'0'));
        for _ in used.len()..9 {
            nanos *= 10;
        }
        i = end;
    }

    let offset = match s.get(i) {
        Some(b'Z') => {
            i += 1;
            0
        }
        Some(&sign @ (b'+' | b'-')) => {
            literal(i + 3, b':')?;
            let hh = digits(i + 1, 2)?;
            let mm = digits(i + 4, 2)?;
            if hh > 24 || mm > 60 {
                return None;
            }
            i += 6;
            let off = i64::from(hh * 3600 + mm * 60);
            if sign == b'-' { -off } else { off }
        }
        _ => return None,
    };
    if i != s.len() || !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let date = civil::Date::new(
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
    )
    .ok()?;
    let days = date.duration_since(civil::date(1970, 1, 1)).as_hours() / 24;
    let clock = i64::from(hour * 3600 + min * 60 + sec);
    Some((days * 86_400 + clock - offset, nanos))
}

/// [`go_parse_rfc3339_unix`] as a [`Timestamp`]; an instant past [`Timestamp::MAX`] reads as it.
pub fn go_parse_rfc3339(s: &str) -> Option<Timestamp> {
    let (secs, nanos) = go_parse_rfc3339_unix(s)?;
    time_unix::from_unix(secs, nanos)
}

/// Formats `t` in UTC as RFC 3339 with up to nanosecond precision: the fraction's trailing zeros
/// are trimmed and it is dropped when zero. Callers that marshal to JSON must check for
/// themselves that the year is within 0..=9999.
pub fn go_format_rfc3339_nano(t: Timestamp) -> String {
    go_format_rfc3339_nano_offset(t, Offset::UTC)
}

/// [`go_format_rfc3339_nano`] in the zone `offset` from UTC: `Z` for a zero offset, `±hh:mm`
/// otherwise, rounded to the nearest minute.
pub fn go_format_rfc3339_nano_offset(t: Timestamp, offset: Offset) -> String {
    let mut s = time_text::civil_text(offset.to_datetime(t));
    let nanos = time_unix::subsec_nanos(t);
    if nanos != 0 {
        s.push('.');
        s.push_str(format!("{nanos:09}").trim_end_matches('0'));
    }
    if offset.is_zero() {
        s.push('Z');
    } else {
        let sign = if offset.seconds() < 0 { '-' } else { '+' };
        let minutes = (offset.seconds().abs() + 30) / 60;
        s.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
    }
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use jiff::SignedDuration;

    use super::*;

    /// The rows of Go `TestParseDurationErrors` (time_test.go) whose input is not valid UTF-8,
    /// which `go_parse_duration(&str)` cannot receive: the byte-level parser and Go's
    /// `time.quote` give Go's full error text.
    #[test]
    fn parse_duration_errors_on_non_utf8_input() {
        let cases: &[(&[u8], &str)] = &[
            (b"\x85\x85", r#"invalid duration "\x85\x85""#),
            (b"\xffff", r#"invalid duration "\xffff""#),
            (
                b"hello \xffff world",
                r#"invalid duration "hello \xffff world""#,
            ),
            (b"1\xff", r#"unknown unit "\xff" in duration "1\xff""#),
        ];
        for (input, want) in cases {
            assert_eq!(parse_duration_bytes(input).unwrap_err(), *want, "{input:?}");
        }
    }

    /// Go `time.RFC3339Nano`: trimmed fraction, `Z` for UTC, `±hh:mm` otherwise.
    #[test]
    fn go_format_rfc3339_nano_matches_go() {
        let cst = Offset::constant(-6);
        // 03:04:05 on 2026-01-02 in the zone `o`.
        let at = |o: Offset, ns: i32| {
            o.to_timestamp(civil::date(2026, 1, 2).at(3, 4, 5, ns))
                .unwrap()
        };
        assert_eq!(
            go_format_rfc3339_nano(at(Offset::UTC, 0)),
            "2026-01-02T03:04:05Z"
        );
        assert_eq!(
            go_format_rfc3339_nano_offset(at(cst, 256_916_000), cst),
            "2026-01-02T03:04:05.256916-06:00"
        );
        // An offset with seconds is rounded to the minute and keeps its sign.
        for (secs, want) in [(-30, "-00:01"), (-2670, "-00:45"), (5025, "+01:24")] {
            let o = Offset::from_seconds(secs).unwrap();
            assert_eq!(
                go_format_rfc3339_nano_offset(at(o, 0), o),
                format!("2026-01-02T03:04:05{want}"),
                "{secs}"
            );
        }
        assert_eq!(
            go_format_rfc3339_nano(at(Offset::UTC, 1)),
            "2026-01-02T03:04:05.000000001Z"
        );
        let t = time_text::parse("2026-07-17T10:00:00Z").unwrap();
        assert_eq!(
            go_format_rfc3339_nano(t + SignedDuration::from_micros(1500)),
            "2026-07-17T10:00:00.0015Z"
        );
    }

    /// Every row's expectation is what Go's `time.Parse(time.RFC3339, input)` returned
    /// (go1.27, module go 1.26), as a UTC instant; `None` is a parse error (the zero time).
    #[test]
    fn go_parse_rfc3339_matches_go_time_parse() {
        let cases: &[(&str, Option<&str>)] = &[
            ("2999-01-01T00:00:00Z", Some("2999-01-01T00:00:00Z")),
            ("2999-01-01t00:00:00Z", None),
            ("2999-01-01T00:00:00z", None),
            ("2999-01-01 00:00:00Z", None),
            ("2016-12-31T23:59:60Z", None),
            (
                "2999-01-01T00:00:00.123+05:30",
                Some("2998-12-31T18:30:00.123Z"),
            ),
            ("2999-01-01T00:00:00,5Z", Some("2999-01-01T00:00:00.5Z")),
            ("2999-01-01T24:00:00Z", None),
            ("2999-01-01T00:00:00+24:00", Some("2998-12-31T00:00:00Z")),
            ("2999-02-29T00:00:00Z", None),
            ("2000-02-29T00:00:00Z", Some("2000-02-29T00:00:00Z")),
            (
                "2999-01-01T00:00:00.123456789123Z",
                Some("2999-01-01T00:00:00.123456789Z"),
            ),
            ("2999-01-01T00:00:00+05:60", Some("2998-12-31T18:00:00Z")),
            ("2999-01-01T00:00:00+25:00", None),
            ("2999-01-01T00:00:00.Z", None),
            ("2999-01-01T00:00:00", None),
            ("0000-01-01T00:00:00Z", Some("0000-01-01T00:00:00Z")),
            ("2999-01-01T00:00:00-01:30", Some("2999-01-01T01:30:00Z")),
            ("2999-1-01T00:00:00Z", None),
            ("2999-01-01T0:00:00Z", Some("2999-01-01T00:00:00Z")),
            ("2999-01-01T00:00:00+0530", None),
            ("2999-01-01T00:00:00 Z", None),
            ("2999-01-01T00:00:00Z ", None),
            ("+2999-01-01T00:00:00Z", None),
            ("2999-01-01T00:00:00.5", None),
            (
                "2999-01-01T00:00:00.000000001Z",
                Some("2999-01-01T00:00:00.000000001Z"),
            ),
            ("", None),
            ("not-a-time", None),
        ];
        for (input, want) in cases {
            let want = want.map(|w| time_text::parse(w).unwrap());
            assert_eq!(go_parse_rfc3339(input), want, "go_parse_rfc3339({input:?})");
        }
    }
}
