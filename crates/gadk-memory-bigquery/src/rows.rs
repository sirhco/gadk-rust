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

//! Rows of the memory table: events to rows (with `gadk_memory::memory_content`, the rule the
//! in-memory service uses), rows to BigQuery query parameters, statement splitting, and result
//! rows to `MemoryEntry` values.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use gadk_bigquery::BigQueryError;
use gadk_genai::Content;
use gadk_memory::{MemoryEntry, memory_content};
use gadk_session::{Event, zero_time};
use serde_json::{Map, Value, json};

/// The most bytes of encoded row values one statement carries: 8 MiB, below BigQuery's request
/// and query-parameter limits.
pub(crate) const MAX_PARAM_BYTES: usize = 8 * 1024 * 1024;

/// One row of the memory table, before it is encoded as a query parameter.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MemoryRow {
    pub(crate) app_name: String,
    pub(crate) user_id: String,
    pub(crate) session_id: String,
    pub(crate) event_id: String,
    pub(crate) author: String,
    /// `None` for an event at the zero time.
    pub(crate) timestamp: Option<DateTime<Utc>>,
    /// The searched text: the non-empty text parts joined by `" "`.
    pub(crate) text: String,
    /// The visible content (thought parts dropped).
    pub(crate) content: Content,
    pub(crate) custom_metadata: Map<String, Value>,
    /// The document embedding (`Embedder` mode only).
    pub(crate) embedding: Option<Vec<f32>>,
}

/// One row per event that has text. An empty event ID becomes `{session_id}:{index}`, `index`
/// being the event's position in `events` (before events without text are dropped); a repeated
/// ID keeps its first row. `custom_metadata` is `base_metadata` with the event's metadata
/// merged over it.
pub(crate) fn collect_rows(
    app_name: &str,
    user_id: &str,
    session_id: &str,
    events: Vec<Event>,
    base_metadata: &Map<String, Value>,
) -> Vec<MemoryRow> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (index, event) in events.into_iter().enumerate() {
        let Some(content) = event.response.content else {
            continue;
        };
        let (content, text) = memory_content(content);
        if text.is_empty() {
            continue;
        }
        let event_id = if event.id.is_empty() {
            format!("{session_id}:{index}")
        } else {
            event.id
        };
        if !seen.insert(event_id.clone()) {
            continue;
        }
        let mut custom_metadata = base_metadata.clone();
        custom_metadata.extend(event.response.custom_metadata);
        rows.push(MemoryRow {
            app_name: app_name.to_owned(),
            user_id: user_id.to_owned(),
            session_id: session_id.to_owned(),
            event_id,
            author: event.author,
            timestamp: (event.timestamp != zero_time()).then_some(event.timestamp),
            text,
            content,
            custom_metadata,
            embedding: None,
        });
    }
    rows
}

/// A scalar query-parameter value.
fn scalar(value: &str) -> Value {
    json!({ "value": value })
}

/// An `ARRAY<FLOAT64>` query-parameter value.
fn vector_value(vector: &[f32]) -> Value {
    let values: Vec<Value> = vector.iter().map(|x| scalar(&x.to_string())).collect();
    json!({ "arrayValues": values })
}

/// The struct field types of the `@rows` parameter, with `embedding ARRAY<FLOAT64>` last when
/// `with_embedding`.
fn struct_types(with_embedding: bool) -> Vec<Value> {
    let mut types: Vec<Value> = [
        ("app_name", "STRING"),
        ("user_id", "STRING"),
        ("session_id", "STRING"),
        ("event_id", "STRING"),
        ("author", "STRING"),
        ("timestamp", "TIMESTAMP"),
        ("text", "STRING"),
        ("content", "STRING"),
        ("custom_metadata", "STRING"),
    ]
    .into_iter()
    .map(|(name, kind)| json!({ "name": name, "type": { "type": kind } }))
    .collect();
    if with_embedding {
        types.push(json!({
            "name": "embedding",
            "type": { "type": "ARRAY", "arrayType": { "type": "FLOAT64" } }
        }));
    }
    types
}

/// The `structValues` of one row. `content` and `custom_metadata` are JSON text (the statement
/// parses them with `PARSE_JSON`); the zero time is a null `timestamp`.
pub(crate) fn row_value(row: &MemoryRow, with_embedding: bool) -> Value {
    let content = serde_json::to_string(&row.content).unwrap_or_else(|_| "null".to_owned());
    let mut fields = Map::new();
    fields.insert("app_name".into(), scalar(&row.app_name));
    fields.insert("user_id".into(), scalar(&row.user_id));
    fields.insert("session_id".into(), scalar(&row.session_id));
    fields.insert("event_id".into(), scalar(&row.event_id));
    fields.insert("author".into(), scalar(&row.author));
    fields.insert(
        "timestamp".into(),
        match row.timestamp {
            Some(t) => scalar(&t.format("%Y-%m-%d %H:%M:%S%.6f+00:00").to_string()),
            None => json!({ "value": null }),
        },
    );
    fields.insert("text".into(), scalar(&row.text));
    fields.insert("content".into(), scalar(&content));
    fields.insert(
        "custom_metadata".into(),
        scalar(&Value::Object(row.custom_metadata.clone()).to_string()),
    );
    if with_embedding {
        fields.insert(
            "embedding".into(),
            vector_value(row.embedding.as_deref().unwrap_or_default()),
        );
    }
    json!({ "structValues": fields })
}

/// The `@rows` parameter: an `ARRAY<STRUCT<…>>` of `rows`.
pub(crate) fn rows_parameter(rows: &[MemoryRow], with_embedding: bool) -> Value {
    let values: Vec<Value> = rows
        .iter()
        .map(|row| row_value(row, with_embedding))
        .collect();
    json!({
        "name": "rows",
        "parameterType": {
            "type": "ARRAY",
            "arrayType": { "type": "STRUCT", "structTypes": struct_types(with_embedding) }
        },
        "parameterValue": { "arrayValues": values }
    })
}

/// `rows` in statements of at most `max_rows` rows whose encoded row values add up to at most
/// `max_bytes`; a row larger than `max_bytes` goes alone.
pub(crate) fn split_rows(
    rows: Vec<MemoryRow>,
    max_rows: usize,
    max_bytes: usize,
    with_embedding: bool,
) -> Vec<Vec<MemoryRow>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let len = row_value(&row, with_embedding).to_string().len();
        if !current.is_empty() && (current.len() >= max_rows || bytes + len > max_bytes) {
            out.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += len;
        current.push(row);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// A named `STRING` parameter.
pub(crate) fn string_param(name: &str, value: &str) -> Value {
    json!({ "name": name, "parameterType": { "type": "STRING" }, "parameterValue": scalar(value) })
}

/// A named `FLOAT64` parameter.
pub(crate) fn float_param(name: &str, value: f64) -> Value {
    json!({
        "name": name,
        "parameterType": { "type": "FLOAT64" },
        "parameterValue": scalar(&value.to_string())
    })
}

/// A named `ARRAY<FLOAT64>` parameter.
pub(crate) fn vector_param(name: &str, vector: &[f32]) -> Value {
    json!({
        "name": name,
        "parameterType": { "type": "ARRAY", "arrayType": { "type": "FLOAT64" } },
        "parameterValue": vector_value(vector)
    })
}

/// A decode error about a result row.
fn decode(detail: String) -> BigQueryError {
    BigQueryError::Decode(format!("memory row {detail}"))
}

/// A search result row (`event_id`, `author`, `timestamp`, `content`, `custom_metadata`,
/// `session_id`, `distance`) as a memory entry: TIMESTAMP cells are RFC 3339 strings, JSON
/// cells are JSON text, and `session_id` and `distance` are added to the stored metadata,
/// replacing stored keys of those names.
pub(crate) fn entry_from_row(row: &Map<String, Value>) -> Result<MemoryEntry, BigQueryError> {
    let text = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let timestamp = match row.get("timestamp") {
        Some(Value::String(s)) => Some(
            DateTime::parse_from_rfc3339(s)
                .map_err(|e| decode(format!("timestamp {s:?}: {e}")))?
                .with_timezone(&Utc),
        ),
        _ => None,
    };
    let content = match row.get("content") {
        Some(Value::String(s)) => {
            Some(serde_json::from_str::<Content>(s).map_err(|e| decode(format!("content: {e}")))?)
        }
        _ => None,
    };
    let mut custom_metadata = match row.get("custom_metadata") {
        Some(Value::String(s)) => serde_json::from_str::<Map<String, Value>>(s)
            .map_err(|e| decode(format!("custom_metadata: {e}")))?,
        _ => Map::new(),
    };
    custom_metadata.insert(
        "session_id".into(),
        row.get("session_id").cloned().unwrap_or(Value::Null),
    );
    custom_metadata.insert(
        "distance".into(),
        row.get("distance").cloned().unwrap_or(Value::Null),
    );
    Ok(MemoryEntry {
        id: text("event_id"),
        content,
        author: text("author"),
        timestamp,
        custom_metadata,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use gadk_genai::Part;
    use serde_json::json;

    use super::*;

    fn ts() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event(id: &str, parts: Vec<Part>) -> Event {
        let mut e = Event {
            id: id.into(),
            author: "user".into(),
            timestamp: ts(),
            ..Default::default()
        };
        e.response.content = Some(Content::from_parts(parts, "user"));
        e
    }

    fn thought(text: &str) -> Part {
        Part {
            thought: true,
            ..Part::from_text(text)
        }
    }

    fn meta(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn row(event_id: &str, text: &str) -> MemoryRow {
        MemoryRow {
            app_name: "app".into(),
            user_id: "u1".into(),
            session_id: "s1".into(),
            event_id: event_id.into(),
            author: "user".into(),
            timestamp: Some(ts()),
            text: text.into(),
            content: Content::from_text(text, "user"),
            custom_metadata: Map::new(),
            embedding: None,
        }
    }

    #[test]
    fn thought_parts_are_dropped_and_texts_joined() {
        let events = vec![event(
            "e1",
            vec![
                thought("thinking"),
                Part::from_text("a"),
                Part::from_text("b"),
            ],
        )];
        let rows = collect_rows("app", "u1", "s1", events, &Map::new());
        assert_eq!(
            rows,
            vec![MemoryRow {
                content: Content::from_parts(
                    vec![Part::from_text("a"), Part::from_text("b")],
                    "user"
                ),
                ..row("e1", "a b")
            }]
        );
    }

    #[test]
    fn events_without_text_are_skipped_and_ids_count_every_event() {
        let mut no_content = event("", vec![]);
        no_content.response.content = None;
        let events = vec![
            no_content,
            event("", vec![Part::from_text("one")]),
            event("", vec![thought("only thinking")]),
            event("", vec![Part::from_text("")]),
            event("", vec![Part::from_text("two")]),
        ];
        let rows = collect_rows("app", "u1", "s1", events, &Map::new());
        let ids: Vec<&str> = rows.iter().map(|r| r.event_id.as_str()).collect();
        assert_eq!(ids, ["s1:1", "s1:4"]);
    }

    #[test]
    fn a_repeated_event_id_keeps_the_first_row() {
        let events = vec![
            event("x", vec![Part::from_text("one")]),
            event("x", vec![Part::from_text("two")]),
        ];
        let rows = collect_rows("app", "u1", "s1", events, &Map::new());
        assert_eq!(rows, vec![row("x", "one")]);
    }

    #[test]
    fn event_metadata_wins_over_request_metadata() {
        let mut e = event("e1", vec![Part::from_text("hi")]);
        e.response.custom_metadata = meta(json!({ "k": "event" }));
        let base = meta(json!({ "k": "req", "r": "req" }));
        let rows = collect_rows("app", "u1", "s1", vec![e], &base);
        assert_eq!(
            rows[0].custom_metadata,
            meta(json!({ "k": "event", "r": "req" }))
        );
    }

    #[test]
    fn the_zero_time_is_no_timestamp() {
        let mut e = event("e1", vec![Part::from_text("hi")]);
        e.timestamp = zero_time();
        let rows = collect_rows("app", "u1", "s1", vec![e], &Map::new());
        assert_eq!(rows[0].timestamp, None);
    }

    #[test]
    fn rows_parameter_has_string_json_fields_and_a_float_array() {
        let r = MemoryRow {
            custom_metadata: meta(json!({ "k": "v" })),
            embedding: Some(vec![0.5, -0.25]),
            ..row("e1", "hello")
        };
        let content = serde_json::to_string(&Content::from_text("hello", "user")).unwrap();
        assert_eq!(
            rows_parameter(std::slice::from_ref(&r), true),
            json!({
                "name": "rows",
                "parameterType": {
                    "type": "ARRAY",
                    "arrayType": {
                        "type": "STRUCT",
                        "structTypes": [
                            { "name": "app_name", "type": { "type": "STRING" } },
                            { "name": "user_id", "type": { "type": "STRING" } },
                            { "name": "session_id", "type": { "type": "STRING" } },
                            { "name": "event_id", "type": { "type": "STRING" } },
                            { "name": "author", "type": { "type": "STRING" } },
                            { "name": "timestamp", "type": { "type": "TIMESTAMP" } },
                            { "name": "text", "type": { "type": "STRING" } },
                            { "name": "content", "type": { "type": "STRING" } },
                            { "name": "custom_metadata", "type": { "type": "STRING" } },
                            {
                                "name": "embedding",
                                "type": { "type": "ARRAY", "arrayType": { "type": "FLOAT64" } }
                            }
                        ]
                    }
                },
                "parameterValue": {
                    "arrayValues": [{
                        "structValues": {
                            "app_name": { "value": "app" },
                            "user_id": { "value": "u1" },
                            "session_id": { "value": "s1" },
                            "event_id": { "value": "e1" },
                            "author": { "value": "user" },
                            "timestamp": { "value": "2026-01-02 03:04:05.123456+00:00" },
                            "text": { "value": "hello" },
                            "content": { "value": content },
                            "custom_metadata": { "value": "{\"k\":\"v\"}" },
                            "embedding": { "arrayValues": [{ "value": "0.5" }, { "value": "-0.25" }] }
                        }
                    }]
                }
            })
        );
        let without = rows_parameter(&[r], false);
        let types = without["parameterType"]["arrayType"]["structTypes"]
            .as_array()
            .unwrap();
        assert_eq!(types.len(), 9);
        assert!(
            without["parameterValue"]["arrayValues"][0]["structValues"]
                .get("embedding")
                .is_none()
        );
    }

    #[test]
    fn a_missing_timestamp_is_a_null_value() {
        let r = MemoryRow {
            timestamp: None,
            ..row("e1", "hi")
        };
        assert_eq!(
            row_value(&r, false)["structValues"]["timestamp"],
            json!({ "value": null })
        );
    }

    #[test]
    fn statements_split_by_row_count() {
        let rows: Vec<MemoryRow> = (0..5).map(|i| row(&format!("e{i}"), "x")).collect();
        let sizes: Vec<usize> = split_rows(rows, 2, MAX_PARAM_BYTES, false)
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(sizes, [2, 2, 1]);
    }

    #[test]
    fn statements_split_at_8_mib() {
        // Each row encodes its 1 MiB text twice (`text` and `content`): just over 2 MiB.
        let text = "a".repeat(1 << 20);
        let rows: Vec<MemoryRow> = (0..5).map(|i| row(&format!("e{i}"), &text)).collect();
        let chunks = split_rows(rows, 500, MAX_PARAM_BYTES, false);
        let sizes: Vec<usize> = chunks.iter().map(Vec::len).collect();
        assert_eq!(sizes, [3, 2]);
        for chunk in &chunks {
            let bytes: usize = chunk
                .iter()
                .map(|r| row_value(r, false).to_string().len())
                .sum();
            assert!(bytes <= MAX_PARAM_BYTES, "{bytes}");
        }
    }

    #[test]
    fn a_row_over_the_byte_limit_goes_alone() {
        let rows = vec![row("e0", "x"), row("e1", "y")];
        let sizes: Vec<usize> = split_rows(rows, 500, 10, false)
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(sizes, [1, 1]);
    }

    #[test]
    fn the_embedding_counts_towards_the_size() {
        let r = MemoryRow {
            embedding: Some(vec![0.5; 100]),
            ..row("e1", "hi")
        };
        let with = row_value(&r, true).to_string().len();
        let without = row_value(&r, false).to_string().len();
        assert!(with > without + 100 * 5, "{with} {without}");
        let sizes: Vec<usize> = split_rows(vec![r.clone(), r], 500, with + 1, true)
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(sizes, [1, 1]);
    }

    fn result_row(custom_metadata: Value) -> Map<String, Value> {
        meta(json!({
            "event_id": "e1",
            "author": "user",
            "timestamp": "2026-01-02T03:04:05.123456Z",
            "content": serde_json::to_string(&Content::from_text("hello", "user")).unwrap(),
            "custom_metadata": custom_metadata,
            "session_id": "s1",
            "distance": 0.125,
        }))
    }

    #[test]
    fn result_rows_decode_to_entries() {
        let stored = json!("{\"k\":\"v\",\"session_id\":\"stored\",\"distance\":9}");
        let entry = entry_from_row(&result_row(stored)).unwrap();
        assert_eq!(
            entry,
            MemoryEntry {
                id: "e1".into(),
                content: Some(Content::from_text("hello", "user")),
                author: "user".into(),
                timestamp: Some(ts()),
                custom_metadata: meta(json!({ "k": "v", "session_id": "s1", "distance": 0.125 })),
            }
        );
    }

    #[test]
    fn null_cells_decode_to_none_and_empty() {
        let mut r = result_row(Value::Null);
        r.insert("content".into(), Value::Null);
        r.insert("timestamp".into(), Value::Null);
        let entry = entry_from_row(&r).unwrap();
        assert_eq!(entry.content, None);
        assert_eq!(entry.timestamp, None);
        assert_eq!(
            entry.custom_metadata,
            meta(json!({ "session_id": "s1", "distance": 0.125 }))
        );
    }

    #[test]
    fn a_bad_timestamp_is_a_decode_error() {
        let mut r = result_row(Value::Null);
        r.insert("timestamp".into(), json!("yesterday"));
        let err = entry_from_row(&r).unwrap_err();
        assert!(matches!(err, BigQueryError::Decode(_)), "{err}");
        assert!(
            err.to_string()
                .contains("memory row timestamp \"yesterday\""),
            "{err}"
        );
    }

    #[test]
    fn scalar_and_vector_parameters() {
        assert_eq!(
            string_param("app", "a"),
            json!({ "name": "app", "parameterType": { "type": "STRING" }, "parameterValue": { "value": "a" } })
        );
        assert_eq!(
            float_param("max", 0.4),
            json!({ "name": "max", "parameterType": { "type": "FLOAT64" }, "parameterValue": { "value": "0.4" } })
        );
        assert_eq!(
            vector_param("qv", &[0.5, -0.25]),
            json!({
                "name": "qv",
                "parameterType": { "type": "ARRAY", "arrayType": { "type": "FLOAT64" } },
                "parameterValue": { "arrayValues": [{ "value": "0.5" }, { "value": "-0.25" }] }
            })
        );
    }

    /// Query parameters written, and cells read as Unix nanoseconds, recorded from gadk 0.5.x.
    /// Do not edit the data file.
    #[test]
    fn timestamps_match_the_recording() {
        let written = [
            (1_767_323_045, 123_456_789),
            (1_767_323_045, 0),
            (-2, 999_999_500),
        ]
        .map(|(secs, nanos)| {
            let row = MemoryRow {
                timestamp: Some(DateTime::from_timestamp(secs, nanos).unwrap()),
                ..row("e", "t")
            };
            row_value(&row, false)["structValues"]["timestamp"].clone()
        });
        let read: Map<String, Value> = [
            "2026-01-02T03:04:05.123456789Z",
            "2026-01-02T03:04:05Z",
            "2026-01-02T03:04:05.1+02:30",
            "1969-12-31T23:59:58.999999Z",
        ]
        .into_iter()
        .map(|text| {
            let t = entry_from_row(&meta(json!({ "timestamp": text })))
                .unwrap()
                .timestamp
                .unwrap();
            (text.into(), t.timestamp_nanos_opt().into())
        })
        .collect();

        let got = json!({ "written": written, "read": read });
        let recorded: Value =
            serde_json::from_str(include_str!("../testdata/time/rows.json")).unwrap();
        assert_eq!(got, recorded);
    }

    /// The parse library's own message follows the recorded text.
    #[test]
    fn a_bad_timestamp_cell_names_the_value() {
        match entry_from_row(&meta(json!({ "timestamp": "x" }))) {
            Err(BigQueryError::Decode(m)) => {
                assert!(m.starts_with("memory row timestamp \"x\": "), "{m}");
            }
            other => panic!("{other:?}"),
        }
    }
}
