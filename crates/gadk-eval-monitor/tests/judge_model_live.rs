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

//! Live: judge scores name the model that graded them, also when a backup answered.
//!
//! Run with `GADK_EVAL_MONITOR_LIVE_PROJECT=sirhco-apps cargo test -p gadk-eval-monitor --test
//! judge_model_live -- --ignored` and Application Default Credentials.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use gadk_eval::{GeminiJudge, JudgeBackend, JudgeKind, JudgeOutcome, JudgeRequest};
use gadk_eval_monitor::{JudgeSpec, vertex_judge};
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::{Backend, FallbackLlm, HttpOptions, Llm};

const MODEL: &str = "gemini-3.8-flash";

fn project() -> String {
    std::env::var("GADK_EVAL_MONITOR_LIVE_PROJECT").expect("GADK_EVAL_MONITOR_LIVE_PROJECT")
}

fn request() -> JudgeRequest {
    JudgeRequest::new(
        JudgeKind::Rubric {
            rubric: "The agent answers the question correctly.".into(),
        },
        "User: What is 2+2?\nAgent: 4\n\n",
        "4",
    )
}

/// `MODEL` on Vertex AI in the live project at `location`, with `http_options`.
async fn gemini(location: &str, http_options: HttpOptions) -> Arc<dyn Llm> {
    let model = GeminiModel::new_concrete(
        MODEL,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project()),
            location: Some(location.to_owned()),
            http_options,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Arc::new(model.with_max_retries(0))
}

#[tokio::test]
#[ignore = "needs GADK_EVAL_MONITOR_LIVE_PROJECT and ADC"]
async fn vertex_judge_reports_model_at_location() {
    let judge = vertex_judge(&JudgeSpec::new(MODEL, &project(), "us"))
        .await
        .unwrap();
    let judged = GeminiJudge::new(judge, Duration::from_secs(120))
        .grade_with_model(&request())
        .await;
    assert!(
        matches!(judged.outcome, JudgeOutcome::Verdict { .. }),
        "{judged:?}"
    );
    assert_eq!(judged.model.as_deref(), Some("gemini-3.8-flash@us"));
}

#[tokio::test]
#[ignore = "needs GADK_EVAL_MONITOR_LIVE_PROJECT and ADC"]
async fn a_backup_verdict_reports_the_backup_label() {
    let unreachable = HttpOptions {
        base_url: Some("https://gadk-unreachable.invalid/".to_string()),
        ..Default::default()
    };
    let chain = FallbackLlm::new(gemini("us", unreachable).await)
        .with_fallback(gemini("global", HttpOptions::default()).await)
        .with_labels(["gemini-3.8-flash@us", "gemini-3.8-flash@global"]);
    let judged = GeminiJudge::new(Arc::new(chain), Duration::from_secs(120))
        .grade_with_model(&request())
        .await;
    assert!(
        matches!(judged.outcome, JudgeOutcome::Verdict { .. }),
        "{judged:?}"
    );
    assert_eq!(judged.model.as_deref(), Some("gemini-3.8-flash@global"));
}
