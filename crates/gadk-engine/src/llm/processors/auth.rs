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

//! The auth request processor: when the user has just answered credential requests
//! (`adk_request_credential` calls), it hands each answer to the tools that waited for it and
//! runs their calls again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::BoxFuture;
use gadk_agent::{AgentError, InvocationContext, Tool};
use gadk_genai::FunctionResponse;
use gadk_model::LlmRequest;
use gadk_session::{Event, toolauth};
use serde_json::{Map, Value};

use crate::{
    llm::{
        flow::Flow,
        functions::{handle_function_calls_with, with_request_events},
        processors::wrap_err,
        state::reveal,
    },
    tool::utils::{function_calls, function_responses},
};

/// One credential answer to act on.
pub(crate) struct AuthBatch {
    /// Where the credential goes: `temp:` and the key of the config ADK sent (never the
    /// `credentialKey` the client returned).
    pub(crate) state_key: String,
    /// The user's `exchanged_auth_credential`, as JSON.
    pub(crate) credential: Value,
    /// The event holding the original function calls.
    pub(crate) call_event: Event,
    /// The calls to run again: every call that asked for the same key in the tool response
    /// event, less those already answered after the user's credential response.
    pub(crate) call_ids: HashSet<String>,
}

/// Runs again the tool calls whose credential the user has just provided.
///
/// For each batch it writes the credential straight into the session state as `temp:<key>`
/// (a processor's returned events reach the session only after it returns, and the re-run tools
/// read the session state), runs the calls whose tools still exist, then sets the key to `null`
/// so a later consent in the same invocation does not reuse a spent answer.
///
/// A re-run call that asks for consent or confirmation again gets its request right after its
/// response; a credential request ends the invocation.
pub(crate) fn auth_preprocessor<'a>(
    ctx: &'a InvocationContext,
    _req: &'a mut LlmRequest,
    f: &'a Flow,
) -> BoxFuture<'a, Result<Vec<Event>, AgentError>> {
    Box::pin(async move {
        let agent = ctx.agent();
        if reveal(&*agent).is_none() {
            return Ok(Vec::new());
        }
        // `collect_auth_batches` leaves out the events that may not decide what runs.
        let events = ctx.session().events();
        let batches = collect_auth_batches(agent.name(), &events);
        if batches.is_empty() {
            return Ok(Vec::new());
        }
        // The tool map is built from `f.tools` (set by the tools processor earlier in this step).
        let tools: HashMap<String, Arc<dyn Tool>> = f
            .tools
            .read()
            .iter()
            .map(|t| (t.name().to_owned(), t.clone()))
            .collect();
        let session = ctx.session();
        let mut out = Vec::new();
        for batch in batches {
            // A call whose tool no longer exists is not run again.
            let ids: HashSet<String> = function_calls(batch.call_event.response.content.as_ref())
                .into_iter()
                .filter(|fc| batch.call_ids.contains(&fc.id) && tools.contains_key(&fc.name))
                .map(|fc| fc.id.clone())
                .collect();
            if ids.is_empty() {
                continue;
            }
            session
                .state()
                .set(&batch.state_key, batch.credential)
                .map_err(|e| wrap_err("auth: store the credential response", e))?;
            let result =
                handle_function_calls_with(ctx, f, &tools, &batch.call_event, Some(&ids), None)
                    .await;
            session
                .state()
                .set(&batch.state_key, Value::Null)
                .map_err(|e| wrap_err("auth: clear the credential response", e))?;
            if let Some(ev) = result? {
                // A re-run call can ask again (another credential, or a confirmation): its requests
                // follow its response, and a credential request ends the invocation. Every batch of
                // this answer still runs, since a later turn reads only its own answers.
                out.extend(with_request_events(ctx, &batch.call_event, ev));
            }
        }
        Ok(out)
    })
}

/// The credential answers in the newest user event, each with the calls it completes. Answers
/// with no matching `adk_request_credential` call by `agent_name`, answers that do not decode,
/// and answers whose calls were all answered after the user's response are skipped. Only the first
/// answer for a state key is kept. Only [`gadk_session::history::deciding`] events count.
pub(crate) fn collect_auth_batches(agent_name: &str, events: &[Event]) -> Vec<AuthBatch> {
    let visible = gadk_session::history::deciding(events);
    let events = visible.as_slice();
    let Some(k) = events.iter().rposition(|e| e.author == "user") else {
        return Vec::new();
    };
    let answers: Vec<&FunctionResponse> = function_responses(events[k].response.content.as_ref())
        .into_iter()
        .filter(|fr| fr.name == toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME)
        .collect();
    if answers.is_empty() {
        return Vec::new();
    }
    // Call ID → index of the latest event holding a response to it.
    let mut response_latest_index: HashMap<&str, usize> = HashMap::new();
    for (idx, ev) in events.iter().enumerate() {
        for resp in function_responses(ev.response.content.as_ref()) {
            response_latest_index.insert(resp.id.as_str(), idx);
        }
    }
    let earlier = &events[..k];
    let mut batches = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for answer in answers {
        let Some(args) = request_arguments(agent_name, earlier, &answer.id) else {
            continue;
        };
        let Some(credential) = answered_credential(&answer.response) else {
            continue;
        };
        let key = args.auth_config.key();
        // One batch per key: a second answer for it would run the same calls twice.
        if !seen_keys.insert(key.clone()) {
            continue;
        }
        // The tool response event that asked; parallel calls sharing the key asked there too.
        let Some((asked_at, asked)) = earlier.iter().enumerate().rev().find(|(_, e)| {
            e.actions
                .requested_auth_configs
                .contains_key(&args.function_call_id)
        }) else {
            continue;
        };
        let call_ids: HashSet<String> = asked
            .actions
            .requested_auth_configs
            .iter()
            .filter(|(_, config)| config.key() == key)
            .map(|(id, _)| id.clone())
            .filter(|id| {
                !response_latest_index
                    .get(id.as_str())
                    .is_some_and(|&idx| idx > k)
            })
            .collect();
        if call_ids.is_empty() {
            continue;
        }
        let Some(call_event) = earlier[..asked_at].iter().rev().find(|e| {
            e.author == agent_name
                && function_calls(e.response.content.as_ref())
                    .iter()
                    .any(|fc| call_ids.contains(&fc.id))
        }) else {
            continue;
        };
        batches.push(AuthBatch {
            state_key: format!("temp:{key}"),
            credential,
            call_event: call_event.clone(),
            call_ids,
        });
    }
    batches
}

/// The arguments of `agent_name`'s `adk_request_credential` call `id`, newest first.
fn request_arguments(
    agent_name: &str,
    events: &[Event],
    id: &str,
) -> Option<toolauth::ToolArguments> {
    let call = events
        .iter()
        .rev()
        .filter(|e| e.author == agent_name)
        .flat_map(|e| function_calls(e.response.content.as_ref()))
        .find(|fc| fc.id == id && fc.name == toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME)?;
    serde_json::from_str(&Value::Object(call.args.clone()).to_string()).ok()
}

/// The `exchanged_auth_credential` of a credential answer, as JSON. The body is the config at
/// the top level, or under `response` as JSON or as JSON text (as the confirmation processor
/// accepts). `None` when it does not decode or has no exchanged credential.
fn answered_credential(body: &Map<String, Value>) -> Option<Value> {
    let config_text = match body.get("response") {
        Some(Value::String(text)) if body.len() == 1 => text.clone(),
        Some(inner) if body.len() == 1 => inner.to_string(),
        _ => Value::Object(body.clone()).to_string(),
    };
    let config: toolauth::Config = serde_json::from_str(&config_text).ok()?;
    serde_json::to_value(config.exchanged_auth_credential?).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::any::Any;

    use async_trait::async_trait;
    use gadk_agent::{Context, RunnableTool, ToolError};
    use gadk_genai::{Content, FunctionCall, FunctionResponse, Part};
    use gadk_model::LlmResponse;
    use gadk_session::{
        CreateRequest, EventActions, GetRequest, InMemorySessionService, SessionService,
    };
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::llm::{config::LlmAgentConfig, processors::test_llm_agent};

    const AGENT: &str = "agent";
    const URI: &str = "http://localhost:8085/callback?code=c-1&state=st-1";

    fn sent_config(key: &str) -> toolauth::Config {
        toolauth::Config {
            auth_scheme: toolauth::Scheme {
                r#type: toolauth::SchemeType::OAUTH2,
                flows: Some(toolauth::OAuthFlows {
                    authorization_code: Some(toolauth::OAuthFlow {
                        authorization_url: "https://auth.example/authorize".into(),
                        token_url: "https://auth.example/token".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            exchanged_auth_credential: Some(toolauth::Credential {
                auth_type: toolauth::CredentialType::OAUTH2,
                oauth2: Some(toolauth::OAuth2Auth {
                    auth_uri: "https://auth.example/authorize?state=st-1".into(),
                    state: "st-1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            credential_key: key.into(),
            ..Default::default()
        }
    }

    fn event(author: &str, role: &str, parts: Vec<Part>) -> Event {
        Event {
            author: author.into(),
            response: LlmResponse {
                content: Some(Content {
                    role: role.into(),
                    parts,
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn call_part(id: &str, name: &str, args: Map<String, Value>) -> Part {
        Part {
            function_call: Some(FunctionCall {
                id: id.into(),
                name: name.into(),
                args,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn response_part(id: &str, name: &str, response: Value) -> Part {
        Part {
            function_response: Some(FunctionResponse {
                id: id.into(),
                name: name.into(),
                response: response.as_object().cloned().unwrap(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The model's calls `(id, tool name)`.
    fn calls_event(calls: &[(&str, &str)]) -> Event {
        event(
            AGENT,
            "model",
            calls
                .iter()
                .map(|(id, name)| call_part(id, name, Map::new()))
                .collect(),
        )
    }

    /// The tools' pending results, each asking for a credential under `key`.
    fn asked_event(asks: &[(&str, &str, &str)]) -> Event {
        let mut ev = event(
            AGENT,
            "user",
            asks.iter()
                .map(|(id, name, _)| response_part(id, name, json!({"status": "pending"})))
                .collect(),
        );
        ev.actions = EventActions {
            requested_auth_configs: asks
                .iter()
                .map(|(id, _, key)| ((*id).to_owned(), sent_config(key)))
                .collect(),
            ..Default::default()
        };
        ev
    }

    /// `author`'s `adk_request_credential` call `request_id` for the call `call_id`.
    fn request_event(author: &str, request_id: &str, call_id: &str, key: &str) -> Event {
        let args = toolauth::ToolArguments {
            function_call_id: call_id.into(),
            auth_config: sent_config(key),
            extra: toolauth::Extra::new(),
        };
        let args = serde_json::to_value(&args)
            .unwrap()
            .as_object()
            .cloned()
            .unwrap();
        let mut ev = event(
            author,
            "user",
            vec![call_part(
                request_id,
                toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME,
                args,
            )],
        );
        ev.long_running_tool_ids = vec![request_id.into()];
        ev
    }

    /// The sent config for `key`, as the user returns it: `authResponseUri` filled in and
    /// `credentialKey` replaced by `returned_key`.
    fn reply_body(key: &str, returned_key: &str) -> Value {
        let mut config = sent_config(key);
        config
            .exchanged_auth_credential
            .as_mut()
            .unwrap()
            .oauth2
            .as_mut()
            .unwrap()
            .auth_response_uri = URI.into();
        config.credential_key = returned_key.into();
        serde_json::to_value(&config).unwrap()
    }

    fn answer_event(request_id: &str, body: Value) -> Event {
        event(
            "user",
            "user",
            vec![response_part(
                request_id,
                toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME,
                body,
            )],
        )
    }

    fn history(body: Value) -> Vec<Event> {
        vec![
            calls_event(&[("a", "cal"), ("b", "cal"), ("c", "cal")]),
            asked_event(&[("a", "cal", "k"), ("b", "cal", "k"), ("c", "cal", "other")]),
            request_event(AGENT, "req-1", "a", "k"),
            answer_event("req-1", body),
        ]
    }

    fn ids(batch: &AuthBatch) -> Vec<String> {
        let mut ids: Vec<String> = batch.call_ids.iter().cloned().collect();
        ids.sort();
        ids
    }

    #[test]
    fn two_answers_for_one_key_make_one_batch() {
        let body = reply_body("k", "k");
        let mut events = vec![
            calls_event(&[("a", "cal"), ("b", "cal")]),
            asked_event(&[("a", "cal", "k"), ("b", "cal", "k")]),
            request_event(AGENT, "req-1", "a", "k"),
            request_event(AGENT, "req-2", "b", "k"),
        ];
        events.push(event(
            "user",
            "user",
            vec![
                response_part(
                    "req-1",
                    toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME,
                    body.clone(),
                ),
                response_part(
                    "req-2",
                    toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME,
                    body,
                ),
            ],
        ));
        let batches = collect_auth_batches(AGENT, &events);
        assert_eq!(batches.len(), 1);
        assert_eq!(ids(&batches[0]), ["a", "b"]);
    }

    #[test]
    fn every_call_that_asked_for_the_same_key_is_collected() {
        let events = history(reply_body("k", "k"));
        let batches = collect_auth_batches(AGENT, &events);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].state_key, "temp:k");
        assert_eq!(ids(&batches[0]), ["a", "b"]);
        assert_eq!(batches[0].call_event, events[0]);
        assert_eq!(batches[0].credential["oauth2"]["authResponseUri"], URI);
    }

    #[test]
    fn a_wrapped_response_decodes_as_json_or_as_text() {
        let body = reply_body("k", "k");
        for wrapped in [
            json!({"response": body.clone()}),
            json!({"response": body.to_string()}),
        ] {
            let batches = collect_auth_batches(AGENT, &history(wrapped));
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].credential["oauth2"]["authResponseUri"], URI);
        }
    }

    #[test]
    fn a_forged_credential_key_is_ignored() {
        let batches = collect_auth_batches(AGENT, &history(reply_body("k", "forged")));
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].state_key, "temp:k");
        assert_eq!(ids(&batches[0]), ["a", "b"]);
    }

    #[test]
    fn unknown_foreign_or_undecodable_responses_are_skipped() {
        // An answer to a call nobody made.
        let mut events = history(reply_body("k", "k"));
        events[3] = answer_event("req-unknown", reply_body("k", "k"));
        assert!(collect_auth_batches(AGENT, &events).is_empty());
        // A request another agent made.
        let mut events = history(reply_body("k", "k"));
        events[2] = request_event("peer", "req-1", "a", "k");
        assert!(collect_auth_batches(AGENT, &events).is_empty());
        // A body that is not a config.
        assert!(collect_auth_batches(AGENT, &history(json!({"nope": 1}))).is_empty());
    }

    #[test]
    fn calls_answered_after_the_response_are_not_run_again() {
        let mut events = history(reply_body("k", "k"));
        events.push(event(
            AGENT,
            "user",
            vec![response_part("a", "cal", json!({"ok": true}))],
        ));
        let batches = collect_auth_batches(AGENT, &events);
        assert_eq!(ids(&batches[0]), ["b"]);
        events.push(event(
            AGENT,
            "user",
            vec![response_part("b", "cal", json!({"ok": true}))],
        ));
        assert!(collect_auth_batches(AGENT, &events).is_empty());
    }

    #[test]
    fn a_newest_user_event_without_credential_responses_is_ignored() {
        let mut events = history(reply_body("k", "k"));
        events.push(event("user", "user", vec![Part::from_text("hello")]));
        assert!(collect_auth_batches(AGENT, &events).is_empty());
    }

    /// Records what it read from `temp:k`.
    struct Probe {
        seen: Arc<parking_lot::Mutex<Vec<Value>>>,
    }

    impl Tool for Probe {
        fn name(&self) -> &str {
            "cal"
        }
        fn description(&self) -> &str {
            "probe"
        }
        fn as_runnable(&self) -> Option<&dyn RunnableTool> {
            Some(self)
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[async_trait]
    impl RunnableTool for Probe {
        async fn run(&self, ctx: Context, _: Value) -> Result<Map<String, Value>, ToolError> {
            self.seen
                .lock()
                .push(ctx.state().get("temp:k").unwrap_or(Value::Null));
            Ok(Map::from_iter([("done".to_owned(), json!(true))]))
        }
    }

    #[tokio::test]
    async fn the_rerun_reads_the_response_and_it_is_cleared_after() {
        let svc = InMemorySessionService::new();
        let created = svc
            .create(CreateRequest {
                app_name: "app".into(),
                user_id: "user".into(),
                session_id: Some("s".into()),
                state: None,
            })
            .await
            .unwrap();
        for mut e in [
            calls_event(&[("a", "cal"), ("gone", "gone_tool")]),
            asked_event(&[("a", "cal", "k"), ("gone", "gone_tool", "k")]),
            request_event(AGENT, "req-1", "a", "k"),
            answer_event("req-1", reply_body("k", "k")),
        ] {
            svc.append_event(&*created, &mut e).await.unwrap();
        }
        let sess = svc
            .get(GetRequest {
                app_name: "app".into(),
                user_id: "user".into(),
                session_id: "s".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let probe: Arc<dyn Tool> = Arc::new(Probe { seen: seen.clone() });
        let agent = test_llm_agent(LlmAgentConfig {
            name: AGENT.into(),
            ..Default::default()
        });
        let ctx = InvocationContext::builder()
            .agent(agent)
            .session(sess)
            .build_invocation();
        let flow = Flow {
            tools: parking_lot::RwLock::new(vec![probe]),
            ..Default::default()
        };
        let events = auth_preprocessor(&ctx, &mut LlmRequest::default(), &flow)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        let parts = &events[0].response.content.as_ref().unwrap().parts;
        // `gone` has no tool any more, so only `a` ran.
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].function_response.as_ref().unwrap().id, "a");
        let seen = seen.lock().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["oauth2"]["authResponseUri"], URI);
        assert_eq!(ctx.session().state().get("temp:k").unwrap(), Value::Null);
    }

    #[test]
    fn a_request_from_a_rewound_turn_is_not_run_again() {
        let mut events = history(reply_body("k", "k"));
        let answer = events.pop().unwrap();
        for ev in &mut events {
            ev.invocation_id = "inv-2".into();
        }
        let mut kept = events.clone();
        kept.push(answer.clone());
        assert_eq!(collect_auth_batches(AGENT, &kept).len(), 1);
        let mut rewind = Event {
            invocation_id: "rw".into(),
            author: "user".into(),
            ..Default::default()
        };
        rewind.actions.rewind_before_invocation_id = Some("inv-2".into());
        events.push(rewind);
        events.push(answer);
        assert!(collect_auth_batches(AGENT, &events).is_empty());
    }
}
