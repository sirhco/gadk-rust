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

//! The judge model: Gemini on Vertex AI, with Application Default Credentials, behind a
//! [`FallbackLlm`] over its backup models that labels every reply `model@location`.

use std::sync::Arc;

use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::{Backend, FallbackLlm, HttpClient, Llm};

use crate::error::MonitorError;
use crate::spec::JudgeSpec;

/// The label of `model` at `location` in judge reports: `"{model}@{location}"`.
pub(crate) fn model_label(model: &str, location: &str) -> String {
    format!("{model}@{location}")
}

/// The Gemini model `spec.model` on Vertex AI in `spec.project` / `spec.location`, always behind
/// a [`FallbackLlm`] (also without backups) that tries each of `spec.fallback` (in `spec.project`,
/// at the backup's location) in order; with `spec.max_retries` every model retries that many
/// times. Its [`Llm::name`] is `spec.model`. Every reply carries the label of the model that wrote
/// it, `"{model}@{location}"`, under [`gadk_model::MODEL_LABEL_KEY`], so a
/// [`gadk_eval::GeminiJudge`] over it reports that label as each score's `judge_model`.
///
/// # Errors
///
/// [`MonitorError::Judge`] naming the model that cannot be built (for example, no Application
/// Default Credentials).
pub async fn vertex_judge(spec: &JudgeSpec) -> Result<Arc<dyn Llm>, MonitorError> {
    build(spec, None).await
}

/// The Gemini model `spec.model` on Vertex AI in `spec.project` / `spec.location`, without
/// backups or labels: the experiment's agent models, whose replies carry no judge label.
pub(crate) async fn vertex_model(spec: &JudgeSpec) -> Result<Arc<dyn Llm>, MonitorError> {
    model_with(spec, None).await
}

/// [`vertex_model`] with an explicit HTTP client (which also skips the ADC lookup).
async fn model_with(
    spec: &JudgeSpec,
    http: Option<Arc<dyn HttpClient>>,
) -> Result<Arc<dyn Llm>, MonitorError> {
    gemini(spec, &spec.model, &spec.location, http).await
}

/// [`vertex_judge`] with an explicit HTTP client (which also skips the ADC lookup).
async fn build(
    spec: &JudgeSpec,
    http: Option<Arc<dyn HttpClient>>,
) -> Result<Arc<dyn Llm>, MonitorError> {
    let mut chain =
        FallbackLlm::new(gemini(spec, &spec.model, &spec.location, http.clone()).await?);
    let mut labels = vec![model_label(&spec.model, &spec.location)];
    for backup in &spec.fallback {
        chain =
            chain.with_fallback(gemini(spec, &backup.model, &backup.location, http.clone()).await?);
        labels.push(model_label(&backup.model, &backup.location));
    }
    Ok(Arc::new(chain.with_labels(labels)))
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
    use gadk_model::{LlmRequest, LlmResponse, MODEL_LABEL_KEY, ModelError};
    use serde_json::Value;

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

    fn label(r: &Result<LlmResponse, ModelError>) -> Option<&Value> {
        r.as_ref().unwrap().custom_metadata.get(MODEL_LABEL_KEY)
    }

    #[tokio::test]
    async fn a_judge_without_backups_labels_its_replies_model_at_location() {
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us");
        let judge = build(&spec, Some(ScriptedClient::json(OK))).await.unwrap();
        assert_eq!(judge.name(), "gemini-3.8-flash");
        let out = run(judge.as_ref()).await;
        assert!(!out.is_empty());
        for r in &out {
            assert_eq!(label(r), Some(&Value::String("gemini-3.8-flash@us".into())));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_backup_reply_is_labelled_with_the_backup_and_its_location() {
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us")
            .with_fallback(JudgeBackup::new("gemini-3.5-flash-lite", "global"))
            .with_max_retries(0);
        let judge = build(&spec, Some(quota_on("gemini-3.8-flash")))
            .await
            .unwrap();
        let out = run(judge.as_ref()).await;
        assert!(!out.is_empty());
        for r in &out {
            assert_eq!(
                label(r),
                Some(&Value::String("gemini-3.5-flash-lite@global".into()))
            );
        }
    }

    #[tokio::test]
    async fn agent_models_carry_no_label() {
        // vertex_model is model_with(spec, None); with a scripted client, the same model.
        let spec = JudgeSpec::new("gemini-3.8-flash", "my-proj", "us");
        let model = model_with(&spec, Some(ScriptedClient::json(OK)))
            .await
            .unwrap();
        assert_eq!(model.name(), "gemini-3.8-flash");
        let out = run(model.as_ref()).await;
        assert!(!out.is_empty());
        assert!(out.iter().all(|r| label(r).is_none()), "{out:?}");
    }

    #[test]
    fn model_label_is_model_at_location() {
        assert_eq!(
            model_label("gemini-3.8-flash", "global"),
            "gemini-3.8-flash@global"
        );
    }
}
