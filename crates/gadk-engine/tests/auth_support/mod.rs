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

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Helpers shared by the credential-answer tests: a scripted model, call and response lookups,
//! and the user's `adk_request_credential` answer.

use std::any::Any;

use futures::StreamExt;
use futures::stream::{self, BoxStream};
use gadk_genai::{Content, FunctionCall, FunctionResponse, Part, ROLE_MODEL, ROLE_USER};
use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
use gadk_session::{Event, toolauth};
use serde_json::{Map, Value, json};

pub const URI: &str = "http://localhost:8085/callback?code=c-1&state=st-1";

pub fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

pub type Script = Box<dyn Fn(&LlmRequest) -> Vec<Part> + Send + Sync>;

/// A model whose answer is `script(request)`.
pub struct FnModel(pub Script);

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

pub fn call(name: &str) -> Part {
    Part {
        function_call: Some(FunctionCall {
            name: name.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn last_answers(req: &LlmRequest, name: &str) -> bool {
    req.contents.last().is_some_and(|c| {
        c.parts
            .iter()
            .any(|p| p.function_response.as_ref().is_some_and(|r| r.name == name))
    })
}

pub fn calls_named(events: &[Event], name: &str) -> Vec<FunctionCall> {
    events
        .iter()
        .flat_map(|ev| ev.response.content.iter().flat_map(|c| c.parts.iter()))
        .filter_map(|p| p.function_call.clone())
        .filter(|fc| fc.name == name)
        .collect()
}

pub fn responses_named(events: &[Event], name: &str) -> Vec<Value> {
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
pub fn credential_reply(request: &FunctionCall, forged_key: Option<&str>, wrapped: bool) -> Part {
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

pub fn question(text: &str) -> Content {
    Content::from_text(text, ROLE_USER)
}
