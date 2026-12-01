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

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! A user's `adk_request_credential` answer re-runs the tool calls that waited for it.

mod llminternal_support;

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt;
use futures::stream::{self, BoxStream};
use gadk_agent::{
    Agent, Context, REQUEST_CONFIRMATION_FUNCTION_CALL_NAME, RunConfig, RunnableTool,
    StreamingMode, Tool, ToolError,
};
use gadk_engine::llm::LlmAgentConfig;
use gadk_engine::runner::RunOptions;
use gadk_engine::testutil::collect_events;
use gadk_engine::tool::{FunctionTool, FunctionToolConfig};
use gadk_genai::{
    Content, FunctionCall, FunctionDeclaration, FunctionResponse, Part, ROLE_MODEL, ROLE_USER,
};
use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
use gadk_session::{CreateRequest, Event, toolauth};
use llminternal_support::*;
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use serde_json::{Map, Value, json};

const KEY: &str = "calendar";
const TEMP_KEY: &str = "temp:calendar";
const URI: &str = "http://localhost:8085/callback?code=c-1&state=st-1";
const SECRET_FIELDS: [&str; 5] = [
    "clientSecret",
    "codeVerifier",
    "authCode",
    "accessToken",
    "refreshToken",
];

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

/// The config a consent-aware tool sends (what `gadk_auth::consent::handle` records).
fn sent_config() -> toolauth::Config {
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
        credential_key: KEY.into(),
        ..Default::default()
    }
}

/// What the calendar tools share: run count, each user's "token", and what re-runs read.
#[derive(Default)]
struct Shared {
    runs: AtomicUsize,
    /// User → the `authResponseUri` their consent completed with.
    tokens: Mutex<HashMap<String, String>>,
    /// Every `authResponseUri` a run read from `temp:calendar`.
    seen: Mutex<Vec<String>>,
    /// What `noop` read from `temp:calendar`, once per run.
    noop_saw: Mutex<Vec<Option<Value>>>,
}

/// Stands in for a tool that uses `gadk_auth::consent::handle`: with no token for the user and
/// no answer in `temp:calendar` it requests a credential and returns a pending result; with an
/// answer it records the user's token and answers.
struct CalendarTool {
    name: &'static str,
    shared: Arc<Shared>,
}

impl Tool for CalendarTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "reads the user's calendar"
    }
    fn declaration(&self) -> Option<FunctionDeclaration> {
        Some(FunctionDeclaration {
            name: self.name.into(),
            description: "reads the user's calendar".into(),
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
impl RunnableTool for CalendarTool {
    async fn run(&self, ctx: Context, _args: Value) -> Result<Map<String, Value>, ToolError> {
        self.shared.runs.fetch_add(1, Ordering::SeqCst);
        let user = ctx.identity().user_id;
        if let Some(answer) = ctx.state().get(TEMP_KEY).ok().filter(|v| !v.is_null()) {
            let uri = answer["oauth2"]["authResponseUri"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            self.shared.seen.lock().push(uri.clone());
            self.shared.tokens.lock().insert(user.clone(), uri);
        }
        if self.shared.tokens.lock().contains_key(&user) {
            return Ok(obj(json!({"events": format!("{} for {user}", self.name)})));
        }
        let id = ctx.function_call_id();
        ctx.update_actions(|a| {
            a.requested_auth_configs.insert(id, sent_config());
        });
        Ok(obj(json!({"status": "pending"})))
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct NoArgs {}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct Done {
    done: bool,
}

fn noop_tool(shared: &Arc<Shared>) -> Arc<dyn Tool> {
    let shared = shared.clone();
    FunctionTool::new(
        FunctionToolConfig::new("noop", "does nothing"),
        move |ctx: Context, _args: NoArgs| {
            let shared = shared.clone();
            async move {
                shared.noop_saw.lock().push(ctx.state().get(TEMP_KEY).ok());
                Ok::<_, ToolError>(Done { done: true })
            }
        },
    )
    .unwrap()
}

fn secure_tool() -> Arc<dyn Tool> {
    FunctionTool::new(
        FunctionToolConfig {
            require_confirmation: true,
            ..FunctionToolConfig::new("secure", "a sensitive action")
        },
        |_ctx: Context, _args: NoArgs| async move { Ok::<_, ToolError>(Done { done: true }) },
    )
    .unwrap()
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

fn last_has_text(req: &LlmRequest) -> bool {
    req.contents
        .last()
        .is_some_and(|c| c.parts.iter().any(|p| !p.text.is_empty()))
}

fn last_answers(req: &LlmRequest, name: &str) -> bool {
    req.contents.last().is_some_and(|c| {
        c.parts
            .iter()
            .any(|p| p.function_response.as_ref().is_some_and(|r| r.name == name))
    })
}

/// A question → `cal_a` and `cal_b` in parallel; their results → `noop`; `noop`'s → "done".
fn calendar_model() -> Arc<dyn Llm> {
    Arc::new(FnModel(Box::new(|req| {
        if last_answers(req, "noop") {
            vec![Part::from_text("done")]
        } else if last_has_text(req) {
            vec![call("cal_a"), call("cal_b")]
        } else {
            vec![call("noop")]
        }
    })))
}

fn calendar_agent(
    model: Arc<dyn Llm>,
    shared: &Arc<Shared>,
    extra: Vec<Arc<dyn Tool>>,
) -> Arc<dyn Agent> {
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(CalendarTool {
            name: "cal_a",
            shared: shared.clone(),
        }),
        Arc::new(CalendarTool {
            name: "cal_b",
            shared: shared.clone(),
        }),
        noop_tool(shared),
    ];
    tools.extend(extra);
    gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "calendar_agent".into(),
        model: Some(model),
        tools,
        ..Default::default()
    })
    .unwrap()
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

/// Turn 1 asks; turn 2 answers with `reply(request)`. Returns both turns.
async fn consent_round(
    r: &TestRunner,
    reply: impl Fn(&FunctionCall) -> Part,
) -> (Vec<Event>, Vec<Event>) {
    let turn1 = r
        .run(question("what's on today?"), StreamingMode::None)
        .await
        .unwrap();
    let requests = calls_named(&turn1, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
    assert_eq!(requests.len(), 1, "one request for the shared key");
    let turn2 = r
        .run(
            Content::from_parts(vec![reply(&requests[0])], ROLE_USER),
            StreamingMode::None,
        )
        .await
        .unwrap();
    (turn1, turn2)
}

#[tokio::test]
async fn parallel_tools_share_one_request_and_both_run_after_consent() {
    let shared = Arc::new(Shared::default());
    let r = TestRunner::new(
        calendar_agent(calendar_model(), &shared, vec![]),
        "app",
        "alice",
        "s1",
    )
    .await;
    let (turn1, turn2) = consent_round(&r, |req| credential_reply(req, None, false)).await;

    // Turn 1: both tools waited, and one secret-free request went out.
    let request = &calls_named(&turn1, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME)[0];
    let args_text = Value::Object(request.args.clone()).to_string();
    for field in SECRET_FIELDS {
        assert!(!args_text.contains(field), "{args_text}");
    }
    let args: toolauth::ToolArguments = serde_json::from_str(&args_text).unwrap();
    // Compared after the same JSON round trip: an empty `tokenEndpointAuthMethod` is written
    // as `client_secret_basic`.
    let sent: toolauth::Config =
        serde_json::from_str(&serde_json::to_string(&sent_config()).unwrap()).unwrap();
    assert_eq!(args.auth_config, sent);
    assert_eq!(
        responses_named(&turn1, "cal_a"),
        [json!({"status": "pending"})]
    );
    assert_eq!(
        responses_named(&turn1, "cal_b"),
        [json!({"status": "pending"})]
    );

    // Turn 2: both calls ran again with the answer, then the model went on.
    assert_eq!(
        responses_named(&turn2, "cal_a"),
        [json!({"events": "cal_a for alice"})]
    );
    assert_eq!(
        responses_named(&turn2, "cal_b"),
        [json!({"events": "cal_b for alice"})]
    );
    assert_eq!(*shared.seen.lock(), [URI, URI]);
    // The step after `noop` did not run them a third time.
    assert_eq!(shared.runs.load(Ordering::SeqCst), 4);
    assert_eq!(responses_named(&turn2, "noop").len(), 1);
    // The spent answer was cleared before `noop` ran.
    assert_eq!(*shared.noop_saw.lock(), [Some(Value::Null)]);
    assert_eq!(
        turn2
            .last()
            .unwrap()
            .response
            .content
            .as_ref()
            .unwrap()
            .parts[0]
            .text,
        "done"
    );

    // A second question in the session asks for no consent.
    let turn3 = r
        .run(question("and tomorrow?"), StreamingMode::None)
        .await
        .unwrap();
    assert!(calls_named(&turn3, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME).is_empty());
    assert_eq!(
        responses_named(&turn3, "cal_a"),
        [json!({"events": "cal_a for alice"})]
    );
}

#[tokio::test]
async fn a_wrapped_answer_works_too() {
    let shared = Arc::new(Shared::default());
    let r = TestRunner::new(
        calendar_agent(calendar_model(), &shared, vec![]),
        "app",
        "alice",
        "s1",
    )
    .await;
    let (_, turn2) = consent_round(&r, |req| credential_reply(req, None, true)).await;
    assert_eq!(
        responses_named(&turn2, "cal_a"),
        [json!({"events": "cal_a for alice"})]
    );
    assert_eq!(
        responses_named(&turn2, "cal_b"),
        [json!({"events": "cal_b for alice"})]
    );
}

#[tokio::test]
async fn a_forged_credential_key_is_stored_under_the_sent_key() {
    let shared = Arc::new(Shared::default());
    let r = TestRunner::new(
        calendar_agent(calendar_model(), &shared, vec![]),
        "app",
        "alice",
        "s1",
    )
    .await;
    let (_, turn2) = consent_round(&r, |req| credential_reply(req, Some("forged"), false)).await;
    // The tools read `temp:calendar`, so the answer landed under the key ADK sent.
    assert_eq!(*shared.seen.lock(), [URI, URI]);
    assert_eq!(
        responses_named(&turn2, "cal_a"),
        [json!({"events": "cal_a for alice"})]
    );
}

#[tokio::test]
async fn a_second_user_is_asked_separately() {
    let shared = Arc::new(Shared::default());
    let r = TestRunner::new(
        calendar_agent(calendar_model(), &shared, vec![]),
        "app",
        "alice",
        "s1",
    )
    .await;
    consent_round(&r, |req| credential_reply(req, None, false)).await;
    r.session_service
        .create(CreateRequest {
            app_name: "app".into(),
            user_id: "bob".into(),
            session_id: Some("s2".into()),
            state: None,
        })
        .await
        .unwrap();
    let bob = collect_events(r.runner.run(
        "bob",
        "s2",
        Some(question("what's on today?")),
        RunConfig::default(),
        RunOptions::default(),
    ))
    .await
    .unwrap();
    assert_eq!(
        calls_named(&bob, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME).len(),
        1
    );
    assert_eq!(
        responses_named(&bob, "cal_a"),
        [json!({"status": "pending"})]
    );
}

#[tokio::test]
async fn a_turn_with_a_credential_and_a_confirmation_answer_runs_both() {
    let shared = Arc::new(Shared::default());
    let model: Arc<dyn Llm> = Arc::new(FnModel(Box::new(|req| {
        if last_has_text(req) {
            vec![call("cal_a"), call("secure")]
        } else {
            vec![Part::from_text("done")]
        }
    })));
    let r = TestRunner::new(
        calendar_agent(model, &shared, vec![secure_tool()]),
        "app",
        "alice",
        "s1",
    )
    .await;
    let turn1 = r
        .run(question("do both"), StreamingMode::None)
        .await
        .unwrap();
    let credential = calls_named(&turn1, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
    let confirmation = calls_named(&turn1, REQUEST_CONFIRMATION_FUNCTION_CALL_NAME);
    assert_eq!((credential.len(), confirmation.len()), (1, 1));
    let approve = Part {
        function_response: Some(FunctionResponse {
            id: confirmation[0].id.clone(),
            name: REQUEST_CONFIRMATION_FUNCTION_CALL_NAME.into(),
            response: obj(json!({"confirmed": true})),
            ..Default::default()
        }),
        ..Default::default()
    };
    let turn2 = r
        .run(
            Content::from_parts(
                vec![credential_reply(&credential[0], None, false), approve],
                ROLE_USER,
            ),
            StreamingMode::None,
        )
        .await
        .unwrap();
    assert_eq!(
        responses_named(&turn2, "cal_a"),
        [json!({"events": "cal_a for alice"})]
    );
    assert_eq!(responses_named(&turn2, "secure"), [json!({"done": true})]);
}
