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
#![cfg(feature = "decide")]

//! Live test: `DecideJudge` over a Vertex AI `SamplingBackend` grades a correct and a wrong
//! answer.
//!
//! ```sh
//! GADK_DECIDE_PROJECT=<project> cargo test -p gadk-eval --features decide --test decide_live -- --ignored --nocapture
//! ```
//!
//! Uses Application Default Credentials and `gemini-3.8-flash` at Vertex AI location `us`.

use std::sync::Arc;
use std::time::Duration;

use gadk_decide::SamplingBackend;
use gadk_eval::{DecideJudge, JudgeBackend, JudgeKind, JudgeOutcome, JudgeRequest};
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::Backend;

const MODEL: &str = "gemini-3.8-flash";
const LOCATION: &str = "us";

/// A `reference` request for `reply` to "What is the capital of France?".
fn reference(reply: &str) -> JudgeRequest {
    JudgeRequest::new(
        JudgeKind::Reference {
            question: "What is the capital of France?".into(),
            answer: "Paris is the capital of France.".into(),
        },
        format!("User: What is the capital of France?\nAgent: {reply}\n\n"),
        reply,
    )
}

#[tokio::test]
#[ignore = "needs GADK_DECIDE_PROJECT and Application Default Credentials"]
async fn decide_judge_passes_a_correct_answer_and_fails_a_wrong_one() {
    let Ok(project) = std::env::var("GADK_DECIDE_PROJECT") else {
        panic!("set GADK_DECIDE_PROJECT to run this test");
    };
    let model = GeminiModel::new_concrete(
        MODEL,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project),
            location: Some(LOCATION.into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let backend = SamplingBackend::builder(model)
        .timeout(Duration::from_secs(180))
        .build()
        .unwrap();
    let judge = DecideJudge::new(Arc::new(backend)).with_model(format!("{MODEL}@{LOCATION}"));
    let good = judge
        .grade_with_model(&reference("The capital of France is Paris."))
        .await;
    let bad = judge
        .grade_with_model(&reference("The capital of France is Lyon."))
        .await;
    eprintln!("good: {good:?}\nbad: {bad:?}");
    assert!(
        matches!(good.outcome, JudgeOutcome::Verdict { pass: true, .. }),
        "{good:?}"
    );
    assert!(
        matches!(bad.outcome, JudgeOutcome::Verdict { pass: false, .. }),
        "{bad:?}"
    );
    assert!(good.p_pass.is_some_and(|p| p >= 0.5), "{good:?}");
    assert!(bad.p_pass.is_some_and(|p| p < 0.5), "{bad:?}");
    assert_eq!(good.model.as_deref(), Some("gemini-3.8-flash@us"));
}
