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

//! Support-ticket triage with `gadk-decide`: three questions about one ticket, answered with
//! probabilities by sampling Gemini on Vertex AI. The ticket goes to a team automatically when
//! the team answer is confident enough, else to a person.
//!
//! `GOOGLE_GENAI_USE_VERTEXAI=true GOOGLE_CLOUD_PROJECT=<project> GOOGLE_CLOUD_LOCATION=us \
//!   cargo run -p gadk --example decide_triage --features decide,gemini`
//!
//! `GADK_MODEL` picks the model (default `gemini-3.5-flash-lite`). Uses Application Default
//! Credentials (Vertex AI User).

use anyhow::Context;
use gadk::decide::{Answer, DecisionBackend, DecisionRequest, Question, SamplingBackend};
use gadk::gemini::{ClientConfig, GeminiModel};

const TICKET: &str = "Hi, I was charged twice for my subscription this month and nobody has \
                      answered my emails for a week. Please fix this.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model_name =
        std::env::var("GADK_MODEL").unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
    let model = GeminiModel::new_concrete(&model_name, ClientConfig::default())
        .await
        .context("create the model")?;
    let backend = SamplingBackend::new(model);

    let request = DecisionRequest::new(TICKET)
        .question(
            "urgent",
            Question::noul("Does this ticket need action today?"),
        )
        .question(
            "team",
            Question::choice(
                "Which team should handle this ticket?",
                [
                    ("billing", "payments, charges, refunds and invoices"),
                    ("technical", "bugs, errors and outages"),
                    ("account", "login, profile and account settings"),
                ],
            ),
        )
        .question(
            "frustration",
            Question::score(
                "How frustrated is the customer?",
                ["calm", "mildly annoyed", "annoyed", "frustrated", "furious"],
            ),
        );

    let response = backend.decide(&request).await.context("decide")?;
    if let Some(feedback) = &response.prompt_feedback {
        println!("the ticket was blocked: {feedback:?}");
        return Ok(());
    }
    for (id, answer) in &response.answers {
        match answer {
            Answer::Noul {
                noul, confidence, ..
            } => {
                println!("{id}: P(true) = {noul:.2} (confidence {confidence:.2})")
            }
            Answer::Choice {
                choice,
                probabilities,
                confidence,
                ..
            } => {
                println!("{id}: {choice} (confidence {confidence:.2}) {probabilities:?}")
            }
            Answer::Score {
                score,
                probabilities,
                confidence,
                ..
            } => {
                println!("{id}: {score:.2} (confidence {confidence:.2}) {probabilities:?}")
            }
            other => println!("{id}: {other:?}"),
        }
    }
    let team_confidence = response
        .answers
        .get("team")
        .and_then(Answer::confidence)
        .unwrap_or(0.0);
    println!(
        "{}",
        if team_confidence >= 0.8 {
            "auto-route"
        } else {
            "human review"
        }
    );
    let u = &response.usage;
    println!(
        "usage: {} calls, {} input tokens, {} output tokens, {} total",
        u.calls, u.prompt_tokens, u.output_tokens, u.total_tokens
    );
    Ok(())
}
