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

//! The retry policy of the official Anthropic and OpenAI SDKs: whether a response is retried,
//! the `x-should-retry` header, retrying a dropped body, `Retry-After` handling and the
//! backoff delay.

use std::time::Duration;

use http::{HeaderMap, StatusCode};
use jiff::{Timestamp, civil::DateTime, tz::Offset};

/// Both SDKs' default retry count (2 retries: up to 3 attempts).
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// Both SDKs' backoff cap (8 seconds).
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(8);

/// The OpenAI SDK's limit on a server-directed wait (2 minutes).
pub const DEFAULT_MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// The first backoff (0.5 seconds).
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// How a server-directed wait (`Retry-After-Ms`, `Retry-After`) is honoured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAfterRule {
    /// Anthropic SDK rule: any parsed wait is honoured (a negative or NaN one is zero, `+Inf`
    /// saturates); an unparsable value falls through to the next header, then to backoff.
    Unbounded,
    /// OpenAI SDK rule: a wait above the limit, or a numeric overflow (`1e400`), stops retrying
    /// and the response is returned; `NaN`, `±Inf` and negative numbers are skipped (the next
    /// header is tried); a past RFC 1123 date waits zero. `StopAbove(Duration::ZERO)` means
    /// [`DEFAULT_MAX_RETRY_AFTER`].
    StopAbove(Duration),
}

/// The server-directed decision for one retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAfter {
    /// Wait this long, then retry.
    Wait(Duration),
    /// Do not retry: the response that asked for the wait ends the call.
    Stop,
}

/// A retry policy: how many retries, the backoff cap, the `Retry-After` rule, and whether a
/// body that fails to read is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub max_retries: u32,
    /// The backoff cap: retry `n` waits `min(0.5s·2ⁿ, max_backoff)` minus a jitter in
    /// `[0, delay/4)`.
    pub max_backoff: Duration,
    /// How `Retry-After-Ms` / `Retry-After` are honoured.
    pub retry_after: RetryAfterRule,
    /// Whether a body that fails while being read (a non-streaming reply, or a final error
    /// status) is retried per [`should_retry_dropped_body`] (the Anthropic SDK) or returned as
    /// it is (the OpenAI SDK reads bodies only after its loop).
    pub retry_dropped_body: bool,
}

impl RetryPolicy {
    /// The Anthropic SDK's policy: 2 retries, 8 s backoff cap, any server wait honoured, a
    /// dropped body retried.
    pub const ANTHROPIC: Self = Self {
        max_retries: DEFAULT_MAX_RETRIES,
        max_backoff: DEFAULT_MAX_BACKOFF,
        retry_after: RetryAfterRule::Unbounded,
        retry_dropped_body: true,
    };

    /// The OpenAI SDK's policy: 2 retries, 8 s backoff cap, server waits up to 2 minutes, a dropped
    /// body never retried.
    pub const OPENAI: Self = Self {
        max_retries: DEFAULT_MAX_RETRIES,
        max_backoff: DEFAULT_MAX_BACKOFF,
        retry_after: RetryAfterRule::StopAbove(DEFAULT_MAX_RETRY_AFTER),
        retry_dropped_body: false,
    };

    /// The delay before retry number `retry_count` (0-based): the server's decision
    /// when [`parse_retry_after`] finds one (`headers` is `None` after a connection error or a
    /// timed-out attempt), else `min(0.5s·2^retry_count, max_backoff)` minus a uniform jitter
    /// in `[0, delay/4)` (`rand`).
    pub fn retry_delay(&self, headers: Option<&HeaderMap>, retry_count: u32) -> RetryAfter {
        if let Some(decision) =
            headers.and_then(|h| parse_retry_after(h, Timestamp::now(), self.retry_after))
        {
            return decision;
        }
        let delay = INITIAL_BACKOFF
            .checked_mul(2u32.checked_pow(retry_count).unwrap_or(u32::MAX))
            .map_or(self.max_backoff, |d| d.min(self.max_backoff));
        let quarter = u64::try_from(delay.as_nanos() / 4).unwrap_or(u64::MAX);
        if quarter == 0 {
            return RetryAfter::Wait(delay);
        }
        RetryAfter::Wait(delay - Duration::from_nanos(rand::random_range(0..quarter)))
    }
}

/// The first value of `name`, `""` when absent (or not visible ASCII, which
/// none of the values compared or reported here can match anyway).
pub fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// `Some(true)` / `Some(false)` for `x-should-retry: true` / `false`, else
/// `None`.
pub fn retry_header(headers: &HeaderMap) -> Option<bool> {
    match header_str(headers, "x-should-retry") {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Whether a received response is retried: the `x-should-retry` header wins, else 408, 409,
/// 429 and every status ≥ 500. (A connection error, with no response, is always retried: the
/// request body is a `Bytes`, which can always be resent.)
pub fn should_retry(status: StatusCode, headers: &HeaderMap) -> bool {
    if let Some(retry) = retry_header(headers) {
        return retry;
    }
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::CONFLICT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.as_u16() >= 500
}

/// Whether a body that could not be read is retried: like a
/// connection error unless the response said `x-should-retry: false`.
pub fn should_retry_dropped_body(headers: &HeaderMap) -> bool {
    retry_header(headers) != Some(false)
}

/// Why [`go_parse_float`] rejected its input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GoParseFloatError {
    /// The input is not a valid number.
    Syntax,
    /// The value overflows `f64`; `value` is `±Inf`.
    Range {
        /// `f64::INFINITY` or `f64::NEG_INFINITY`.
        value: f64,
    },
}

/// Parses an `f64` with the number syntax of the retry headers: decimal and hexadecimal
/// (`0x1.8p1`) forms with underscore digit separators (`1_000`), and `inf`/`infinity` (any
/// case, optional sign) and `nan` (any case, no sign). An out-of-range value (`1e400`) is
/// [`GoParseFloatError::Range`] with `±Inf`; an underflow is `±0` without an error.
/// Nothing is trimmed.
pub fn go_parse_float(s: &str) -> Result<f64, GoParseFloatError> {
    if let Some(v) = go_special_float(s) {
        return Ok(v);
    }
    let r = go_read_float(s.as_bytes()).ok_or(GoParseFloatError::Syntax)?;
    let v = if r.hex {
        go_atof_hex(r.mantissa, r.exp, r.neg, r.trunc)
    } else {
        // The accepted grammar (sign, digits with at most one dot, at least
        // one digit, optional exponent) is the grammar of Rust's `f64::from_str` once the
        // validated underscores are gone, and both round correctly.
        let digits: String = s.chars().filter(|&c| c != '_').collect();
        digits.parse().map_err(|_| GoParseFloatError::Syntax)?
    };
    if v.is_infinite() {
        return Err(GoParseFloatError::Range { value: v });
    }
    Ok(v)
}

/// `inf`, `infinity` and `nan`, matched against the whole input.
fn go_special_float(s: &str) -> Option<f64> {
    let lower = s.to_ascii_lowercase();
    let (sign, word) = match lower.as_bytes().first() {
        Some(b'+') => (1.0, &lower[1..]),
        Some(b'-') => (-1.0, &lower[1..]),
        _ => {
            if lower == "nan" {
                return Some(f64::NAN);
            }
            (1.0, lower.as_str())
        }
    };
    (word == "inf" || word == "infinity").then_some(sign * f64::INFINITY)
}

/// What [`go_read_float`] read from a whole, valid input.
struct GoReadFloat {
    mantissa: u64,
    exp: i64,
    neg: bool,
    trunc: bool,
    hex: bool,
}

/// Reads a float literal, requiring the whole input to be consumed; `None` is a syntax error.
fn go_read_float(s: &[u8]) -> Option<GoReadFloat> {
    let mut i = 0;
    let mut neg = false;
    let mut underscores = false;
    match s.first()? {
        b'+' => i += 1,
        b'-' => {
            i += 1;
            neg = true;
        }
        _ => {}
    }
    let mut base: u64 = 10;
    let mut max_mant_digits = 19;
    let mut exp_char = b'e';
    let mut hex = false;
    if i + 2 < s.len() && s[i] == b'0' && s[i + 1].eq_ignore_ascii_case(&b'x') {
        base = 16;
        max_mant_digits = 16;
        i += 2;
        exp_char = b'p';
        hex = true;
    }
    let (mut sawdot, mut sawdigits) = (false, false);
    let (mut nd, mut nd_mant, mut dp): (i64, i64, i64) = (0, 0, 0);
    let mut mantissa: u64 = 0;
    let mut trunc = false;
    while i < s.len() {
        let c = s[i];
        let lc = c.to_ascii_lowercase();
        if c == b'_' {
            underscores = true;
        } else if c == b'.' {
            if sawdot {
                break;
            }
            sawdot = true;
            dp = nd;
        } else if c.is_ascii_digit() {
            sawdigits = true;
            if c == b'0' && nd == 0 {
                dp -= 1;
            } else {
                nd += 1;
                if nd_mant < max_mant_digits {
                    mantissa = mantissa * base + u64::from(c - b'0');
                    nd_mant += 1;
                } else if c != b'0' {
                    trunc = true;
                }
            }
        } else if base == 16 && (b'a'..=b'f').contains(&lc) {
            sawdigits = true;
            nd += 1;
            if nd_mant < max_mant_digits {
                mantissa = mantissa * 16 + u64::from(lc - b'a' + 10);
                nd_mant += 1;
            } else {
                trunc = true;
            }
        } else {
            break;
        }
        i += 1;
    }
    if !sawdigits {
        return None;
    }
    if !sawdot {
        dp = nd;
    }
    if base == 16 {
        dp *= 4;
        nd_mant *= 4;
    }
    if i < s.len() && s[i].to_ascii_lowercase() == exp_char {
        i += 1;
        let mut esign = 1;
        match s.get(i)? {
            b'+' => i += 1,
            b'-' => {
                i += 1;
                esign = -1;
            }
            _ => {}
        }
        if !s.get(i)?.is_ascii_digit() {
            return None;
        }
        let mut e: i64 = 0;
        while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
            if s[i] == b'_' {
                underscores = true;
            } else if e < 10000 {
                e = e * 10 + i64::from(s[i] - b'0');
            }
            i += 1;
        }
        dp += e * esign;
    } else if base == 16 {
        // A hexadecimal mantissa must have an exponent.
        return None;
    }
    let exp = if mantissa != 0 { dp - nd_mant } else { 0 };
    if underscores && !go_underscore_ok(&s[..i]) {
        return None;
    }
    (i == s.len()).then_some(GoReadFloat {
        mantissa,
        exp,
        neg,
        trunc,
        hex,
    })
}

/// Underscores are allowed only between digits (or after a base prefix).
fn go_underscore_ok(s: &[u8]) -> bool {
    let mut s = s;
    if let Some(b'-' | b'+') = s.first() {
        s = &s[1..];
    }
    let mut saw = b'^';
    let mut i = 0;
    let mut hex = false;
    if s.len() >= 2 && s[0] == b'0' && matches!(s[1].to_ascii_lowercase(), b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = s[1].eq_ignore_ascii_case(&b'x');
    }
    for &c in &s[i..] {
        if c.is_ascii_digit() || hex && (b'a'..=b'f').contains(&c.to_ascii_lowercase()) {
            saw = b'0';
            continue;
        }
        if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
            continue;
        }
        if saw == b'_' {
            return false;
        }
        saw = b'!';
    }
    saw != b'_'
}

/// Builds an `f64` from a hexadecimal float (52 mantissa bits, 11 exponent bits, bias -1023):
/// `mantissa * 2^exp`, rounded half to even; an overflow is `±Inf`.
fn go_atof_hex(mut mantissa: u64, exp: i64, neg: bool, trunc: bool) -> f64 {
    const MANTBITS: u32 = 52;
    const BIAS: i64 = -1023;
    const MAX_EXP: i64 = (1 << 11) + BIAS - 2;
    const MIN_EXP: i64 = BIAS + 1;
    let mut exp = exp + i64::from(MANTBITS);
    while mantissa != 0 && mantissa >> (MANTBITS + 2) == 0 {
        mantissa <<= 1;
        exp -= 1;
    }
    if trunc {
        mantissa |= 1;
    }
    while mantissa >> (1 + MANTBITS + 2) != 0 {
        mantissa = (mantissa >> 1) | (mantissa & 1);
        exp += 1;
    }
    while mantissa > 1 && exp < MIN_EXP - 2 {
        mantissa = (mantissa >> 1) | (mantissa & 1);
        exp += 1;
    }
    let mut round = mantissa & 3;
    mantissa >>= 2;
    round |= mantissa & 1;
    exp += 2;
    if round == 3 {
        mantissa += 1;
        if mantissa == 1 << (1 + MANTBITS) {
            mantissa >>= 1;
            exp += 1;
        }
    }
    if mantissa >> MANTBITS == 0 {
        exp = BIAS;
    }
    if exp > MAX_EXP {
        mantissa = 1 << MANTBITS;
        exp = MAX_EXP + 1;
    }
    let mut bits = mantissa & ((1 << MANTBITS) - 1);
    bits |= (((exp - BIAS) & ((1 << 11) - 1)) as u64) << MANTBITS;
    if neg {
        bits |= 1 << 63;
    }
    f64::from_bits(bits)
}

/// Converts nanoseconds to a [`Duration`]: NaN and
/// negative waits are zero; a wait past `i64::MAX` nanoseconds saturates there.
fn duration_from_nanos(nanos: f64) -> Duration {
    if nanos.is_nan() || nanos <= 0.0 {
        return Duration::ZERO;
    }
    // `i64::MAX as f64` rounds up to 2^63; anything at or above it saturates.
    if nanos >= i64::MAX as f64 {
        return Duration::from_nanos(i64::MAX.unsigned_abs());
    }
    // In range: `as` truncates the fraction.
    Duration::from_nanos(nanos as u64)
}

/// Parses an RFC 1123 date (`Mon, 02 Jan 2006 15:04:05 MST`) leniently: the weekday is checked
/// for syntax only (one of `Mon`..`Sun`, case-sensitive, not against the date), and the zone is
/// any 3 to 5 ASCII letters, in any case, read as UTC whatever it names. Numeric offsets and
/// zone shapes like `GMT+3` are rejected.
fn parse_rfc1123(v: &str) -> Option<Timestamp> {
    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let (weekday, rest) = v.split_at_checked(3)?;
    if !WEEKDAYS.contains(&weekday) {
        return None;
    }
    let rest = rest.strip_prefix(", ")?;
    let (stamp, zone) = rest.rsplit_once(' ')?;
    if !(3..=5).contains(&zone.len()) || !zone.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    parse_stamp(stamp)
}

/// Parses `02 Jan 2026 15:04:05` in UTC: one or two digits per field and up to four for the year
/// (any number after a sign), the month in any case, and any white space before a field. Second 60
/// reads as 59, and a date [`Timestamp`] cannot hold as [`Timestamp::MIN`] or
/// [`Timestamp::MAX`].
///
/// These are the forms gadk 0.5.x accepted. jiff's `strptime` is not used because it refuses signed
/// years of more than four digits, accepts a space after the sign, and gives no instant for the
/// last hours of 9999, which must read as [`Timestamp::MAX`].
fn parse_stamp(text: &str) -> Option<Timestamp> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let (day, rest) = digits(text.trim_start(), 2)?;
    let (month, rest) = rest.trim_start().split_at_checked(3)?;
    let month = (1..)
        .zip(MONTHS)
        .find(|(_, m)| month.eq_ignore_ascii_case(m))?
        .0;
    let rest = rest.trim_start();
    let (year, rest) = if let Some(rest) = rest.strip_prefix('-') {
        let (year, rest) = digits(rest, usize::MAX)?;
        (-year, rest)
    } else if let Some(rest) = rest.strip_prefix('+') {
        digits(rest, usize::MAX)?
    } else {
        digits(rest, 4)?
    };
    let (hour, rest) = digits(rest.trim_start(), 2)?;
    let (minute, rest) = digits(rest.strip_prefix(':')?.trim_start(), 2)?;
    let (second, rest) = digits(rest.strip_prefix(':')?.trim_start(), 2)?;
    if !rest.is_empty() || second > 60 || !(-262_143..=262_142).contains(&year) {
        return None;
    }
    let (day, hour) = (i8::try_from(day).ok()?, i8::try_from(hour).ok()?);
    let (minute, second) = (
        i8::try_from(minute).ok()?,
        i8::try_from(second.min(59)).ok()?,
    );
    // The calendar repeats every 400 years, so this checks the fields of a year jiff cannot hold.
    let in_cycle = i16::try_from(2000 + year.rem_euclid(400)).ok()?;
    let in_cycle = DateTime::new(in_cycle, month, day, hour, minute, second, 0).ok()?;
    let limit = if year < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    };
    let at = i16::try_from(year)
        .ok()
        .and_then(|year| in_cycle.with().year(year).build().ok())
        .and_then(|at| Offset::UTC.to_timestamp(at).ok());
    Some(at.unwrap_or(limit))
}

/// The number in the first `1..=max` digits of `text`, and the rest.
fn digits(text: &str, max: usize) -> Option<(i64, &str)> {
    let len = text
        .bytes()
        .take(max)
        .take_while(u8::is_ascii_digit)
        .count();
    let (number, rest) = text.split_at(len);
    Some((number.parse().ok()?, rest))
}

/// Parses the server-directed wait: `Retry-After-Ms` (float milliseconds), then `Retry-After`
/// (float seconds, or an RFC 1123 date measured from `now`), under `rule`. `None` when neither
/// header gives a decision (the caller backs off).
///
/// - [`RetryAfterRule::Unbounded`] (Anthropic SDK): the first header that parses as a float
///   wins (negative or NaN → zero, `+Inf` saturates at `i64::MAX` ns); a `Retry-After` that is
///   not a float is read as a date (a past date → zero).
/// - [`RetryAfterRule::StopAbove`] (OpenAI SDK): an overflowing number (`+Inf` with
///   [`GoParseFloatError::Range`]) → [`RetryAfter::Stop`]; `NaN`, `±Inf` and negative numbers
///   are skipped; a number above the limit → `Stop`, equal to it → the limit; a date at or
///   before `now` → zero, beyond the limit → `Stop`.
pub fn parse_retry_after(
    headers: &HeaderMap,
    now: Timestamp,
    rule: RetryAfterRule,
) -> Option<RetryAfter> {
    match rule {
        RetryAfterRule::Unbounded => parse_unbounded(headers, now),
        RetryAfterRule::StopAbove(limit) => parse_stop_above(headers, now, limit),
    }
}

fn parse_unbounded(headers: &HeaderMap, now: Timestamp) -> Option<RetryAfter> {
    let ms = header_str(headers, "retry-after-ms");
    if !ms.is_empty()
        && let Ok(v) = go_parse_float(ms)
    {
        return Some(RetryAfter::Wait(duration_from_nanos(v * 1e6)));
    }
    let secs = header_str(headers, "retry-after");
    if secs.is_empty() {
        return None;
    }
    if let Ok(v) = go_parse_float(secs) {
        return Some(RetryAfter::Wait(duration_from_nanos(v * 1e9)));
    }
    let at = parse_rfc1123(secs)?;
    Some(RetryAfter::Wait(
        Duration::try_from(at.duration_since(now)).unwrap_or(Duration::ZERO),
    ))
}

fn parse_stop_above(headers: &HeaderMap, now: Timestamp, limit: Duration) -> Option<RetryAfter> {
    let limit = if limit.is_zero() {
        DEFAULT_MAX_RETRY_AFTER
    } else {
        limit
    };
    // (header, nanoseconds per unit, whether a date is accepted)
    for (name, unit, date) in [("retry-after-ms", 1e6, false), ("retry-after", 1e9, true)] {
        let v = header_str(headers, name);
        if v.is_empty() {
            continue;
        }
        match go_parse_float(v) {
            Err(GoParseFloatError::Range { value }) if value == f64::INFINITY => {
                return Some(RetryAfter::Stop);
            }
            Ok(n) => {
                if n.is_nan() || n.is_infinite() || n < 0.0 {
                    continue;
                }
                let maximum = limit.as_nanos() as f64 / unit;
                if n > maximum {
                    return Some(RetryAfter::Stop);
                }
                if n == maximum {
                    return Some(RetryAfter::Wait(limit));
                }
                return Some(RetryAfter::Wait(Duration::from_nanos((n * unit) as u64)));
            }
            Err(_) => {}
        }
        if date && let Some(at) = parse_rfc1123(v) {
            let Ok(wait) = Duration::try_from(at.duration_since(now)) else {
                return Some(RetryAfter::Wait(Duration::ZERO));
            };
            if wait > limit {
                return Some(RetryAfter::Stop);
            }
            return Some(RetryAfter::Wait(wait));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use gadk_platform::{time_text, time_unix};
    use http::HeaderValue;

    /// Header name/value pairs.
    type Pairs = &'static [(&'static str, &'static str)];

    const OPENAI_RULE: RetryAfterRule = RetryAfterRule::StopAbove(DEFAULT_MAX_RETRY_AFTER);

    fn headers(pairs: Pairs) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_static(v));
        }
        h
    }

    fn now() -> Timestamp {
        time_text::parse("2026-11-07T12:00:00Z").unwrap()
    }

    fn wait(d: Duration) -> Option<RetryAfter> {
        Some(RetryAfter::Wait(d))
    }

    #[test]
    fn retry_header_cases() {
        let cases: [(&str, Pairs, Option<bool>); 6] = [
            ("true", &[("x-should-retry", "true")], Some(true)),
            ("false", &[("x-should-retry", "false")], Some(false)),
            (
                "capitalised_value_is_unset",
                &[("x-should-retry", "True")],
                None,
            ),
            ("one_is_unset", &[("x-should-retry", "1")], None),
            ("empty_is_unset", &[("x-should-retry", "")], None),
            ("absent", &[], None),
        ];
        for (name, h, want) in cases {
            assert_eq!(retry_header(&headers(h)), want, "{name}");
        }
    }

    #[test]
    fn retry_header_reads_the_first_value() {
        let h = headers(&[("x-should-retry", "false"), ("x-should-retry", "true")]);
        assert_eq!(retry_header(&h), Some(false));
    }

    #[test]
    fn should_retry_statuses_and_header_override() {
        let none: Pairs = &[];
        let yes: Pairs = &[("x-should-retry", "true")];
        let no: Pairs = &[("x-should-retry", "false")];
        let cases: [(&str, u16, Pairs, bool); 16] = [
            ("200", 200, none, false),
            ("201", 201, none, false),
            ("400", 400, none, false),
            ("401", 401, none, false),
            ("403", 403, none, false),
            ("404", 404, none, false),
            ("408_request_timeout", 408, none, true),
            ("409_conflict", 409, none, true),
            ("429_too_many_requests", 429, none, true),
            ("500", 500, none, true),
            ("503", 503, none, true),
            ("529_overloaded", 529, none, true),
            ("500_with_false", 500, no, false),
            ("429_with_false", 429, no, false),
            ("400_with_true", 400, yes, true),
            ("200_with_true", 200, yes, true),
        ];
        for (name, status, h, want) in cases {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(should_retry(status, &headers(h)), want, "{name}");
        }
    }

    #[test]
    fn should_retry_dropped_body_cases() {
        assert!(should_retry_dropped_body(&headers(&[])), "no header");
        assert!(
            should_retry_dropped_body(&headers(&[("x-should-retry", "true")])),
            "true"
        );
        assert!(
            !should_retry_dropped_body(&headers(&[("x-should-retry", "false")])),
            "false"
        );
        assert!(
            should_retry_dropped_body(&headers(&[("x-should-retry", "maybe")])),
            "unrecognised value"
        );
    }

    #[test]
    fn go_parse_float_cases() {
        let cases: [(&str, Result<f64, GoParseFloatError>); 12] = [
            ("2", Ok(2.0)),
            ("1.5", Ok(1.5)),
            ("1e1", Ok(10.0)),
            ("-3", Ok(-3.0)),
            (".5", Ok(0.5)),
            ("inf", Ok(f64::INFINITY)),
            ("+Inf", Ok(f64::INFINITY)),
            ("-Infinity", Ok(f64::NEG_INFINITY)),
            (
                "1e400",
                Err(GoParseFloatError::Range {
                    value: f64::INFINITY,
                }),
            ),
            (
                "-1e400",
                Err(GoParseFloatError::Range {
                    value: f64::NEG_INFINITY,
                }),
            ),
            ("soon", Err(GoParseFloatError::Syntax)),
            ("", Err(GoParseFloatError::Syntax)),
        ];
        for (input, want) in cases {
            assert_eq!(go_parse_float(input), want, "{input}");
        }
        assert!(go_parse_float("NaN").unwrap().is_nan());
        assert_eq!(go_parse_float("-nan"), Err(GoParseFloatError::Syntax));
    }

    /// Go `strconv.ParseFloat(s, 64)` on each input, as recorded from Go: the error kind and
    /// the returned value's bits (`ErrSyntax` returns 0, `ErrRange` ±Inf).
    #[test]
    fn go_parse_float_matches_go_strconv() {
        let cases: &[(&str, &str, u64)] = &[
            ("2", "ok", 0x4000000000000000),
            ("1.5", "ok", 0x3ff8000000000000),
            ("1e1", "ok", 0x4024000000000000),
            ("-3", "ok", 0xc008000000000000),
            (".5", "ok", 0x3fe0000000000000),
            ("1.", "ok", 0x3ff0000000000000),
            ("+2.5", "ok", 0x4004000000000000),
            (" 2.5", "syntax", 0x0000000000000000),
            ("inf", "ok", 0x7ff0000000000000),
            ("+Inf", "ok", 0x7ff0000000000000),
            ("-Infinity", "ok", 0xfff0000000000000),
            ("infin", "syntax", 0x0000000000000000),
            ("NaN", "ok", 0x7ff8000000000001),
            ("-nan", "syntax", 0x0000000000000000),
            ("+nan", "syntax", 0x0000000000000000),
            ("nan", "ok", 0x7ff8000000000001),
            ("1e400", "range", 0x7ff0000000000000),
            ("-1e400", "range", 0xfff0000000000000),
            ("1e-400", "ok", 0x0000000000000000),
            ("soon", "syntax", 0x0000000000000000),
            ("", "syntax", 0x0000000000000000),
            ("1_0", "ok", 0x4024000000000000),
            ("1__0", "syntax", 0x0000000000000000),
            ("_1", "syntax", 0x0000000000000000),
            ("1_", "syntax", 0x0000000000000000),
            ("1_.5", "syntax", 0x0000000000000000),
            ("1._5", "syntax", 0x0000000000000000),
            ("1e1_0", "ok", 0x4202a05f20000000),
            ("0x1p-2", "ok", 0x3fd0000000000000),
            ("0X1P+2", "ok", 0x4010000000000000),
            ("0x1.8p1", "ok", 0x4008000000000000),
            ("0x_1p0", "ok", 0x3ff0000000000000),
            ("0x1", "syntax", 0x0000000000000000),
            ("0x", "syntax", 0x0000000000000000),
            ("0xp1", "syntax", 0x0000000000000000),
            ("0x.8p1", "ok", 0x3ff0000000000000),
            ("-0x1p-1074", "ok", 0x8000000000000001),
            ("0x1p-1075", "ok", 0x0000000000000000),
            ("0x1.8p-1075", "ok", 0x0000000000000001),
            ("0x1.0000000000001p0", "ok", 0x3ff0000000000001),
            ("0x1.00000000000008p0", "ok", 0x3ff0000000000000),
            ("0x1.00000000000018p0", "ok", 0x3ff0000000000002),
            ("0x1.000000000000081p0", "ok", 0x3ff0000000000001),
            ("0x1fffffffffffffp971", "ok", 0x7fefffffffffffff),
            ("0x1fffffffffffffp972", "range", 0x7ff0000000000000),
            ("0x1.fffffffffffff8p1023", "range", 0x7ff0000000000000),
            ("0x123456789abcdef0123p-10", "ok", 0x43d23456789abcdf),
            ("0x0p0", "ok", 0x0000000000000000),
            ("-0x0p0", "ok", 0x8000000000000000),
            ("0x1p-1022", "ok", 0x0010000000000000),
            ("0x1.fffffffffffffp-1023", "ok", 0x0010000000000000),
            ("0x0.0000000000001p-1022", "ok", 0x0000000000000001),
            ("0x3p-1076", "ok", 0x0000000000000001),
            ("00012", "ok", 0x4028000000000000),
            ("1e", "syntax", 0x0000000000000000),
            ("1e+", "syntax", 0x0000000000000000),
            ("e5", "syntax", 0x0000000000000000),
            (".", "syntax", 0x0000000000000000),
            ("-", "syntax", 0x0000000000000000),
            ("+", "syntax", 0x0000000000000000),
            ("1.2.3", "syntax", 0x0000000000000000),
            ("0x1p1e", "syntax", 0x0000000000000000),
            ("0x1.p1", "ok", 0x4000000000000000),
            ("0x.p1", "syntax", 0x0000000000000000),
            ("1e100000", "range", 0x7ff0000000000000),
            ("0x1p100000", "range", 0x7ff0000000000000),
            ("0x1p-100000", "ok", 0x0000000000000000),
            ("0b101", "syntax", 0x0000000000000000),
            ("0o17", "syntax", 0x0000000000000000),
            ("1e-5_0", "ok", 0x358dee7a4ad4b81f),
            ("1_000.000_1", "ok", 0x408f4000346dc5d6),
            ("0x_1_p_1", "syntax", 0x0000000000000000),
        ];
        for &(input, kind, bits) in cases {
            let (got_kind, got) = match go_parse_float(input) {
                Ok(v) => ("ok", v),
                Err(GoParseFloatError::Syntax) => ("syntax", 0.0),
                Err(GoParseFloatError::Range { value }) => ("range", value),
            };
            assert_eq!(got_kind, kind, "{input:?}");
            if got.is_nan() {
                assert!(f64::from_bits(bits).is_nan(), "{input:?}");
            } else {
                assert_eq!(got.to_bits(), bits, "{input:?}: {got}");
            }
        }
    }

    #[test]
    fn anthropic_parse_retry_after_cases() {
        let cases: [(&str, Pairs, Option<RetryAfter>); 17] = [
            ("absent", &[], None),
            (
                "ms_integer",
                &[("retry-after-ms", "1500")],
                wait(Duration::from_millis(1500)),
            ),
            (
                "ms_fraction",
                &[("retry-after-ms", "0.5")],
                wait(Duration::from_micros(500)),
            ),
            (
                "ms_wins_over_seconds",
                &[("retry-after-ms", "10"), ("retry-after", "30")],
                wait(Duration::from_millis(10)),
            ),
            (
                "ms_unparsable_falls_back_to_seconds",
                &[("retry-after-ms", "soon"), ("retry-after", "3")],
                wait(Duration::from_secs(3)),
            ),
            (
                "ms_empty_falls_back_to_seconds",
                &[("retry-after-ms", ""), ("retry-after", "3")],
                wait(Duration::from_secs(3)),
            ),
            (
                "seconds_integer",
                &[("retry-after", "2")],
                wait(Duration::from_secs(2)),
            ),
            (
                "seconds_fraction",
                &[("retry-after", "1.5")],
                wait(Duration::from_millis(1500)),
            ),
            (
                "seconds_exponent",
                &[("retry-after", "1e1")],
                wait(Duration::from_secs(10)),
            ),
            (
                "seconds_negative_is_zero",
                &[("retry-after", "-3")],
                wait(Duration::ZERO),
            ),
            (
                "ms_negative_is_zero",
                &[("retry-after-ms", "-1")],
                wait(Duration::ZERO),
            ),
            (
                "seconds_nan_is_zero",
                &[("retry-after", "NaN")],
                wait(Duration::ZERO),
            ),
            (
                "seconds_out_of_range_is_unparsable",
                &[("retry-after", "1e400")],
                None,
            ),
            (
                "date_in_ten_seconds",
                &[("retry-after", "Sat, 07 Nov 2026 12:00:10 GMT")],
                wait(Duration::from_secs(10)),
            ),
            (
                "date_weekday_is_syntax_only",
                &[("retry-after", "Mon, 07 Nov 2026 12:01:00 GMT")],
                wait(Duration::from_secs(60)),
            ),
            (
                "date_in_the_past_is_zero",
                &[("retry-after", "Sat, 07 Nov 2026 11:59:00 GMT")],
                wait(Duration::ZERO),
            ),
            ("garbage", &[("retry-after", "later")], None),
        ];
        for (name, h, want) in cases {
            assert_eq!(
                parse_retry_after(&headers(h), now(), RetryAfterRule::Unbounded),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn anthropic_parse_retry_after_infinity_saturates() {
        let h = headers(&[("retry-after", "+Inf")]);
        assert_eq!(
            parse_retry_after(&h, now(), RetryAfterRule::Unbounded),
            wait(Duration::from_nanos(i64::MAX.unsigned_abs()))
        );
    }

    #[test]
    fn openai_parse_retry_after_cases() {
        let stop = Some(RetryAfter::Stop);
        let cases: [(&str, Pairs, Option<RetryAfter>); 26] = [
            ("absent", &[], None),
            (
                "ms_integer",
                &[("retry-after-ms", "1500")],
                wait(Duration::from_millis(1500)),
            ),
            (
                "ms_fraction",
                &[("retry-after-ms", "0.5")],
                wait(Duration::from_micros(500)),
            ),
            (
                "ms_wins_over_seconds",
                &[("retry-after-ms", "10"), ("retry-after", "30")],
                wait(Duration::from_millis(10)),
            ),
            (
                "ms_unparsable_falls_back_to_seconds",
                &[("retry-after-ms", "soon"), ("retry-after", "3")],
                wait(Duration::from_secs(3)),
            ),
            (
                "seconds_integer",
                &[("retry-after", "2")],
                wait(Duration::from_secs(2)),
            ),
            (
                "seconds_at_the_limit_waits_the_limit",
                &[("retry-after", "120")],
                wait(Duration::from_secs(120)),
            ),
            (
                "seconds_above_the_limit_stop",
                &[("retry-after", "121")],
                stop,
            ),
            (
                "ms_at_the_limit_waits_the_limit",
                &[("retry-after-ms", "120000")],
                wait(Duration::from_secs(120)),
            ),
            (
                "ms_above_the_limit_stop",
                &[("retry-after-ms", "120001"), ("retry-after", "1")],
                stop,
            ),
            ("seconds_overflow_stops", &[("retry-after", "1e400")], stop),
            (
                "ms_overflow_stops_before_seconds",
                &[("retry-after-ms", "1e400"), ("retry-after", "1")],
                stop,
            ),
            (
                "seconds_negative_overflow_is_unparsable",
                &[("retry-after", "-1e400")],
                None,
            ),
            ("seconds_inf_is_skipped", &[("retry-after", "inf")], None),
            (
                "seconds_plus_inf_is_skipped",
                &[("retry-after", "+Inf")],
                None,
            ),
            ("seconds_nan_is_skipped", &[("retry-after", "NaN")], None),
            (
                "seconds_negative_is_skipped",
                &[("retry-after", "-3")],
                None,
            ),
            (
                "ms_inf_falls_through_to_seconds",
                &[("retry-after-ms", "inf"), ("retry-after", "3")],
                wait(Duration::from_secs(3)),
            ),
            (
                "ms_nan_falls_through_to_seconds",
                &[("retry-after-ms", "NaN"), ("retry-after", "3")],
                wait(Duration::from_secs(3)),
            ),
            (
                "ms_negative_falls_through_to_seconds",
                &[("retry-after-ms", "-1"), ("retry-after", "2")],
                wait(Duration::from_secs(2)),
            ),
            (
                "date_in_ten_seconds",
                &[("retry-after", "Sat, 07 Nov 2026 12:00:10 GMT")],
                wait(Duration::from_secs(10)),
            ),
            (
                "date_in_the_past_is_zero",
                &[("retry-after", "Sat, 07 Nov 2026 11:59:00 GMT")],
                wait(Duration::ZERO),
            ),
            (
                "date_at_the_limit_waits",
                &[("retry-after", "Sat, 07 Nov 2026 12:02:00 GMT")],
                wait(Duration::from_secs(120)),
            ),
            (
                "date_beyond_the_limit_stops",
                &[("retry-after", "Sat, 07 Nov 2026 12:02:01 GMT")],
                stop,
            ),
            (
                "ms_date_is_not_accepted",
                &[("retry-after-ms", "Sat, 07 Nov 2026 12:00:10 GMT")],
                None,
            ),
            ("garbage", &[("retry-after", "later")], None),
        ];
        for (name, h, want) in cases {
            assert_eq!(
                parse_retry_after(&headers(h), now(), OPENAI_RULE),
                want,
                "{name}"
            );
        }
    }

    #[test]
    fn openai_zero_limit_is_the_default_limit() {
        let rule = RetryAfterRule::StopAbove(Duration::ZERO);
        let h = headers(&[("retry-after", "120")]);
        assert_eq!(
            parse_retry_after(&h, now(), rule),
            wait(Duration::from_secs(120))
        );
        let h = headers(&[("retry-after", "121")]);
        assert_eq!(parse_retry_after(&h, now(), rule), Some(RetryAfter::Stop));
    }

    #[test]
    fn parse_retry_after_rejects_non_rfc1123_dates() {
        for rule in [RetryAfterRule::Unbounded, OPENAI_RULE] {
            for v in [
                "2026-11-07T12:00:10Z",
                "Sat, 07 Nov 2026 12:00:10",
                "Sat, 07 Nov 2026 12:00:10 +0000",
                "Xyz, 07 Nov 2026 12:00:10 GMT",
                "Saturday, 07-Nov-26 12:00:10 GMT",
            ] {
                let h = HeaderMap::from_iter([(
                    http::header::RETRY_AFTER,
                    HeaderValue::from_str(v).unwrap(),
                )]);
                assert_eq!(parse_retry_after(&h, now(), rule), None, "{rule:?} {v}");
            }
        }
    }

    #[test]
    fn retry_delay_uses_the_servers_wait() {
        let h = headers(&[("retry-after-ms", "250")]);
        for policy in [RetryPolicy::ANTHROPIC, RetryPolicy::OPENAI] {
            for n in 0..4 {
                assert_eq!(
                    policy.retry_delay(Some(&h), n),
                    RetryAfter::Wait(Duration::from_millis(250)),
                    "retry {n}"
                );
            }
        }
        let zero = headers(&[("retry-after", "0")]);
        assert_eq!(
            RetryPolicy::ANTHROPIC.retry_delay(Some(&zero), 3),
            RetryAfter::Wait(Duration::ZERO)
        );
    }

    #[test]
    fn retry_delay_stops_or_waits_per_rule() {
        let long = headers(&[("retry-after", "121")]);
        assert_eq!(
            RetryPolicy::ANTHROPIC.retry_delay(Some(&long), 0),
            RetryAfter::Wait(Duration::from_secs(121))
        );
        assert_eq!(
            RetryPolicy::OPENAI.retry_delay(Some(&long), 0),
            RetryAfter::Stop
        );
    }

    fn assert_backoff(policy: RetryPolicy, headers: Option<&HeaderMap>) {
        let bases_ms = [500u64, 1000, 2000, 4000, 8000, 8000, 8000];
        for (n, base_ms) in bases_ms.into_iter().enumerate() {
            let base = Duration::from_millis(base_ms);
            let floor = base - base / 4;
            let n = u32::try_from(n).unwrap();
            let mut distinct = std::collections::HashSet::new();
            for _ in 0..200 {
                let RetryAfter::Wait(d) = policy.retry_delay(headers, n) else {
                    panic!("retry {n}: want a wait");
                };
                assert!(
                    d > floor && d <= base,
                    "retry {n}: {d:?} not in ({floor:?}, {base:?}]"
                );
                distinct.insert(d);
            }
            assert!(distinct.len() > 1, "retry {n}: no jitter");
        }
    }

    #[test]
    fn retry_delay_backoff_bounds_with_jitter() {
        let no_wait = headers(&[("x-should-retry", "true")]);
        for policy in [RetryPolicy::ANTHROPIC, RetryPolicy::OPENAI] {
            assert_backoff(policy, None);
            assert_backoff(policy, Some(&no_wait));
        }
    }

    #[test]
    fn openai_skipped_waits_fall_back_to_backoff() {
        for v in ["inf", "+Inf", "NaN", "-5"] {
            let h =
                HeaderMap::from_iter([(http::header::RETRY_AFTER, HeaderValue::from_static(v))]);
            assert_backoff(RetryPolicy::OPENAI, Some(&h));
        }
    }

    #[test]
    fn retry_delay_caps_huge_retry_counts() {
        let RetryAfter::Wait(d) = RetryPolicy::ANTHROPIC.retry_delay(None, u32::MAX) else {
            panic!("want a wait");
        };
        assert!(
            d > Duration::from_secs(6) && d <= DEFAULT_MAX_BACKOFF,
            "{d:?}"
        );
    }

    #[test]
    fn retry_delay_small_backoff_cap_has_no_jitter_panic() {
        let policy = RetryPolicy {
            max_backoff: Duration::ZERO,
            ..RetryPolicy::OPENAI
        };
        assert_eq!(
            policy.retry_delay(None, 0),
            RetryAfter::Wait(Duration::ZERO)
        );
        let policy = RetryPolicy {
            max_backoff: Duration::from_nanos(3),
            ..RetryPolicy::OPENAI
        };
        assert_eq!(
            policy.retry_delay(None, 5),
            RetryAfter::Wait(Duration::from_nanos(3))
        );
    }

    #[test]
    fn policy_constants() {
        assert_eq!(DEFAULT_MAX_RETRIES, 2);
        assert_eq!(
            RetryPolicy::ANTHROPIC,
            RetryPolicy {
                max_retries: 2,
                max_backoff: Duration::from_secs(8),
                retry_after: RetryAfterRule::Unbounded,
                retry_dropped_body: true,
            }
        );
        assert_eq!(
            RetryPolicy::OPENAI,
            RetryPolicy {
                max_retries: 2,
                max_backoff: Duration::from_secs(8),
                retry_after: RetryAfterRule::StopAbove(Duration::from_secs(120)),
                retry_dropped_body: false,
            }
        );
    }

    /// Dates read as Unix seconds (`null` when refused), recorded from gadk 0.5.x. Do not edit
    /// the data file.
    #[test]
    fn rfc1123_dates_match_the_recording() {
        let got: serde_json::Value = [
            "Fri, 02 Jan 2026 03:04:05 GMT",
            "Mon, 02 Jan 2026 03:04:05 pst",
            "Fri, 2 Jan 2026 03:04:05 GMT",
            "Fri,  2 Jan 2026 03:04:05 GMT",
            "Fri, 02 jan 2026 03:04:05 GMT",
            "Fri, 02 January 2026 03:04:05 GMT",
            "Fri, 02 Jan 26 03:04:05 GMT",
            "Fri, 02 Jan 2026 3:4:5 GMT",
            "Wed, 31 Dec 1969 23:59:58 GMT",
            "Thu, 29 Feb 2024 00:00:00 GMT",
            "Sun, 29 Feb 2026 00:00:00 GMT",
            "Fri, 02 Jan 2026 24:00:00 GMT",
            "Fri, 02 Jan 2026 03:04:05 +0000",
            "Fri, 02 Jan 2026 03:04 GMT",
            "fri, 02 Jan 2026 03:04:05 GMT",
            "",
        ]
        .into_iter()
        .map(|text| (text, parse_rfc1123(text).map(time_unix::secs)))
        .map(|(text, secs)| (text, serde_json::Value::from(secs)))
        .collect();
        let recorded: serde_json::Value =
            serde_json::from_str(include_str!("../../testdata/time/rfc1123.json")).unwrap();
        assert_eq!(got, recorded);
    }

    #[test]
    fn rfc1123_dates_at_the_limits() {
        let time = |text: &str| Some(time_text::parse_relaxed(text).unwrap());
        let cases = [
            // Dates a `Timestamp` cannot hold read as its limits.
            ("31 Dec 9999 23:59:59", Some(Timestamp::MAX)),
            ("29 Feb +12024 00:00:00", Some(Timestamp::MAX)),
            ("31 Dec +262142 23:59:59", Some(Timestamp::MAX)),
            ("01 Jan -262143 00:00:00", Some(Timestamp::MIN)),
            // Past the years gadk accepts, or not a real date.
            ("01 Jan +262143 00:00:00", None),
            ("31 Dec -262144 23:59:59", None),
            ("29 Feb +12023 00:00:00", None),
            ("02 Jan +99999999999999999999 03:04:05", None),
            // Only a year with a sign has more than four digits.
            ("02 Jan 12026 03:04:05", None),
            ("02 Jan +002026 03:04:05", time("2026-01-02T03:04:05Z")),
            ("02 Jan -0044 03:04:05", time("-0044-01-02T03:04:05Z")),
            ("02 Jan - 2026 03:04:05", None),
            // Second 60 reads as 59.
            ("02 Jan 2026 03:04:60", time("2026-01-02T03:04:59Z")),
            ("02 Jan 2026 03:04:61", None),
            // White space is optional before a field and refused after the last one.
            (" 2Jan2026 3: 4: 5", time("2026-01-02T03:04:05Z")),
            ("02 Jan 2026 03 :04:05", None),
            ("02 Jan 2026 03:04:05 ", None),
        ];
        for (stamp, want) in cases {
            assert_eq!(parse_rfc1123(&format!("Fri, {stamp} GMT")), want, "{stamp}");
        }
    }
}
