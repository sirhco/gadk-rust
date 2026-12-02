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

//! An agent that answers with Gemini's built-in code execution: the model writes and runs
//! Python inside Gemini. Files the code produces (a chart, for example) are saved as artifacts,
//! and the reply notes `Saved as artifact: <name>.`.
//!
//! Run with `GOOGLE_CLOUD_PROJECT=<project> cargo run -p gadk --example code_execution
//! --features gemini,launcher`, then ask "what is the sum of the first 50 primes?" or
//! "plot y = x^2 for x from 0 to 10". Uses Application Default Credentials for Gemini on
//! Vertex AI (location `us`).

use std::sync::Arc;

use gadk::agent::SingleLoader;
use gadk::artifact::InMemoryArtifactService;
use gadk::engine::llm::LlmAgentConfig;
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::launcher::golog::Logger;
use gadk::launcher::{CancellationToken, Config, Launcher, console};
use gadk::model::Backend;
use gadk::tools::gemini::CodeExecution;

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
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "code_agent".to_string(),
        model: Some(model),
        description: "Answers questions by writing and running Python code.".to_string(),
        instruction: "Answer by writing and running Python code. Show the result plainly."
            .to_string(),
        tools: vec![Arc::new(CodeExecution)],
        ..Default::default()
    })?;

    let mut config = Config::new(Arc::new(SingleLoader::new(agent)));
    config.artifact_service = Some(Arc::new(InMemoryArtifactService::new()));
    let mut l = console::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = l.execute(CancellationToken::new(), config, args).await {
        Logger::stderr().print(&format!("Run failed: {e}\n\n{}", l.command_line_syntax()));
        std::process::exit(1);
    }
    Ok(())
}
