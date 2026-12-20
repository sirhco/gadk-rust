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

//! Unix-time conversions of [`jiff::Timestamp`] that round toward negative infinity, and its
//! capped subtraction.
//!
//! jiff's own accessors (`as_second`, `as_microsecond`, …) truncate toward zero, so they differ
//! from these for instants before 1970 that have a fraction.

use jiff::{SignedDuration, Timestamp};

/// Unix seconds of `-262143-01-01T00:00:00Z`, the earliest instant [`from_unix`] accepts.
const MIN_SECS: i64 = -8_334_601_228_800;
/// Unix seconds of `+262142-12-31T23:59:59Z`, the latest instant [`from_unix`] accepts.
const MAX_SECS: i64 = 8_210_266_876_799;

/// The instant `secs` seconds and `nanos` nanoseconds after the Unix epoch.
///
/// `None` when `nanos` is 1_000_000_000 or more, or the year is outside -262143..=262142. Other
/// instants that [`Timestamp`] cannot hold become [`Timestamp::MIN`] or [`Timestamp::MAX`].
pub fn from_unix(secs: i64, nanos: u32) -> Option<Timestamp> {
    if nanos >= 1_000_000_000 || !(MIN_SECS..=MAX_SECS).contains(&secs) {
        return None;
    }
    let total = i128::from(secs) * 1_000_000_000 + i128::from(nanos);
    let total = total.clamp(
        Timestamp::MIN.as_nanosecond(),
        Timestamp::MAX.as_nanosecond(),
    );
    Timestamp::from_nanosecond(total).ok()
}

/// The instant `micros` microseconds after the Unix epoch, with the range rules of
/// [`from_unix`].
pub fn from_micros(micros: i64) -> Option<Timestamp> {
    let nanos = u32::try_from(micros.rem_euclid(1_000_000)).ok()? * 1_000;
    from_unix(micros.div_euclid(1_000_000), nanos)
}

/// `n` units of `unit_secs` seconds. `None` when the result is more than `i64::MAX` milliseconds
/// either way, the longest duration gadk accepts from text.
pub fn duration(n: i64, unit_secs: i64) -> Option<SignedDuration> {
    const MAX: i64 = i64::MAX / 1_000;
    let secs = n.checked_mul(unit_secs)?;
    (-MAX..=MAX)
        .contains(&secs)
        .then(|| SignedDuration::from_secs(secs))
}

/// The instant `d` before `t`, or after it when `d` is negative: [`Timestamp::MIN`] or
/// [`Timestamp::MAX`] when that is outside their range, where the `-` operator panics.
///
/// Use it for the start of a time window when the end or the length comes from a caller, a
/// request, a config or stored data.
pub fn saturating_sub(t: Timestamp, d: SignedDuration) -> Timestamp {
    // jiff's error is for calendar spans only.
    t.saturating_sub(d).unwrap_or(Timestamp::MIN)
}

/// Whole seconds since the Unix epoch, rounded toward negative infinity.
pub fn secs(t: Timestamp) -> i64 {
    floor_div(t, 1_000_000_000)
}

/// Whole milliseconds since the Unix epoch, rounded toward negative infinity.
pub fn millis(t: Timestamp) -> i64 {
    floor_div(t, 1_000_000)
}

/// Whole microseconds since the Unix epoch, rounded toward negative infinity.
pub fn micros(t: Timestamp) -> i64 {
    floor_div(t, 1_000)
}

/// Nanoseconds after [`secs`], in `0..=999_999_999`.
pub fn subsec_nanos(t: Timestamp) -> u32 {
    u32::try_from(t.as_nanosecond().rem_euclid(1_000_000_000)).unwrap_or(0)
}

fn floor_div(t: Timestamp, unit: i128) -> i64 {
    // A `Timestamp` spans about ±3.8e11 seconds, so even its microseconds fit an i64.
    i64::try_from(t.as_nanosecond().div_euclid(unit)).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturating_sub_is_capped_at_both_ends() {
        let t = Timestamp::UNIX_EPOCH;
        let hour = SignedDuration::from_hours(1);
        assert_eq!(secs(saturating_sub(t, hour)), -3_600);
        assert_eq!(secs(saturating_sub(t, -hour)), 3_600);

        assert_eq!(saturating_sub(Timestamp::MIN + hour, hour), Timestamp::MIN);
        assert_eq!(saturating_sub(Timestamp::MIN, hour), Timestamp::MIN);
        assert_eq!(saturating_sub(t, SignedDuration::MAX), Timestamp::MIN);

        assert_eq!(saturating_sub(Timestamp::MAX - hour, -hour), Timestamp::MAX);
        assert_eq!(saturating_sub(Timestamp::MAX, -hour), Timestamp::MAX);
        assert_eq!(saturating_sub(t, SignedDuration::MIN), Timestamp::MAX);
    }
}
