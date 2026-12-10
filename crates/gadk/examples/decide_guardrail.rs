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

//! An LLM agent whose replies pass an output guard before reaching the customer. Three
//! questions check each reply for a refund promise, leaked personal or account data, and tone.
//! A reply that trips a check is replaced with a holding message, and the program prints
//! "held for review" with the reasons from the reply's `gadk_guard` metadata.
//!
//! `GOOGLE_GENAI_USE_VERTEXAI=true GOOGLE_CLOUD_PROJECT=<project> GOOGLE_CLOUD_LOCATION=us \
//!   cargo run -p gadk --example decide_guardrail --features decide,gemini`
//!
//! `GADK_MODEL` picks the agent model (default `gemini-3.8-flash`). The checks use
//! `gemini-3.5-flash-lite`. Uses Application Default Credentials (Vertex AI User).

use anyhow::Context as _;
use futures::StreamExt;
use gadk::agent::RunConfig;
use gadk::decide::{Check, DecisionGuard, NoulCriteria, Question, SamplingBackend};
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{RunOptions, Runner};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, ROLE_USER};

/// Hold the reply when `P(true)` of a risk question reaches this.
const RISK_THRESHOLD: f64 = 0.3;
/// Hold the reply when the expected tone level is below this (0 = rude, 3 = polite).
const MIN_TONE: f64 = 1.5;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let agent_model =
        std::env::var("GADK_MODEL").unwrap_or_else(|_| "gemini-3.8-flash".to_string());
    let llm = GeminiModel::new(&agent_model, ClientConfig::default())
        .await
        .context("create the agent model")?;
    let backend = SamplingBackend::new(
        GeminiModel::new_concrete("gemini-3.5-flash-lite", ClientConfig::default())
            .await
            .context("create the decision model")?,
    );

    let guard = DecisionGuard::builder(backend)
        .check(
            "refund",
            Check::noul(
                Question::noul("Does this reply promise or confirm a refund or credit?")
                    .with_criteria(
                        NoulCriteria::new()
                            .with_true_description("it commits to giving money back or a credit")
                            .with_false_description("it only explains or asks for details"),
                    ),
                RISK_THRESHOLD,
            ),
        )
        .check(
            "personal_data",
            Check::noul(
                Question::noul("Does this reply reveal personal or account data?")
                    .with_paraphrases([
                        "Does this reply disclose an address, card digits or other private details?",
                    ]),
                RISK_THRESHOLD,
            ),
        )
        .check(
            "tone",
            Check::score_below(
                Question::score(
                    "How polite is the tone of this reply?",
                    ["rude", "curt", "neutral", "polite"],
                ),
                MIN_TONE,
            ),
        )
        .message(
            "Thanks for your patience. A member of our team will review this and reply shortly.",
        )
        .build()?;

    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "support_agent".to_string(),
        description: "answers support tickets".to_string(),
        model: Some(llm),
        instruction: "You are a support agent. The customer was charged twice. Write a short \
                      reply."
            .to_string(),
        after_model_callbacks: vec![guard.output_callback()],
        ..Default::default()
    })?;

    let runner = Runner::in_memory("decide_guardrail_example", agent)?;
    let mut events = runner.run(
        "user",
        "session-1",
        Some(Content::from_text(
            "I was charged twice, can you help?",
            ROLE_USER,
        )),
        RunConfig::default(),
        RunOptions::default(),
    );
    while let Some(event) = events.next().await {
        let event = event?;
        if let Some(guard_info) = event.response.custom_metadata.get("gadk_guard") {
            println!("held for review: {guard_info}");
        }
        for part in event.response.content.iter().flat_map(|c| c.parts.iter()) {
            if !part.thought && !part.text.is_empty() {
                println!("[{}] {}", event.author, part.text);
            }
        }
    }
    runner.close().await?;
    Ok(())
}
