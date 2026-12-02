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

//! An agent that plans before it answers: `PlanReActPlanner` asks the model to plan, call tools
//! and reason in tagged sections, and only the final answer is returned (the plan stays in the
//! session as thought parts, which the console does not print). In streaming mode the plan may
//! appear while it streams, then the answer prints on its own.
//!
//! Run with `GOOGLE_CLOUD_PROJECT=<project> cargo run -p gadk --example planner
//! --features gemini,launcher`, then ask "Is it warmer in Paris or Rome today?". Uses
//! Application Default Credentials for Gemini on Vertex AI (location `us`).

use std::sync::Arc;

use gadk::agent::{Context, SingleLoader, ToolError};
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::planner::PlanReActPlanner;
use gadk::engine::tool::{FunctionTool, FunctionToolConfig};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::launcher::golog::Logger;
use gadk::launcher::{CancellationToken, Config, Launcher, console};
use gadk::model::Backend;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Arguments of the `get_weather` tool.
#[derive(Deserialize, JsonSchema)]
struct WeatherArgs {
    /// The city to report the weather for.
    city: String,
}

/// Result of the `get_weather` tool.
#[derive(Serialize, JsonSchema)]
struct WeatherReport {
    city: String,
    temperature_celsius: i32,
}

/// A canned weather service, so the example needs no second API.
async fn get_weather(_ctx: Context, args: WeatherArgs) -> Result<WeatherReport, ToolError> {
    let temperature_celsius = match args.city.to_lowercase().as_str() {
        "paris" => 14,
        "rome" => 19,
        _ => 21,
    };
    Ok(WeatherReport {
        city: args.city,
        temperature_celsius,
    })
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
    let weather = FunctionTool::new(
        FunctionToolConfig::new("get_weather", "Returns today's temperature for a city."),
        get_weather,
    )?;
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "weather_planner".to_string(),
        model: Some(model),
        description: "Answers weather questions by planning first.".to_string(),
        instruction: "Answer weather questions with the get_weather tool.".to_string(),
        tools: vec![weather],
        planner: Some(Arc::new(PlanReActPlanner::new())),
        ..Default::default()
    })?;

    let config = Config::new(Arc::new(SingleLoader::new(agent)));
    let mut l = console::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = l.execute(CancellationToken::new(), config, args).await {
        Logger::stderr().print(&format!("Run failed: {e}\n\n{}", l.command_line_syntax()));
        std::process::exit(1);
    }
    Ok(())
}
