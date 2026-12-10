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

//! `GeminiModel::generate_content_response`: the whole response with every candidate.

use std::sync::Arc;

use futures::StreamExt;
use gadk_gemini::{ClientConfig, GeminiModel, MapEnv};
use gadk_genai::{GenerateContentConfig, text};
use gadk_model::rest::test_util::{FakeResponse, ScriptedClient, bearer_credentials};
use gadk_model::{Backend, HttpClient, Llm, LlmRequest, ModelError};

const TWO_CANDIDATES: &str = r#"{"candidates":[
  {"index":0,"content":{"role":"model","parts":[{"text":"a"}]},"finishReason":"STOP"},
  {"index":1,"content":{"role":"model","parts":[{"text":"b"}]},"finishReason":"STOP"}],
  "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;

const SERVER_ERROR: &str = r#"{"error":{"code":500,"message":"boom","status":"INTERNAL"}}"#;

async fn model(client: Arc<ScriptedClient>) -> GeminiModel {
    let http: Arc<dyn HttpClient> = client;
    GeminiModel::new_concrete(
        "gemini-3.5-flash-lite",
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some("p".into()),
            location: Some("us".into()),
            credentials: Some(bearer_credentials("t")),
            http_client: Some(http),
            env: Arc::new(MapEnv(Default::default())),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .with_max_retries(0)
}

fn request() -> LlmRequest {
    LlmRequest {
        contents: text("hi"),
        config: Some(GenerateContentConfig {
            candidate_count: 2,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn candidate_text(resp: &gadk_genai::GenerateContentResponse, i: usize) -> String {
    resp.candidates[i].content.as_ref().unwrap().parts[0]
        .text
        .clone()
}

#[tokio::test]
async fn generate_content_response_returns_every_candidate() {
    let client = ScriptedClient::always(FakeResponse::json(TWO_CANDIDATES));
    let m = model(client.clone()).await;

    let full = m.generate_content_response(request()).await.unwrap();
    assert_eq!(full.candidates.len(), 2);
    assert_eq!(candidate_text(&full, 0), "a");
    assert_eq!(candidate_text(&full, 1), "b");
    assert_eq!(full.usage_metadata.as_ref().unwrap().total_token_count, 5);
    assert_eq!(
        client.last_request().json()["generationConfig"]["candidateCount"],
        2
    );

    // The `Llm` path keeps only the first candidate.
    let first = m
        .generate_content(request(), false)
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.content.unwrap().parts.len(), 1);
}

#[tokio::test]
async fn generate_content_response_maps_errors_like_generate_content() {
    let client = ScriptedClient::always(FakeResponse::json_status(500, SERVER_ERROR));
    let m = model(client).await;

    let full = m.generate_content_response(request()).await.unwrap_err();
    let streamed = m
        .generate_content(request(), false)
        .next()
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(full.to_string(), streamed.to_string());
    assert!(
        matches!(full, ModelError::Api { code: 500, .. }),
        "{full:?}"
    );
}
