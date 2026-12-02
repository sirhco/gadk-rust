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

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! A re-run tool call that asks for consent or confirmation again gets a new request in the same step.

mod llminternal_support;

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt;
use futures::stream::{self, BoxStream};
use gadk_agent::{
    Agent, AgentError, Context, REQUEST_CONFIRMATION_FUNCTION_CALL_NAME, RunnableTool,
    StreamingMode, Tool, ToolError,
};
use gadk_engine::llm::LlmAgentConfig;
use gadk_genai::{
    Content, FunctionCall, FunctionDeclaration, FunctionResponse, Part, ROLE_MODEL, ROLE_USER,
};
use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
use gadk_session::{Event, toolauth};
use llminternal_support::*;
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use serde_json::{Map, Value, json};

const URI: &str = "http://localhost:8085/callback?code=c-1&state=st-1";

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

type Script = Box<dyn Fn(&LlmRequest) -> Vec<Part> + Send + Sync>;

/// A model whose answer is `script(request)`.
struct FnModel(Script);

impl Llm for FnModel {
    fn name(&self) -> &str {
        "fn-model"
    }
    fn generate_content(
        &self,
        req: LlmRequest,
        _stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        let parts = (self.0)(&req);
        stream::iter(vec![Ok(LlmResponse {
            content: Some(Content::from_parts(parts, ROLE_MODEL)),
            ..Default::default()
        })])
        .boxed()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn call(name: &str) -> Part {
    Part {
        function_call: Some(FunctionCall {
            name: name.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn last_answers(req: &LlmRequest, name: &str) -> bool {
    req.contents.last().is_some_and(|c| {
        c.parts
            .iter()
            .any(|p| p.function_response.as_ref().is_some_and(|r| r.name == name))
    })
}

fn calls_named(events: &[Event], name: &str) -> Vec<FunctionCall> {
    events
        .iter()
        .flat_map(|ev| ev.response.content.iter().flat_map(|c| c.parts.iter()))
        .filter_map(|p| p.function_call.clone())
        .filter(|fc| fc.name == name)
        .collect()
}

fn responses_named(events: &[Event], name: &str) -> Vec<Value> {
    events
        .iter()
        .flat_map(|ev| ev.response.content.iter().flat_map(|c| c.parts.iter()))
        .filter_map(|p| p.function_response.clone())
        .filter(|fr| fr.name == name)
        .map(|fr| Value::Object(fr.response))
        .collect()
}

/// The user's answer to `request`: the config it was sent with, `authResponseUri` filled in,
/// `credentialKey` replaced by `forged_key` when given, at the top level or under `response`.
fn credential_reply(request: &FunctionCall, forged_key: Option<&str>, wrapped: bool) -> Part {
    let args: toolauth::ToolArguments =
        serde_json::from_str(&Value::Object(request.args.clone()).to_string()).unwrap();
    let mut config = args.auth_config;
    config
        .exchanged_auth_credential
        .as_mut()
        .unwrap()
        .oauth2
        .as_mut()
        .unwrap()
        .auth_response_uri = URI.into();
    if let Some(key) = forged_key {
        config.credential_key = key.into();
    }
    let body = serde_json::to_value(&config).unwrap();
    let response = if wrapped {
        json!({"response": body})
    } else {
        body
    };
    Part {
        function_response: Some(FunctionResponse {
            id: request.id.clone(),
            name: toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME.into(),
            response: obj(response),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn question(text: &str) -> Content {
    Content::from_text(text, ROLE_USER)
}

/// A tool's request for credential `key` (what `gadk_auth::consent::handle` records).
fn config_for(key: &str) -> toolauth::Config {
    toolauth::Config {
        auth_scheme: toolauth::Scheme {
            r#type: toolauth::SchemeType::OAUTH2,
            flows: Some(toolauth::OAuthFlows::default()),
            ..Default::default()
        },
        exchanged_auth_credential: Some(toolauth::Credential {
            auth_type: toolauth::CredentialType::OAUTH2,
            oauth2: Some(toolauth::OAuth2Auth {
                auth_uri: format!("https://auth.example/authorize?state=st-{key}"),
                state: format!("st-{key}"),
                ..Default::default()
            }),
            ..Default::default()
        }),
        credential_key: key.into(),
        ..Default::default()
    }
}

/// What the test tools remember across runs.
#[derive(Default)]
struct Memory {
    granted: Mutex<Vec<String>>,
    confirmations: AtomicUsize,
    model_calls: AtomicUsize,
    after_agent: AtomicUsize,
}

impl Memory {
    /// Records the answers the engine wrote to `temp:<key>` for `keys`.
    fn take_answers(&self, ctx: &Context, keys: &[&str]) {
        for key in keys {
            let answered = ctx
                .state()
                .get(&format!("temp:{key}"))
                .ok()
                .is_some_and(|v| !v.is_null());
            if answered && !self.granted.lock().iter().any(|g| g == key) {
                self.granted.lock().push((*key).to_owned());
            }
        }
    }
    fn has(&self, key: &str) -> bool {
        self.granted.lock().iter().any(|g| g == key)
    }
}

fn request_credential(ctx: &Context, key: &str) -> Map<String, Value> {
    let id = ctx.function_call_id();
    let config = config_for(key);
    ctx.update_actions(|a| {
        a.requested_auth_configs.insert(id, config);
    });
    obj(json!({"status": "pending"}))
}

/// What a test tool does on each run.
type ToolScript = fn(&Memory, &Context) -> Result<Map<String, Value>, ToolError>;

/// A plain tool around `run`, named `name`.
struct ScriptTool {
    name: &'static str,
    memory: Arc<Memory>,
    run: ToolScript,
}

impl Tool for ScriptTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "a test tool"
    }
    fn declaration(&self) -> Option<FunctionDeclaration> {
        Some(FunctionDeclaration {
            name: self.name.into(),
            description: "a test tool".into(),
            ..Default::default()
        })
    }
    fn as_runnable(&self) -> Option<&dyn RunnableTool> {
        Some(self)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl RunnableTool for ScriptTool {
    async fn run(&self, ctx: Context, _args: Value) -> Result<Map<String, Value>, ToolError> {
        (self.run)(&self.memory, &ctx)
    }
}

/// Asks for `k1`, then for `k2`, then answers.
fn two_key(m: &Memory, ctx: &Context) -> Result<Map<String, Value>, ToolError> {
    m.take_answers(ctx, &["k1", "k2"]);
    if !m.has("k1") {
        return Ok(request_credential(ctx, "k1"));
    }
    if !m.has("k2") {
        return Ok(request_credential(ctx, "k2"));
    }
    Ok(obj(json!({"ok": true})))
}

/// Asks for confirmation twice, then answers.
fn confirm_twice(m: &Memory, ctx: &Context) -> Result<Map<String, Value>, ToolError> {
    match ctx.tool_confirmation() {
        None => {
            ctx.request_confirmation("first", None)?;
            Err(ToolError::ConfirmationRequired)
        }
        Some(c) if !c.confirmed => Err(ToolError::ConfirmationRejected),
        Some(_) if m.confirmations.fetch_add(1, Ordering::SeqCst) == 0 => {
            ctx.request_confirmation("second", None)?;
            Err(ToolError::ConfirmationRequired)
        }
        Some(_) => Ok(obj(json!({"ok": true}))),
    }
}

/// Asks for `k1`, then for confirmation, then answers.
fn auth_then_confirm(m: &Memory, ctx: &Context) -> Result<Map<String, Value>, ToolError> {
    m.take_answers(ctx, &["k1"]);
    if !m.has("k1") {
        return Ok(request_credential(ctx, "k1"));
    }
    match ctx.tool_confirmation() {
        None => {
            ctx.request_confirmation("approve?", None)?;
            Err(ToolError::ConfirmationRequired)
        }
        Some(c) if c.confirmed => Ok(obj(json!({"ok": true}))),
        Some(_) => Err(ToolError::ConfirmationRejected),
    }
}

/// A user question → call `tool`; the tool's answer → "done". Counts model calls.
fn agent_with(tool: &'static str, run: ToolScript, memory: &Arc<Memory>) -> Arc<dyn Agent> {
    let counter = memory.clone();
    let model: Arc<dyn Llm> = Arc::new(FnModel(Box::new(move |req| {
        counter.model_calls.fetch_add(1, Ordering::SeqCst);
        if last_answers(req, tool) {
            vec![Part::from_text("done")]
        } else {
            vec![call(tool)]
        }
    })));
    let after = memory.clone();
    gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "rerun_agent".into(),
        model: Some(model),
        tools: vec![Arc::new(ScriptTool {
            name: tool,
            memory: memory.clone(),
            run,
        })],
        after_agent_callbacks: vec![Arc::new(move |_ctx: Context| {
            after.after_agent.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok::<Option<Content>, AgentError>(None) })
        })],
        ..Default::default()
    })
    .unwrap()
}

fn last_call_name(events: &[Event]) -> String {
    events
        .last()
        .and_then(|ev| ev.response.content.as_ref())
        .and_then(|c| c.parts.iter().find_map(|p| p.function_call.as_ref()))
        .map(|fc| fc.name.clone())
        .unwrap_or_default()
}

fn approve(request: &FunctionCall) -> Content {
    Content::from_parts(
        vec![Part {
            function_response: Some(FunctionResponse {
                id: request.id.clone(),
                name: REQUEST_CONFIRMATION_FUNCTION_CALL_NAME.into(),
                response: obj(json!({"confirmed": true})),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ROLE_USER,
    )
}

fn hint(request: &FunctionCall) -> String {
    request.args["toolConfirmation"]["hint"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_rerun_that_needs_a_second_credential_asks_for_it_at_once() {
    let memory = Arc::new(Memory::default());
    let r = TestRunner::new(
        agent_with("two_key", two_key, &memory),
        "app",
        "alice",
        "s1",
    )
    .await;

    let turn1 = r.run(question("go"), StreamingMode::None).await.unwrap();
    let first = calls_named(&turn1, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].args["authConfig"]["credentialKey"], "k1");
    let calls_before = memory.model_calls.load(Ordering::SeqCst);

    // Turn 2: the re-run asks for k2 in the same step, and the model is not called.
    let turn2 = r
        .run(
            Content::from_parts(vec![credential_reply(&first[0], None, false)], ROLE_USER),
            StreamingMode::None,
        )
        .await
        .unwrap();
    assert_eq!(
        responses_named(&turn2, "two_key"),
        [json!({"status": "pending"})]
    );
    let second = calls_named(&turn2, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].args["authConfig"]["credentialKey"], "k2");
    assert_eq!(
        last_call_name(&turn2),
        toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME
    );
    assert_eq!(memory.model_calls.load(Ordering::SeqCst), calls_before);

    // Turn 3: answering k2 runs the call again; it succeeds and the model answers.
    let turn3 = r
        .run(
            Content::from_parts(vec![credential_reply(&second[0], None, false)], ROLE_USER),
            StreamingMode::None,
        )
        .await
        .unwrap();
    assert_eq!(responses_named(&turn3, "two_key"), [json!({"ok": true})]);
    assert!(calls_named(&turn3, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME).is_empty());
    let last = turn3.last().unwrap().response.content.as_ref().unwrap();
    assert_eq!(last.parts[0].text, "done");
}

#[tokio::test]
async fn a_confirmed_call_that_asks_again_gets_a_new_confirmation_request() {
    let memory = Arc::new(Memory::default());
    let r = TestRunner::new(
        agent_with("confirm_twice", confirm_twice, &memory),
        "app",
        "alice",
        "s1",
    )
    .await;

    let turn1 = r.run(question("go"), StreamingMode::None).await.unwrap();
    let first = calls_named(&turn1, REQUEST_CONFIRMATION_FUNCTION_CALL_NAME);
    assert_eq!(first.len(), 1);
    assert_eq!(hint(&first[0]), "first");
    let calls_before = memory.model_calls.load(Ordering::SeqCst);

    // Turn 2: the resumed call asks again; the new request comes in the same step.
    let turn2 = r
        .run(approve(&first[0]), StreamingMode::None)
        .await
        .unwrap();
    let second = calls_named(&turn2, REQUEST_CONFIRMATION_FUNCTION_CALL_NAME);
    assert_eq!(second.len(), 1);
    assert_eq!(hint(&second[0]), "second");
    assert_eq!(
        last_call_name(&turn2),
        REQUEST_CONFIRMATION_FUNCTION_CALL_NAME
    );
    assert_eq!(memory.model_calls.load(Ordering::SeqCst), calls_before);

    // Turn 3: the second approval completes the call.
    let turn3 = r
        .run(approve(&second[0]), StreamingMode::None)
        .await
        .unwrap();
    assert_eq!(
        responses_named(&turn3, "confirm_twice"),
        [json!({"ok": true})]
    );
}

#[tokio::test]
async fn a_credential_rerun_that_needs_confirmation_asks_for_it() {
    let memory = Arc::new(Memory::default());
    let r = TestRunner::new(
        agent_with("auth_then_confirm", auth_then_confirm, &memory),
        "app",
        "alice",
        "s1",
    )
    .await;

    let turn1 = r.run(question("go"), StreamingMode::None).await.unwrap();
    let credential = calls_named(&turn1, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
    assert_eq!(credential.len(), 1);
    // Asking to sign in ended turn 1, so the after-agent callback did not run.
    assert_eq!(memory.after_agent.load(Ordering::SeqCst), 0);
    let calls_before = memory.model_calls.load(Ordering::SeqCst);

    // Turn 2: the re-run asks for confirmation; no model call, the invocation is not ended.
    let turn2 = r
        .run(
            Content::from_parts(
                vec![credential_reply(&credential[0], None, false)],
                ROLE_USER,
            ),
            StreamingMode::None,
        )
        .await
        .unwrap();
    let confirmation = calls_named(&turn2, REQUEST_CONFIRMATION_FUNCTION_CALL_NAME);
    assert_eq!(confirmation.len(), 1);
    assert_eq!(hint(&confirmation[0]), "approve?");
    assert_eq!(
        last_call_name(&turn2),
        REQUEST_CONFIRMATION_FUNCTION_CALL_NAME
    );
    assert_eq!(memory.model_calls.load(Ordering::SeqCst), calls_before);
    assert_eq!(memory.after_agent.load(Ordering::SeqCst), 1);
}
