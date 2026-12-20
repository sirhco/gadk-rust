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

//! Time text and Unix conversions recorded from gadk 0.5.x. The data files are frozen: do not
//! edit them to make a test pass.
#![allow(clippy::unwrap_used)]
use gadk_platform::time_text::{Fraction, format_with, parse, parse_relaxed};
use gadk_platform::{go_format_rfc3339_nano, go_parse_rfc3339, time_unix};

type Time = jiff::Timestamp;

fn nanos(t: Time) -> String {
    t.as_nanosecond().to_string()
}
fn from_unix(secs: i64, nanos: u32) -> Option<Time> {
    time_unix::from_unix(secs, nanos)
}
fn strict(s: &str) -> Option<Time> {
    parse(s).ok()
}
fn relaxed(s: &str) -> Option<Time> {
    parse_relaxed(s).ok()
}
fn formats(t: Time) -> [String; 6] {
    let f = |p| format_with(t, p);
    [
        f(Fraction::Auto),
        f(Fraction::Secs),
        f(Fraction::Millis),
        f(Fraction::Micros),
        f(Fraction::Nanos),
        go_format_rfc3339_nano(t),
    ]
}
fn floors(t: Time) -> [String; 4] {
    [
        time_unix::secs(t).to_string(),
        time_unix::millis(t).to_string(),
        time_unix::micros(t).to_string(),
        time_unix::subsec_nanos(t).to_string(),
    ]
}

fn rows(text: &str, count: usize) -> Vec<Vec<&str>> {
    let rows: Vec<Vec<&str>> = text.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(rows.len(), count);
    rows
}
fn cell(t: Option<Time>) -> String {
    t.map_or_else(|| "-".to_owned(), nanos)
}

#[test]
fn parsers_match_the_recording() {
    let parse = rows(include_str!("testdata/time/parse.tsv"), 39);
    let extra = rows(include_str!("testdata/time/parse_extra.tsv"), 10);
    for row in parse.into_iter().chain(extra) {
        let input: String = serde_json::from_str(row[0]).unwrap();
        assert_eq!(cell(strict(&input)), row[1], "strict {input:?}");
        assert_eq!(cell(relaxed(&input)), row[2], "relaxed {input:?}");
        assert_eq!(cell(go_parse_rfc3339(&input)), row[3], "go {input:?}");
    }
}

#[test]
fn formats_match_the_recording() {
    for row in rows(include_str!("testdata/time/format.tsv"), 14) {
        let n: i128 = row[0].parse().unwrap();
        let t = from_unix(
            i64::try_from(n.div_euclid(1_000_000_000)).unwrap(),
            u32::try_from(n.rem_euclid(1_000_000_000)).unwrap(),
        )
        .unwrap();
        assert_eq!(formats(t).as_slice(), &row[1..], "{n}");
    }
}

#[test]
fn unix_conversions_match_the_recording() {
    for row in rows(include_str!("testdata/time/unix.tsv"), 19) {
        let t = from_unix(row[0].parse().unwrap(), row[1].parse().unwrap());
        assert_eq!(cell(t), row[2], "{row:?}");
        if let Some(t) = t {
            assert_eq!(floors(t).as_slice(), &row[3..], "{row:?}");
        }
    }
}

#[test]
fn late_dates_cap_and_leap_seconds_read_as_59() {
    let max = jiff::Timestamp::MAX;
    for s in ["9999-12-31T23:59:59Z", "9999-12-30T23:00:00Z"] {
        assert_eq!(parse(s).unwrap(), max, "{s}");
        assert_eq!(go_parse_rfc3339(s), Some(max), "{s}");
    }
    assert_eq!(parse_relaxed("+12026-01-02T03:04:05Z").unwrap(), max);
    let leap = parse("2026-01-02T03:04:60.5Z").unwrap();
    assert_eq!(
        format_with(leap, Fraction::Auto),
        "2026-01-02T03:04:59.500Z"
    );
    assert_eq!(time_unix::from_micros(i64::MIN), None);
    // The first and last seconds 0.5.x accepted.
    assert_eq!(
        time_unix::from_unix(-8_334_601_228_800, 0),
        Some(jiff::Timestamp::MIN)
    );
    assert_eq!(time_unix::from_unix(8_210_266_876_799, 0), Some(max));
}

#[test]
fn serde_fields_keep_the_0_5_encoding() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Row {
        #[serde(with = "gadk_platform::time_text")]
        at: jiff::Timestamp,
        #[serde(
            default,
            with = "gadk_platform::time_text::option",
            skip_serializing_if = "Option::is_none"
        )]
        end: Option<jiff::Timestamp>,
    }
    let round = |s: &str| serde_json::to_string(&serde_json::from_str::<Row>(s).unwrap()).unwrap();
    assert_eq!(
        round(r#"{"at":"2026-01-02T03:04:05.1Z"}"#),
        r#"{"at":"2026-01-02T03:04:05.100Z"}"#
    );
    let both = r#"{"at":"2026-01-02T03:04:05Z","end":"2026-01-02T03:04:06.000001Z"}"#;
    assert_eq!(round(both), both);
    assert_eq!(
        round(r#"{"at":"2026-01-02T03:04:05Z","end":null}"#),
        r#"{"at":"2026-01-02T03:04:05Z"}"#
    );
}

#[test]
fn auto_writes_three_digits_for_any_whole_millisecond() {
    let t = from_unix(1_767_323_045, 123_000_000).unwrap();
    assert_eq!(format_with(t, Fraction::Auto), "2026-01-02T03:04:05.123Z");
}

#[test]
fn from_micros_rounds_toward_negative_infinity() {
    let t = time_unix::from_micros(-1_000_001).unwrap();
    assert_eq!(time_unix::secs(t), -2);
    assert_eq!(time_unix::subsec_nanos(t), 999_999_000);
}

#[test]
fn duration_accepts_up_to_i64_max_milliseconds() {
    let max = i64::MAX / 1_000;
    for secs in [max, -max] {
        let want = jiff::SignedDuration::from_secs(secs);
        assert_eq!(time_unix::duration(secs, 1), Some(want), "{secs}");
    }
    assert_eq!(time_unix::duration(max + 1, 1), None);
    assert_eq!(time_unix::duration(-max - 1, 1), None);
    // The multiplication overflows.
    assert_eq!(time_unix::duration(i64::MAX, 86_400), None);
    assert_eq!(time_unix::duration(i64::MIN, 86_400), None);
    assert_eq!(
        time_unix::duration(-2, 86_400),
        Some(jiff::SignedDuration::from_hours(-48))
    );
}
