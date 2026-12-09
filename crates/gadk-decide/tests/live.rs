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

//! Live check against Vertex AI. Run with
//! `GADK_DECIDE_PROJECT=<project> cargo test -p gadk-decide --test live -- --ignored`.

use std::time::Duration;
use std::time::Instant;

use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::Backend;

#[tokio::test]
#[ignore = "needs GADK_DECIDE_PROJECT (real project, ADC); run with -- --ignored"]
async fn live_decide_answers_every_question_type() {
    let Ok(project) = std::env::var("GADK_DECIDE_PROJECT") else {
        eprintln!("skipping: GADK_DECIDE_PROJECT is not set");
        return;
    };
    let location = std::env::var("GADK_DECIDE_LOCATION").unwrap_or_else(|_| "us".to_string());
    let model_name =
        std::env::var("GADK_DECIDE_MODEL").unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
    let model = GeminiModel::new_concrete(
        &model_name,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project),
            location: Some(location),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let backend = SamplingBackend::new(model.clone());
    let req = DecisionRequest::new("I was charged twice this month and nobody answers my emails.")
        .question(
            "urgent",
            Question::noul("Does this ticket need action today?"),
        )
        .question(
            "team",
            Question::choice(
                "Which team should handle it?",
                [
                    ("billing", "payments and refunds"),
                    ("technical", "bugs"),
                    ("account", "login"),
                ],
            ),
        )
        .question(
            "mood",
            Question::score(
                "How frustrated is the customer?",
                ["calm", "annoyed", "angry"],
            ),
        );

    let start = Instant::now();
    let resp = backend.decide(&req).await.unwrap();
    eprintln!("latency: {:?}, usage: {:?}", start.elapsed(), resp.usage);

    assert!(resp.prompt_feedback.is_none(), "{:?}", resp.prompt_feedback);
    assert_eq!(resp.answers.len(), 3);
    for (id, answer) in &resp.answers {
        eprintln!("{id}: {answer:?}");
        let probs: Vec<f64> = match answer {
            Answer::Noul { noul, .. } => vec![*noul, 1.0 - *noul],
            Answer::Choice { probabilities, .. } | Answer::Score { probabilities, .. } => {
                probabilities.values().copied().collect()
            }
            other => panic!("unexpected answer {other:?}"),
        };
        assert!(
            (probs.iter().sum::<f64>() - 1.0).abs() < 1e-6,
            "{id}: {probs:?}"
        );
        let c = answer.confidence().unwrap();
        assert!((0.0..=1.0).contains(&c), "{id}: confidence {c}");
    }
    assert!(resp.usage.total_tokens > 0);

    let timed = SamplingBackend::builder(model)
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap();
    let outcome = timed.decide_with_usage(&req).await;
    eprintln!("decide_with_usage usage: {:?}", outcome.usage);
    let resp = outcome.result.unwrap();
    assert!(outcome.usage.calls > 0);
    assert_eq!(outcome.usage, resp.usage);
    assert_eq!(resp.answers.len(), 3);
}
