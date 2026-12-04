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

//! Rewinding a session: an `LlmAgent` saves the user's favorite color in session state, the
//! user changes it, and `Runner::rewind` rolls the session back to just before that change. The
//! agent then answers from the conversation before the rewind, and the state is what it was.
//!
//! `GOOGLE_CLOUD_PROJECT=<project> cargo run -p gadk --example session_rewind --features gemini`
//!
//! Uses Application Default Credentials for Gemini on Vertex AI (`gemini-3.8-flash`, location
//! `us`) and in-memory session and artifact services.

use std::sync::Arc;

use futures::StreamExt;
use gadk::agent::{Context, RunConfig, ToolError};
use gadk::artifact::InMemoryArtifactService;
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk::engine::tool::{FunctionTool, FunctionToolConfig};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, ROLE_USER};
use gadk::model::Backend;
use gadk::platform::Platform;
use gadk::session::{GetRequest, InMemorySessionService, SessionService};
use serde_json::Value;

const APP_NAME: &str = "session_rewind_example";
const USER_ID: &str = "example_user";
const SESSION_ID: &str = "session_1";

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ColorArgs {
    /// The color the user named, in lower case.
    color: String,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct ColorSaved {
    /// The color now saved.
    saved: String,
}

/// Saves the color in session state under `favorite_color`.
async fn set_favorite_color(ctx: Context, args: ColorArgs) -> Result<ColorSaved, ToolError> {
    ctx.state()
        .set("favorite_color", Value::String(args.color.clone()))
        .map_err(|e| ToolError::Execution(Box::new(e)))?;
    Ok(ColorSaved { saved: args.color })
}

/// Runs one turn, prints the agent's text, and returns the turn's invocation ID.
async fn turn(runner: &Runner, text: &str) -> anyhow::Result<String> {
    println!("User -> {text}");
    let mut events = runner.run(
        USER_ID,
        SESSION_ID,
        Some(Content::from_text(text, ROLE_USER)),
        RunConfig::default(),
        RunOptions::default(),
    );
    let mut invocation_id = String::new();
    while let Some(event) = events.next().await {
        let event = event?;
        if invocation_id.is_empty() {
            invocation_id = event.invocation_id.clone();
        }
        let Some(content) = event.response.content else {
            continue;
        };
        for part in content.parts {
            if !part.text.is_empty() && !part.thought {
                println!("Agent -> {}", part.text.trim());
            }
        }
    }
    Ok(invocation_id)
}

/// Prints the session's `favorite_color`.
async fn print_color(sessions: &InMemorySessionService, when: &str) -> anyhow::Result<()> {
    let session = sessions
        .get(GetRequest {
            app_name: APP_NAME.to_string(),
            user_id: USER_ID.to_string(),
            session_id: SESSION_ID.to_string(),
            ..Default::default()
        })
        .await?;
    let color = session.state().get("favorite_color").unwrap_or(Value::Null);
    println!("[state {when}: favorite_color = {color}]");
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let project = std::env::var("GOOGLE_CLOUD_PROJECT")?;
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
    let tool = FunctionTool::new(
        FunctionToolConfig::new("set_favorite_color", "Saves the user's favorite color."),
        set_favorite_color,
    )?;
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "color_keeper".to_string(),
        model: Some(model),
        description: "Remembers the user's favorite color.".to_string(),
        instruction: "When the user tells you their favorite color, save it with \
                      set_favorite_color, then confirm in one short sentence. Answer questions \
                      from the conversation so far."
            .to_string(),
        tools: vec![tool],
        ..Default::default()
    })?;
    let sessions = Arc::new(InMemorySessionService::new());
    let runner = Runner::new(RunnerConfig {
        app_name: APP_NAME.to_string(),
        agent,
        session_service: sessions.clone(),
        artifact_service: Some(Arc::new(InMemoryArtifactService::new())),
        memory_service: None,
        plugin_config: PluginConfig::default(),
        auto_create_session: true,
        platform: Platform::default(),
        compaction: None,
    })?;

    turn(&runner, "My favorite color is blue.").await?;
    print_color(&sessions, "after turn 1").await?;
    let second = turn(&runner, "Actually, my favorite color is green now.").await?;
    print_color(&sessions, "after turn 2").await?;

    let rewind = runner.rewind(USER_ID, SESSION_ID, &second).await?;
    println!(
        "Rewound to just before invocation {second} (rewind event {}).",
        rewind.id
    );
    print_color(&sessions, "after the rewind").await?;

    turn(&runner, "What is my favorite color?").await?;
    runner.close().await?;
    Ok(())
}
