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

//! Fallback models: a primary that cannot answer (an unknown model ID, HTTP 404) and a
//! working backup. `FallbackLlm` moves to the backup and tags the answer with the model that
//! produced it. 404 is not a default failover error, so the example extends the default check.
//!
//! Run with `GOOGLE_CLOUD_PROJECT=<project> cargo run -p gadk --example fallback`.

use std::sync::Arc;

use futures::StreamExt;
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::model::{
    Backend, FALLBACK_MODEL_KEY, FallbackLlm, Llm, LlmRequest, ModelError, default_should_fail_over,
};

/// `GeminiModel::new` already returns `Arc<dyn Llm>`.
async fn vertex_model(name: &str, project: &str) -> anyhow::Result<Arc<dyn Llm>> {
    Ok(GeminiModel::new(
        name,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project.to_string()),
            location: Some("us".to_string()),
            ..Default::default()
        },
    )
    .await?)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let project = std::env::var("GOOGLE_CLOUD_PROJECT")?;
    let model = FallbackLlm::new(vertex_model("gemini-not-a-model", &project).await?)
        .with_fallback(vertex_model("gemini-3.8-flash", &project).await?)
        .with_should_fail_over(|e| {
            default_should_fail_over(e) || matches!(e, ModelError::Api { code: 404, .. })
        });

    let req = LlmRequest {
        contents: gadk::genai::text("Say hello in one sentence."),
        ..Default::default()
    };
    let mut answered_by = model.name().to_string();
    let mut out = model.generate_content(req, false);
    while let Some(resp) = out.next().await {
        let resp = resp?;
        if let Some(name) = resp
            .custom_metadata
            .get(FALLBACK_MODEL_KEY)
            .and_then(|v| v.as_str())
        {
            answered_by = name.to_string();
        }
        for part in resp.content.map(|c| c.parts).unwrap_or_default() {
            print!("{}", part.text);
        }
    }
    println!();
    println!("answered by: {answered_by}");
    Ok(())
}
