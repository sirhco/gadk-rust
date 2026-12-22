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

//! The usage of a reply, on both APIs, streaming and not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use futures::StreamExt;
use gadk_genai::{Content, GenerateContentResponseUsageMetadata, ROLE_USER};
use gadk_model::LlmRequest;
use gadk_model::rest::test_util::{FakeResponse, ScriptedClient};
use gadk_openai::{Api, ClientConfig, MapEnv, new_model};
use serde_json::{Value, json};

/// The final response's usage for a reply that reports `usage` (null for none).
async fn usage(
    api: Api,
    stream: bool,
    usage: Value,
) -> Option<GenerateContentResponseUsageMetadata> {
    let mut reply = match api {
        Api::Responses => json!({
            "id": "r", "status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "hi"}]}],
        }),
        _ if stream => json!({
            "id": "c", "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop", "delta": {"content": "hi"}}],
        }),
        _ => json!({
            "id": "c", "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"content": "hi"}}],
        }),
    };
    if !usage.is_null() {
        reply["usage"] = usage;
    }
    let client = ScriptedClient::always(match (api, stream) {
        (_, false) => FakeResponse::json(reply.to_string()),
        (Api::Responses, true) => FakeResponse::sse(format!(
            "data: {}\n\n",
            json!({"type": "response.completed", "response": reply})
        )),
        (_, true) => FakeResponse::sse(format!("data: {reply}\n\n")),
    });
    let model = new_model(
        "m",
        ClientConfig {
            api,
            http_client: Some(client),
            env: Arc::new(MapEnv::default()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    let req = LlmRequest {
        contents: vec![Content::from_text("q", ROLE_USER)],
        ..LlmRequest::default()
    };
    let items: Vec<_> = model.generate_content(req, stream).collect().await;
    items.into_iter().last().unwrap().unwrap().usage_metadata
}

/// The usage object of `api` with 10 input tokens and these output and reasoning tokens.
fn report(api: Api, output: i64, reasoning: i64) -> Value {
    let total = 10 + output;
    match api {
        Api::Responses => json!({
            "input_tokens": 10, "output_tokens": output, "total_tokens": total,
            "output_tokens_details": {"reasoning_tokens": reasoning},
        }),
        _ => json!({
            "prompt_tokens": 10, "completion_tokens": output, "total_tokens": total,
            "completion_tokens_details": {"reasoning_tokens": reasoning},
        }),
    }
}

const CASES: [(Api, bool); 4] = [
    (Api::Responses, false),
    (Api::Responses, true),
    (Api::ChatCompletions, false),
    (Api::ChatCompletions, true),
];

#[tokio::test]
async fn reasoning_tokens_are_not_candidate_tokens() {
    for (api, stream) in CASES {
        for (output, reasoning, candidates) in [(20, 7, 13), (20, 0, 20), (7, 7, 0), (5, 7, 0)] {
            let what = format!("{api} stream={stream} output={output} reasoning={reasoning}");
            let got = usage(api, stream, report(api, output, reasoning))
                .await
                .unwrap();
            assert_eq!(got.candidates_token_count, candidates, "{what}");
            assert_eq!(got.candidates_tokens_details.len(), 1, "{what}");
            assert_eq!(
                got.candidates_tokens_details[0].token_count, candidates,
                "{what}"
            );
            assert_eq!(i64::from(got.thoughts_token_count), reasoning, "{what}");
            assert_eq!(i64::from(got.total_token_count), 10 + output, "{what}");
        }
    }
}

/// Zeros would say that the call was free.
#[tokio::test]
async fn a_reply_without_usage_has_none() {
    for (api, stream) in CASES {
        for none in [Value::Null, json!("x")] {
            let what = format!("{api} stream={stream} {none}");
            assert_eq!(usage(api, stream, none).await, None, "{what}");
        }
        let zeros = usage(api, stream, json!({})).await;
        assert_eq!(zeros.unwrap().total_token_count, 0, "{api} stream={stream}");
    }
}
