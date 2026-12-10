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

//! The judge model: Gemini on Vertex AI, with Application Default Credentials, optionally
//! behind a [`FallbackLlm`] over backup models.

use std::sync::Arc;

use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::{Backend, FallbackLlm, HttpClient, Llm};

use crate::error::MonitorError;
use crate::spec::JudgeSpec;

/// The Gemini model `spec.model` on Vertex AI in `spec.project` / `spec.location`. With
/// `spec.fallback` it is a [`FallbackLlm`] that tries each backup (in `spec.project`, at the
/// backup's location) in order; with `spec.max_retries` every model retries that many times.
///
/// # Errors
///
/// [`MonitorError::Judge`] naming the model that cannot be built (for example, no Application
/// Default Credentials).
pub async fn vertex_judge(spec: &JudgeSpec) -> Result<Arc<dyn Llm>, MonitorError> {
    build(spec, None).await
}

/// [`vertex_judge`] with an explicit HTTP client (which also skips the ADC lookup).
async fn build(
    spec: &JudgeSpec,
    http: Option<Arc<dyn HttpClient>>,
) -> Result<Arc<dyn Llm>, MonitorError> {
    let primary = gemini(spec, &spec.model, &spec.location, http.clone()).await?;
    if spec.fallback.is_empty() {
        return Ok(primary);
    }
    let mut chain = FallbackLlm::new(primary);
    for backup in &spec.fallback {
        chain =
            chain.with_fallback(gemini(spec, &backup.model, &backup.location, http.clone()).await?);
    }
    Ok(Arc::new(chain))
}

/// `model` on Vertex AI in `spec.project` / `location`, with `spec.max_retries` when set; the
/// error names `model`.
async fn gemini(
    spec: &JudgeSpec,
    model: &str,
    location: &str,
    http: Option<Arc<dyn HttpClient>>,
) -> Result<Arc<dyn Llm>, MonitorError> {
    let m = GeminiModel::new_concrete(
        model,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(spec.project.clone()),
            location: Some(location.to_owned()),
            http_client: http,
            ..Default::default()
        },
    )
    .await
    .map_err(|e| MonitorError::Judge(format!("building {model} on Vertex AI: {e}")))?;
    Ok(Arc::new(match spec.max_retries {
        Some(n) => m.with_max_retries(n),
        None => m,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::StreamExt;
    use gadk_genai::Content;
    use gadk_model::rest::test_util::{FakeResponse, ScriptedClient};
    use gadk_model::{LlmRequest, LlmResponse, ModelError};

    use super::*;
    use crate::spec::JudgeBackup;

    const OK: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#;
    const QUOTA: &str = r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#;

    fn request() -> LlmRequest {
        LlmRequest {
            contents: vec![Content::from_text("hi", "user")],
            ..Default::default()
        }
    }

    async fn run(m: &dyn Llm) -> Vec<Result<LlmResponse, ModelError>> {
        m.generate_content(request(), false).collect().await
    }

    /// A client that answers 429 for the `primary` model and 200 for any other.
    fn quota_on(primary: &'static str) -> Arc<ScriptedClient> {
        ScriptedClient::new(move |req| {
            if req
                .path_and_query()
                .contains(&format!("/models/{primary}:"))
            {
                FakeResponse::json_status(429, QUOTA)
            } else {
                FakeResponse::json(OK)
            }
        })
    }

    #[tokio::test]
    async fn builds_a_vertex_gemini_model() {
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us-central1");
        let judge = build(&spec, Some(ScriptedClient::json("{}")))
            .await
            .unwrap();
        assert_eq!(judge.name(), "gemini-3.8-flash");
        assert_eq!(judge.google_variant(), Some(Backend::VertexAi));
    }

    #[tokio::test(start_paused = true)]
    async fn a_quota_error_fails_over_to_the_backup_in_its_location() {
        let http = quota_on("gemini-3.8-flash");
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us")
            .with_fallback(JudgeBackup::new("gemini-3.5-flash-lite", "global"))
            .with_max_retries(0);
        let judge = build(&spec, Some(http.clone())).await.unwrap();
        assert_eq!(judge.name(), "gemini-3.8-flash");
        let out = run(judge.as_ref()).await;
        assert!(out.iter().all(Result::is_ok), "{out:?}");
        let paths: Vec<String> = http.requests().iter().map(|r| r.path_and_query()).collect();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(
            paths[0].contains("/locations/us/") && paths[0].contains("/models/gemini-3.8-flash:"),
            "{paths:?}"
        );
        assert!(
            paths[1].contains("/locations/global/")
                && paths[1].contains("/projects/my-proj/")
                && paths[1].contains("/models/gemini-3.5-flash-lite:"),
            "{paths:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_retries_twice_before_failing_over() {
        let http = quota_on("gemini-3.8-flash");
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us")
            .with_fallback(JudgeBackup::new("gemini-3.5-flash-lite", "us"));
        let judge = build(&spec, Some(http.clone())).await.unwrap();
        let out = run(judge.as_ref()).await;
        assert!(out.iter().all(Result::is_ok), "{out:?}");
        let primary = http
            .requests()
            .iter()
            .filter(|r| r.path_and_query().contains("/models/gemini-3.8-flash:"))
            .count();
        assert_eq!(primary, 3);
        assert_eq!(http.hits(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn max_retries_applies_to_every_model_in_the_chain() {
        // Both models answer 429: with max_retries 1 each is tried twice.
        let http = ScriptedClient::new(|_| FakeResponse::json_status(429, QUOTA));
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us")
            .with_fallback(JudgeBackup::new("gemini-3.5-flash-lite", "us"))
            .with_max_retries(1);
        let judge = build(&spec, Some(http.clone())).await.unwrap();
        let out = run(judge.as_ref()).await;
        assert!(out.iter().any(Result::is_err), "{out:?}");
        assert_eq!(http.hits(), 4);
    }
}
