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
use chrono::{DateTime, SecondsFormat, Utc};
use gadk_platform::{go_format_rfc3339_nano, go_parse_rfc3339};

type Time = DateTime<Utc>;

fn nanos(t: Time) -> String {
    (i128::from(t.timestamp()) * 1_000_000_000 + i128::from(t.timestamp_subsec_nanos())).to_string()
}
fn from_unix(secs: i64, nanos: u32) -> Option<Time> {
    DateTime::from_timestamp(secs, nanos)
}
fn strict(s: &str) -> Option<Time> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}
fn relaxed(s: &str) -> Option<Time> {
    s.parse().ok()
}
fn formats(t: Time) -> [String; 6] {
    let f = |p| t.to_rfc3339_opts(p, true);
    [
        f(SecondsFormat::AutoSi),
        f(SecondsFormat::Secs),
        f(SecondsFormat::Millis),
        f(SecondsFormat::Micros),
        f(SecondsFormat::Nanos),
        go_format_rfc3339_nano(&t),
    ]
}
fn floors(t: Time) -> [String; 4] {
    [
        t.timestamp().to_string(),
        t.timestamp_millis().to_string(),
        t.timestamp_micros().to_string(),
        t.timestamp_subsec_nanos().to_string(),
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
