// Copyright 2026 Chris Olson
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

//! RFC 3339 text of [`jiff::Timestamp`] as gadk writes and reads it.
//!
//! jiff's own `Display`, `FromStr` and serde implementations trim fractional zeros and accept a
//! different set of inputs, so gadk's wire and storage formats use this module instead.

use std::fmt;

use jiff::{
    Timestamp,
    civil::{Date, DateTime},
    tz::Offset,
};

use crate::time_unix;

/// Text that is not a timestamp in the grammar of the parser that returned it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeTextError(String);

impl fmt::Display for TimeTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid timestamp {:?}", self.0)
    }
}

impl std::error::Error for TimeTextError {}

/// How many fractional digits [`format_with`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fraction {
    /// None; the fraction is dropped.
    Secs,
    /// Three; the rest are dropped.
    Millis,
    /// Six; the rest are dropped.
    Micros,
    /// Nine.
    Nanos,
    /// The fewest of 0, 3, 6 and 9 that lose nothing.
    Auto,
}

/// Formats `t` in UTC with 0, 3, 6 or 9 fractional digits, the fewest that lose nothing, e.g.
/// `2026-01-02T03:04:05.100Z`.
pub fn format(t: Timestamp) -> String {
    format_with(t, Fraction::Auto)
}

/// Formats `t` in UTC with the fractional digits of `fraction`.
pub fn format_with(t: Timestamp, fraction: Fraction) -> String {
    let mut s = civil_text(Offset::UTC.to_datetime(t));
    let nanos = time_unix::subsec_nanos(t);
    let fraction = match fraction {
        Fraction::Auto if nanos == 0 => Fraction::Secs,
        Fraction::Auto if nanos.is_multiple_of(1_000_000) => Fraction::Millis,
        Fraction::Auto if nanos.is_multiple_of(1_000) => Fraction::Micros,
        Fraction::Auto => Fraction::Nanos,
        fixed => fixed,
    };
    match fraction {
        Fraction::Secs | Fraction::Auto => {}
        Fraction::Millis => s.push_str(&format!(".{:03}", nanos / 1_000_000)),
        Fraction::Micros => s.push_str(&format!(".{:06}", nanos / 1_000)),
        Fraction::Nanos => s.push_str(&format!(".{nanos:09}")),
    }
    s.push('Z');
    s
}

/// Formats `dt` as `YYYY-MM-DDThh:mm:ss`, with a sign before years below 0 (`-0044`); the fraction
/// is dropped and no offset is written.
///
/// Use it for the date and time of an RFC 3339 text whose offset is not UTC. [`format()`] and
/// [`format_with`] write a whole UTC timestamp.
pub fn civil_text(dt: DateTime) -> String {
    let year = year_text(dt.year());
    format!("{year}{}", dt.strftime("-%m-%dT%H:%M:%S"))
}

/// Formats `t` in UTC with a strftime `pattern`, e.g. `%Y%m%dT%H%M%SZ`, with `%Y` as four digits
/// after any sign (`-0044`, `0000`, `2026`).
///
/// It exists because jiff's `%Y` counts the sign as one of the four characters, so it is one digit
/// short for years below 0 (`-044`). Only `%Y` is corrected: `%G`, `%C`, `%y`, `%D`, `%x` and `%c`
/// can still differ for years below 0. An invalid directive is written as it stands.
pub fn format_pattern(t: Timestamp, pattern: &str) -> String {
    let dt = Offset::UTC.to_datetime(t);
    let year = year_text(dt.year());
    // Split at `%%` first: the `Y` of `%%Y` is text.
    let parts: Vec<String> = pattern
        .split("%%")
        .map(|part| part.replace("%Y", &year))
        .collect();
    t.strftime(&parts.join("%%")).to_string()
}

/// The year in four digits, after a sign when it is below 0.
fn year_text(year: i16) -> String {
    match year {
        ..0 => format!("{year:+05}"),
        _ => format!("{year:04}"),
    }
}

/// Parses the strict RFC 3339 form: four-digit year, two-digit fields, `T`, `t` or a space
/// between date and time, any number of fractional digits (those past the ninth are dropped) and
/// `Z`, `z` or `±hh:mm`. Second 60 reads as 59. Instants past [`Timestamp::MAX`] read as it.
///
/// # Errors
/// Fails when `text` has another form or names no real date or time.
pub fn parse(text: &str) -> Result<Timestamp, TimeTextError> {
    strict(text).ok_or_else(|| TimeTextError(text.to_owned()))
}

/// Parses the forms of [`parse`] and also one-digit fields, spaces between the parts and around
/// the text, signed years of any length, offsets without a colon, and `UTC`.
///
/// # Errors
/// Fails when `text` has another form or names no real date or time.
pub fn parse_relaxed(text: &str) -> Result<Timestamp, TimeTextError> {
    relaxed(text).ok_or_else(|| TimeTextError(text.to_owned()))
}

/// Writes a timestamp field with [`format()`].
///
/// # Errors
/// Fails when the serializer does.
pub fn serialize<S: serde::Serializer>(t: &Timestamp, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&format(*t))
}

/// Reads a timestamp field with [`parse_relaxed`].
///
/// # Errors
/// Fails when the value is not a string that [`parse_relaxed`] accepts.
pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Timestamp, D::Error> {
    d.deserialize_str(Visitor)
}

struct Visitor;

impl serde::de::Visitor<'_> for Visitor {
    type Value = Timestamp;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an RFC 3339 formatted date and time string")
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Timestamp, E> {
        parse_relaxed(v).map_err(E::custom)
    }
}

/// The same encoding for an `Option<Timestamp>` field. Pair it with `#[serde(default)]` so a
/// missing field reads as `None`.
pub mod option {
    use jiff::Timestamp;
    use serde::{Deserialize, Deserializer, Serializer};

    struct Field(Timestamp);

    impl<'de> Deserialize<'de> for Field {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            super::deserialize(d).map(Field)
        }
    }

    /// Writes the timestamp, or null.
    ///
    /// # Errors
    /// Fails when the serializer does.
    pub fn serialize<S: Serializer>(t: &Option<Timestamp>, s: S) -> Result<S::Ok, S::Error> {
        match t {
            Some(t) => s.serialize_some(&super::format(*t)),
            None => s.serialize_none(),
        }
    }

    /// Reads a timestamp, or `None` from null.
    ///
    /// # Errors
    /// Fails when the value is neither null nor a timestamp.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Timestamp>, D::Error> {
        Ok(Option::<Field>::deserialize(d)?.map(|f| f.0))
    }
}

/// The civil fields of a timestamp and its offset in seconds.
struct Fields {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
    offset: i64,
}

/// Days from 1970-01-01 to the date, for any year (Gregorian, proleptic).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    // The Gregorian calendar repeats every 400 years (146_097 days): move the year into
    // 2000..=2399, which jiff can hold, and add the cycles back.
    let cycles = (year - 2000).div_euclid(400);
    let base = i16::try_from(2000 + (year - 2000).rem_euclid(400)).ok()?;
    let date = Date::new(base, i8::try_from(month).ok()?, i8::try_from(day).ok()?).ok()?;
    let epoch = Date::constant(1970, 1, 1);
    let days = date.duration_since(epoch).as_hours() / 24;
    Some(days + cycles * 146_097)
}

impl Fields {
    fn instant(&self) -> Option<Timestamp> {
        if self.hour > 23 || self.minute > 59 || self.second > 60 {
            return None;
        }
        // The years `time_unix::from_unix` accepts.
        if !(-262_143..=262_142).contains(&self.year) {
            return None;
        }
        let days = days_from_civil(self.year, self.month, self.day)?;
        let clock = self.hour * 3600 + self.minute * 60 + self.second.min(59);
        let secs = days * 86_400 + i64::from(clock) - self.offset;
        time_unix::from_unix(secs, self.nanos)
    }
}

/// A cursor over the text; every method returns `None` when the text does not match.
struct Scan<'a>(&'a str);

impl Scan<'_> {
    fn spaces(&mut self) {
        self.0 = self.0.trim_start();
    }

    fn literal(&mut self, c: char) -> Option<()> {
        self.0 = self.0.strip_prefix(c)?;
        Some(())
    }

    fn one_of(&mut self, chars: &[char]) -> Option<()> {
        self.0 = self.0.strip_prefix(chars)?;
        Some(())
    }

    /// A run of `min..=max` digits.
    fn digits(&mut self, min: usize, max: usize) -> Option<i64> {
        let n = self
            .0
            .bytes()
            .take(max)
            .take_while(u8::is_ascii_digit)
            .count();
        if n < min {
            return None;
        }
        let (digits, rest) = self.0.split_at(n);
        self.0 = rest;
        digits.parse().ok()
    }

    fn field(&mut self, min: usize) -> Option<u32> {
        u32::try_from(self.digits(min, 2)?).ok()
    }

    /// `.` and at least one digit, as nanoseconds; digits past the ninth are dropped. Zero when
    /// there is no `.`.
    fn fraction(&mut self) -> Option<u32> {
        if self.literal('.').is_none() {
            return Some(0);
        }
        let before = self.0.len();
        let value = u32::try_from(self.digits(1, 9)?).ok()?;
        let used = u32::try_from(before - self.0.len()).ok()?;
        self.0 = self.0.trim_start_matches(|c: char| c.is_ascii_digit());
        Some(value * 10u32.pow(9 - used))
    }

    /// `±hh`, the separator `colon` consumes, then `mm`, as seconds. U+2212 is a minus too.
    fn offset(&mut self, colon: impl FnOnce(&mut Self) -> Option<()>) -> Option<i64> {
        let sign = match self.0.chars().next()? {
            '+' => 1,
            '-' | '\u{2212}' => -1,
            _ => return None,
        };
        self.one_of(&['+', '-', '\u{2212}'])?;
        let hours = self.digits(2, 2)?;
        colon(self)?;
        let minutes = self.digits(2, 2)?;
        // An offset is less than a day.
        (hours <= 23 && minutes <= 59).then_some(sign * (hours * 3600 + minutes * 60))
    }

    fn end(&self) -> Option<()> {
        self.0.is_empty().then_some(())
    }
}

fn strict(text: &str) -> Option<Timestamp> {
    let mut s = Scan(text);
    let year = s.digits(4, 4)?;
    s.literal('-')?;
    let month = s.field(2)?;
    s.literal('-')?;
    let day = s.field(2)?;
    s.one_of(&['T', 't', ' '])?;
    let hour = s.field(2)?;
    s.literal(':')?;
    let minute = s.field(2)?;
    s.literal(':')?;
    let second = s.field(2)?;
    let nanos = s.fraction()?;
    let offset = match s.one_of(&['Z', 'z']) {
        Some(()) => 0,
        None => s.offset(|s| s.literal(':'))?,
    };
    s.end()?;
    Fields {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
        offset,
    }
    .instant()
}

fn relaxed(text: &str) -> Option<Timestamp> {
    let mut s = Scan(text);
    s.spaces();
    let year = if s.literal('-').is_some() {
        -s.digits(1, usize::MAX)?
    } else if s.literal('+').is_some() {
        s.digits(1, usize::MAX)?
    } else {
        s.digits(1, 4)?
    };
    s.spaces();
    s.literal('-')?;
    s.spaces();
    let month = s.field(1)?;
    s.spaces();
    s.literal('-')?;
    s.spaces();
    let day = s.field(1)?;
    s.one_of(&['T', 't', ' '])?;
    s.spaces();
    let hour = s.field(1)?;
    s.spaces();
    s.literal(':')?;
    s.spaces();
    let minute = s.field(1)?;
    s.spaces();
    s.literal(':')?;
    s.spaces();
    let second = s.field(1)?;
    let nanos = s.fraction()?;
    s.spaces();
    let offset = if s.0.get(..3).is_some_and(|z| z.eq_ignore_ascii_case("UTC")) {
        s.0 = &s.0[3..];
        0
    } else if s.one_of(&['Z', 'z']).is_some() {
        0
    } else {
        s.offset(|s| {
            s.0 =
                s.0.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
            Some(())
        })?
    };
    s.spaces();
    s.end()?;
    Fields {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
        offset,
    }
    .instant()
}
