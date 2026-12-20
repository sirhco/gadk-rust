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

//! Tests for the platform clock.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gadk_platform::{Platform, time_text, time_unix};
use jiff::Timestamp;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn test_now_default_uses_wall_clock() {
    let before = Timestamp::now();
    let got = Platform::default().now();
    let after = Timestamp::now();
    assert!(got >= before && got <= after);
}

#[test]
fn test_with_time_provider_overrides_now() {
    let fixed = time_text::parse("2024-01-02T03:04:05Z").unwrap();
    let p = Platform::default().with_time(move || fixed);
    assert_eq!(p.now(), fixed);
}

#[test]
fn test_with_time_provider_derived_context() {
    let fixed = time_text::parse("2024-01-02T03:04:05Z").unwrap();
    let derived = Platform::default().with_time(move || fixed).clone();
    assert_eq!(derived.now(), fixed);
}

#[test]
fn test_with_time_provider_nested_override() {
    let a = time_text::parse("2020-01-01T00:00:00Z").unwrap();
    let b = time_text::parse("2021-01-01T00:00:00Z").unwrap();
    let outer = Platform::default().with_time(move || a);
    let inner = outer.clone().with_time(move || b);
    assert_eq!(outer.now(), a);
    assert_eq!(inner.now(), b);
}

#[test]
fn test_with_time_provider_is_called_each_time() {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    let p = Platform::default().with_time(move || {
        let i = n2.fetch_add(1, Ordering::SeqCst) as i64;
        time_unix::from_unix(i, 0).unwrap()
    });
    p.now();
    p.now();
    assert_eq!(n.load(Ordering::SeqCst), 2);
}

#[test]
fn deterministic_sequence_reproducible() {
    let (a, b) = (Platform::deterministic(7), Platform::deterministic(7));
    let seq_a: Vec<_> = (0..3).map(|_| (a.now(), a.new_uuid())).collect();
    let seq_b: Vec<_> = (0..3).map(|_| (b.now(), b.new_uuid())).collect();
    assert_eq!(seq_a, seq_b);
    assert!(seq_a[1].0 > seq_a[0].0);
    assert_ne!(seq_a[0].1, seq_a[1].1);
    assert!(uuid::Uuid::parse_str(&seq_a[0].1).is_ok());
}

/// The same patterns and expected texts for a year below 0, year 0 and a current year.
#[test]
fn format_pattern_writes_four_digit_years() {
    let patterns = [
        "%Y-%m-%d %H:%M:%S%.6f+00:00",
        "%Y%m%dT%H%M%SZ",
        "%Y-%m-%dT%H:%M:%S%.3fZ",
        "%Y-%m-%d %H:%M UTC",
        "%a, %d %b %Y %H:%M:%S GMT",
    ];
    let cases = [
        (
            -44,
            [
                "-0044-01-02 03:04:05.678901+00:00",
                "-00440102T030405Z",
                "-0044-01-02T03:04:05.678Z",
                "-0044-01-02 03:04 UTC",
                "Mon, 02 Jan -0044 03:04:05 GMT",
            ],
        ),
        (
            0,
            [
                "0000-01-02 03:04:05.678901+00:00",
                "00000102T030405Z",
                "0000-01-02T03:04:05.678Z",
                "0000-01-02 03:04 UTC",
                "Sun, 02 Jan 0000 03:04:05 GMT",
            ],
        ),
        (
            2026,
            [
                "2026-01-02 03:04:05.678901+00:00",
                "20260102T030405Z",
                "2026-01-02T03:04:05.678Z",
                "2026-01-02 03:04 UTC",
                "Fri, 02 Jan 2026 03:04:05 GMT",
            ],
        ),
    ];
    for (year, want) in cases {
        let t = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(year, 1, 2).at(3, 4, 5, 678_901_000))
            .unwrap();
        assert_eq!(patterns.map(|p| time_text::format_pattern(t, p)), want);
        // `%%` is a percent sign, so the `Y` after it is text.
        assert_eq!(time_text::format_pattern(t, "%%Y"), "%Y");
    }
}
