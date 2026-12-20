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

//! Writes tests/testdata/time/*.tsv from chrono. Run once, before the jiff migration:
//! `cargo run -p gadk-platform --example record_time`.
#![allow(clippy::unwrap_used)]
use std::fmt::Write as _;

use chrono::{DateTime, SecondsFormat, Utc};
use gadk_platform::{go_format_rfc3339_nano, go_parse_rfc3339};

const INPUTS: &[&str] = &[
    "2026-01-02T03:04:05Z",
    "2026-01-02T03:04:05.1Z",
    "2026-01-02T03:04:05.123456789Z",
    "2026-01-02T03:04:05.1234567891Z",
    "2026-01-02T03:04:05,5Z",
    "2026-01-02T03:04:05.Z",
    "2026-01-02t03:04:05z",
    "2026-01-02 03:04:05Z",
    "2026-01-02T03:04:05+02:30",
    "2026-01-02T03:04:05-23:59",
    "2026-01-02T03:04:05+24:00",
    "2026-01-02T03:04:05+23:60",
    "2026-01-02T03:04:05+0000",
    "2026-01-02T03:04:05 +00:00",
    "2026-01-02T03:04:05+05 30",
    "2026-01-02T03:04:05 UTC",
    "2026-01-02T03:04:05UTC",
    "2026-01-02T03:04:05\u{2212}05:00",
    "2026-1-2T3:4:5Z",
    "2026-01-02T3:04:05Z",
    " 2026-01-02T03:04:05Z ",
    "2026 - 01 - 02T03 : 04 : 05Z",
    "2026-01-02T03:04Z",
    "20260102T030405Z",
    "2026-01-02",
    "2026-01-02T03:04:05",
    "2026-01-02T24:00:00Z",
    "2026-01-02T03:60:00Z",
    "2026-02-29T00:00:00Z",
    "2024-02-29T00:00:00Z",
    "2026-13-01T00:00:00Z",
    "0000-01-01T00:00:00Z",
    "0001-01-01T00:00:00Z",
    "-0001-12-31T00:00:00Z",
    "1969-12-31T23:59:58.9999995Z",
    "1970-01-01T00:00:00Z",
    "",
    "x",
    "2026",
];
/// Further parser inputs, recorded in parse_extra.tsv.
const EXTRA_INPUTS: &[&str] = &[
    "2026-01-02T03:04:05 utc",
    "2026-01-02T03:04:05 Z",
    "2026-01-02  03:04:05Z",
    "2026-01-02T03:04:05+05::30",
    "2026-01-02T03:04:05\u{2212}0500",
    "2026-01-02T03:04:05\u{a0}Z",
    "26-01-02T03:04:05Z",
    "+2026-01-02T03:04:05Z",
    "2026-01-02T03:04:05-00:00",
    "0000-01-01T00:00:00+05:00",
];
/// Inputs whose jiff result differs by design (R5); tested in Task 4, not recorded.
const R5_INPUTS: &[&str] = &[
    "2026-01-02T03:04:60Z",
    "9999-12-31T23:59:59Z",
    "+12026-01-02T03:04:05Z",
];

const INSTANTS: &[(i64, u32)] = &[
    (0, 0),
    (0, 1),
    (1_767_323_045, 0),
    (1_767_323_045, 100_000_000),
    (1_767_323_045, 123_400_000),
    (1_767_323_045, 123_456_000),
    (1_767_323_045, 123_456_789),
    (-1, 999_999_500),
    (-2, 999_999_500),
    (-2, 1),
    (-62_135_596_800, 0),
    (-62_135_596_800, 500_000_000),
    (-62_198_755_200, 0),
    (253_402_207_199, 999_999_999),
];
const OUT_OF_RANGE: &[(i64, u32)] = &[
    (i64::MIN, 0),
    (i64::MAX, 0),
    (-8_334_601_228_801, 0),
    (8_210_266_876_800, 0),
    (0, 2_000_000_000),
];

fn nanos(t: DateTime<Utc>) -> String {
    (i128::from(t.timestamp()) * 1_000_000_000 + i128::from(t.timestamp_subsec_nanos())).to_string()
}

/// One row per input: the JSON text, then the strict, relaxed and `go_parse_rfc3339` results.
fn parse_rows(inputs: &[&str]) -> String {
    let cell = |t: Option<DateTime<Utc>>| t.map_or_else(|| "-".to_owned(), nanos);
    let mut out = String::new();
    for s in inputs {
        let strict = DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc));
        let relaxed = s.parse::<DateTime<Utc>>().ok();
        writeln!(
            out,
            "{}\t{}\t{}\t{}",
            serde_json::to_string(s).unwrap(),
            cell(strict),
            cell(relaxed),
            cell(go_parse_rfc3339(s))
        )
        .unwrap();
    }
    out
}

fn main() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/testdata/time");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(format!("{dir}/parse.tsv"), parse_rows(INPUTS)).unwrap();
    std::fs::write(format!("{dir}/parse_extra.tsv"), parse_rows(EXTRA_INPUTS)).unwrap();
    let (mut text, mut unix) = (String::new(), String::new());
    for &(s, n) in INSTANTS {
        let t = DateTime::<Utc>::from_timestamp(s, n).unwrap();
        let f = |p| t.to_rfc3339_opts(p, true);
        writeln!(
            text,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            nanos(t),
            f(SecondsFormat::AutoSi),
            f(SecondsFormat::Secs),
            f(SecondsFormat::Millis),
            f(SecondsFormat::Micros),
            f(SecondsFormat::Nanos),
            go_format_rfc3339_nano(&t)
        )
        .unwrap();
        writeln!(
            unix,
            "{s}\t{n}\t{}\t{}\t{}\t{}\t{}",
            nanos(t),
            t.timestamp(),
            t.timestamp_millis(),
            t.timestamp_micros(),
            t.timestamp_subsec_nanos()
        )
        .unwrap();
    }
    for &(s, n) in OUT_OF_RANGE {
        assert!(DateTime::<Utc>::from_timestamp(s, n).is_none());
        writeln!(unix, "{s}\t{n}\t-\t-\t-\t-\t-").unwrap();
    }
    std::fs::write(format!("{dir}/format.tsv"), &text).unwrap();
    std::fs::write(format!("{dir}/unix.tsv"), &unix).unwrap();
    for s in R5_INPUTS {
        assert!(s.parse::<DateTime<Utc>>().is_ok(), "{s}");
    }
}
