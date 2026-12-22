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

//! `should_fail_over` in a `FallbackLlm` over a local server, on both APIs, streaming and not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gadk_genai::{Content, ROLE_USER};
use gadk_model::rest::test_util::{FakeResponse, FakeServer};
use gadk_model::{
    FALLBACK_MODEL_KEY, FallbackLlm, HttpOptions, Llm, LlmRequest, LlmResponse, ModelError,
};
use gadk_openai::{Api, ClientConfig, ErrorKind, MapEnv, OpenAiError, new_model, should_fail_over};

const APIS: [Api; 2] = [Api::Responses, Api::ChatCompletions];

fn model(name: &str, api: Api, base_url: &str, api_key: &str) -> Arc<dyn Llm> {
    new_model(
        name,
        ClientConfig {
            api_key: api_key.into(),
            base_url: base_url.into(),
            api,
            env: Arc::new(MapEnv::default()),
            ..ClientConfig::default()
        },
    )
    .unwrap()
}

/// A response that answers `hi`, streamed or whole.
fn answer(api: Api, stream: bool) -> FakeResponse {
    let whole = match api {
        Api::Responses => {
            r#"{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]}]}"#
        }
        _ => {
            r#"{"id":"c","model":"m","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}]}"#
        }
    };
    match (api, stream) {
        (_, false) => FakeResponse::json(whole),
        (Api::Responses, true) => FakeResponse::sse(format!(
            "data: {{\"type\":\"response.completed\",\"response\":{whole}}}\n\n"
        )),
        (_, true) => FakeResponse::sse(
            "data: {\"id\":\"c\",\"model\":\"m\",\"choices\":[{\"index\":0,\"finish_reason\":\"stop\",\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
        ),
    }
}

/// An error reply that the client does not retry.
fn error_reply(status: u16, body: &str) -> FakeResponse {
    FakeResponse::json_status(status, body).header("x-should-retry", "false")
}

fn request(timeout: Option<Duration>) -> LlmRequest {
    LlmRequest {
        contents: vec![Content::from_text("q", ROLE_USER)],
        http_options: timeout.map(|t| HttpOptions {
            timeout: Some(t),
            ..HttpOptions::default()
        }),
        ..LlmRequest::default()
    }
}

async fn run(
    primary: Arc<dyn Llm>,
    api: Api,
    stream: bool,
    timeout: Option<Duration>,
) -> Vec<Result<LlmResponse, ModelError>> {
    let backup = FakeServer::always(answer(api, stream));
    FallbackLlm::new(primary)
        .with_fallback(model("backup", api, &backup.url(), "k"))
        .with_should_fail_over(should_fail_over)
        .generate_content(request(timeout), stream)
        .collect()
        .await
}

fn assert_backup_answered(what: &str, got: &[Result<LlmResponse, ModelError>]) {
    let last = got.last().unwrap_or_else(|| panic!("{what}: no items"));
    let resp = last.as_ref().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(resp.custom_metadata[FALLBACK_MODEL_KEY], "backup", "{what}");
}

fn only_error(what: &str, got: Vec<Result<LlmResponse, ModelError>>) -> OpenAiError {
    assert_eq!(got.len(), 1, "{what}");
    match got.into_iter().next().unwrap() {
        Err(ModelError::Other(e)) => e.downcast_ref::<OpenAiError>().unwrap().clone(),
        other => panic!("{what}: {other:?}"),
    }
}

#[tokio::test]
async fn temporary_failures_move_to_the_backup() {
    for api in APIS {
        for stream in [false, true] {
            for (name, reply) in [
                ("408", error_reply(408, "{}")),
                (
                    "429",
                    error_reply(429, r#"{"error":{"message":"slow down"}}"#),
                ),
                ("500", error_reply(500, "oops")),
                ("502", error_reply(502, "")),
                ("503", error_reply(503, r#"{"error":{}}"#)),
                ("504", error_reply(504, "")),
                // Some compatible servers answer `error` as a string.
                ("503 text", error_reply(503, r#"{"error":"overloaded"}"#)),
                (
                    "broken body",
                    answer(api, false)
                        .delay(Duration::from_millis(50))
                        .fail("connection lost"),
                ),
            ] {
                let what = format!("{api} stream={stream} {name}");
                if name == "broken body" && stream {
                    continue; // See the next test.
                }
                let server = FakeServer::always(reply);
                let got = run(model("p", api, &server.url(), "k"), api, stream, None).await;
                assert_backup_answered(&what, &got);
                assert_eq!(server.hits(), 1, "{what}");
            }
        }
    }
}

#[tokio::test]
async fn a_stream_that_breaks_before_any_output_moves_to_the_backup() {
    for api in APIS {
        let server = FakeServer::always(FakeResponse::sse(": hello\n\n").fail("connection lost"));
        let got = run(model("p", api, &server.url(), "k"), api, true, None).await;
        assert_backup_answered(&api.to_string(), &got);
    }
}

#[tokio::test]
async fn a_refused_connection_moves_to_the_backup() {
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    for stream in [false, true] {
        let primary = model("p", Api::Responses, &format!("http://{addr}"), "k");
        let got = run(primary, Api::Responses, stream, None).await;
        assert_backup_answered(&format!("stream={stream}"), &got);
    }
}

#[tokio::test]
async fn a_timeout_moves_to_the_backup() {
    for api in APIS {
        for stream in [false, true] {
            let server = FakeServer::always(FakeResponse::never());
            let primary = model("p", api, &server.url(), "k");
            let got = run(primary, api, stream, Some(Duration::from_secs(1))).await;
            assert_backup_answered(&format!("{api} stream={stream}"), &got);
        }
    }
}

#[tokio::test]
async fn an_empty_response_moves_to_the_backup() {
    for (api, stream, reply) in [
        (
            Api::Responses,
            false,
            FakeResponse::json(r#"{"id":"r","output":[]}"#),
        ),
        (
            Api::Responses,
            false,
            FakeResponse::json(r#"{"id":"r","output":[{"type":"message","content":[]}]}"#),
        ),
        (
            Api::ChatCompletions,
            false,
            FakeResponse::json(r#"{"id":"c","choices":[]}"#),
        ),
        (Api::ChatCompletions, false, FakeResponse::json("")),
        (Api::Responses, true, FakeResponse::sse("")),
        (
            Api::ChatCompletions,
            true,
            FakeResponse::sse("data: [DONE]\n\n"),
        ),
    ] {
        let server = FakeServer::always(reply);
        let got = run(model("p", api, &server.url(), "k"), api, stream, None).await;
        assert_backup_answered(&format!("{api} stream={stream}"), &got);
    }
}

#[tokio::test]
async fn permanent_errors_stay_with_the_primary() {
    for api in APIS {
        for stream in [false, true] {
            for (status, body) in [
                (400, r#"{"error":{"message":"bad"}}"#),
                (400, r#"{"error":"bad"}"#),
                (401, "{}"),
                (403, "{}"),
                (404, "{}"),
            ] {
                let what = format!("{api} stream={stream} {status} {body}");
                let server = FakeServer::always(error_reply(status, body));
                let got = run(model("p", api, &server.url(), "k"), api, stream, None).await;
                only_error(&what, got);
            }
        }
    }
}

/// The status decides, although the body that explains it is lost.
#[tokio::test]
async fn an_error_whose_body_breaks_off_is_decided_by_its_status() {
    for api in APIS {
        for stream in [false, true] {
            for status in [400, 401, 403, 404, 429, 503] {
                let what = format!("{api} stream={stream} {status}");
                let server = FakeServer::always(
                    error_reply(status, r#"{"error":{"#)
                        .delay(Duration::from_millis(50))
                        .fail("connection lost"),
                );
                let got = run(model("p", api, &server.url(), "k"), api, stream, None).await;
                assert_eq!(server.hits(), 1, "{what}");
                if status == 429 || status == 503 {
                    assert_backup_answered(&what, &got);
                } else {
                    let err = only_error(&what, got);
                    assert!(err.is_transport() && err.status().is_none(), "{what}");
                }
            }
        }
    }
}

/// A reply without text or tool calls counts as empty, whatever ended it.
#[tokio::test]
async fn a_reply_without_text_moves_to_the_backup() {
    let responses = |reason: &str| {
        format!(
            r#"{{"id":"r","status":"incomplete","incomplete_details":{{"reason":"{reason}"}},"output":[{{"type":"reasoning","id":"x","summary":[]}}]}}"#
        )
    };
    let chat = |message: &str, reason: &str| {
        format!(
            r#"{{"id":"c","model":"m","choices":[{{"index":0,"finish_reason":"{reason}","{message}":{{"role":"assistant","content":""}}}}]}}"#
        )
    };
    for (api, stream, reply) in [
        (Api::Responses, false, responses("content_filter")),
        (Api::Responses, false, responses("max_output_tokens")),
        (
            Api::ChatCompletions,
            false,
            chat("message", "content_filter"),
        ),
        (Api::ChatCompletions, false, chat("message", "length")),
        (Api::Responses, true, responses("content_filter")),
        (Api::Responses, true, responses("max_output_tokens")),
        (Api::ChatCompletions, true, chat("delta", "content_filter")),
        (Api::ChatCompletions, true, chat("delta", "length")),
    ] {
        let what = format!("{api} stream={stream} {reply}");
        let server = FakeServer::always(match (api, stream) {
            (_, false) => FakeResponse::json(reply),
            (Api::Responses, true) => FakeResponse::sse(format!(
                "data: {{\"type\":\"response.incomplete\",\"response\":{reply}}}\n\n"
            )),
            (_, true) => FakeResponse::sse(format!("data: {reply}\n\ndata: [DONE]\n\n")),
        });
        let got = run(model("p", api, &server.url(), "k"), api, stream, None).await;
        assert_backup_answered(&what, &got);
    }
}

#[tokio::test]
async fn configuration_errors_stay_with_the_primary() {
    let server = FakeServer::json("{}");
    for (what, base_url, key) in [
        ("key with a line break", server.url(), "k\nx"),
        ("no scheme", "/v1".to_owned(), "k"),
    ] {
        let primary = model("p", Api::Responses, &base_url, key);
        let err = only_error(what, run(primary, Api::Responses, false, None).await);
        assert!(err.is_transport(), "{what}: {err}");
    }
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn a_failure_inside_a_response_stays_with_the_primary() {
    let server =
        FakeServer::json(r#"{"id":"r","status":"failed","error":{"code":"server_error"}}"#);
    let primary = model("p", Api::Responses, &server.url(), "k");
    let err = only_error("failed", run(primary, Api::Responses, false, None).await);
    assert!(err.is(ErrorKind::ResponseFailed));
}

#[test]
fn other_errors_follow_the_default_check() {
    let api = |code| ModelError::Api {
        code,
        status: String::new(),
        message: String::new(),
        details: Vec::new(),
    };
    let codes: HashSet<u16> = (400..600).filter(|c| should_fail_over(&api(*c))).collect();
    assert_eq!(codes, HashSet::from([408, 429, 500, 502, 503, 504]));
    assert!(should_fail_over(&ModelError::EmptyResponse));
    assert!(!should_fail_over(&ModelError::Config("x".into())));
    assert!(!should_fail_over(&ModelError::Other("x".into())));
}
