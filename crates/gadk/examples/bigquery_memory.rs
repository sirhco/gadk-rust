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

//! An agent whose long-term memory lives in BigQuery through `gadk-memory-bigquery`. It stores a
//! short conversation about a trip in the memory table (the events have fixed IDs, so running
//! the example again adds nothing), then asks the agent one question about it; the
//! `preload_memory` and `load_memory` tools search the table with `VECTOR_SEARCH`.
//!
//! `GOOGLE_CLOUD_PROJECT=<project> GADK_MEMORY_BQ_TABLE=<project.dataset.table> cargo run -p gadk \
//!   --example bigquery_memory --features memory-bigquery,gemini`
//!
//! The dataset must exist; the table is created when missing. Uses Application Default
//! Credentials for BigQuery (BigQuery Data Editor on the dataset, BigQuery Job User) and for
//! Vertex AI (Vertex AI User): Gemini at location `us`, and the `gemini-embedding-001`
//! embeddings at `us-central1` (`GOOGLE_CLOUD_EMBEDDING_LOCATION` overrides it).
//! `GADK_MEMORY_BQ_LOCATION` sets the BigQuery job location, such as `US`.

use std::sync::Arc;

use anyhow::Context;
use futures::StreamExt;
use gadk::agent::RunConfig;
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, ROLE_USER};
use gadk::memory::{AddEventsRequest, add_events_to_memory};
use gadk::memory_bigquery::{
    BigQueryMemoryConfig, BigQueryMemoryService, EmbeddingSource, VertexEmbedder,
};
use gadk::model::Backend;
use gadk::platform::Platform;
use gadk::session::{Event, InMemorySessionService};

const APP_NAME: &str = "bigquery_memory_example";
const USER_ID: &str = "example_user";

/// The remembered conversation: event ID, author and text.
const HISTORY: [(&str, &str, &str); 4] = [
    (
        "trip-0",
        "user",
        "I just got back from Tokyo, where I visited the Senso-ji temple in Asakusa.",
    ),
    (
        "trip-1",
        "model",
        "Senso-ji is Tokyo's oldest temple. What else did you do on the trip?",
    ),
    (
        "trip-2",
        "user",
        "I ate ramen in Shinjuku and saw Mount Fuji from the Tokyo Skytree.",
    ),
    (
        "trip-3",
        "model",
        "Seeing Mount Fuji from the Skytree on a clear day is unforgettable!",
    ),
];

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let project = std::env::var("GOOGLE_CLOUD_PROJECT").context("set GOOGLE_CLOUD_PROJECT")?;
    let table = std::env::var("GADK_MEMORY_BQ_TABLE")
        .context("set GADK_MEMORY_BQ_TABLE to project.dataset.table")?;
    let embedding_location = std::env::var("GOOGLE_CLOUD_EMBEDDING_LOCATION")
        .unwrap_or_else(|_| "us-central1".to_string());

    let embedder = VertexEmbedder::new(project.clone(), embedding_location);
    let mut config =
        BigQueryMemoryConfig::new(table.clone(), EmbeddingSource::Embedder(Arc::new(embedder)));
    if let Ok(location) = std::env::var("GADK_MEMORY_BQ_LOCATION") {
        config = config.with_location(location);
    }
    let memory = Arc::new(BigQueryMemoryService::new(config)?);
    memory.ensure_table().await?;

    let events = HISTORY
        .iter()
        .map(|&(id, author, text)| {
            let mut event = Event {
                id: id.to_string(),
                author: author.to_string(),
                ..Default::default()
            };
            event.response.content = Some(Content::from_text(text, author));
            event
        })
        .collect();
    add_events_to_memory(
        &*memory,
        AddEventsRequest {
            app_name: APP_NAME.to_string(),
            user_id: USER_ID.to_string(),
            session_id: "previous_trip".to_string(),
            events,
            ..Default::default()
        },
    )
    .await?;
    println!("Memory table {table} holds the conversation about the trip.");

    let model = GeminiModel::new(
        "gemini-3.8-flash",
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project),
            location: Some("us".to_string()),
            ..Default::default()
        },
    )
    .await?;
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "memory_assistant".to_string(),
        model: Some(model),
        description: "An assistant that recalls earlier conversations.".to_string(),
        instruction: "You are a helpful assistant with access to memory. Relevant memory may be \
            preloaded for each request; if it is not enough, use the load_memory tool. Use what \
            you find to answer."
            .to_string(),
        tools: vec![
            gadk::tools::preload_memory::new(),
            gadk::tools::load_memory::new(),
        ],
        ..Default::default()
    })?;
    let runner = Runner::new(RunnerConfig {
        app_name: APP_NAME.to_string(),
        agent,
        session_service: Arc::new(InMemorySessionService::new()),
        artifact_service: None,
        memory_service: Some(memory),
        plugin_config: PluginConfig::default(),
        auto_create_session: true,
        platform: Platform::default(),
        compaction: None,
    })?;

    let question = "What do you remember about my trip?";
    println!("User -> {question}");
    let mut events = runner.run(
        USER_ID,
        "session_1",
        Some(Content::from_text(question, ROLE_USER)),
        RunConfig::default(),
        RunOptions::default(),
    );
    while let Some(event) = events.next().await {
        let Some(content) = event?.response.content else {
            continue;
        };
        for part in content.parts {
            if !part.text.is_empty() && !part.thought {
                println!("Agent -> {}", part.text.trim());
            }
        }
    }
    runner.close().await?;
    Ok(())
}
