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

//! Routes a support ticket to a billing or technical agent with a decision, or to a person when
//! the pick is not confident enough.
//!
//! `GOOGLE_GENAI_USE_VERTEXAI=true GOOGLE_CLOUD_PROJECT=<project> GOOGLE_CLOUD_LOCATION=us \
//!   cargo run -p gadk --example decide_router --features decide,gemini`
//!
//! `GADK_MODEL` picks the agents' model (default `gemini-3.8-flash`). `GADK_DECIDE_MODEL`
//! picks the routing decision's model (default `gemini-3.5-flash-lite`). Uses Application Default
//! Credentials (Vertex AI User).

use std::sync::Arc;

use anyhow::Context as _;
use futures::{StreamExt, stream};
use gadk::agent::{AgentConfig, AgentError, InvocationContext, RunConfig, new_agent};
use gadk::decide::{DecisionRouter, SamplingBackend};
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{RunOptions, Runner};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, ROLE_MODEL, ROLE_USER};
use gadk::session::Event;

const TICKET: &str = "I was charged twice for my subscription this month. Please fix it.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let agent_model =
        std::env::var("GADK_MODEL").unwrap_or_else(|_| "gemini-3.8-flash".to_string());
    let decide_model =
        std::env::var("GADK_DECIDE_MODEL").unwrap_or_else(|_| "gemini-3.5-flash-lite".to_string());
    let llm = GeminiModel::new(&agent_model, ClientConfig::default())
        .await
        .context("create the agent model")?;
    let backend = SamplingBackend::new(
        GeminiModel::new_concrete(&decide_model, ClientConfig::default())
            .await
            .context("create the decision model")?,
    );

    let billing = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "billing".to_string(),
        description: "charges, invoices and refunds".to_string(),
        model: Some(llm.clone()),
        instruction: "You handle billing tickets. Reply in two sentences.".to_string(),
        ..Default::default()
    })?;
    let technical = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "technical".to_string(),
        description: "bugs, crashes and outages".to_string(),
        model: Some(llm),
        instruction: "You handle technical tickets. Reply in two sentences.".to_string(),
        ..Default::default()
    })?;
    let human_review = new_agent(AgentConfig {
        name: "human_review".to_string(),
        description: "a person reviews the ticket".to_string(),
        run: Some(Arc::new(|ctx: InvocationContext| {
            let mut ev = Event::new(ctx.platform(), ctx.invocation_id());
            ev.response.content = Some(Content::from_text(
                "Thanks, a person from our team will reply shortly.",
                ROLE_MODEL,
            ));
            Box::pin(stream::once(async move { Ok::<Event, AgentError>(ev) }))
        })),
        ..Default::default()
    })?;

    let router = DecisionRouter::builder("support_router", backend)
        .description("routes support tickets")
        .route(billing)
        .route(technical)
        .fallback(human_review)
        .build()?;

    let runner = Runner::in_memory("decide_router_example", router)?;
    println!("ticket: {TICKET}\n");
    let mut events = runner.run(
        "user",
        "session-1",
        Some(Content::from_text(TICKET, ROLE_USER)),
        RunConfig::default(),
        RunOptions::default(),
    );
    while let Some(event) = events.next().await {
        let event = event?;
        for part in event.response.content.iter().flat_map(|c| c.parts.iter()) {
            if !part.thought && !part.text.is_empty() {
                println!("[{}] {}", event.author, part.text);
            }
        }
    }
    runner.close().await?;
    Ok(())
}
