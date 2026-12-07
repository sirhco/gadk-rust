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

//! An agent that lists records of one Integration Connectors entity through the project's
//! `ExecuteConnection` Application Integration integration.
//!
//! `GADK_MODEL=gemini-3.8-flash GADK_CONNECTOR=my-project/us-central1/my-connection/Issues \
//! cargo run -p gadk --example integration_connectors --features gemini,openapi`
//!
//! Uses Application Default Credentials for the connector and for Gemini on Vertex AI (location
//! `us`, in the connection's project). The connection and the `ExecuteConnection` integration
//! must already exist; see the gadk-openapi README. Without both variables the example prints
//! what to set and exits 0.

use std::sync::Arc;

use futures::StreamExt;
use gadk::agent::RunConfig;
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{RunOptions, Runner};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, ROLE_USER};
use gadk::model::Backend;
use gadk::openapi::{ConnectorConfig, ConnectorToolset, OpenApiConfig};
use serde_json::Value;

const USAGE: &str = "set GADK_MODEL (for example gemini-3.8-flash) and \
                     GADK_CONNECTOR=project/location/connection/entity";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model_name = std::env::var("GADK_MODEL").unwrap_or_default();
    let connector = std::env::var("GADK_CONNECTOR").unwrap_or_default();
    if model_name.trim().is_empty() {
        println!("{USAGE}");
        return Ok(());
    }
    let parts: Vec<&str> = connector.split('/').collect();
    let [project, location, connection, entity] = parts[..] else {
        println!("{USAGE}");
        return Ok(());
    };

    let toolset = ConnectorToolset::fetch(
        ConnectorConfig::new(project, location, connection)
            .entity_operations(entity, &["LIST", "GET"]),
        OpenApiConfig::new(),
    )
    .await?;
    let model = GeminiModel::new(
        model_name.trim(),
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project.to_string()),
            location: Some("us".to_string()),
            ..Default::default()
        },
    )
    .await?;
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "connector_agent".to_string(),
        model: Some(model),
        description: "Answers questions about records of one connector entity.".to_string(),
        instruction: format!(
            "Answer questions about {entity} records with the list and get tools. Ask for at \
             most 5 records at a time."
        ),
        toolsets: vec![Arc::new(toolset)],
        ..Default::default()
    })?;

    let runner = Runner::in_memory("integration_connectors_example", agent)?;
    let msg = Content::from_text(format!("List a few {entity} records."), ROLE_USER);
    let mut events = runner.run(
        "user",
        "session-1",
        Some(msg),
        RunConfig::default(),
        RunOptions::default(),
    );
    while let Some(event) = events.next().await {
        let event = event?;
        let parts = event.response.content.iter().flat_map(|c| c.parts.iter());
        for part in parts {
            if let Some(call) = &part.function_call {
                let args = Value::Object(call.args.clone());
                println!("[{}] tool call: {}({args})", event.author, call.name);
            } else if let Some(resp) = &part.function_response {
                let result = Value::Object(resp.response.clone());
                println!("[{}] tool result: {} -> {result}", event.author, resp.name);
            } else if !part.thought && !part.text.is_empty() {
                println!("[{}] {}", event.author, part.text);
            }
        }
    }
    runner.close().await?;
    Ok(())
}
