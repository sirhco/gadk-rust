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

//! `should_fail_over` in a `FallbackLlm` over a local server, on the Anthropic API and on Vertex
//! AI, streaming and not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gadk_anthropic::{
    AnthropicError, AnthropicModel, Backend, ClientConfig, ErrorKind, MapEnv, should_fail_over,
};
use gadk_genai::{Content, ROLE_USER};
use gadk_model::rest::test_util::{FakeResponse, FakeServer, bearer_credentials, sse_event};
use gadk_model::{
    FALLBACK_MODEL_KEY, FallbackLlm, HttpOptions, Llm, LlmRequest, LlmResponse, ModelError,
};
use google_cloud_auth::credentials::{CacheableResource, Credentials, CredentialsProvider};
use google_cloud_auth::errors::CredentialsError;

const BACKENDS: [Backend; 2] = [Backend::Anthropic, Backend::Vertex];

/// A model whose calls are never retried.
fn config(backend: Backend, base_url: &str) -> ClientConfig {
    let vertex = backend == Backend::Vertex;
    ClientConfig {
        backend,
        base_url: Some(base_url.into()),
        api_key: (!vertex).then(|| "k".into()),
        credentials: vertex.then(|| bearer_credentials("t")),
        project: vertex.then(|| "my-project".into()),
        location: vertex.then(|| "us-east5".into()),
        max_retries: Some(0),
        env: Arc::new(MapEnv::default()),
        ..ClientConfig::default()
    }
}

async fn model(name: &str, cfg: ClientConfig) -> Arc<dyn Llm> {
    AnthropicModel::new(name, cfg).await.unwrap()
}

/// A response that answers `hi`, streamed or whole.
fn answer(stream: bool) -> FakeResponse {
    if !stream {
        return FakeResponse::json(
            r#"{"id":"m","type":"message","role":"assistant","model":"claude","stop_reason":"end_turn","content":[{"type":"text","text":"hi"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        );
    }
    FakeResponse::sse(
        [
            ("message_start", r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"claude","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}"#),
            ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
            ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#),
            ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ]
        .map(|(name, data)| sse_event(name, data))
        .concat(),
    )
}

async fn run(
    primary: ClientConfig,
    stream: bool,
    timeout: Option<Duration>,
) -> Vec<Result<LlmResponse, ModelError>> {
    let backup = FakeServer::always(answer(stream));
    let req = LlmRequest {
        contents: vec![Content::from_text("q", ROLE_USER)],
        http_options: timeout.map(|t| HttpOptions {
            timeout: Some(t),
            ..HttpOptions::default()
        }),
        ..LlmRequest::default()
    };
    FallbackLlm::new(model("claude-primary", primary).await)
        .with_fallback(model("claude-backup", config(Backend::Anthropic, &backup.url())).await)
        .with_should_fail_over(should_fail_over)
        .generate_content(req, stream)
        .collect()
        .await
}

fn assert_backup_answered(what: &str, got: &[Result<LlmResponse, ModelError>]) {
    let last = got.last().unwrap_or_else(|| panic!("{what}: no items"));
    let resp = last.as_ref().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(
        resp.custom_metadata[FALLBACK_MODEL_KEY], "claude-backup",
        "{what}"
    );
}

fn only_error(what: &str, got: Vec<Result<LlmResponse, ModelError>>) -> AnthropicError {
    assert_eq!(got.len(), 1, "{what}");
    match got.into_iter().next().unwrap() {
        Err(ModelError::Other(e)) => e.downcast_ref::<AnthropicError>().unwrap().clone(),
        other => panic!("{what}: {other:?}"),
    }
}

fn api_error(kind: &str) -> String {
    format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"x"}}}}"#)
}

#[tokio::test]
async fn temporary_failures_move_to_the_backup() {
    for backend in BACKENDS {
        for stream in [false, true] {
            for status in [408, 429, 500, 502, 503, 504, 529] {
                let server = FakeServer::always(FakeResponse::json_status(status, "{}"));
                let got = run(config(backend, &server.url()), stream, None).await;
                assert_backup_answered(&format!("{backend:?} stream={stream} {status}"), &got);
                assert_eq!(server.hits(), 1);
            }
        }
    }
}

#[tokio::test]
async fn a_refused_connection_moves_to_the_backup() {
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    for backend in BACKENDS {
        for stream in [false, true] {
            let got = run(config(backend, &format!("http://{addr}")), stream, None).await;
            assert_backup_answered(&format!("{backend:?} stream={stream}"), &got);
        }
    }
}

#[tokio::test]
async fn a_timeout_moves_to_the_backup() {
    for backend in BACKENDS {
        for stream in [false, true] {
            let server = FakeServer::always(FakeResponse::never());
            let cfg = config(backend, &server.url());
            let got = run(cfg, stream, Some(Duration::from_secs(1))).await;
            assert_backup_answered(&format!("{backend:?} stream={stream}"), &got);
        }
    }
}

#[tokio::test]
async fn a_response_that_breaks_before_any_output_moves_to_the_backup() {
    for (what, stream, reply) in [
        (
            "whole",
            false,
            answer(false)
                .delay(Duration::from_millis(50))
                .fail("connection lost"),
        ),
        (
            "stream",
            true,
            FakeResponse::sse(": hello\n\n").fail("connection lost"),
        ),
        ("empty body", false, FakeResponse::json("")),
        ("empty stream", true, FakeResponse::sse("")),
        (
            "ping only",
            true,
            FakeResponse::sse(sse_event("ping", "{}")),
        ),
        ("not SSE", true, FakeResponse::sse("<html></html>\n")),
        (
            "overloaded event",
            true,
            FakeResponse::sse(sse_event("error", &api_error("overloaded_error"))),
        ),
    ] {
        let server = FakeServer::always(reply);
        let got = run(config(Backend::Anthropic, &server.url()), stream, None).await;
        assert_backup_answered(what, &got);
    }
}

#[tokio::test]
async fn permanent_errors_stay_with_the_primary() {
    for backend in BACKENDS {
        for stream in [false, true] {
            for (status, kind) in [
                (400, "invalid_request_error"),
                (401, "authentication_error"),
                (403, "permission_error"),
                (404, "not_found_error"),
            ] {
                let what = format!("{backend:?} stream={stream} {status}");
                let server = FakeServer::always(FakeResponse::json_status(status, api_error(kind)));
                let got = run(config(backend, &server.url()), stream, None).await;
                assert_eq!(
                    only_error(&what, got).api_error().unwrap().status_code,
                    status,
                    "{what}"
                );
            }
        }
    }
}

/// The status decides, although the body that explains it is lost.
#[tokio::test]
async fn an_error_whose_body_breaks_off_is_decided_by_its_status() {
    for backend in BACKENDS {
        for stream in [false, true] {
            for status in [400, 401, 403, 404, 429, 529] {
                let what = format!("{backend:?} stream={stream} {status}");
                let server = FakeServer::always(
                    FakeResponse::json_status(status, r#"{"type":"error","#)
                        .delay(Duration::from_millis(50))
                        .fail("connection lost"),
                );
                let got = run(config(backend, &server.url()), stream, None).await;
                assert_eq!(server.hits(), 1, "{what}");
                if status == 429 || status == 529 {
                    assert_backup_answered(&what, &got);
                } else {
                    let text = only_error(&what, got).to_string();
                    assert!(
                        text.starts_with(
                            "anthropicmodel: request failed: error reading response body: "
                        ),
                        "{what}: {text}"
                    );
                }
            }
        }
    }
}

/// Credentials that never yield a token.
#[derive(Debug)]
struct NoToken;

impl CredentialsProvider for NoToken {
    async fn headers(
        &self,
        _extensions: http::Extensions,
    ) -> Result<CacheableResource<http::HeaderMap>, CredentialsError> {
        Err(CredentialsError::from_msg(false, "no token"))
    }

    async fn universe_domain(&self) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn authentication_and_configuration_errors_stay_with_the_primary() {
    let server = FakeServer::json("{}");
    for (what, cfg) in [
        (
            "Vertex credentials",
            ClientConfig {
                credentials: Some(Credentials::from(NoToken)),
                ..config(Backend::Vertex, &server.url())
            },
        ),
        (
            "key with a line break",
            ClientConfig {
                api_key: Some("k\nx".into()),
                ..config(Backend::Anthropic, &server.url())
            },
        ),
    ] {
        let err = only_error(what, run(cfg, false, None).await);
        assert!(err.is_transport(), "{what}: {err}");
    }
    assert_eq!(server.hits(), 0);

    let server = FakeServer::json("not json");
    let cfg = config(Backend::Anthropic, &server.url());
    let err = only_error("undecodable", run(cfg, false, None).await);
    assert!(!err.is(ErrorKind::ApiStatus));
}
