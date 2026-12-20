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

//! The four document kinds: their fields, and reading them back.

use gadk_firestore::value::{get_integer, get_string, get_timestamp, integer, string, timestamp};
use gadk_firestore::{Document, FirestoreError};
use gadk_session::{Event, SessionError};
use jiff::Timestamp;
use serde_json::{Map, Value, json};

use crate::errors;
use crate::paths::{EVENTS, Paths, SESSIONS};

/// Session, app or user state: key → JSON value.
pub(crate) type StateMap = Map<String, Value>;

/// `state` as JSON text.
fn state_text(state: &StateMap) -> String {
    Value::Object(state.clone()).to_string()
}

/// The JSON object stored as text in field `state` of document `name`.
fn decode_state(name: &str, text: &str) -> Result<StateMap, FirestoreError> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(state)) => Ok(state),
        Ok(other) => Err(FirestoreError::Decode(format!(
            "{name}: field state: want a JSON object, got {other}"
        ))),
        Err(e) => Err(FirestoreError::Decode(format!("{name}: field state: {e}"))),
    }
}

/// `read` (a field reader on document `name`) with the document's name before a decode error:
/// `{name}: field …`.
fn named<T>(name: &str, read: Result<T, FirestoreError>) -> Result<T, FirestoreError> {
    read.map_err(|e| match e {
        FirestoreError::Decode(msg) => FirestoreError::Decode(format!("{name}: {msg}")),
        other => other,
    })
}

/// The fields of an app or user document: `state` as JSON text.
pub(crate) fn state_fields(state: &StateMap) -> Value {
    json!({ "state": string(&state_text(state)) })
}

/// The `state` of an app or user document; empty for one that does not exist.
pub(crate) fn read_state(doc: Option<&Document>) -> Result<StateMap, FirestoreError> {
    match doc {
        Some(doc) => decode_state(
            &doc.name,
            &named(&doc.name, get_string(&doc.fields, "state"))?,
        ),
        None => Ok(StateMap::new()),
    }
}

/// A session document.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionDoc {
    pub(crate) app_name: String,
    pub(crate) user_id: String,
    pub(crate) session_id: String,
    /// The session's own keys (no `app:`, `user:` or `temp:` key).
    pub(crate) state: StateMap,
    pub(crate) update_time: Timestamp,
    /// The sequence number the next event gets.
    pub(crate) next_seq: i64,
    /// `now + ttl` of the last write, when the writing service has a TTL.
    pub(crate) expire_at: Option<Timestamp>,
}

impl SessionDoc {
    /// The document's fields.
    pub(crate) fn fields(&self) -> Value {
        let mut fields = json!({
            "app_name": string(&self.app_name),
            "user_id": string(&self.user_id),
            "session_id": string(&self.session_id),
            "state": string(&state_text(&self.state)),
            "update_time": timestamp(self.update_time),
            "next_seq": integer(self.next_seq),
        });
        if let Some(t) = self.expire_at {
            fields["expire_at"] = timestamp(t);
        }
        fields
    }

    /// Reads a session document.
    pub(crate) fn read(doc: &Document) -> Result<Self, FirestoreError> {
        let (f, name) = (&doc.fields, doc.name.as_str());
        Ok(Self {
            app_name: named(name, get_string(f, "app_name"))?,
            user_id: named(name, get_string(f, "user_id"))?,
            session_id: named(name, get_string(f, "session_id"))?,
            state: decode_state(name, &named(name, get_string(f, "state"))?)?,
            update_time: named(name, get_timestamp(f, "update_time"))?,
            next_seq: named(name, get_integer(f, "next_seq"))?,
            expire_at: f
                .contains_key("expire_at")
                .then(|| named(name, get_timestamp(f, "expire_at")))
                .transpose()?,
        })
    }
}

/// The fields of an event document: `event` (the event as JSON text), `timestamp` and, with a
/// TTL, `expire_at`.
pub(crate) fn event_fields(
    event: &Event,
    expire_at: Option<Timestamp>,
) -> Result<Value, SessionError> {
    let text =
        serde_json::to_string(event).map_err(|e| errors::wrap("failed to encode event", e))?;
    let mut fields = json!({ "event": string(&text), "timestamp": timestamp(event.timestamp) });
    if let Some(t) = expire_at {
        fields["expire_at"] = timestamp(t);
    }
    Ok(fields)
}

/// Reads the event of an event document.
pub(crate) fn read_event(doc: &Document) -> Result<Event, FirestoreError> {
    let text = named(&doc.name, get_string(&doc.fields, "event"))?;
    serde_json::from_str(&text)
        .map_err(|e| FirestoreError::Decode(format!("{}: field event: {e}", doc.name)))
}

/// A write replacing every field of document `name`.
pub(crate) fn update(name: &str, fields: Value) -> Value {
    json!({ "update": { "name": name, "fields": fields } })
}

/// A write of document `name` that fails when it exists.
pub(crate) fn create(name: &str, fields: Value) -> Value {
    json!({
        "update": { "name": name, "fields": fields },
        "currentDocument": { "exists": false },
    })
}

/// A write deleting document `name`.
pub(crate) fn delete(name: &str) -> Value {
    json!({ "delete": name })
}

/// The query of the events of session document `session_doc`, oldest first, ordered by
/// `__name__` ascending only, so the built-in single-field index serves it (no field filter and
/// no descending order, either of which would need a composite index): all of them for
/// `recent == 0`, else the last `recent`. Event documents are numbered `0..next_seq`, so the
/// last `recent` start at sequence number `next_seq - recent` (at least 0): a `startAt` cursor
/// on that event's name, with `limit` `recent` (an `Int32Value`, clamped to `i32::MAX`). When
/// older events are gone (removed by a TTL), fewer come back, still the newest ones.
pub(crate) fn events_query(session_doc: &str, recent: usize, next_seq: i64) -> Value {
    let from = json!([{ "collectionId": EVENTS, "allDescendants": false }]);
    let order_by = json!([{ "field": { "fieldPath": "__name__" }, "direction": "ASCENDING" }]);
    if recent == 0 {
        return json!({ "from": from, "orderBy": order_by });
    }
    let first = next_seq
        .saturating_sub(i64::try_from(recent).unwrap_or(i64::MAX))
        .max(0);
    let limit = i32::try_from(recent).unwrap_or(i32::MAX);
    json!({
        "from": from,
        "orderBy": order_by,
        "startAt": {
            "values": [{ "referenceValue": Paths::event(session_doc, first) }],
            "before": true,
        },
        "limit": limit,
    })
}

/// The names (no fields) of the `collection` documents under the query's parent.
pub(crate) fn names_query(collection: &str) -> Value {
    json!({
        "select": { "fields": [{ "fieldPath": "__name__" }] },
        "from": [{ "collectionId": collection, "allDescendants": false }],
    })
}

/// The `sessions` documents under the query's parent: one user's (`all_users == false`, the
/// parent being the user document) or every user's of an app (the parent being the app
/// document).
pub(crate) fn sessions_query(all_users: bool) -> Value {
    json!({ "from": [{ "collectionId": SESSIONS, "allDescendants": all_users }] })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gadk_platform::time_text;

    fn object(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    fn sample() -> SessionDoc {
        SessionDoc {
            app_name: "a/b".into(),
            user_id: "u".into(),
            session_id: "s".into(),
            state: object(json!({"k": [1, 2]})),
            update_time: time_text::parse("2026-01-02T03:04:05.123456Z").unwrap(),
            next_seq: 7,
            expire_at: None,
        }
    }

    #[test]
    fn a_session_document_round_trips_with_typed_fields() {
        let doc = sample();
        let fields = doc.fields();
        assert_eq!(fields["app_name"], json!({"stringValue": "a/b"}));
        assert_eq!(fields["state"], json!({"stringValue": "{\"k\":[1,2]}"}));
        assert_eq!(
            fields["update_time"],
            json!({"timestampValue": "2026-01-02T03:04:05.123456Z"})
        );
        assert_eq!(fields["next_seq"], json!({"integerValue": "7"}));
        let read = SessionDoc::read(&Document::new("n", object(fields))).unwrap();
        assert_eq!(read, doc);
    }

    #[test]
    fn expire_at_is_written_and_read_only_when_set() {
        let none = sample();
        assert!(none.fields().get("expire_at").is_none());
        let some = SessionDoc {
            expire_at: Some(time_text::parse("2026-02-01T00:00:00Z").unwrap()),
            ..sample()
        };
        let fields = some.fields();
        assert_eq!(
            fields["expire_at"],
            json!({"timestampValue": "2026-02-01T00:00:00.000000Z"})
        );
        assert_eq!(
            SessionDoc::read(&Document::new("n", object(fields))).unwrap(),
            some
        );
    }

    #[test]
    fn state_must_be_a_json_object() {
        let bad = Document::new("n", object(json!({"state": {"stringValue": "[1]"}})));
        assert_eq!(
            read_state(Some(&bad)),
            Err(FirestoreError::Decode(
                "n: field state: want a JSON object, got [1]".into()
            ))
        );
        assert_eq!(read_state(None), Ok(StateMap::new()));
    }

    #[test]
    fn field_decode_errors_name_the_document() {
        let mut fields = object(sample().fields());
        fields.insert("update_time".into(), json!({"stringValue": "x"}));
        assert_eq!(
            SessionDoc::read(&Document::new("docs/s", fields)),
            Err(FirestoreError::Decode(
                "docs/s: field update_time: want timestampValue".into()
            ))
        );
        let mut fields = object(sample().fields());
        fields.insert("next_seq".into(), json!({"integerValue": "x"}));
        let e = SessionDoc::read(&Document::new("docs/s", fields)).unwrap_err();
        assert!(
            matches!(&e, FirestoreError::Decode(m) if m.starts_with("docs/s: field next_seq: ")),
            "{e:?}"
        );
        assert_eq!(
            read_state(Some(&Document::new("docs/app", Map::new()))),
            Err(FirestoreError::Decode(
                "docs/app: field state: want stringValue".into()
            ))
        );
        assert_eq!(
            read_event(&Document::new("docs/e", Map::new())),
            Err(FirestoreError::Decode(
                "docs/e: field event: want stringValue".into()
            ))
        );
    }

    #[test]
    fn an_event_round_trips_as_json_text() {
        let mut ev = Event {
            id: "e".into(),
            author: "a".into(),
            timestamp: time_text::parse("2026-01-02T03:04:05.123456Z").unwrap(),
            ..Event::default()
        };
        ev.actions.state_delta = Some(object(json!({"k": 1})));
        let fields = event_fields(&ev, None).unwrap();
        assert!(fields.get("expire_at").is_none());
        let t = time_text::parse("2026-02-01T00:00:00Z").unwrap();
        assert_eq!(
            event_fields(&ev, Some(t)).unwrap()["expire_at"],
            json!({"timestampValue": "2026-02-01T00:00:00.000000Z"})
        );
        assert_eq!(
            fields["timestamp"],
            json!({"timestampValue": "2026-01-02T03:04:05.123456Z"})
        );
        let read = read_event(&Document::new("n", object(fields))).unwrap();
        assert_eq!(read, ev);
    }

    #[test]
    fn queries_order_by_name_only() {
        let from = json!([{"collectionId": "events", "allDescendants": false}]);
        let order_by = json!([{"field": {"fieldPath": "__name__"}, "direction": "ASCENDING"}]);
        assert_eq!(
            events_query("S", 0, 9),
            json!({"from": from, "orderBy": order_by})
        );
        let cursor = |seq: &str| json!({"values": [{"referenceValue": format!("S/events/{seq}")}], "before": true});
        assert_eq!(
            events_query("S", 3, 9),
            json!({"from": from, "orderBy": order_by,
                   "startAt": cursor("00000000000000000006"), "limit": 3})
        );
        // Fewer events than asked for: from the first.
        assert_eq!(
            events_query("S", 5, 2)["startAt"],
            cursor("00000000000000000000")
        );
        let all = events_query("S", usize::MAX, i64::MAX);
        assert_eq!(all["limit"], json!(i32::MAX));
        assert_eq!(all["startAt"], cursor("00000000000000000000"));
        assert_eq!(
            names_query("events")["select"],
            json!({"fields": [{"fieldPath": "__name__"}]})
        );
        assert_eq!(
            sessions_query(true)["from"],
            json!([{"collectionId": "sessions", "allDescendants": true}])
        );
    }
}
