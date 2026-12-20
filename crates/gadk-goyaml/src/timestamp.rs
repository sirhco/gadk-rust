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

//! A YAML timestamp: the written date, time and offset.

use std::cmp::Ordering;

use gadk_platform::time_text;
use jiff::{Timestamp, civil, tz::Offset};

/// A YAML timestamp as written: a civil date and time with its offset from UTC. Equality and
/// ordering compare the instant, so the same moment at two offsets is equal.
///
/// It holds dates through `9999-12-31`, which [`Timestamp`] does not.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct YamlTimestamp {
    datetime: civil::DateTime,
    offset: Offset,
}

impl YamlTimestamp {
    /// The date and time `datetime` at `offset`. The text of an offset of 24 hours or more decodes
    /// as a string, not as a timestamp.
    pub fn new(datetime: civil::DateTime, offset: Offset) -> Self {
        Self { datetime, offset }
    }

    /// The date and time as written.
    pub fn datetime(&self) -> civil::DateTime {
        self.datetime
    }

    /// The offset from UTC as written; zero when none was.
    pub fn offset(&self) -> Offset {
        self.offset
    }

    /// The instant, or `None` when [`Timestamp`] cannot hold it.
    pub fn to_timestamp(&self) -> Option<Timestamp> {
        self.offset.to_timestamp(self.datetime).ok()
    }

    /// RFC 3339 text: the fraction's trailing zeros trimmed, `Z` for a zero offset and `±hh:mm`
    /// otherwise.
    pub fn to_rfc3339_nano(&self) -> String {
        let mut s = time_text::civil_text(self.datetime);
        let nanos = self.datetime.subsec_nanosecond();
        if nanos != 0 {
            s.push('.');
            s.push_str(format!("{nanos:09}").trim_end_matches('0'));
        }
        if self.offset.is_zero() {
            s.push('Z');
        } else {
            let sign = if self.offset.seconds() < 0 { '-' } else { '+' };
            let minutes = (self.offset.seconds().abs() + 30) / 60;
            s.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
        }
        s
    }

    /// Nanoseconds from the Unix epoch.
    fn instant(&self) -> i128 {
        self.datetime
            .duration_since(civil::date(1970, 1, 1).at(0, 0, 0, 0))
            .as_nanos()
            - i128::from(self.offset.seconds()) * 1_000_000_000
    }
}

impl PartialEq for YamlTimestamp {
    fn eq(&self, other: &Self) -> bool {
        self.instant() == other.instant()
    }
}

impl Eq for YamlTimestamp {}

impl PartialOrd for YamlTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for YamlTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.instant().cmp(&other.instant())
    }
}

/// The timestamp of RFC 3339 `text`, read without the YAML decoder, so that decode tests do not
/// compare the decoder with itself.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn timestamp(text: &str) -> YamlTimestamp {
    let p = jiff::fmt::temporal::Pieces::parse(text).unwrap();
    YamlTimestamp::new(
        p.date().to_datetime(p.time().unwrap()),
        p.to_numeric_offset().unwrap(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ts(y: i16, mo: i8, d: i8, h: i8, nanos: i32, offset: i32) -> YamlTimestamp {
        YamlTimestamp::new(
            civil::date(y, mo, d).at(h, 0, 0, nanos),
            Offset::from_seconds(offset).unwrap(),
        )
    }

    #[test]
    fn late_dates_keep_their_text() {
        let t = ts(9999, 12, 31, 0, 0, 0);
        assert_eq!(t.to_rfc3339_nano(), "9999-12-31T00:00:00Z");
        assert_eq!(t.to_timestamp(), None);
    }

    #[test]
    fn equality_and_order_are_by_instant() {
        assert_eq!(ts(2026, 1, 2, 12, 0, 0), ts(2026, 1, 2, 7, 0, -18_000));
        assert!(ts(9999, 12, 31, 0, 0, 0) < ts(9999, 12, 31, 0, 1, 0));
    }

    #[test]
    fn text_trims_the_fraction_and_writes_the_offset() {
        assert_eq!(
            ts(2001, 12, 14, 21, 100_000_000, -18_000).to_rfc3339_nano(),
            "2001-12-14T21:00:00.1-05:00"
        );
    }

    #[test]
    fn years_below_zero_have_four_digits() {
        let text = |y| {
            YamlTimestamp::new(civil::date(y, 1, 2).at(3, 4, 5, 0), Offset::UTC).to_rfc3339_nano()
        };
        assert_eq!(text(-44), "-0044-01-02T03:04:05Z");
        assert_eq!(text(-1), "-0001-01-02T03:04:05Z");
    }

    #[test]
    fn offsets_with_seconds_round_to_the_minute() {
        assert_eq!(
            ts(2026, 1, 2, 3, 0, 3630).to_rfc3339_nano(),
            "2026-01-02T03:00:00+01:01"
        );
        assert_eq!(
            ts(2026, 1, 2, 3, 0, -29).to_rfc3339_nano(),
            "2026-01-02T03:00:00-00:00"
        );
    }
}
