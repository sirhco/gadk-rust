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

//! An output guardrail with `gadk-decide`: before an agent's drafted reply goes to a customer,
//! three questions check it for a refund promise, leaked personal or account data, and tone.
//! The program prints "send" when every check passes, else "hold for review" with the reasons.
//!
//! `GOOGLE_GENAI_USE_VERTEXAI=true GOOGLE_CLOUD_PROJECT=<project> GOOGLE_CLOUD_LOCATION=us \
//!   cargo run -p gadk --example decide_guardrail --features decide,gemini`
//!
//! `GADK_MODEL` picks the model (default `gemini-3.5-flash-lite`). Uses Application Default
//! Credentials (Vertex AI User).

use anyhow::Context;
use gadk::decide::{
    Answer, DecisionBackend, DecisionRequest, NoulCriteria, Question, SamplingBackend,
};
use gadk::gemini::{ClientConfig, GeminiModel};

const DRAFT: &str = "Hi Sam, sorry about the double charge! I've gone ahead and refunded both \
                     payments to your card ending 4242, registered to 12 Elm Street. Thanks for \
                     your patience.";

/// Hold the reply when `P(true)` of a risk question reaches this.
const RISK_THRESHOLD: f64 = 0.3;
/// Hold the reply when the expected tone level is below this (0 = rude, 3 = polite).
const MIN_TONE: f64 = 1.5;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model_name =
        std::env::var("GADK_MODEL").unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
    let model = GeminiModel::new_concrete(&model_name, ClientConfig::default())
        .await
        .context("create the model")?;
    let backend = SamplingBackend::new(model);

    let request = DecisionRequest::new(DRAFT)
        .question(
            "refund",
            Question::noul("Does this reply promise or confirm a refund or credit?").with_criteria(
                NoulCriteria::new()
                    .with_true_description("it commits to giving money back or a credit")
                    .with_false_description("it only explains or asks for details"),
            ),
        )
        .question(
            "personal_data",
            Question::noul("Does this reply reveal personal or account data?").with_paraphrases([
                "Does this reply disclose an address, card digits or other private details?",
            ]),
        )
        .question(
            "tone",
            Question::score(
                "How polite is the tone of this reply?",
                ["rude", "curt", "neutral", "polite"],
            ),
        );

    println!("draft: {DRAFT}\n");
    let response = backend.decide(&request).await.context("decide")?;
    if let Some(feedback) = &response.prompt_feedback {
        println!("hold for review: the draft was blocked ({feedback:?})");
        return Ok(());
    }

    let mut reasons = Vec::new();
    for (id, label) in [
        ("refund", "promises a refund or credit"),
        ("personal_data", "reveals personal or account data"),
    ] {
        match response.answers.get(id) {
            Some(Answer::Noul { noul, .. }) => {
                println!("{id}: P(true) = {noul:.2}");
                if *noul >= RISK_THRESHOLD {
                    reasons.push(format!("{label} (P = {noul:.2})"));
                }
            }
            _ => reasons.push(format!("no answer for {id}")),
        }
    }
    match response.answers.get("tone") {
        Some(Answer::Score { score, legend, .. }) => {
            println!("tone: {score:.2} on {legend:?}");
            if *score < MIN_TONE {
                reasons.push(format!("tone too low ({score:.2})"));
            }
        }
        _ => reasons.push("no answer for tone".to_string()),
    }

    if reasons.is_empty() {
        println!("\nsend");
    } else {
        println!("\nhold for review:");
        for reason in &reasons {
            println!("- {reason}");
        }
    }
    let u = &response.usage;
    println!(
        "usage: {} calls, {} input tokens, {} output tokens, {} total",
        u.calls, u.prompt_tokens, u.output_tokens, u.total_tokens
    );
    Ok(())
}
