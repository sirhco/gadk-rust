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

//! A `tracing` layer and span store that serve the debug trace endpoints.
//!
//! gadk's telemetry is `tracing`, so [`DebugTelemetry`] is a [`tracing_subscriber::Layer`] reading
//! the engine's spans and log events (decoded by [`gadk_engine::telemetry::d6`]):
//! - an OTel span is a span whose metadata declares an `otel.name` field (every span gadk emits
//!   for telemetry does); any other span in the process (e.g. h2's `Connection`,
//!   `hpack::encode`) is transparent: it gets no IDs, is never stored, and an OTel span or log
//!   record under it belongs to its nearest OTel ancestor, so only the engine's spans are stored;
//! - a span's name is its `otel.name` field, else its static name; every other field is an
//!   OTel attribute (str → STRING, i64/u64 → INT64, f64 → FLOAT64, bool → BOOL, bytes → the JSON
//!   text of a structured value, an all-string array being STRINGSLICE), except the other
//!   `otel.*` fields and `error.message` (the span status and its description);
//! - an OTel log record is an event with target `gadk_engine::telemetry::log` and fields
//!   `event.name`, `otel.log.body` (JSON text) and `otel.log.attributes` (JSON object text),
//!   attached to the nearest OTel span it is emitted under.
//!
//! Trace and span IDs are a span's [`SpanIds`] extension when a layer before this one (the OTel
//! bridge) stored valid ones; otherwise they are random (16 and 8 bytes, lowercase hex) as the
//! OTel SDK's. Either way they print as lowercase hex; a span keeps its OTel parent's trace ID, a
//! span without an OTel ancestor (`parent_span_id` sixteen zeros) starts a trace. Times are
//! wall-clock Unix nanoseconds. A span is stored when it closes, with the log
//! records emitted under it; the store keeps the most recently used `trace_capacity` traces.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use gadk_engine::telemetry::d6::{self, D6Fields, D6Value, SpanIds};
use gadk_platform::{go_format_rfc3339_nano_offset, go_sprint_value};
use jiff::{Timestamp, ZonedDateTime, tz::Offset};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Map, Number, Value};
use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::registry::LookupSpan;

use super::DebugTelemetryConfig;

/// The default number of traces kept.
pub(crate) const DEFAULT_TRACE_CAPACITY: usize = 10_000;

/// The span attribute carrying the event ID the event index reads.
pub(crate) const EVENT_ID_ATTRIBUTE: &str = "gcp.vertex.agent.event_id";
/// The span attribute carrying the session ID the session index reads.
pub(crate) const CONVERSATION_ID_ATTRIBUTE: &str = "gen_ai.conversation.id";
/// The name prefix of a model-call span.
const GENERATE_CONTENT_SPAN_PREFIX: &str = "generate_content";

/// The event name of a user message log record.
const USER_MESSAGE_EVENT_NAME: &str = "gen_ai.user.message";
/// The event name of a model choice log record.
const CHOICE_EVENT_NAME: &str = "gen_ai.choice";
/// The event name of an inference-details log record.
const INFERENCE_DETAILS_EVENT_NAME: &str = "gen_ai.client.inference.operation.details";
/// The inference-details attribute holding the input messages.
const INPUT_MESSAGES_KEY: &str = "gen_ai.input.messages";
/// The inference-details attribute holding the output messages.
const OUTPUT_MESSAGES_KEY: &str = "gen_ai.output.messages";
/// The inference-details attribute holding the system instructions.
const SYSTEM_INSTRUCTIONS_KEY: &str = "gen_ai.system_instructions";

/// Key of a message body's content.
const CONTENT_KEY: &str = "content";
/// Key of a message's parts.
const PARTS_KEY: &str = "parts";
/// Key of a text part's text.
const TEXT_KEY: &str = "text";
/// Key of a message's role.
const ROLE_KEY: &str = "role";
/// The role of a user message.
const USER_ROLE: &str = "user";
/// The role of a model message.
const MODEL_ROLE: &str = "model";
/// The content standing in for a log body that cannot be represented.
const UNREPRESENTABLE_CONTENT: &str = "<unrepresentable>";

/// The Unix-nanosecond value ADK servers report for the zero time (year 1, as an overflowed
/// `i64`): the start and end of a [`SpanRecord`] that never had times.
pub(crate) const GO_ZERO_TIME_UNIX_NANO: i64 = -6_795_364_578_871_345_152;

/// A closed span and its logs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpanRecord {
    pub(crate) name: String,
    pub(crate) start_time: i64,
    pub(crate) end_time: i64,
    pub(crate) trace_id: [u8; 16],
    pub(crate) span_id: [u8; 8],
    pub(crate) parent_span_id: [u8; 8],
    pub(crate) attributes: BTreeMap<String, Value>,
    pub(crate) logs: Vec<DebugLog>,
}

impl Default for SpanRecord {
    /// The empty record: zero times, invalid (all-zero) IDs, no attributes or logs.
    fn default() -> Self {
        Self {
            name: String::new(),
            start_time: GO_ZERO_TIME_UNIX_NANO,
            end_time: GO_ZERO_TIME_UNIX_NANO,
            trace_id: [0; 16],
            span_id: [0; 8],
            parent_span_id: [0; 8],
            attributes: BTreeMap::new(),
            logs: Vec::new(),
        }
    }
}

/// The span store, behind one lock. A span's logs are kept in the open span's state in the
/// `tracing` registry until it closes and is stored.
pub(crate) struct Store {
    inner: Mutex<StoreInner>,
}

struct StoreInner {
    /// The trace LRU: trace ID to its records.
    traces: TraceLru,
    /// Session ID to the IDs of its traces.
    trace_ids_by_session_id: HashMap<String, BTreeSet<String>>,
    /// Event ID to the records carrying it.
    records_by_event_id: HashMap<String, Vec<Arc<SpanRecord>>>,
}

/// A least-recently-used cache of traces (trace ID to records): `get` marks a trace most recently
/// used; adding a trace beyond the capacity evicts the least recently used one.
struct TraceLru {
    capacity: usize,
    tick: u64,
    entries: HashMap<String, (u64, Vec<Arc<SpanRecord>>)>,
    order: BTreeMap<u64, String>,
}

impl TraceLru {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// The trace's records, marking it most recently used.
    fn get(&mut self, trace_id: &str) -> Option<Vec<Arc<SpanRecord>>> {
        let tick = self.next_tick();
        let (used, records) = self.entries.get_mut(trace_id)?;
        self.order.remove(used);
        *used = tick;
        self.order.insert(tick, trace_id.to_owned());
        Some(records.clone())
    }

    /// Appends `record` to its trace and marks the trace most recently used; a new trace beyond the
    /// capacity evicts the least recently used one, which is returned.
    fn push(
        &mut self,
        trace_id: &str,
        record: Arc<SpanRecord>,
    ) -> Option<(String, Vec<Arc<SpanRecord>>)> {
        let tick = self.next_tick();
        if let Some((used, records)) = self.entries.get_mut(trace_id) {
            self.order.remove(used);
            *used = tick;
            records.push(record);
            self.order.insert(tick, trace_id.to_owned());
            return None;
        }
        self.entries
            .insert(trace_id.to_owned(), (tick, vec![record]));
        self.order.insert(tick, trace_id.to_owned());
        if self.entries.len() <= self.capacity {
            return None;
        }
        let (_, oldest) = self.order.pop_first()?;
        let (_, records) = self.entries.remove(&oldest)?;
        Some((oldest, records))
    }
}

impl Store {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(StoreInner {
                traces: TraceLru::new(capacity),
                trace_ids_by_session_id: HashMap::new(),
                records_by_event_id: HashMap::new(),
            }),
        }
    }

    /// Stores `record` and indexes it by session and event ID.
    pub(crate) fn export(&self, record: SpanRecord) {
        let record = Arc::new(record);
        let trace_id = hex(&record.trace_id);
        let mut inner = self.inner.lock();
        if let Some(session_id) = string_attribute(&record, CONVERSATION_ID_ATTRIBUTE) {
            inner
                .trace_ids_by_session_id
                .entry(session_id.to_owned())
                .or_default()
                .insert(trace_id.clone());
        }
        if let Some(event_id) = string_attribute(&record, EVENT_ID_ATTRIBUTE) {
            inner
                .records_by_event_id
                .entry(event_id.to_owned())
                .or_default()
                .push(record.clone());
        }
        if let Some((evicted_trace, records)) = inner.traces.push(&trace_id, record) {
            inner.evict(&evicted_trace, &records);
        }
    }

    /// The converted spans carrying `event_id`.
    fn spans_by_event_id(&self, event_id: &str) -> Vec<DebugSpan> {
        let mut inner = self.inner.lock();
        let records = inner
            .records_by_event_id
            .get(event_id)
            .cloned()
            .unwrap_or_default();
        inner.touch_traces(&records);
        drop(inner);
        convert_records(records)
    }

    /// The converted spans of the traces of session `session_id`.
    fn spans_by_session_id(&self, session_id: &str) -> Vec<DebugSpan> {
        let mut inner = self.inner.lock();
        let traces: Vec<String> = inner
            .trace_ids_by_session_id
            .get(session_id)
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default();
        let mut records = Vec::new();
        for trace_id in traces {
            if let Some(trace_records) = inner.traces.get(&trace_id) {
                records.extend(trace_records);
            }
        }
        drop(inner);
        convert_records(records)
    }
}

impl StoreInner {
    /// Fetching by event ID bypasses the trace LRU, so each trace the records
    /// belong to is marked recently used once.
    fn touch_traces(&mut self, records: &[Arc<SpanRecord>]) {
        let mut touched = BTreeSet::new();
        for r in records {
            let trace_id = hex(&r.trace_id);
            if touched.insert(trace_id.clone()) {
                let _ = self.traces.get(&trace_id);
            }
        }
    }

    /// Drops an evicted trace's spans from the event and session indexes.
    fn evict(&mut self, trace_id: &str, records: &[Arc<SpanRecord>]) {
        for span in records {
            if !is_valid_trace_id(&span.trace_id) {
                continue;
            }
            if let Some(event_id) = string_attribute(span, EVENT_ID_ATTRIBUTE) {
                // The event index.
                if let Some(list) = self.records_by_event_id.get_mut(event_id) {
                    list.retain(|r| r.span_id != span.span_id);
                    if list.is_empty() {
                        self.records_by_event_id.remove(event_id);
                    }
                }
            }
            if let Some(session_id) = string_attribute(span, CONVERSATION_ID_ATTRIBUTE) {
                // The session index.
                if let Some(traces) = self.trace_ids_by_session_id.get_mut(session_id) {
                    traces.remove(trace_id);
                    if traces.is_empty() {
                        self.trace_ids_by_session_id.remove(session_id);
                    }
                }
            }
        }
    }
}

/// A string attribute of `record`: the session and event indexes only use string values.
fn string_attribute<'a>(record: &'a SpanRecord, key: &str) -> Option<&'a str> {
    record.attributes.get(key).and_then(Value::as_str)
}

/// Whether the trace ID is not all zeros.
fn is_valid_trace_id(id: &[u8; 16]) -> bool {
    id.iter().any(|b| *b != 0)
}

/// Lowercase hex.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Drops records without a valid trace ID, sorts the rest by start time
/// (stable) and converts them, with empty containers rather than absent ones.
pub(crate) fn convert_records(records: Vec<Arc<SpanRecord>>) -> Vec<DebugSpan> {
    let mut records: Vec<Arc<SpanRecord>> = records
        .into_iter()
        .filter(|r| is_valid_trace_id(&r.trace_id))
        .collect();
    records.sort_by_key(|r| r.start_time);
    records
        .iter()
        .map(|r| DebugSpan {
            name: r.name.clone(),
            start_time: r.start_time,
            end_time: r.end_time,
            span_id: hex(&r.span_id),
            trace_id: hex(&r.trace_id),
            parent_span_id: hex(&r.parent_span_id),
            attributes: event_id_attributes(r),
            logs: r.logs.clone(),
        })
        .collect()
}

/// A fresh copy of the span's attributes in which a `generate_content`
/// span without an event ID gets its own span ID as one (the web UI's schema requires the
/// attribute there, and a failed model call never records it). The stored record is untouched.
fn event_id_attributes(r: &SpanRecord) -> BTreeMap<String, Value> {
    let mut attributes = r.attributes.clone();
    if !attributes.contains_key(EVENT_ID_ATTRIBUTE)
        && r.name.starts_with(GENERATE_CONTENT_SPAN_PREFIX)
    {
        attributes.insert(
            EVENT_ID_ATTRIBUTE.to_owned(),
            Value::String(hex(&r.span_id)),
        );
    }
    attributes
}

/// A [`tracing_subscriber::Layer`] recording spans and the
/// engine's log events, and the store the debug controller reads. Clones share one store.
#[derive(Clone)]
pub struct DebugTelemetry {
    store: Arc<Store>,
}

impl DebugTelemetry {
    /// A store keeping `cfg.trace_capacity` traces (zero or negative: 10 000).
    pub fn new(cfg: DebugTelemetryConfig) -> Self {
        let capacity = usize::try_from(cfg.trace_capacity)
            .ok()
            .filter(|c| *c > 0)
            .unwrap_or(DEFAULT_TRACE_CAPACITY);
        Self {
            store: Arc::new(Store::new(capacity)),
        }
    }

    /// The closed spans carrying `event_id`, by start time.
    pub fn get_spans_by_event_id(&self, event_id: &str) -> Vec<DebugSpan> {
        self.store.spans_by_event_id(event_id)
    }

    /// The closed spans of the traces of session `session_id` (every
    /// trace with a span whose `gen_ai.conversation.id` is `session_id`), by start time.
    pub fn get_spans_by_session_id(&self, session_id: &str) -> Vec<DebugSpan> {
        self.store.spans_by_session_id(session_id)
    }
}

/// An open span's record, kept in the span's registry extensions until it closes.
struct OpenSpan(SpanRecord);

/// Unix nanoseconds now.
fn now_unix_nano() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or_default()
}

/// A random non-zero trace ID (the OTel SDK's random ID generator).
fn random_trace_id() -> [u8; 16] {
    loop {
        let id: u128 = rand::random();
        if id != 0 {
            return id.to_be_bytes();
        }
    }
}

/// A random non-zero span ID (the OTel SDK's random ID generator).
fn random_span_id() -> [u8; 8] {
    loop {
        let id: u64 = rand::random();
        if id != 0 {
            return id.to_be_bytes();
        }
    }
}

/// Merges one visit's decoded span fields into `record`: a recorded name replaces the current
/// one, every attribute is stored as its JSON value ([`from_log_value`]), and one JSON cannot
/// encode is left out; the status is not stored.
fn apply(record: &mut SpanRecord, fields: D6Fields) {
    if let Some(name) = fields.name {
        record.name = name;
    }
    for (key, value) in fields.attributes {
        // A value JSON cannot encode is skipped.
        if let Some(v) = from_log_value(&value) {
            record.attributes.insert(key, v);
        }
    }
}

/// The JSON value of a decoded attribute: STRING, INT64, BOOL as JSON scalars, FLOAT64 as a
/// number, STRINGSLICE as an array, a structured value (its JSON bytes) as itself, BYTESLICE as
/// base64 text. `None` for a non-finite FLOAT64, which JSON cannot encode.
fn from_log_value(v: &D6Value) -> Option<Value> {
    Some(match v {
        D6Value::Str(s) => Value::String(s.clone()),
        D6Value::I64(i) => Value::from(*i),
        D6Value::U64(u) => Value::from(*u),
        D6Value::F64(f) => Value::Number(Number::from_f64(*f)?),
        D6Value::Bool(b) => Value::Bool(*b),
        D6Value::StrSlice(items) => {
            Value::Array(items.iter().cloned().map(Value::String).collect())
        }
        D6Value::Json(value) => value.clone(),
        D6Value::Bytes(bytes) => {
            Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
    })
}

/// The body reshaped for the web UI ([`normalize_message_shape`]); a body
/// that is not representable (`Err`) becomes `{"content": "<unrepresentable>"}`, reshaped too.
pub(crate) fn normalize_log_body(event_name: &str, body: Result<Value, ()>) -> Value {
    match body {
        Ok(body) => normalize_message_shape(event_name, body),
        Err(()) => normalize_message_shape(
            event_name,
            Value::Object(Map::from_iter([(
                CONTENT_KEY.to_owned(),
                Value::String(UNREPRESENTABLE_CONTENT.to_owned()),
            )])),
        ),
    }
}

/// For `gen_ai.user.message` and `gen_ai.choice`, `body.content`
/// becomes a message object (see [`message_content`]); other event names are untouched.
fn normalize_message_shape(event_name: &str, body: Value) -> Value {
    if event_name != USER_MESSAGE_EVENT_NAME && event_name != CHOICE_EVENT_NAME {
        return body;
    }
    let role = default_role(event_name);
    match body {
        Value::Object(mut fields) => {
            let content = fields.get(CONTENT_KEY).cloned().unwrap_or(Value::Null);
            let outer_role = fields.get(ROLE_KEY).cloned().unwrap_or(Value::Null);
            fields.insert(
                CONTENT_KEY.to_owned(),
                Value::Object(message_content(content, role, &outer_role)),
            );
            Value::Object(fields)
        }
        other => Value::Object(Map::from_iter([(
            CONTENT_KEY.to_owned(),
            Value::Object(message_content(other, role, &Value::Null)),
        )])),
    }
}

/// The role a message of `event_name` gets by default: `model` for a choice, else `user`.
fn default_role(event_name: &str) -> &'static str {
    if event_name == CHOICE_EVENT_NAME {
        MODEL_ROLE
    } else {
        USER_ROLE
    }
}

/// `v` as a `{"parts": [...], "role": …}` object keeping its other fields;
/// a missing or empty role is `outer_role` when that is a non-empty string, else
/// `fallback_role`.
fn message_content(v: Value, fallback_role: &str, outer_role: &Value) -> Map<String, Value> {
    let mut content = match v {
        Value::Object(mut content) => {
            if !content.get(PARTS_KEY).is_some_and(Value::is_array) {
                let parts = text_parts(content.get(PARTS_KEY).unwrap_or(&Value::Null));
                content.insert(PARTS_KEY.to_owned(), parts);
            }
            content
        }
        other => Map::from_iter([(PARTS_KEY.to_owned(), text_parts(&other))]),
    };
    let has_role = content
        .get(ROLE_KEY)
        .and_then(Value::as_str)
        .is_some_and(|r| !r.is_empty());
    if !has_role {
        let role = match outer_role.as_str() {
            Some(r) if !r.is_empty() => r,
            _ => fallback_role,
        };
        content.insert(ROLE_KEY.to_owned(), Value::String(role.to_owned()));
    }
    content
}

/// No parts for a missing value, else one text part (a non-string formatted by
/// [`go_sprint_log_value`]).
fn text_parts(v: &Value) -> Value {
    let text = match v {
        Value::Null => return Value::Array(Vec::new()),
        Value::String(s) => s.clone(),
        other => go_sprint_log_value(other),
    };
    Value::Array(vec![Value::Object(Map::from_iter([(
        TEXT_KEY.to_owned(),
        Value::String(text),
    )]))])
}

/// The text of a non-string value: like [`go_sprint_value`] (`[a b]` for arrays, `map[k:v]` with
/// sorted keys for objects), but an integer is printed in full rather than as a float.
fn go_sprint_log_value(v: &Value) -> String {
    match v {
        Value::Number(n) if !n.is_f64() => n.to_string(),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(go_sprint_log_value)
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Value::Object(m) => format!(
            "map[{}]",
            m.iter()
                .map(|(k, v)| format!("{k}:{}", go_sprint_log_value(v)))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        other => go_sprint_value(other),
    }
}

/// In an inference-details record, rewrites the message parts the
/// web UI cannot render ([`ui_parts`]); attributes that are not representable (`None`: absent,
/// not JSON or not a JSON object, as [`d6::decode_log`] reads them) stay dropped.
pub(crate) fn normalize_log_attributes(
    event_name: &str,
    attrs: Option<Map<String, Value>>,
) -> Option<Map<String, Value>> {
    let mut attrs = attrs?;
    if event_name == INFERENCE_DETAILS_EVENT_NAME {
        for key in [INPUT_MESSAGES_KEY, OUTPUT_MESSAGES_KEY] {
            if let Some(Value::Array(msgs)) = attrs.get_mut(key) {
                for m in msgs {
                    if let Value::Object(msg) = m {
                        let parts = msg.remove(PARTS_KEY).unwrap_or(Value::Null);
                        msg.insert(PARTS_KEY.to_owned(), ui_parts(parts));
                    }
                }
            }
        }
        if let Some(parts) = attrs.remove(SYSTEM_INSTRUCTIONS_KEY) {
            attrs.insert(SYSTEM_INSTRUCTIONS_KEY.to_owned(), ui_parts(parts));
        }
    }
    Some(attrs)
}

/// [`ui_part`] applied to every object in an array of parts; anything else is unchanged.
fn ui_parts(v: Value) -> Value {
    match v {
        Value::Array(parts) => Value::Array(
            parts
                .into_iter()
                .map(|p| match p {
                    Value::Object(part) => Value::Object(ui_part(part)),
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

/// The web UI's part shapes for reasoning, blob and URI parts, and object-valued
/// tool-call arguments and responses.
fn ui_part(mut p: Map<String, Value>) -> Map<String, Value> {
    let field = |p: &Map<String, Value>, k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let mime_type = Value::String(
        p.get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    );
    let s = |v: &str| Value::String(v.to_owned());
    match p.get("type").and_then(Value::as_str) {
        Some("reasoning") => Map::from_iter([
            ("type".to_owned(), s("text")),
            ("content".to_owned(), field(&p, "content")),
        ]),
        Some("blob") => Map::from_iter([
            ("type".to_owned(), s("blob")),
            ("mime_type".to_owned(), mime_type),
            ("data".to_owned(), field(&p, "content")),
        ]),
        Some("uri") => Map::from_iter([
            ("type".to_owned(), s("file_data")),
            ("mime_type".to_owned(), mime_type),
            ("uri".to_owned(), field(&p, "uri")),
        ]),
        Some("tool_call") => {
            let args = ui_object(field(&p, "arguments"));
            p.insert("arguments".to_owned(), args);
            p
        }
        Some("tool_call_response") => {
            let resp = ui_object(field(&p, "response"));
            p.insert("response".to_owned(), resp);
            p
        }
        _ => p,
    }
}

/// An object or `null` as is, anything else wrapped as `{"value": v}`.
fn ui_object(v: Value) -> Value {
    match v {
        Value::Object(_) | Value::Null => v,
        other => Value::Object(Map::from_iter([("value".to_owned(), other)])),
    }
}

impl<S> tracing_subscriber::Layer<S> for DebugTelemetry
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: LayerContext<'_, S>) {
        if !d6::is_adk_span(attrs.metadata()) {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        // The nearest OTel ancestor: only OTel spans hold an `OpenSpan`.
        let parent = span.scope().skip(1).find_map(|p| {
            p.extensions()
                .get::<OpenSpan>()
                .map(|o| (o.0.trace_id, o.0.span_id))
        });
        // IDs a layer before this one (the OTel bridge) owns, when valid.
        let shared = span
            .extensions()
            .get::<SpanIds>()
            .copied()
            .filter(SpanIds::is_valid);
        let parent_span_id = parent.map_or([0; 8], |(_, span_id)| span_id);
        let (trace_id, span_id) = match shared {
            Some(ids) => (ids.trace_id, ids.span_id),
            None => (
                parent.map_or_else(random_trace_id, |(trace_id, _)| trace_id),
                random_span_id(),
            ),
        };
        let mut record = SpanRecord {
            name: attrs.metadata().name().to_owned(),
            start_time: now_unix_nano(),
            end_time: 0,
            trace_id,
            span_id,
            parent_span_id,
            attributes: BTreeMap::new(),
            logs: Vec::new(),
        };
        let mut fields = D6Fields::default();
        attrs.record(&mut fields);
        apply(&mut record, fields);
        span.extensions_mut().insert(OpenSpan(record));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: LayerContext<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        if let Some(open) = span.extensions_mut().get_mut::<OpenSpan>() {
            let mut fields = D6Fields::default();
            values.record(&mut fields);
            apply(&mut open.0, fields);
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: LayerContext<'_, S>) {
        let Some(log) = d6::decode_log(event) else {
            return;
        };
        // A record without a span is dropped: it would never be returned. The record belongs to
        // the nearest OTel span in scope.
        let Some(span) = ctx
            .event_scope(event)
            .and_then(|mut scope| scope.find(|s| s.extensions().get::<OpenSpan>().is_some()))
        else {
            return;
        };
        let now = ZonedDateTime::now();
        let observed = observed_time(now.timestamp(), now.offset());
        let mut ext = span.extensions_mut();
        let Some(open) = ext.get_mut::<OpenSpan>() else {
            return;
        };
        let event_name = log.event_name;
        open.0.logs.push(DebugLog {
            body: normalize_log_body(&event_name, log.body),
            attributes: normalize_log_attributes(&event_name, log.attributes),
            observed_timestamp: observed,
            trace_id: hex(&open.0.trace_id),
            span_id: hex(&open.0.span_id),
            event_name,
        });
    }

    fn on_close(&self, id: Id, ctx: LayerContext<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(OpenSpan(mut record)) = span.extensions_mut().remove::<OpenSpan>() else {
            return;
        };
        record.end_time = now_unix_nano();
        self.store.export(record);
    }
}

/// The `observed_timestamp` text of a log observed at `t`, in the zone `offset` from UTC.
fn observed_time(t: Timestamp, offset: Offset) -> String {
    go_format_rfc3339_nano_offset(t, offset)
}

/// One span as the debug endpoints return it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DebugSpan {
    /// The span name (the engine's `otel.name`).
    pub name: String,
    /// Start, Unix nanoseconds.
    pub start_time: i64,
    /// End, Unix nanoseconds.
    pub end_time: i64,
    /// 8 random bytes, lowercase hex.
    pub span_id: String,
    /// 16 random bytes, lowercase hex.
    pub trace_id: String,
    /// The parent's span ID; 16 zeros for a root span.
    pub parent_span_id: String,
    /// The span's attributes as JSON values (values JSON cannot encode are left out), sorted by
    /// key.
    pub attributes: BTreeMap<String, Value>,
    /// The log records emitted under the span.
    pub logs: Vec<DebugLog>,
}

/// One log record attached to a [`DebugSpan`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DebugLog {
    /// The record's body.
    pub body: Value,
    /// The record's attributes; omitted when `None` or empty.
    #[serde(skip_serializing_if = "is_none_or_empty")]
    pub attributes: Option<Map<String, Value>>,
    /// When the record was observed, as RFC 3339 text with nanoseconds.
    pub observed_timestamp: String,
    /// The trace ID, lowercase hex.
    pub trace_id: String,
    /// The span ID, lowercase hex.
    pub span_id: String,
    /// The record's event name.
    pub event_name: String,
}

fn is_none_or_empty(m: &Option<Map<String, Value>>) -> bool {
    m.as_ref().is_none_or(Map::is_empty)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use gadk_platform::{time_text, time_unix};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn debug_span_bytes_follow_go_tags() {
        let span = DebugSpan {
            name: "invoke_agent a".into(),
            start_time: 1,
            end_time: 2,
            span_id: "00000000000000aa".into(),
            trace_id: "0000000000000000000000000000000b".into(),
            parent_span_id: "0000000000000000".into(),
            attributes: BTreeMap::from([("z".into(), 1.into()), ("a".into(), "<x>".into())]),
            logs: vec![DebugLog {
                body: serde_json::json!({"content": "hi"}),
                attributes: Some(Map::new()),
                observed_timestamp: "t".into(),
                trace_id: "tr".into(),
                span_id: "sp".into(),
                event_name: "gen_ai.user.message".into(),
            }],
        };
        assert_eq!(
            String::from_utf8(gadk_model::to_go_json(&span).unwrap()).unwrap(),
            concat!(
                r#"{"name":"invoke_agent a","start_time":1,"end_time":2,"span_id":"00000000000000aa","#,
                r#""trace_id":"0000000000000000000000000000000b","parent_span_id":"0000000000000000","#,
                r#""attributes":{"a":"\u003cx\u003e","z":1},"logs":[{"body":{"content":"hi"},"#,
                r#""observed_timestamp":"t","trace_id":"tr","span_id":"sp","event_name":"gen_ai.user.message"}]}"#
            )
        );
    }

    /// Go `telemetry.FromLogValue` per type, as the engine records each (plan decision D6): JSON
    /// scalars, arrays and objects keep their types; non-finite floats are left out (#1988).
    #[test]
    fn span_attributes_keep_their_json_types_like_go() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::registry().with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let span = tracing::info_span!(
                "generate_content",
                otel.name = %"generate_content m",
                gen_ai.conversation.id = "s",
                s = "<a>",
                b = true,
                i = -3_i64,
                u = 7_u64,
                f_int = 1_000_000.0_f64,
                f_frac = 0.5_f64,
                f_nan = f64::NAN,
                f_inf = f64::NEG_INFINITY,
                otel.status_code = "ERROR",
                error.message = "boom",
                strs = br#"["tool_call","<x>"]"#.as_slice(),
                slice = br#"[1,"<y>",2.5,1e21,true,null]"#.as_slice(),
                map = br#"{"k":"v\u2028"}"#.as_slice(),
                raw = b"\xff".as_slice(),
            );
            drop(span);
        });
        let spans = dt.get_spans_by_session_id("s");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "generate_content m");
        let attrs = &spans[0].attributes;
        let want: BTreeMap<String, Value> = [
            ("gen_ai.conversation.id", serde_json::json!("s")),
            ("s", serde_json::json!("<a>")),
            ("b", serde_json::json!(true)),
            ("i", serde_json::json!(-3)),
            ("u", serde_json::json!(7)),
            ("f_int", serde_json::json!(1_000_000.0)),
            ("f_frac", serde_json::json!(0.5)),
            ("strs", serde_json::json!(["tool_call", "<x>"])),
            (
                "slice",
                serde_json::json!([1, "<y>", 2.5, 1e21, true, null]),
            ),
            ("map", serde_json::json!({"k": "v\u{2028}"})),
            ("raw", serde_json::json!("/w==")),
            // A failed generate_content span gains its own span ID as the event ID.
            (EVENT_ID_ATTRIBUTE, serde_json::json!(spans[0].span_id)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        assert_eq!(attrs, &want);
    }

    /// Children keep the root's trace ID; a root's parent is sixteen zeros; IDs are 32 and 16
    /// lowercase hex digits; times are ordered.
    #[test]
    fn ids_and_times_follow_the_otel_sdk() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::registry().with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let root =
                tracing::info_span!("root", otel.name = "root", gen_ai.conversation.id = "s");
            let _g = root.enter();
            let child = tracing::info_span!("child", otel.name = "child");
            drop(child);
        });
        let mut spans = dt.get_spans_by_session_id("s");
        assert_eq!(spans.len(), 2);
        spans.sort_by(|a, b| b.name.cmp(&a.name));
        let (root, child) = (&spans[0], &spans[1]);
        assert_eq!(root.name, "root");
        assert_eq!(root.parent_span_id, "0000000000000000");
        assert_eq!(child.parent_span_id, root.span_id);
        assert_eq!(child.trace_id, root.trace_id);
        for s in &spans {
            assert_eq!(s.trace_id.len(), 32);
            assert_eq!(s.span_id.len(), 16);
            assert!(
                s.trace_id
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            );
            assert!(s.start_time > 0 && s.start_time <= s.end_time);
        }
        assert!(root.end_time >= child.end_time);
    }

    /// Log events attach to their span with its IDs; other targets are not logs.
    #[test]
    fn log_events_attach_to_their_span() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::registry().with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let span = tracing::info_span!("s", otel.name = "s", gen_ai.conversation.id = "s");
            tracing::event!(
                target: "gadk_engine::telemetry::log",
                parent: &span,
                tracing::Level::DEBUG,
                event.name = "e",
                otel.log.body = "null",
                otel.log.attributes = r#"{"a":[1]}"#
            );
            tracing::info!(parent: &span, "not a log record");
        });
        let spans = dt.get_spans_by_session_id("s");
        let logs = &spans[0].logs;
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].body, Value::Null);
        assert_eq!(
            logs[0].attributes,
            Some(serde_json::from_str(r#"{"a":[1]}"#).unwrap())
        );
        assert_eq!(logs[0].event_name, "e");
        assert_eq!(logs[0].trace_id, spans[0].trace_id);
        assert_eq!(logs[0].span_id, spans[0].span_id);
        assert!(time_text::parse(&logs[0].observed_timestamp).is_ok());
    }

    /// A span without `otel.name` (e.g. h2's `Connection`) is not an OTel span: neither it nor
    /// its non-OTel children are stored, so they appear under no session or event.
    #[test]
    fn foreign_spans_are_not_stored() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::registry().with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let root = tracing::debug_span!(
                parent: None,
                "Connection",
                gen_ai.conversation.id = "s",
                gcp.vertex.agent.event_id = "e"
            );
            drop(tracing::trace_span!(parent: &root, "poll_ready"));
            drop(root);
        });
        assert!(dt.get_spans_by_session_id("s").is_empty());
        assert!(dt.get_spans_by_event_id("e").is_empty());
        assert!(dt.store.inner.lock().traces.entries.is_empty());
    }

    /// A foreign span between two OTel spans is skipped: the OTel grandchild's parent is the OTel
    /// grandparent, in its trace.
    #[test]
    fn foreign_spans_are_transparent_to_parenting() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::registry().with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let root = tracing::info_span!(
                parent: None,
                "generate_content",
                otel.name = "generate_content m",
                gen_ai.conversation.id = "s"
            );
            let foreign = tracing::trace_span!(parent: &root, "hpack::encode");
            drop(
                tracing::info_span!(parent: &foreign, "execute_tool", otel.name = "execute_tool f"),
            );
            drop(foreign);
            drop(root);
        });
        let spans = dt.get_spans_by_session_id("s");
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["generate_content m", "execute_tool f"]);
        let (root, child) = (&spans[0], &spans[1]);
        assert_eq!(root.parent_span_id, "0000000000000000");
        assert_eq!(child.parent_span_id, root.span_id);
        assert_eq!(child.trace_id, root.trace_id);
    }

    /// A log record emitted inside a foreign span nested in an OTel span attaches to the OTel span.
    #[test]
    fn log_events_under_foreign_spans_attach_to_the_otel_span() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::registry().with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let span = tracing::info_span!(
                parent: None,
                "generate_content",
                otel.name = "generate_content m",
                gen_ai.conversation.id = "s"
            );
            let foreign = tracing::trace_span!(parent: &span, "client_handshake");
            tracing::event!(
                target: "gadk_engine::telemetry::log",
                parent: &foreign,
                tracing::Level::DEBUG,
                event.name = "e",
                otel.log.body = "null"
            );
        });
        let spans = dt.get_spans_by_session_id("s");
        assert_eq!(spans.len(), 1);
        let logs = &spans[0].logs;
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].event_name, "e");
        assert_eq!(logs[0].span_id, spans[0].span_id);
    }

    /// Stores fixed [`SpanIds`] on every ADK span, as the OTel bridge does: per span name, the
    /// IDs to store.
    struct IdsLayer(Vec<(&'static str, SpanIds)>);

    impl<S> tracing_subscriber::Layer<S> for IdsLayer
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: LayerContext<'_, S>) {
            let name = attrs.metadata().name();
            if let (Some(span), Some((_, ids))) =
                (ctx.span(id), self.0.iter().find(|(n, _)| *n == name))
            {
                span.extensions_mut().insert(*ids);
            }
        }
    }

    fn ids(trace: u8, span: u8) -> SpanIds {
        SpanIds {
            trace_id: [trace; 16],
            span_id: [span; 8],
        }
    }

    /// Valid `SpanIds` stored by a layer before the debug layer are the stored IDs (spec R11);
    /// the parent is the nearest OTel ancestor's span ID.
    #[test]
    fn shared_span_ids_are_used() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::Registry::default()
            .with(IdsLayer(vec![("root", ids(1, 2)), ("child", ids(1, 3))]))
            .with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let root =
                tracing::info_span!("root", otel.name = "root", gen_ai.conversation.id = "s");
            let _g = root.enter();
            let child = tracing::info_span!("child", otel.name = "child");
            let _c = child.enter();
            tracing::event!(
                target: "gadk_engine::telemetry::log",
                tracing::Level::DEBUG,
                event.name = "e",
                otel.log.body = "null"
            );
        });
        let mut spans = dt.get_spans_by_session_id("s");
        spans.sort_by(|a, b| b.name.cmp(&a.name));
        let (root, child) = (&spans[0], &spans[1]);
        assert_eq!(root.trace_id, "01".repeat(16));
        assert_eq!(root.span_id, "02".repeat(8));
        assert_eq!(root.parent_span_id, "0000000000000000");
        assert_eq!(child.trace_id, "01".repeat(16));
        assert_eq!(child.span_id, "03".repeat(8));
        assert_eq!(child.parent_span_id, "02".repeat(8));
        assert_eq!(child.logs[0].trace_id, "01".repeat(16));
        assert_eq!(child.logs[0].span_id, "03".repeat(8));
    }

    /// Invalid (all-zero, e.g. after provider shutdown) `SpanIds` are replaced by generated IDs.
    #[test]
    fn invalid_span_ids_are_generated() {
        let dt = DebugTelemetry::new(DebugTelemetryConfig::default());
        let sub = tracing_subscriber::Registry::default()
            .with(IdsLayer(vec![("root", ids(0, 0)), ("child", ids(1, 0))]))
            .with(dt.clone());
        tracing::subscriber::with_default(sub, || {
            let root =
                tracing::info_span!("root", otel.name = "root", gen_ai.conversation.id = "s");
            let _g = root.enter();
            drop(tracing::info_span!("child", otel.name = "child"));
        });
        let mut spans = dt.get_spans_by_session_id("s");
        assert_eq!(spans.len(), 2);
        spans.sort_by(|a, b| b.name.cmp(&a.name));
        let (root, child) = (&spans[0], &spans[1]);
        assert_ne!(root.trace_id, "0".repeat(32));
        assert_ne!(root.span_id, "0".repeat(16));
        assert_ne!(child.span_id, "0".repeat(16));
        assert_ne!(child.trace_id, "01".repeat(16));
        assert_eq!(child.trace_id, root.trace_id);
        assert_eq!(child.parent_span_id, root.span_id);
    }

    /// Go `textParts` prints a non-string with `fmt.Sprint` (an int64 in full).
    #[test]
    fn text_parts_print_non_strings_like_go() {
        let parts = |v: Value| text_parts(&v);
        assert_eq!(parts(Value::Null), serde_json::json!([]));
        assert_eq!(
            parts(serde_json::json!(1_000_000)),
            serde_json::json!([{"text": "1000000"}])
        );
        assert_eq!(
            parts(serde_json::json!(2.5)),
            serde_json::json!([{"text": "2.5"}])
        );
        assert_eq!(
            parts(serde_json::json!({"b": [1, true], "a": "x"})),
            serde_json::json!([{"text": "map[a:x b:[1 true]]"}])
        );
    }

    /// The trace LRU evicts the least recently used trace and its index entries.
    #[test]
    fn eviction_clears_the_indexes() {
        let store = Store::new(1);
        let record = |t: u8, s: &str, e: &str| SpanRecord {
            name: "n".into(),
            start_time: 1,
            end_time: 2,
            trace_id: [t; 16],
            span_id: [t; 8],
            attributes: BTreeMap::from([
                (CONVERSATION_ID_ATTRIBUTE.to_owned(), Value::from(s)),
                (EVENT_ID_ATTRIBUTE.to_owned(), Value::from(e)),
            ]),
            ..Default::default()
        };
        store.export(record(1, "s1", "e1"));
        store.export(record(2, "s2", "e2"));
        let inner = store.inner.lock();
        assert!(!inner.trace_ids_by_session_id.contains_key("s1"));
        assert!(!inner.records_by_event_id.contains_key("e1"));
        assert!(inner.trace_ids_by_session_id.contains_key("s2"));
        assert!(inner.records_by_event_id.contains_key("e2"));
    }

    /// The layout of a log's local `observed_timestamp`, at a fixed instant and offsets.
    #[test]
    fn observed_times_are_rfc3339_with_their_offset() {
        let t = time_unix::from_unix(1_767_323_045, 123_456_000).unwrap();
        let text = |offset_secs| observed_time(t, Offset::from_seconds(offset_secs).unwrap());
        assert_eq!(text(19_800), "2026-01-02T08:34:05.123456+05:30");
        assert_eq!(text(-12_600), "2026-01-01T23:34:05.123456-03:30");
        assert_eq!(text(0), "2026-01-02T03:04:05.123456Z");
    }
}
