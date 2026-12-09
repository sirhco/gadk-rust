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

//! Retries of the Gemini REST transport.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gadk_gemini::{ClientConfig, GEMINI_RETRY_POLICY, GeminiModel, MapEnv};
use gadk_genai::Content;
use gadk_model::rest::test_util::{FakeResponse, ScriptedClient, bearer_credentials};
use gadk_model::rest::{RetryAfterRule, RetryPolicy};
use gadk_model::{Backend, HttpClient, HttpOptions, Llm, LlmRequest, LlmResponse, ModelError};
use tokio::time::Instant;

const OK: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#;
const UNAVAILABLE: &str = r#"{"error":{"code":503,"message":"overloaded","status":"UNAVAILABLE"}}"#;
const INTERNAL: &str = r#"{"error":{"code":500,"message":"boom","status":"INTERNAL"}}"#;
const BAD_REQUEST: &str = r#"{"error":{"code":400,"message":"bad","status":"INVALID_ARGUMENT"}}"#;

/// A 429 body with a `google.rpc.RetryInfo` delay.
fn quota(delay: &str) -> String {
    format!(
        r#"{{"error":{{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED","details":[{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"{delay}"}}]}}}}"#
    )
}

fn config(client: &Arc<ScriptedClient>, timeout: Option<Duration>) -> ClientConfig {
    let http: Arc<dyn HttpClient> = client.clone();
    ClientConfig {
        backend: Some(Backend::VertexAi),
        project: Some("p".into()),
        location: Some("us".into()),
        credentials: Some(bearer_credentials("t")),
        http_options: HttpOptions {
            timeout,
            ..Default::default()
        },
        http_client: Some(http),
        env: Arc::new(MapEnv(Default::default())),
        ..Default::default()
    }
}

async fn model(client: &Arc<ScriptedClient>) -> GeminiModel {
    GeminiModel::new_concrete("gemini-3.8-flash", config(client, None))
        .await
        .unwrap()
}

fn request() -> LlmRequest {
    LlmRequest {
        contents: vec![Content::from_text("hi", "user")],
        ..Default::default()
    }
}

async fn run(m: &dyn Llm, stream: bool) -> Vec<Result<LlmResponse, ModelError>> {
    m.generate_content(request(), stream).collect().await
}

fn api_code(item: &Result<LlmResponse, ModelError>) -> u16 {
    match item {
        Err(ModelError::Api { code, .. }) => *code,
        other => panic!("want an API error, got {other:?}"),
    }
}

#[test]
fn default_policy_values() {
    assert_eq!(
        GEMINI_RETRY_POLICY,
        RetryPolicy {
            max_retries: 2,
            max_backoff: Duration::from_secs(8),
            retry_after: RetryAfterRule::StopAbove(Duration::from_secs(60)),
            retry_dropped_body: false,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn retries_a_503_then_answers() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(503, UNAVAILABLE),
        FakeResponse::json(OK),
    ]);
    let out = run(&model(&client).await, false).await;
    assert!(out.iter().all(Result::is_ok), "{out:?}");
    assert_eq!(client.hits(), 2);
}

#[tokio::test(start_paused = true)]
async fn honours_a_short_retry_info_delay() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(429, quota("2s")),
        FakeResponse::json(OK),
    ]);
    let out = run(&model(&client).await, false).await;
    assert!(out.iter().all(Result::is_ok), "{out:?}");
    assert_eq!(client.hits(), 2);
    assert_eq!(client.gap(0), Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn a_long_retry_info_delay_returns_the_429_at_once() {
    let client = ScriptedClient::always(FakeResponse::json_status(429, quota("300s")));
    let start = Instant::now();
    let out = run(&model(&client).await, false).await;
    assert_eq!(api_code(&out[0]), 429);
    assert_eq!(client.hits(), 1);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn repeated_500s_return_the_last_after_three_requests() {
    let client = ScriptedClient::always(FakeResponse::json_status(500, INTERNAL));
    let out = run(&model(&client).await, false).await;
    assert_eq!(api_code(&out[0]), 500);
    assert_eq!(client.hits(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_400_is_not_retried() {
    let client = ScriptedClient::always(FakeResponse::json_status(400, BAD_REQUEST));
    let out = run(&model(&client).await, false).await;
    assert_eq!(api_code(&out[0]), 400);
    assert_eq!(client.hits(), 1);
}

#[tokio::test(start_paused = true)]
async fn with_max_retries_zero_sends_once() {
    let client = ScriptedClient::always(FakeResponse::json_status(503, UNAVAILABLE));
    let m = model(&client).await.with_max_retries(0);
    let out = run(&m, false).await;
    assert_eq!(api_code(&out[0]), 503);
    assert_eq!(client.hits(), 1);
}

#[tokio::test(start_paused = true)]
async fn with_retry_policy_is_used() {
    let client = ScriptedClient::always(FakeResponse::json_status(503, UNAVAILABLE));
    let m = model(&client).await.with_retry_policy(RetryPolicy {
        max_retries: 1,
        ..GEMINI_RETRY_POLICY
    });
    run(&m, false).await;
    assert_eq!(client.hits(), 2);
}
