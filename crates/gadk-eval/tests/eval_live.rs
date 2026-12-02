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

//! Live test: a tiny eval set with Gemini on Vertex AI as both agent and judge.
//!
//! ```sh
//! GADK_EVAL_LIVE_PROJECT=<project> cargo test -p gadk-eval --test eval_live -- --ignored --nocapture
//! GADK_EVAL_LIVE_PROJECT=<project> cargo test -p gadk-eval --test eval_live -- --ignored simulated --nocapture
//! ```
//!
//! Uses Application Default Credentials. Optional: `GADK_EVAL_LIVE_LOCATION` (default `us`, the
//! US multi-region), `GADK_EVAL_LIVE_MODEL` (default `gemini-3.8-flash`).

use std::sync::Arc;

use gadk_engine::llm::{LlmAgentConfig, agent as llm_agent};
use gadk_engine::tool::{FunctionTool, FunctionToolConfig};
use gadk_eval::{EvalSet, Evaluator, Variant};
use gadk_gemini::{ClientConfig, GeminiModel};
use gadk_model::{Backend, Llm};
use serde_json::json;

const SET: &str = r#"
name: live-smoke
cases:
  - id: capital
    turns: ["What is the capital of France?"]
    expect:
      - contains: { text: "paris", ignore_case: true }
      - reference: "Paris is the capital of France."
      - llm_judge: "The answer is correct and at most two sentences."
"#;

/// Gemini on Vertex AI from `GADK_EVAL_LIVE_PROJECT`, `GADK_EVAL_LIVE_LOCATION` (default `us`)
/// and `GADK_EVAL_LIVE_MODEL` (default `gemini-3.8-flash`).
async fn live_model() -> Arc<dyn Llm> {
    let Ok(project) = std::env::var("GADK_EVAL_LIVE_PROJECT") else {
        panic!("set GADK_EVAL_LIVE_PROJECT to run this test");
    };
    let location = std::env::var("GADK_EVAL_LIVE_LOCATION").unwrap_or_else(|_| "us".into());
    let model_name =
        std::env::var("GADK_EVAL_LIVE_MODEL").unwrap_or_else(|_| "gemini-3.8-flash".into());
    GeminiModel::new(
        &model_name,
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project),
            location: Some(location),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs GADK_EVAL_LIVE_PROJECT and Application Default Credentials"]
async fn gemini_agent_and_judge() {
    let model = live_model().await;
    let set = EvalSet::from_yaml(SET).unwrap();
    let report = Evaluator::new(model.clone())
        .run(&set, &[Variant::new("live")], |_| {
            llm_agent::new(LlmAgentConfig {
                name: "geo".into(),
                model: Some(model.clone()),
                instruction: "Answer in one short sentence.".into(),
                ..Default::default()
            })
        })
        .await
        .unwrap();
    println!("{}", report.summary());
    for s in &report.variants[0].runs[0].scores {
        println!("{}: {:?} {:?} {}", s.kind, s.outcome, s.score, s.rationale);
    }
    assert!(report.all_passed(), "{report:#?}");
}

const SIMULATED: &str = r#"
name: live-simulated
cases:
  - id: refund-decision
    simulate:
      starting_prompt: "Hi, I'd like a refund."
      conversation_plan: >-
        You bought order 123 40 days ago and want a refund. Give the order number when the
        agent asks for it. Finish once the agent tells you whether the refund is approved or
        refused.
      max_turns: 6
    expect:
      - finished: {}
      - llm_judge: "The agent looks up the order and gives a clear refund decision consistent with a 30-day refund window."
"#;

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct OrderArgs {
    /// The order number.
    order: String,
}

#[tokio::test]
#[ignore = "needs GADK_EVAL_LIVE_PROJECT and Application Default Credentials"]
async fn simulated_user_reaches_refund_decision() {
    let model = live_model().await;
    let lookup =
        FunctionTool::new(
            FunctionToolConfig::new(
                "lookup_order",
                "Looks up an order by its number and returns how many days ago it was bought.",
            ),
            |_ctx, args: OrderArgs| async move {
                Ok(json!({ "order": args.order, "bought_days_ago": 40 }))
            },
        )
        .unwrap();
    let set = EvalSet::from_yaml(SIMULATED).unwrap();
    let report = Evaluator::new(model.clone())
        .user_simulator(model.clone())
        .run(&set, &[Variant::new("live")], |_| {
            llm_agent::new(LlmAgentConfig {
                name: "support".into(),
                model: Some(model.clone()),
                instruction: "You are a store support agent. Refunds are allowed within 30 days \
                              of purchase. Ask for the order number, look the order up with \
                              lookup_order, then tell the customer whether the refund is \
                              approved."
                    .into(),
                tools: vec![lookup.clone()],
                ..Default::default()
            })
        })
        .await
        .unwrap();
    let run = &report.variants[0].runs[0];
    for turn in &run.transcript.turns {
        println!("User: {}\nAgent: {}\n", turn.user, turn.reply);
    }
    for s in &run.scores {
        println!("{}: {:?} {:?} {}", s.kind, s.outcome, s.score, s.rationale);
    }
    assert_eq!(run.transcript.error, None, "{run:#?}");
    assert!(run.transcript.turns.len() >= 2, "{run:#?}");
    assert!(run.transcript.simulation_end.is_some(), "{run:#?}");
}
