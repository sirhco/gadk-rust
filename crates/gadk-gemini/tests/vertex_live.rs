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

//! A live Vertex AI call through the retrying transport. Needs Application Default
//! Credentials and `GOOGLE_CLOUD_PROJECT`; run with
//! `GOOGLE_CLOUD_PROJECT=<project> cargo test -p gadk-gemini --test vertex_live -- --ignored`.

use futures::StreamExt;
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_genai::Content;
use gadk_model::{Backend, Llm, LlmRequest};

#[tokio::test]
#[ignore = "needs Vertex credentials (ADC) and GOOGLE_CLOUD_PROJECT"]
async fn vertex_generate_through_the_retrying_transport() {
    let model = GeminiModel::new_concrete(
        "gemini-3.8-flash",
        ClientConfig {
            backend: Some(Backend::VertexAi),
            location: Some("us".into()),
            ..Default::default()
        },
    )
    .await
    .expect("model");
    let req = LlmRequest {
        contents: vec![Content::from_text(
            "Reply with the single word: pong",
            "user",
        )],
        ..Default::default()
    };
    let out: Vec<_> = model.generate_content(req, false).collect().await;
    let resp = out[0].as_ref().expect("a response");
    let text: String = resp
        .content
        .as_ref()
        .expect("content")
        .parts
        .iter()
        .map(|p| p.text.as_str())
        .collect();
    assert!(!text.trim().is_empty(), "{resp:?}");
}
