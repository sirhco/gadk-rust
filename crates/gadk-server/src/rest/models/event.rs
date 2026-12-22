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

//! The REST view of a session event.

use std::collections::BTreeMap;

use gadk_agent::REQUEST_CONFIRMATION_FUNCTION_CALL_NAME;
use gadk_genai::serde_util::is_zero;
use gadk_genai::{
    Content, FinishReason, GenerateContentResponseUsageMetadata, GroundingMetadata, Part,
    Transcription,
};
use gadk_platform::{go_format_float_v, time_unix};
use gadk_session::history::IMPORTED_EVENT_KEY;
use gadk_session::toolauth;
use gadk_session::{EventCompaction, NodeInfo, RequestInput, ToolConfirmation, zero_time};
use jiff::Timestamp;
use serde::ser::{Error as _, SerializeMap};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::null_default;
use super::redact::serialize_auth_configs;

/// The REST view of an event's actions (`stateDelta` and `artifactDelta` are written as `null`
/// when unset).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EventActions {
    /// The state changes (`null` when `None`).
    pub state_delta: Option<Map<String, Value>>,
    /// Artifact name to saved version (`null` when `None`).
    pub artifact_delta: Option<BTreeMap<String, i64>>,
    /// Omitted from the JSON when empty.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub escalate: bool,
    /// Omitted from the JSON when empty.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub skip_summarization: bool,
    /// Omitted from the JSON when empty.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub transfer_to_agent: String,
    /// Omitted from the JSON when empty.
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "null_default"
    )]
    pub requested_tool_confirmations: BTreeMap<String, ToolConfirmation>,
    /// Omitted from the JSON when empty; written without the credential secret keys at any depth
    /// and read-only over REST: [`Event::to_session_event`] drops it.
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        serialize_with = "serialize_auth_configs",
        deserialize_with = "null_default"
    )]
    pub requested_auth_configs: BTreeMap<String, toolauth::Config>,
    /// Omitted from the JSON when absent; read-only over REST: [`Event::to_session_event`] drops
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<EventCompaction>,
    /// Set only on a rewind event: the invocation the session was rewound to just before.
    /// Omitted from the JSON when absent; read-only over REST: [`Event::to_session_event`] drops
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewind_before_invocation_id: Option<String>,
}

/// The REST view of a session event. Serialization writes the fields in a fixed order with
/// `content` last, and inside it `role` before `parts`, each part's `functionCall` last and that
/// call's `args` last and always present (`{}` when empty); this is the field order ADK servers
/// write.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Event {
    /// The event ID.
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    /// Epoch seconds with microseconds, `0` for no timestamp (the zero time).
    #[serde(deserialize_with = "null_default")]
    pub timestamp: f64,
    /// The invocation the event belongs to.
    #[serde(deserialize_with = "null_default")]
    pub invocation_id: String,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub branch: String,
    /// Who produced the event.
    #[serde(deserialize_with = "null_default")]
    pub author: String,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub partial: bool,
    /// The long-running tool call IDs (`longRunningToolIds`); omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub long_running_tool_ids: Vec<String>,
    /// `null` when `None`.
    pub content: Option<Content>,
    /// `null` when `None`.
    pub grounding_metadata: Option<GroundingMetadata>,
    /// `null` when `None`.
    pub usage_metadata: Option<GenerateContentResponseUsageMetadata>,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub turn_complete: bool,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub interrupted: bool,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub error_code: String,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub error_message: String,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub avg_logprobs: f64,
    /// Omitted from the JSON when empty.
    pub finish_reason: Option<FinishReason>,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub model_version: String,
    /// Omitted from the JSON when empty.
    pub input_transcription: Option<Transcription>,
    /// Omitted from the JSON when empty.
    pub output_transcription: Option<Transcription>,
    /// The event's actions.
    #[serde(deserialize_with = "null_default")]
    pub actions: EventActions,
    /// The node output; omitted when `None` or JSON `null`.
    pub output: Option<Value>,
    /// Omitted from the JSON when empty.
    pub node_info: Option<NodeInfo>,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub isolation_scope: String,
    /// Omitted from the JSON when empty.
    #[serde(deserialize_with = "null_default")]
    pub routes: Vec<String>,
    /// Omitted from the JSON when empty.
    pub requested_input: Option<RequestInput>,
}

impl Event {
    /// The REST view of a session event: the timestamp as epoch seconds with microseconds
    /// (`0` for the zero time).
    pub fn from_session_event(ev: &gadk_session::Event) -> Event {
        let r = &ev.response;
        let timestamp = if ev.timestamp == zero_time() {
            0.0
        } else {
            time_unix::micros(ev.timestamp) as f64 / 1e6
        };
        Event {
            id: ev.id.clone(),
            timestamp,
            invocation_id: ev.invocation_id.clone(),
            branch: ev.branch.clone(),
            author: ev.author.clone(),
            partial: r.partial,
            long_running_tool_ids: ev.long_running_tool_ids.clone(),
            content: r.content.clone(),
            grounding_metadata: r.grounding_metadata.clone(),
            usage_metadata: r.usage_metadata.clone(),
            turn_complete: r.turn_complete,
            interrupted: r.interrupted,
            error_code: r.error_code.clone(),
            error_message: r.error_message.clone(),
            avg_logprobs: r.avg_logprobs,
            finish_reason: r.finish_reason.clone(),
            model_version: r.model_version.clone(),
            input_transcription: r.input_transcription.clone(),
            output_transcription: r.output_transcription.clone(),
            actions: EventActions {
                state_delta: ev.actions.state_delta.clone(),
                artifact_delta: ev.actions.artifact_delta.clone(),
                escalate: ev.actions.escalate,
                skip_summarization: ev.actions.skip_summarization,
                transfer_to_agent: ev.actions.transfer_to_agent.clone(),
                requested_tool_confirmations: ev.actions.requested_tool_confirmations.clone(),
                requested_auth_configs: ev.actions.requested_auth_configs.clone(),
                compaction: ev.actions.compaction.clone(),
                rewind_before_invocation_id: ev.actions.rewind_before_invocation_id.clone(),
            },
            output: ev.output.clone(),
            node_info: ev.node_info.clone(),
            isolation_scope: ev.isolation_scope.clone(),
            routes: ev.routes.clone(),
            requested_input: ev.requested_input.clone(),
        }
    }

    /// The session event for this REST event. `actions.compaction` is deliberately dropped: a
    /// client-supplied compaction record would let it erase history and speak into the gap.
    /// `actions.requested_auth_configs` is dropped too: only a tool writes a credential
    /// request. A rewind marker (`actions.rewind_before_invocation_id`) is dropped as well.
    ///
    /// A part that calls `adk_request_confirmation` is dropped: only the agent asks for a
    /// confirmation, and the answer to one the caller wrote would run a tool of the caller's
    /// choice with the caller's arguments. The event is marked with
    /// [`IMPORTED_EVENT_KEY`], so it does not decide which agent, step, node or tool runs (see
    /// [`gadk_session::history`]). A session recreated from exported history therefore starts at
    /// the root agent and loses its open confirmations, task delegations and workflow pauses.
    ///
    /// Fails when the timestamp is not a plausible date (see
    /// [`timestamp_from_epoch_seconds`]).
    pub fn to_session_event(&self) -> Result<gadk_session::Event, String> {
        let timestamp = timestamp_from_epoch_seconds(self.timestamp)?;
        let mut ev = gadk_session::Event {
            id: self.id.clone(),
            timestamp,
            invocation_id: self.invocation_id.clone(),
            branch: self.branch.clone(),
            author: self.author.clone(),
            long_running_tool_ids: self.long_running_tool_ids.clone(),
            output: self.output.clone(),
            node_info: self.node_info.clone(),
            isolation_scope: self.isolation_scope.clone(),
            routes: self.routes.clone(),
            requested_input: self.requested_input.clone(),
            ..Default::default()
        };
        let r = &mut ev.response;
        r.avg_logprobs = self.avg_logprobs;
        r.content = self.content.clone();
        if let Some(content) = &mut r.content {
            content.parts.retain(|part| {
                part.function_call
                    .as_ref()
                    .is_none_or(|call| call.name != REQUEST_CONFIRMATION_FUNCTION_CALL_NAME)
            });
        }
        r.custom_metadata
            .insert(IMPORTED_EVENT_KEY.to_owned(), Value::Bool(true));
        r.grounding_metadata = self.grounding_metadata.clone();
        r.usage_metadata = self.usage_metadata.clone();
        r.partial = self.partial;
        r.turn_complete = self.turn_complete;
        r.interrupted = self.interrupted;
        r.error_code = self.error_code.clone();
        r.error_message = self.error_message.clone();
        r.finish_reason = self.finish_reason.clone();
        r.model_version = self.model_version.clone();
        r.input_transcription = self.input_transcription.clone();
        r.output_transcription = self.output_transcription.clone();
        ev.actions = gadk_session::EventActions {
            state_delta: self.actions.state_delta.clone(),
            artifact_delta: self.actions.artifact_delta.clone(),
            escalate: self.actions.escalate,
            skip_summarization: self.actions.skip_summarization,
            transfer_to_agent: self.actions.transfer_to_agent.clone(),
            requested_tool_confirmations: self.actions.requested_tool_confirmations.clone(),
            // requestedAuthConfigs is ignored inbound: one taken from a request body would claim
            // a sign-in no tool asked for, which compaction then holds open as an unanswered
            // call.
            requested_auth_configs: Default::default(),
            compaction: None,
            // A rewind marker is written only by a rewind (`gadk_engine::rewind`).
            rewind_before_invocation_id: None,
        };
        Ok(ev)
    }
}

/// The calendar bounds for an event timestamp, in epoch microseconds: the first and last
/// instants of years 1 and 9999 (the session event decoder's bounds for a numeric timestamp).
const MIN_TIMESTAMP_MICROS: f64 = -62_135_596_800.0 * 1e6;
const MAX_TIMESTAMP_MICROS: f64 = 253_402_300_799.0 * 1e6;

/// A REST event timestamp as a time. Zero means the client sent
/// none and maps to the zero time. A value outside years 1 to 9999 (most often epoch
/// milliseconds sent as seconds) is an error rather than an instant.
fn timestamp_from_epoch_seconds(secs: f64) -> Result<Timestamp, String> {
    if secs == 0.0 {
        return Ok(zero_time());
    }
    let micros = (secs * 1e6).round();
    let implausible = || {
        format!(
            "event timestamp {} is not a plausible date: want epoch seconds between years 1 and 9999",
            go_format_float_v(secs)
        )
    };
    if micros.is_nan() || !(MIN_TIMESTAMP_MICROS..=MAX_TIMESTAMP_MICROS).contains(&micros) {
        return Err(implausible());
    }
    // In range by the check above; an instant past `Timestamp::MAX` becomes it.
    time_unix::from_micros(micros as i64).ok_or_else(implausible)
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("id", &self.id)?;
        m.serialize_entry("timestamp", &self.timestamp)?;
        m.serialize_entry("invocationId", &self.invocation_id)?;
        if !self.branch.is_empty() {
            m.serialize_entry("branch", &self.branch)?;
        }
        m.serialize_entry("author", &self.author)?;
        if self.partial {
            m.serialize_entry("partial", &true)?;
        }
        if !self.long_running_tool_ids.is_empty() {
            m.serialize_entry("longRunningToolIds", &self.long_running_tool_ids)?;
        }
        m.serialize_entry("groundingMetadata", &self.grounding_metadata)?;
        m.serialize_entry("usageMetadata", &self.usage_metadata)?;
        if self.turn_complete {
            m.serialize_entry("turnComplete", &true)?;
        }
        if self.interrupted {
            m.serialize_entry("interrupted", &true)?;
        }
        if !self.error_code.is_empty() {
            m.serialize_entry("errorCode", &self.error_code)?;
        }
        if !self.error_message.is_empty() {
            m.serialize_entry("errorMessage", &self.error_message)?;
        }
        if self.avg_logprobs != 0.0 {
            m.serialize_entry("avgLogprobs", &self.avg_logprobs)?;
        }
        if let Some(f) = &self.finish_reason {
            m.serialize_entry("finishReason", f)?;
        }
        if !self.model_version.is_empty() {
            m.serialize_entry("modelVersion", &self.model_version)?;
        }
        if let Some(t) = &self.input_transcription {
            m.serialize_entry("inputTranscription", t)?;
        }
        if let Some(t) = &self.output_transcription {
            m.serialize_entry("outputTranscription", t)?;
        }
        m.serialize_entry("actions", &self.actions)?;
        if let Some(o) = self.output.as_ref().filter(|o| !o.is_null()) {
            m.serialize_entry("output", o)?;
        }
        if let Some(n) = &self.node_info {
            m.serialize_entry("nodeInfo", n)?;
        }
        if !self.isolation_scope.is_empty() {
            m.serialize_entry("isolationScope", &self.isolation_scope)?;
        }
        if !self.routes.is_empty() {
            m.serialize_entry("routes", &self.routes)?;
        }
        if let Some(r) = &self.requested_input {
            m.serialize_entry("requestedInput", r)?;
        }
        let content = match &self.content {
            Some(c) => Some(proxy_content(c).map_err(S::Error::custom)?),
            None => None,
        };
        m.serialize_entry("content", &content)?;
        m.end()
    }
}

/// The JSON text of `v` ([`gadk_model::to_go_json`]).
fn go_json<T: Serialize + ?Sized>(v: &T) -> Result<String, serde_json::Error> {
    let b = gadk_model::to_go_json(v)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// `obj` (a JSON object's text) with `"key":raw` appended as its last member.
fn append_member(obj: &str, key: &str, raw: &str) -> String {
    let inner = obj
        .strip_prefix('{')
        .and_then(|o| o.strip_suffix('}'))
        .unwrap_or_default();
    if inner.is_empty() {
        format!("{{\"{key}\":{raw}}}")
    } else {
        format!("{{{inner},\"{key}\":{raw}}}")
    }
}

/// The content as JSON with `role` before `parts`, each part written by [`proxy_part`].
fn proxy_content(c: &Content) -> Result<Box<RawValue>, serde_json::Error> {
    let mut members = Vec::new();
    if !c.role.is_empty() {
        members.push(format!("\"role\":{}", go_json(&c.role)?));
    }
    if !c.parts.is_empty() {
        let parts = c
            .parts
            .iter()
            .map(proxy_part)
            .collect::<Result<Vec<_>, _>>()?;
        members.push(format!("\"parts\":[{}]", parts.join(",")));
    }
    RawValue::from_string(format!("{{{}}}", members.join(",")))
}

/// The part's own fields, then `functionCall` (the call's fields, then `args`, `{}` when
/// empty).
fn proxy_part(p: &Part) -> Result<String, serde_json::Error> {
    let Some(fc) = &p.function_call else {
        return go_json(p);
    };
    let mut rest = p.clone();
    rest.function_call = None;
    let mut call = fc.clone();
    call.args = Map::new();
    let call = append_member(&go_json(&call)?, "args", &go_json(&fc.args)?);
    Ok(append_member(&go_json(&rest)?, "functionCall", &call))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use gadk_genai::FunctionCall;
    use serde_json::json;

    use super::*;

    fn wire(ev: &Event) -> String {
        String::from_utf8(gadk_model::to_go_json(ev).unwrap()).unwrap()
    }

    /// Go `json.Marshal(models.Event{ID: "e", Author: "a"})`.
    #[test]
    fn zero_event_bytes_match_go() {
        let ev = Event {
            id: "e".into(),
            author: "a".into(),
            ..Default::default()
        };
        assert_eq!(
            wire(&ev),
            r#"{"id":"e","timestamp":0,"invocationId":"","author":"a","groundingMetadata":null,"usageMetadata":null,"actions":{"stateDelta":null,"artifactDelta":null},"content":null}"#
        );
    }

    /// Go `json.Marshal` of an event whose model content has a text part and a function call
    /// without args, plus omitempty fields: `content` last, `role` before `parts`,
    /// `functionCall` last in its part and `args` last (and `{}`) in the call.
    #[test]
    fn content_proxy_bytes_match_go() {
        let ev = Event {
            id: "e1".into(),
            invocation_id: "inv".into(),
            author: "model".into(),
            branch: "b".into(),
            turn_complete: true,
            avg_logprobs: -0.5,
            content: Some(Content {
                role: "model".into(),
                parts: vec![
                    Part {
                        text: "<hi>".into(),
                        ..Default::default()
                    },
                    Part {
                        thought: true,
                        function_call: Some(FunctionCall {
                            id: "c1".into(),
                            name: "get".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ],
            }),
            actions: EventActions {
                state_delta: Some(Map::from_iter([("k".to_owned(), json!(1))])),
                escalate: true,
                ..Default::default()
            },
            output: Some(json!("out")),
            routes: vec!["r".into()],
            ..Default::default()
        };
        assert_eq!(
            wire(&ev),
            concat!(
                r#"{"id":"e1","timestamp":0,"invocationId":"inv","branch":"b","author":"model","#,
                r#""groundingMetadata":null,"usageMetadata":null,"turnComplete":true,"#,
                r#""avgLogprobs":-0.5,"actions":{"stateDelta":{"k":1},"artifactDelta":null,"escalate":true},"#,
                r#""output":"out","routes":["r"],"#,
                r#""content":{"role":"model","parts":[{"text":"\u003chi\u003e"},"#,
                r#"{"thought":true,"functionCall":{"id":"c1","name":"get","args":{}}}]}}"#
            )
        );
    }

    #[test]
    fn empty_content_writes_an_empty_object() {
        let ev = Event {
            content: Some(Content::default()),
            ..Default::default()
        };
        assert!(wire(&ev).ends_with(r#""content":{}}"#));
    }

    #[test]
    fn decodes_go_output_and_nulls() {
        let ev: Event = serde_json::from_str(
            r#"{"id":"e","invocationId":null,"author":"a","groundingMetadata":null,"usageMetadata":null,
                "actions":{"stateDelta":null,"artifactDelta":{"f":2}},"routes":null,
                "content":{"role":"user","parts":[{"text":"x"}]},"unknown":1}"#,
        )
        .unwrap();
        assert_eq!(ev.id, "e");
        assert_eq!(ev.invocation_id, "");
        assert_eq!(
            ev.actions.artifact_delta,
            Some(BTreeMap::from([("f".into(), 2)]))
        );
        assert_eq!(ev.content.unwrap().parts[0].text, "x");
    }

    #[test]
    fn a_rewind_marker_is_shown_but_not_accepted() {
        let mut ev = gadk_session::Event::default();
        ev.actions.rewind_before_invocation_id = Some("inv-2".into());
        let rest = Event::from_session_event(&ev);
        assert_eq!(
            rest.actions.rewind_before_invocation_id.as_deref(),
            Some("inv-2")
        );
        let v = serde_json::to_value(&rest).unwrap();
        assert_eq!(v["actions"]["rewindBeforeInvocationId"], json!("inv-2"));
        assert_eq!(
            rest.to_session_event()
                .unwrap()
                .actions
                .rewind_before_invocation_id,
            None
        );
        let plain =
            serde_json::to_value(Event::from_session_event(&gadk_session::Event::default()))
                .unwrap();
        assert!(plain["actions"].get("rewindBeforeInvocationId").is_none());
    }

    /// The last second of year 9999 is accepted and reads as the latest time gadk holds.
    #[test]
    fn a_timestamp_past_the_latest_time_is_capped() {
        let ev: Event =
            serde_json::from_value(json!({ "timestamp": 253_402_300_799_i64 })).unwrap();
        assert_eq!(ev.to_session_event().unwrap().timestamp, Timestamp::MAX);
    }

    /// Event JSON written, and epoch seconds read back (Unix microseconds, or the error text),
    /// recorded from gadk 0.5.x. Do not edit the data file.
    #[test]
    fn times_match_the_recording() {
        let times = [
            (1_767_323_045, 123_456_789),
            (1_767_323_045, 0),
            (-2, 999_999_500),
            (-62_135_596_800, 0),
        ]
        .map(|(secs, nanos)| time_unix::from_unix(secs, nanos).unwrap());

        let written = times.map(|timestamp| {
            wire(&Event::from_session_event(&gadk_session::Event {
                timestamp,
                ..Default::default()
            }))
        });
        let read: serde_json::Value = [
            1_767_323_045.123_456,
            1_767_323_045.0,
            1_767_323_045.123_456_7,
            -1.000_000_5,
            253_402_207_199.0,
            -62_135_596_801.0,
            1_767_323_045_000.0,
            1e300,
            f64::NAN,
        ]
        .into_iter()
        .map(|secs| match timestamp_from_epoch_seconds(secs) {
            Ok(t) => (format!("{secs:?}"), json!(time_unix::micros(t))),
            Err(e) => (format!("{secs:?}"), e.into()),
        })
        .collect();

        let got = json!({ "written": written, "read": read });
        let recorded: serde_json::Value =
            serde_json::from_str(include_str!("../../../testdata/time/rest_event.json")).unwrap();
        assert_eq!(got, recorded);
    }
}
