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

//! Time text and JSON of the public types, recorded from gadk 0.5.x. Do not edit the data
//! files to make a test pass.

#![allow(clippy::unwrap_used)]

use gadk_analytics::TimeRange;
use gadk_analytics::review::{Cursor, PendingTrace, at_text};
use gadk_analytics::row::{timestamp, ts_param};
use gadk_analytics::scores::ScoreRow;
use gadk_analytics::sessions::{
    SessionCursor, SessionQuery, SessionRow, TurnRow, UserQuery, UserRow,
};
use gadk_platform::time_unix;
use jiff::Timestamp;
use pretty_assertions::assert_eq;
use serde::Serialize;
use serde_json::{Map, Value, json};

const TRACE: &str = "0123456789abcdef0123456789abcdef";

fn at(secs: i64, nanos: u32) -> Timestamp {
    time_unix::from_unix(secs, nanos).unwrap()
}

/// With nanoseconds, whole, and before 1970.
fn times() -> [Timestamp; 3] {
    [
        at(1_767_323_045, 123_456_789),
        at(1_767_323_045, 0),
        at(-2, 999_999_500),
    ]
}

fn json_text(v: &impl Serialize) -> Value {
    serde_json::to_string(v).unwrap().into()
}

#[test]
fn time_text_matches_the_recording() {
    let read: Map<String, Value> = [
        "2026-01-02T03:04:05.123456789Z",
        "2026-01-02T03:04:05+02:30",
        "1969-12-31T23:59:58.9999995Z",
        "2026-01-02T03:04:05",
        "",
        "x",
    ]
    .into_iter()
    .map(|text| {
        let row = Map::from_iter([("at".to_owned(), text.into())]);
        let results = json!({
            "timestamp": match timestamp(&row, "at") {
                Ok(t) => i64::try_from(t.as_nanosecond()).ok().into(),
                Err(e) => Value::from(e.to_string()),
            },
            "Cursor::parse": match Cursor::parse(text, TRACE) {
                Ok(c) => i64::try_from(c.at.as_nanosecond()).ok().into(),
                Err(e) => Value::from(e),
            },
            "SessionCursor::parse": match SessionCursor::parse(text, "s") {
                Ok(c) => i64::try_from(c.at.as_nanosecond()).ok().into(),
                Err(e) => Value::from(e),
            },
        });
        (text.to_owned(), results)
    })
    .collect();

    let got = json!({
        "at_text": times().map(at_text),
        "ts_param": times().map(ts_param),
        "read": read,
    });
    let recorded: Value = serde_json::from_str(include_str!("../testdata/time/text.json")).unwrap();
    assert_eq!(got, recorded);
}

#[test]
fn json_matches_the_recording() {
    let [nanos, whole, before_1970] = times();
    let cursor = SessionCursor::new(nanos, "s".into());
    let query = |end| SessionQuery::new(TimeRange::Hour1, end);
    let turn = |start, end| TurnRow::new("i".into(), None, start, end, 0, vec![], vec![], vec![]);
    let text = String::new;

    let got = json!({
        "Cursor": times().map(|t| json_text(&Cursor::new(t, TRACE.into()))),
        "PendingTrace": times().map(|t| json_text(&PendingTrace::new(TRACE.into(), t, vec![], 0))),
        "SessionCursor": times().map(|t| json_text(&SessionCursor::new(t, "s".into()))),
        "SessionQuery": [
            json_text(&query(whole)),
            json_text(&query(before_1970).with_after(cursor)),
        ],
        "UserQuery": times().map(|t| json_text(&UserQuery::new(TimeRange::Days7, t))),
        "SessionRow": json_text(&SessionRow::new(
            "s".into(), "u".into(), "a".into(), whole, nanos, 1, 0, 0, 0, vec![],
        )),
        "UserRow": times().map(|t| json_text(&UserRow::new("u".into(), 1, 1, 0, 0, 0, t, vec![]))),
        "TurnRow": [
            json_text(&turn(whole, Some(nanos))),
            json_text(&turn(before_1970, None)),
        ],
        "ScoreRow": times().map(|t| {
            json_text(&ScoreRow::new(t, text(), text(), "n".into(), text(), text(), text()))
        }),
    });
    let recorded: Value =
        serde_json::from_str(include_str!("../testdata/time/types.json")).unwrap();
    assert_eq!(got, recorded);
}
