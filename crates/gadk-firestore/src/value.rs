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

//! Typed Firestore field values: builders and readers.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::error::FirestoreError;

/// A `stringValue`.
pub fn string(v: &str) -> Value {
    json!({ "stringValue": v })
}

/// An `integerValue` (a decimal string on the wire).
pub fn integer(v: i64) -> Value {
    json!({ "integerValue": v.to_string() })
}

/// A `timestampValue`: RFC 3339 in UTC with microseconds (Firestore keeps microseconds).
pub fn timestamp(t: DateTime<Utc>) -> Value {
    json!({ "timestampValue": t.to_rfc3339_opts(SecondsFormat::Micros, true) })
}

fn decode(msg: String) -> FirestoreError {
    FirestoreError::Decode(msg)
}

/// The `stringValue` of field `key`; `Decode("field {key}: want stringValue")` otherwise.
pub fn get_string(fields: &Map<String, Value>, key: &str) -> Result<String, FirestoreError> {
    fields
        .get(key)
        .and_then(|v| v.get("stringValue"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| decode(format!("field {key}: want stringValue")))
}

/// The `integerValue` of field `key` (a string or a number on the wire).
pub fn get_integer(fields: &Map<String, Value>, key: &str) -> Result<i64, FirestoreError> {
    let v = fields
        .get(key)
        .and_then(|v| v.get("integerValue"))
        .ok_or_else(|| decode(format!("field {key}: want integerValue")))?;
    let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    text.parse()
        .map_err(|e| decode(format!("field {key}: {e}")))
}

/// The `timestampValue` of field `key`, in UTC.
pub fn get_timestamp(
    fields: &Map<String, Value>,
    key: &str,
) -> Result<DateTime<Utc>, FirestoreError> {
    let text = fields
        .get(key)
        .and_then(|v| v.get("timestampValue"))
        .and_then(Value::as_str)
        .ok_or_else(|| decode(format!("field {key}: want timestampValue")))?;
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| decode(format!("field {key}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn values_round_trip() {
        let t: DateTime<Utc> = "2026-01-02T03:04:05.123456Z".parse().unwrap();
        let f = fields(json!({"s": string("x"), "i": integer(-7), "t": timestamp(t)}));
        assert_eq!(
            f["t"],
            json!({"timestampValue": "2026-01-02T03:04:05.123456Z"})
        );
        assert_eq!(f["i"], json!({"integerValue": "-7"}));
        assert_eq!(get_string(&f, "s").unwrap(), "x");
        assert_eq!(get_integer(&f, "i").unwrap(), -7);
        assert_eq!(get_timestamp(&f, "t").unwrap(), t);
        let whole = fields(
            json!({"t": {"timestampValue": "2026-01-02T03:04:05Z"}, "i": {"integerValue": 3}}),
        );
        assert_eq!(
            get_timestamp(&whole, "t").unwrap().to_rfc3339(),
            "2026-01-02T03:04:05+00:00"
        );
        assert_eq!(get_integer(&whole, "i").unwrap(), 3);
    }

    #[test]
    fn readers_report_the_field() {
        let f = fields(json!({"n": {"integerValue": "x"}}));
        assert_eq!(
            get_string(&f, "s"),
            Err(FirestoreError::Decode("field s: want stringValue".into()))
        );
        assert_eq!(
            get_timestamp(&f, "t"),
            Err(FirestoreError::Decode(
                "field t: want timestampValue".into()
            ))
        );
        assert!(
            matches!(get_integer(&f, "n"), Err(FirestoreError::Decode(m)) if m.starts_with("field n: "))
        );
    }

    /// Timestamps written, and read as Unix nanoseconds, recorded from gadk 0.5.x. Do not edit
    /// the data file.
    #[test]
    fn timestamps_match_the_recording() {
        let written = [
            (1_767_323_045, 123_456_789),
            (1_767_323_045, 0),
            (-2, 999_999_500),
            (-62_135_596_800, 0),
        ]
        .map(|(secs, nanos)| timestamp(DateTime::<Utc>::from_timestamp(secs, nanos).unwrap()));
        let read: Map<String, Value> = [
            "2026-01-02T03:04:05.123456789Z",
            "2026-01-02T03:04:05Z",
            "2026-01-02T03:04:05.1+02:30",
            "1969-12-31T23:59:58.9999995Z",
        ]
        .into_iter()
        .map(|text| {
            let f = fields(json!({"t": {"timestampValue": text}}));
            let t = get_timestamp(&f, "t").unwrap();
            (text.into(), t.timestamp_nanos_opt().into())
        })
        .collect();

        let got = json!({ "written": written, "read": read });
        let recorded: Value =
            serde_json::from_str(include_str!("../testdata/time/value.json")).unwrap();
        assert_eq!(got, recorded);
    }

    /// The parse library's own message follows the recorded text.
    #[test]
    fn a_bad_timestamp_names_the_field() {
        for text in ["", "x", "2026-01-02"] {
            let f = fields(json!({"t": {"timestampValue": text}}));
            let e = get_timestamp(&f, "t");
            assert!(
                matches!(&e, Err(FirestoreError::Decode(m)) if m.starts_with("field t: ")),
                "{e:?}"
            );
        }
    }
}
