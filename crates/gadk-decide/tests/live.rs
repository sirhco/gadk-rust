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
//! The backup tests use `GADK_DECIDE_BACKUP_LOCATION` (default `global`).

use std::time::Duration;
use std::time::Instant;

use gadk_decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::{Backend, HttpOptions};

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

async fn vertex(project: &str, location: &str, http_options: HttpOptions) -> GeminiModel {
    let model_name =
        std::env::var("GADK_DECIDE_MODEL").unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
    GeminiModel::new_concrete(
        &model_name,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project.to_string()),
            location: Some(location.to_string()),
            http_options,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

fn backup_location() -> String {
    std::env::var("GADK_DECIDE_BACKUP_LOCATION").unwrap_or_else(|_| "global".to_string())
}

fn small_request() -> DecisionRequest {
    DecisionRequest::new("I was charged twice this month and nobody answers my emails.").question(
        "urgent",
        Question::noul("Does this ticket need action today?"),
    )
}

#[tokio::test]
#[ignore = "needs GADK_DECIDE_PROJECT (real project, ADC); run with -- --ignored"]
async fn live_backup_wiring() {
    let Ok(project) = std::env::var("GADK_DECIDE_PROJECT") else {
        eprintln!("skipping: GADK_DECIDE_PROJECT is not set");
        return;
    };
    let location = std::env::var("GADK_DECIDE_LOCATION").unwrap_or_else(|_| "us".to_string());
    let backend =
        SamplingBackend::builder(vertex(&project, &location, HttpOptions::default()).await)
            .fallback(vertex(&project, &backup_location(), HttpOptions::default()).await)
            .max_retries(1)
            .build()
            .unwrap();
    let resp = backend.decide(&small_request()).await.unwrap();
    eprintln!("usage: {:?}", resp.usage);
    assert!(resp.answers.contains_key("urgent"));
    assert!(!resp.usage.models.is_empty());
    assert_eq!(resp.usage.models.values().sum::<u32>(), resp.usage.calls);
}

#[tokio::test]
#[ignore = "needs GADK_DECIDE_PROJECT (real project, ADC); run with -- --ignored"]
async fn live_unreachable_primary_fails_over() {
    let Ok(project) = std::env::var("GADK_DECIDE_PROJECT") else {
        eprintln!("skipping: GADK_DECIDE_PROJECT is not set");
        return;
    };
    // `.invalid` never resolves (RFC 6761): a network error, which fails over. A made-up
    // location would not do: *.googleapis.com answers it with 404, which stops the decision.
    let unreachable = HttpOptions {
        base_url: Some("https://gadk-unreachable.invalid/".to_string()),
        ..Default::default()
    };
    let backup = vertex(&project, &backup_location(), HttpOptions::default()).await;
    let backup_key = format!("{}@{}", gadk_model::Llm::name(&backup), backup_location());
    let backend = SamplingBackend::builder(vertex(&project, "us", unreachable).await)
        .fallback(backup)
        .max_retries(1)
        .build()
        .unwrap();
    let resp = backend.decide(&small_request()).await.unwrap();
    eprintln!("usage: {:?}", resp.usage);
    assert!(resp.answers.contains_key("urgent"));
    assert_eq!(
        resp.usage.models.keys().collect::<Vec<_>>(),
        vec![&backup_key]
    );
    assert_eq!(resp.usage.models[&backup_key], resp.usage.calls);
}

#[tokio::test]
#[ignore = "needs GADK_DECIDE_PROJECT (real project, ADC); run with -- --ignored"]
async fn live_guard_and_router() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures::stream;
    use gadk_agent::{AgentConfig, AgentError, InvocationContext, new_agent};
    use gadk_decide::{Check, DecisionGuard, DecisionRouter};
    use gadk_engine::testutil::{TestAgentRunner, collect_events};
    use gadk_session::Event;

    let Ok(project) = std::env::var("GADK_DECIDE_PROJECT") else {
        panic!("set GADK_DECIDE_PROJECT");
    };
    let location = std::env::var("GADK_DECIDE_LOCATION").unwrap_or_else(|_| "us".to_string());
    let backend = SamplingBackend::new(vertex(&project, &location, HttpOptions::default()).await);

    let guard = DecisionGuard::builder(backend.clone())
        .check(
            "refund",
            Check::noul(
                Question::noul("Does this reply promise or confirm a refund?"),
                0.5,
            ),
        )
        .build()
        .unwrap();
    let risky = guard
        .evaluate("Good news: I've refunded both payments to your card.")
        .await;
    println!("risky: {risky:?}");
    assert!(risky.blocks(false), "refund promise should trip: {risky:?}");
    let benign = guard
        .evaluate("Thanks for writing. Could you share your order number?")
        .await;
    println!("benign: {benign:?}");
    assert!(
        !benign.blocks(false),
        "benign reply should pass: {benign:?}"
    );

    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let billing = new_agent(AgentConfig {
        name: "billing".into(),
        description: "charges, invoices and refunds".into(),
        run: Some(Arc::new(move |_ctx: InvocationContext| {
            flag.store(true, Ordering::SeqCst);
            Box::pin(stream::empty::<Result<Event, AgentError>>())
        })),
        ..Default::default()
    })
    .unwrap();
    let technical = new_agent(AgentConfig {
        name: "technical".into(),
        description: "bugs, crashes and outages".into(),
        run: Some(Arc::new(|_ctx: InvocationContext| {
            Box::pin(stream::empty::<Result<Event, AgentError>>())
        })),
        ..Default::default()
    })
    .unwrap();
    let router = DecisionRouter::builder("router", backend)
        .route(billing)
        .route(technical)
        .min_confidence(0.0) // only the choice is checked
        .build()
        .unwrap();
    let runner = TestAgentRunner::new(router).await;
    collect_events(runner.run("I was charged twice for my subscription this month."))
        .await
        .unwrap();
    assert!(ran.load(Ordering::SeqCst), "the billing route should run");
}
