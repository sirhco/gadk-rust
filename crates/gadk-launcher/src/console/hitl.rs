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

//! Human-in-the-loop prompting: prompting for pending interrupts (tool confirmations,
//! credential requests, workflow input requests and other long-running calls) and answering
//! them with function responses.

use std::collections::HashSet;
use std::io::Write;

use gadk_agent::{REQUEST_CONFIRMATION_FUNCTION_CALL_NAME, original_call_from};
use gadk_engine::workflow::WORKFLOW_INPUT_FUNCTION_CALL_NAME;
use gadk_genai::{FunctionCall, FunctionResponse, Part};
use gadk_session::Event;
use gadk_session::toolauth::{self, REQUEST_CREDENTIAL_FUNCTION_CALL_NAME};
use serde_json::{Map, Value};

/// One HITL prompt the agent emitted on the previous turn that still needs
/// a user reply on the next. The id and name come from a `FunctionCall` part whose ID appears in
/// `Event::long_running_tool_ids`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PendingInterrupt {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: Map<String, Value>,
}

/// The `FunctionCall` parts referenced from
/// `long_running_tool_ids` on the same event, in order of appearance. Partial events are skipped
/// (only the final aggregated event represents a settled interrupt) and call IDs are deduplicated
/// (SSE streaming emits the same function-call event more than once).
pub(crate) fn collect_pending_interrupts(events: &[Event]) -> Vec<PendingInterrupt> {
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for ev in events {
        if ev.long_running_tool_ids.is_empty() || ev.response.partial {
            continue;
        }
        let Some(content) = &ev.response.content else {
            continue;
        };
        for p in &content.parts {
            let Some(fc) = &p.function_call else {
                continue;
            };
            if !ev.long_running_tool_ids.contains(&fc.id) {
                continue;
            }
            if !seen.insert(fc.id.as_str()) {
                continue;
            }
            out.push(PendingInterrupt {
                id: fc.id.clone(),
                name: fc.name.clone(),
                args: fc.args.clone(),
            });
        }
    }
    out
}

/// Prints the pending interrupt and a `User -> ` input prompt. The
/// caller reads the user's reply and passes it to [`build_interrupt_response`]. Write errors are
/// ignored.
pub(crate) fn render_interrupt_prompt(out: &mut dyn Write, p: &PendingInterrupt) {
    match p.name.as_str() {
        WORKFLOW_INPUT_FUNCTION_CALL_NAME => render_workflow_input_prompt(out, &p.args),
        REQUEST_CONFIRMATION_FUNCTION_CALL_NAME => render_tool_confirmation_prompt(out, &p.args),
        REQUEST_CREDENTIAL_FUNCTION_CALL_NAME => render_credential_prompt(out, &p.name, &p.args),
        _ => render_generic_interrupt_prompt(out, &p.name, &p.args),
    }
    let _ = out.write_all(b"User -> ");
}

/// The operator's one-line input as a `FunctionResponse` part keyed
/// by the interrupt's id and name, with the same per-name dispatch as
/// [`render_interrupt_prompt`].
pub(crate) fn build_interrupt_response(p: &PendingInterrupt, user_input: &str) -> Part {
    let line = user_input.trim_end_matches(['\r', '\n']);
    let response = match p.name.as_str() {
        WORKFLOW_INPUT_FUNCTION_CALL_NAME => workflow_input_response_from_user_input(line),
        REQUEST_CONFIRMATION_FUNCTION_CALL_NAME => tool_confirmation_response_from_user_input(line),
        REQUEST_CREDENTIAL_FUNCTION_CALL_NAME => credential_response_from_user_input(&p.args, line),
        _ => generic_response_from_user_input(line),
    };
    Part {
        function_response: Some(FunctionResponse {
            id: p.id.clone(),
            name: p.name.clone(),
            response,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The workflow request prompt. The args carry the fields of a workflow input request:
/// `interruptId`, `message`, `payload`, `responseSchema`.
pub(crate) fn render_workflow_input_prompt(out: &mut dyn Write, args: &Map<String, Value>) {
    let msg = match args.get("message").and_then(Value::as_str) {
        Some(m) if !m.is_empty() => m,
        _ => "Input requested",
    };
    let _ = writeln!(out, "Agent -> {msg}");
    if let Some(payload) = args.get("payload").filter(|v| !v.is_null()) {
        // Strings print raw; other values as pretty JSON aligned under the "  Payload: " label
        // (indented with a two-space prefix and unit).
        match payload.as_str() {
            Some(s) => {
                let _ = writeln!(out, "  Payload: {s}");
            }
            None => {
                let _ = writeln!(out, "  Payload: {}", go_json(payload, Some(("  ", "  "))));
            }
        }
    }
    if let Some(schema) = args.get("responseSchema").filter(|v| !v.is_null()) {
        let _ = writeln!(out, "  Expected response schema: {}", go_json(schema, None));
    }
}

/// A JSON object reply is returned verbatim, other JSON
/// values are wrapped under `payload`, and unparseable input is passed through under `payload`.
fn workflow_input_response_from_user_input(line: &str) -> Map<String, Value> {
    wrap_reply(line, "payload")
}

/// `Agent -> Confirm <original tool>?` (`unknown` when the
/// original call cannot be read) and the answer hint.
///
/// The `toolConfirmation` hint in the args is not printed, so the prompt is always this fallback
/// (`Confirm transfer_funds?` even for a tool whose hint reads `Please approve or reject the tool
/// call transfer_funds() …`). That is the text an ADK console prints for the events its runner
/// yields, where the hint is not a JSON map; gadk's args are JSON, so skipping the hint
/// reproduces it. An ADK console does print the hint when the args were decoded from JSON into a
/// map (for example a remote A2A sub-agent's events); this one never does.
fn render_tool_confirmation_prompt(out: &mut dyn Write, args: &Map<String, Value>) {
    let call = FunctionCall {
        args: args.clone(),
        ..Default::default()
    };
    let original_name = match original_call_from(&call) {
        Ok(oc) if !oc.name.is_empty() => oc.name,
        _ => "unknown".to_owned(),
    };
    let _ = writeln!(out, "Agent -> Confirm {original_name}?");
    let _ = writeln!(out, "  Type 'yes' to confirm, anything else to reject.");
}

/// `y`/`yes`/`true`/`confirm` (case-insensitive,
/// surrounding space ignored) → `{"confirmed": true}`; anything else, a blank line included,
/// → `{"confirmed": false}`.
fn tool_confirmation_response_from_user_input(line: &str) -> Map<String, Value> {
    let lower = line.to_lowercase();
    let confirmed = matches!(lower.trim(), "y" | "yes" | "true" | "confirm");
    Map::from_iter([("confirmed".to_owned(), Value::Bool(confirmed))])
}

/// The `authConfig` of an `adk_request_credential` call's args, when they decode.
fn requested_config(args: &Map<String, Value>) -> Option<toolauth::Config> {
    serde_json::from_str::<toolauth::ToolArguments>(&Value::Object(args.clone()).to_string())
        .ok()
        .map(|a| a.auth_config)
}

/// `Agent -> Open this URL to grant access:`, the consent URL on a line of its own (so it can
/// be copied whole) and how to answer. Args without a consent URL get the generic prompt.
fn render_credential_prompt(out: &mut dyn Write, name: &str, args: &Map<String, Value>) {
    let auth_uri = requested_config(args)
        .and_then(|c| c.exchanged_auth_credential)
        .and_then(|c| c.oauth2)
        .map(|o| o.auth_uri)
        .filter(|uri| !uri.is_empty());
    let Some(auth_uri) = auth_uri else {
        render_generic_interrupt_prompt(out, name, args);
        return;
    };
    let _ = writeln!(out, "Agent -> Open this URL to grant access:");
    let _ = writeln!(out, "{auth_uri}");
    let _ = writeln!(
        out,
        "  Then paste the address your browser was sent to (an empty line cancels; the tool then reports that no authorization code was given)."
    );
}

/// The call's `authConfig`, at the top level, with
/// `exchangedAuthCredential.oauth2.authResponseUri` set to the trimmed line; an empty line
/// leaves it empty: the tool then reports that no authorization code was given. Args that do not decode get the
/// generic reply.
fn credential_response_from_user_input(
    args: &Map<String, Value>,
    line: &str,
) -> Map<String, Value> {
    let Some(mut config) = requested_config(args) else {
        return generic_response_from_user_input(line);
    };
    let credential = config
        .exchanged_auth_credential
        .get_or_insert_with(|| toolauth::Credential {
            auth_type: toolauth::CredentialType::OAUTH2,
            ..Default::default()
        });
    credential
        .oauth2
        .get_or_insert_with(Default::default)
        .auth_response_uri = line.trim().to_owned();
    match serde_json::to_value(&config) {
        Ok(Value::Object(map)) => map,
        _ => generic_response_from_user_input(line),
    }
}

/// The fallback for kinds the launcher does not recognize; the
/// kind name and the raw args.
fn render_generic_interrupt_prompt(out: &mut dyn Write, name: &str, args: &Map<String, Value>) {
    let _ = writeln!(out, "Agent -> waiting for response (kind: {name})");
    if !args.is_empty() {
        let _ = writeln!(
            out,
            "  Args: {}",
            go_json(&Value::Object(args.clone()), None)
        );
    }
}

/// A JSON object reply is returned verbatim, other JSON values
/// and raw text are wrapped under `result`.
fn generic_response_from_user_input(line: &str) -> Map<String, Value> {
    wrap_reply(line, "result")
}

/// The shared body of the two JSON-or-text reply parsers. Numbers keep serde's integer/float
/// distinction.
fn wrap_reply(line: &str, key: &str) -> Map<String, Value> {
    let value = match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(m)) => return m,
        Ok(parsed) => parsed,
        Err(_) => Value::String(line.to_owned()),
    };
    Map::from_iter([(key.to_owned(), value)])
}

/// A node's output value for the console; strings as they are, anything else as compact JSON.
pub(crate) fn render_output(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => go_json(other, None),
    }
}

/// A decoded JSON value as compact text (`indent == None`) or indented with `(prefix, unit)`:
/// [`gadk_model::to_go_json`] (map keys sorted, `<`, `>`, `&`, U+2028 and U+2029 escaped, float32
/// values in their shortest text), then [`go_indent`] when indenting.
fn go_json(v: &Value, indent: Option<(&str, &str)>) -> String {
    let compact = gadk_model::to_go_json(v).unwrap_or_default();
    let bytes = match indent {
        Some((prefix, unit)) => go_indent(&compact, prefix, unit),
        None => compact,
    };
    String::from_utf8(bytes).unwrap_or_default()
}

/// Indents compact JSON: a line break (newline, `prefix`,
/// one `indent` per nesting level) after `{`, `[` and `,` and before the closing bracket, a space
/// after `:`; `{}` and `[]` stay as they are.
fn go_indent(src: &[u8], prefix: &str, indent: &str) -> Vec<u8> {
    fn newline(out: &mut Vec<u8>, prefix: &str, indent: &str, depth: usize) {
        out.push(b'\n');
        out.extend_from_slice(prefix.as_bytes());
        for _ in 0..depth {
            out.extend_from_slice(indent.as_bytes());
        }
    }
    let mut out = Vec::with_capacity(src.len() * 2);
    let (mut depth, mut in_string, mut escaped, mut need_indent) = (0usize, false, false, false);
    for &c in src {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        if need_indent && c != b']' && c != b'}' {
            need_indent = false;
            depth += 1;
            newline(&mut out, prefix, indent, depth);
        }
        match c {
            b'"' => {
                in_string = true;
                out.push(c);
            }
            b'{' | b'[' => {
                out.push(c);
                need_indent = true;
            }
            b',' => {
                out.push(c);
                newline(&mut out, prefix, indent, depth);
            }
            b':' => out.extend_from_slice(b": "),
            b'}' | b']' => {
                if need_indent {
                    need_indent = false;
                } else {
                    depth = depth.saturating_sub(1);
                    newline(&mut out, prefix, indent, depth);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;

    #[test]
    fn go_json_matches_go_marshal() {
        let v = json!({"b": [1, 2.5, "x<y>&z"], "a": {}, "c": [], "d": null, "e": 1e21, "f": 1e-7});
        assert_eq!(
            go_json(&v, None),
            r#"{"a":{},"b":[1,2.5,"x\u003cy\u003e\u0026z"],"c":[],"d":null,"e":1e+21,"f":1e-7}"#
        );
    }

    #[test]
    fn go_json_matches_go_marshal_indent() {
        let v = json!({"user": "alice", "days": 5, "list": [1, {"k": true}], "empty": {}});
        assert_eq!(
            go_json(&v, Some(("  ", "  "))),
            "{\n    \"days\": 5,\n    \"empty\": {},\n    \"list\": [\n      1,\n      {\n        \"k\": true\n      }\n    ],\n    \"user\": \"alice\"\n  }"
        );
        // Brackets, commas, colons and escaped quotes inside strings are left alone.
        assert_eq!(
            go_json(&json!({"a": "x{,}:\"[]"}), Some(("", "\t"))),
            "{\n\t\"a\": \"x{,}:\\\"[]\"\n}"
        );
        assert_eq!(go_json(&json!([]), Some(("", " "))), "[]");
    }

    #[test]
    fn tool_confirmation_prompt_names_the_original_call_as_go_prints_it() {
        let mut out = Vec::new();
        render_tool_confirmation_prompt(
            &mut out,
            json!({
                "originalFunctionCall": {"name": "transfer_funds", "args": {"amount": 100}},
                "toolConfirmation": {"hint": "Please approve or reject the tool call transfer_funds() by responding with a FunctionResponse with an expected ToolConfirmation payload.", "confirmed": false},
            })
                .as_object()
                .unwrap(),
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Agent -> Confirm transfer_funds?\n  Type 'yes' to confirm, anything else to reject.\n"
        );
        let mut out = Vec::new();
        render_tool_confirmation_prompt(&mut out, &Map::new());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Agent -> Confirm unknown?\n  Type 'yes' to confirm, anything else to reject.\n"
        );
    }

    #[test]
    fn generic_prompt_prints_kind_and_args() {
        let mut out = Vec::new();
        render_interrupt_prompt(
            &mut out,
            &PendingInterrupt {
                id: "g".into(),
                name: "ask".into(),
                args: json!({"q": "a&b"}).as_object().unwrap().clone(),
            },
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Agent -> waiting for response (kind: ask)\n  Args: {\"q\":\"a\\u0026b\"}\nUser -> "
        );
    }

    #[test]
    fn workflow_prompt_defaults_message_and_prints_schema() {
        let mut out = Vec::new();
        render_workflow_input_prompt(
            &mut out,
            json!({"responseSchema": {"type": "string"}, "payload": null})
                .as_object()
                .unwrap(),
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Agent -> Input requested\n  Expected response schema: {\"type\":\"string\"}\n"
        );
    }

    const CONSENT_URL: &str = "https://accounts.example/authorize?client_id=c&state=st-1";

    /// The `adk_request_credential` interrupt as the console finds it in a turn's events.
    fn credential_interrupt() -> PendingInterrupt {
        let config = toolauth::Config {
            auth_scheme: toolauth::Scheme {
                r#type: toolauth::SchemeType::OAUTH2,
                flows: Some(toolauth::OAuthFlows {
                    authorization_code: Some(toolauth::OAuthFlow {
                        authorization_url: "https://accounts.example/authorize".into(),
                        token_url: "https://accounts.example/token".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            exchanged_auth_credential: Some(toolauth::Credential {
                auth_type: toolauth::CredentialType::OAUTH2,
                oauth2: Some(toolauth::OAuth2Auth {
                    auth_uri: CONSENT_URL.into(),
                    state: "st-1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            credential_key: "calendar".into(),
            ..Default::default()
        };
        let args = serde_json::to_value(toolauth::ToolArguments {
            function_call_id: "fc-1".into(),
            auth_config: config,
            extra: toolauth::Extra::new(),
        })
        .unwrap();
        let event = Event {
            long_running_tool_ids: vec!["req-1".into()],
            response: gadk_model::LlmResponse {
                content: Some(gadk_genai::Content::from_parts(
                    vec![Part {
                        function_call: Some(FunctionCall {
                            id: "req-1".into(),
                            name: REQUEST_CREDENTIAL_FUNCTION_CALL_NAME.into(),
                            args: args.as_object().cloned().unwrap(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    "user",
                )),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pending = collect_pending_interrupts(&[event]);
        assert_eq!(pending.len(), 1);
        pending.remove(0)
    }

    fn expected_reply(auth_response_uri: Option<&str>) -> Value {
        let mut oauth2 = json!({
            "authUri": CONSENT_URL,
            "state": "st-1",
            "tokenEndpointAuthMethod": "client_secret_basic"
        });
        if let Some(uri) = auth_response_uri {
            oauth2["authResponseUri"] = json!(uri);
        }
        json!({
            "authScheme": {"type": "oauth2", "flows": {"authorizationCode": {
                "authorizationUrl": "https://accounts.example/authorize",
                "tokenUrl": "https://accounts.example/token",
                "scopes": {}
            }}},
            "exchangedAuthCredential": {"authType": "oauth2", "oauth2": oauth2},
            "credentialKey": "calendar"
        })
    }

    #[test]
    fn a_credential_request_prints_its_consent_url() {
        let mut out = Vec::new();
        render_interrupt_prompt(&mut out, &credential_interrupt());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "Agent -> Open this URL to grant access:\n{CONSENT_URL}\n  Then paste the address your browser was sent to (an empty line cancels; the tool then reports that no authorization code was given).\nUser -> "
            )
        );
    }

    #[test]
    fn the_reply_is_the_auth_config_with_the_pasted_address() {
        let p = credential_interrupt();
        let part = build_interrupt_response(
            &p,
            " http://localhost:8085/callback?code=c-1&state=st-1\r\n",
        );
        let fr = part.function_response.unwrap();
        assert_eq!(fr.id, "req-1");
        assert_eq!(fr.name, REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
        assert_eq!(
            Value::Object(fr.response),
            expected_reply(Some("http://localhost:8085/callback?code=c-1&state=st-1"))
        );
    }

    #[test]
    fn an_empty_line_replies_with_no_address() {
        let part = build_interrupt_response(&credential_interrupt(), "\n");
        let fr = part.function_response.unwrap();
        assert_eq!(Value::Object(fr.response), expected_reply(None));
    }

    #[test]
    fn a_credential_request_without_a_consent_url_gets_the_generic_prompt() {
        let p = PendingInterrupt {
            id: "req-2".into(),
            name: REQUEST_CREDENTIAL_FUNCTION_CALL_NAME.into(),
            args: json!({"x": 1}).as_object().unwrap().clone(),
        };
        let mut out = Vec::new();
        render_interrupt_prompt(&mut out, &p);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Agent -> waiting for response (kind: adk_request_credential)\n  Args: {\"x\":1}\nUser -> "
        );
        let fr = build_interrupt_response(&p, "ok")
            .function_response
            .unwrap();
        assert_eq!(Value::Object(fr.response), json!({"result": "ok"}));
    }
}
