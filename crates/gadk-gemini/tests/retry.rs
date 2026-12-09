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

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use gadk_gemini::apigee::{ApigeeConfig, ApigeeModel};
use gadk_gemini::{ClientConfig, GEMINI_RETRY_POLICY, GeminiModel, MapEnv};
use gadk_genai::Content;
use gadk_model::rest::test_util::{FakeResponse, ScriptedClient, bearer_credentials};
use gadk_model::rest::{RetryAfterRule, RetryPolicy};
use gadk_model::{Backend, HttpClient, HttpOptions, Llm, LlmRequest, LlmResponse, ModelError};
use gadk_model::{FALLBACK_MODEL_KEY, FallbackLlm};
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt;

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

// ------------------------------------------------------------ connection and auth errors

#[tokio::test(start_paused = true)]
async fn a_connection_error_is_retried() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::reset("connection reset by peer"),
        FakeResponse::json(OK),
    ]);
    let out = run(&model(&client).await, false).await;
    assert!(out.iter().all(Result::is_ok), "{out:?}");
    assert_eq!(client.hits(), 2);
}

#[tokio::test(start_paused = true)]
async fn repeated_connection_errors_return_a_transport_error() {
    let client = ScriptedClient::always(FakeResponse::reset("connection reset by peer"));
    let out = run(&model(&client).await, false).await;
    assert!(matches!(out[0], Err(ModelError::Transport(_))), "{out:?}");
    assert_eq!(client.hits(), 3);
}

/// Credentials whose token changes on every fetch: `Bearer t0`, `Bearer t1`, ….
#[derive(Debug, Default)]
struct CountingCredentials(AtomicUsize);

impl google_cloud_auth::credentials::CredentialsProvider for CountingCredentials {
    async fn headers(
        &self,
        _extensions: http::Extensions,
    ) -> Result<
        google_cloud_auth::credentials::CacheableResource<http::HeaderMap>,
        google_cloud_auth::errors::CredentialsError,
    > {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        let value = http::HeaderValue::from_str(&format!("Bearer t{n}")).unwrap();
        Ok(google_cloud_auth::credentials::CacheableResource::New {
            entity_tag: google_cloud_auth::credentials::EntityTag::new(),
            data: http::HeaderMap::from_iter([(http::header::AUTHORIZATION, value)]),
        })
    }

    async fn universe_domain(&self) -> Option<String> {
        None
    }
}

#[tokio::test(start_paused = true)]
async fn auth_headers_are_fetched_for_every_attempt() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(503, UNAVAILABLE),
        FakeResponse::json(OK),
    ]);
    let cfg = ClientConfig {
        credentials: Some(google_cloud_auth::credentials::Credentials::from(
            CountingCredentials::default(),
        )),
        ..config(&client, None)
    };
    let m = GeminiModel::new_concrete("gemini-3.8-flash", cfg)
        .await
        .unwrap();
    run(&m, false).await;
    let auth: Vec<String> = client
        .requests()
        .iter()
        .map(|r| r.header("authorization"))
        .collect();
    assert_eq!(auth, ["Bearer t0", "Bearer t1"]);
}

#[tokio::test(start_paused = true)]
async fn an_auth_failure_is_retried_then_returned() {
    // An API key that is not a valid header value fails while building each attempt's
    // headers: nothing is sent, and the original error comes back after the retries.
    let client = ScriptedClient::json(OK);
    let http: Arc<dyn HttpClient> = client.clone();
    let cfg = ClientConfig {
        backend: Some(Backend::GeminiApi),
        api_key: Some("bad\nkey".into()),
        http_options: HttpOptions {
            base_url: Some("http://fake/".into()),
            ..Default::default()
        },
        http_client: Some(http),
        env: Arc::new(MapEnv(Default::default())),
        ..Default::default()
    };
    let m = GeminiModel::new_concrete("gemini-3.8-flash", cfg)
        .await
        .unwrap();
    let start = Instant::now();
    let out = run(&m, false).await;
    assert!(matches!(out[0], Err(ModelError::Other(_))), "{out:?}");
    assert_eq!(client.hits(), 0);
    // Two backoffs: (375, 500] ms then (750, 1000] ms.
    assert!(
        start.elapsed() > Duration::from_millis(1125),
        "{:?}",
        start.elapsed()
    );
}

// ------------------------------------------------------------ timeouts and streaming

#[tokio::test(start_paused = true)]
async fn the_generate_timeout_covers_retries() {
    let client = ScriptedClient::always(FakeResponse::json_status(429, quota("30s")));
    let m = GeminiModel::new_concrete(
        "gemini-3.8-flash",
        config(&client, Some(Duration::from_secs(1))),
    )
    .await
    .unwrap();
    let start = Instant::now();
    let out = run(&m, false).await;
    match &out[0] {
        Err(ModelError::Transport(e)) => assert_eq!(e.to_string(), "request timed out"),
        other => panic!("want the timed-out error, got {other:?}"),
    }
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert_eq!(client.hits(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stream_retries_a_503_before_its_response() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(503, UNAVAILABLE),
        FakeResponse::sse(format!("data: {OK}\n\n")),
    ]);
    let out = run(&model(&client).await, true).await;
    assert!(!out.is_empty() && out.iter().all(Result::is_ok), "{out:?}");
    assert_eq!(client.hits(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_stream_is_not_retried_after_its_first_chunk() {
    let partial = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"a"}]}}]}"#;
    let client = ScriptedClient::always(
        FakeResponse::new(200)
            .header("Content-Type", "text/event-stream")
            .chunk(format!("data: {partial}\n\n"))
            .fail("connection reset by peer"),
    );
    let out = run(&model(&client).await, true).await;
    assert!(out[0].is_ok(), "{out:?}");
    assert!(
        matches!(out.last(), Some(Err(ModelError::Transport(_)))),
        "{out:?}"
    );
    assert_eq!(client.hits(), 1);
}

// ------------------------------------------------------------ Apigee and FallbackLlm

#[tokio::test(start_paused = true)]
async fn apigee_with_max_retries_zero_sends_once() {
    let client = ScriptedClient::always(FakeResponse::json_status(503, UNAVAILABLE));
    let http: Arc<dyn HttpClient> = client.clone();
    let cfg = ApigeeConfig {
        proxy_url: Some("http://proxy.test".into()),
        http_client: Some(http),
        env: Arc::new(MapEnv(HashMap::from([(
            "GOOGLE_API_KEY".to_string(),
            "test-key".to_string(),
        )]))),
        ..Default::default()
    };
    let m = ApigeeModel::new("apigee/gemini/v1/gemini-3.8-flash", cfg)
        .await
        .unwrap()
        .with_max_retries(0);
    let out = run(&m, false).await;
    assert_eq!(api_code(&out[0]), 503);
    assert_eq!(client.hits(), 1);
}

#[tokio::test(start_paused = true)]
async fn fallback_switches_at_once_on_a_long_quota_wait() {
    let primary_http = ScriptedClient::always(FakeResponse::json_status(429, quota("3600s")));
    let backup_http = ScriptedClient::json(OK);
    let fallback = FallbackLlm::new(Arc::new(model(&primary_http).await))
        .with_fallback(Arc::new(model(&backup_http).await));
    let start = Instant::now();
    let out = run(&fallback, false).await;
    let first = out[0].as_ref().expect("the backup answers");
    assert!(first.custom_metadata.contains_key(FALLBACK_MODEL_KEY));
    assert_eq!(primary_http.hits(), 1);
    assert_eq!(backup_http.hits(), 1);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

// ------------------------------------------------------------ logging

/// One captured event: its target and its fields.
type CapturedEvent = (String, BTreeMap<String, String>);

/// Records every event's target and fields.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<CapturedEvent>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Fields(BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0
                    .insert(field.name().to_string(), format!("{value:?}"));
            }
        }
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push((event.metadata().target().to_string(), fields.0));
    }
}

/// Installs (once per test binary) a no-op global registry so callsite interest never collapses
/// to "off" while the thread-local capture subscriber comes and goes on parallel test threads
/// (as `crates/gadk-engine/tests/spans_agent.rs` does).
fn pin_tracing_interest() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
    });
}

#[tokio::test(start_paused = true)]
async fn a_retry_logs_a_debug_event() {
    pin_tracing_interest();
    let captured = Captured::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(503, UNAVAILABLE),
        FakeResponse::json(OK),
    ]);
    run(&model(&client).await, false).await;
    let events = captured.0.lock().unwrap();
    let retry = events
        .iter()
        .find(|(target, f)| {
            target == "adk" && f.get("message").map(String::as_str) == Some("retrying request")
        })
        .unwrap_or_else(|| panic!("no retry event in {events:?}"));
    assert_eq!(retry.1.get("reason").map(String::as_str), Some("503"));
    assert!(retry.1.contains_key("wait_ms"), "{:?}", retry.1);
}
