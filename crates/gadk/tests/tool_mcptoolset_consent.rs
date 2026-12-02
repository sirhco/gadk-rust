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

#![cfg(feature = "mcp")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Per-user OAuth consent for an MCP toolset, driven through the engine: a new user sees only
//! the authorize tool, grants access through a credential request, and then gets the server's
//! tools, which run with the user's own token.

use std::any::Any;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::stream::{self, BoxStream};
use gadk::agent::EventStream;
use gadk::engine::llm::{LlmAgentConfig, agent as llm_agent};
use gadk::engine::testutil::TestAgentRunner;
use gadk::genai::{Content, FunctionCall, FunctionResponse, Part, ROLE_MODEL, ROLE_USER};
use gadk::mcp::testutil::{ConsentProvider, HttpTestServer};
use gadk::mcp::{Config, McpTransport};
use gadk::model::{Llm, LlmRequest, LlmResponse, ModelError};
use gadk::session::{Event, toolauth};
use pretty_assertions::assert_eq;
use serde_json::{Map, Value, json};

const URI: &str = "http://localhost:8085/callback?code=c-1&state=st-test_user";

/// Declared tool names of every model request, in order.
type Seen = Arc<Mutex<Vec<Vec<String>>>>;

fn declared(req: &LlmRequest) -> Vec<String> {
    req.config
        .as_ref()
        .map(|c| {
            c.tools
                .iter()
                .flat_map(|t| t.function_declarations.iter())
                .map(|d| d.name.clone())
                .collect()
        })
        .unwrap_or_default()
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

fn call(name: &str) -> Part {
    Part {
        function_call: Some(FunctionCall {
            name: name.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A user question → `whoami` when declared, else `mcp_authorize`; any tool answer → text.
struct ScriptModel(Seen);

impl Llm for ScriptModel {
    fn name(&self) -> &str {
        "script-model"
    }
    fn generate_content(
        &self,
        req: LlmRequest,
        _stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        let names = declared(&req);
        self.0.lock().unwrap().push(names.clone());
        let parts = if last_answers(&req, "whoami") {
            vec![Part::from_text("done")]
        } else if last_answers(&req, "mcp_authorize") {
            vec![Part::from_text("ok")]
        } else if last_has_text(&req) && names.iter().any(|n| n == "whoami") {
            vec![call("whoami")]
        } else {
            vec![call("mcp_authorize")]
        };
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

async fn collect(mut s: EventStream) -> Vec<Event> {
    let mut events = Vec::new();
    while let Some(item) = s.next().await {
        match item {
            Ok(e) => events.push(e),
            Err(e) => panic!("runner returned unexpected error: {e}"),
        }
    }
    events
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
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

/// The user's answer to `request`: the config it was sent with, `authResponseUri` filled in.
fn credential_reply(request: &FunctionCall) -> Part {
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
    Part {
        function_response: Some(FunctionResponse {
            id: request.id.clone(),
            name: toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME.into(),
            response: obj(serde_json::to_value(&config).unwrap()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_new_user_authorizes_then_gets_the_server_tools() {
    let server = HttpTestServer::user_bound().await;
    let provider = Arc::new(ConsentProvider::new());
    let mut cfg = Config::new(McpTransport::Endpoint(server.url()));
    cfg.auth = Some(provider.clone() as Arc<dyn gadk::auth::CredentialProvider>);
    let toolset = Arc::new(gadk::mcp::new(cfg).unwrap());
    let seen: Seen = Arc::default();
    let agent = llm_agent::new(LlmAgentConfig {
        name: "mcp_agent".into(),
        model: Some(Arc::new(ScriptModel(seen.clone()))),
        toolsets: vec![toolset.clone()],
        ..Default::default()
    })
    .unwrap();
    let r = TestAgentRunner::new(agent).await;

    // Turn 1: only the authorize tool is declared; calling it asks for a credential.
    let turn1 = collect(r.run("who am I?")).await;
    assert_eq!(seen.lock().unwrap()[0], ["mcp_authorize"]);
    let requests = calls_named(&turn1, toolauth::REQUEST_CREDENTIAL_FUNCTION_CALL_NAME);
    assert_eq!(requests.len(), 1);

    // Turn 2: the answer re-runs the authorize call; that step still declares only it.
    let before = seen.lock().unwrap().len();
    let turn2 = collect(r.run_content(Content::from_parts(
        vec![credential_reply(&requests[0])],
        ROLE_USER,
    )))
    .await;
    assert_eq!(
        responses_named(&turn2, "mcp_authorize").last().unwrap(),
        &json!({"status": "authorized",
                "message": "Access granted. The server's tools are available from the next step."})
    );
    assert_eq!(provider.completions(), 1);
    assert_eq!(seen.lock().unwrap()[before], ["mcp_authorize"]);

    // Turn 3: the following step declares the server's tools, and whoami runs as the user.
    let before = seen.lock().unwrap().len();
    let turn3 = collect(r.run("who am I now?")).await;
    assert_eq!(seen.lock().unwrap()[before], ["whoami"]);
    let whoami = responses_named(&turn3, "whoami");
    assert_eq!(whoami.len(), 1);
    assert!(whoami[0].to_string().contains("test_user"), "{whoami:?}");

    toolset.close().await.unwrap();
}
