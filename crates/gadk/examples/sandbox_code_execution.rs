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

//! An agent that runs the code the model writes in a Vertex AI Agent Engine code-execution
//! sandbox (`execute_code`). The first call in a session creates a sandbox, which can take a few
//! minutes; it expires after its TTL (1 hour here). Files the code writes are saved as
//! artifacts, and files the model names under `input_files` are read from artifacts.
//!
//! Needs `GOOGLE_CLOUD_PROJECT` (for the model) and `GADK_SANDBOX_ENGINE`, the resource name of
//! an Agent Engine (`projects/{project}/locations/{location}/reasoningEngines/{id}`) in a region
//! where Agent Engine code execution is available, such as `us-central1`. Run with
//! `cargo run -p gadk --example sandbox_code_execution --features vertexai,gemini,launcher`, then
//! ask "write the first 20 Fibonacci numbers to a CSV file and show me the sum". Uses
//! Application Default Credentials; the model runs on Vertex AI (location `us`).

use std::sync::Arc;
use std::time::Duration;

use gadk::agent::SingleLoader;
use gadk::artifact::InMemoryArtifactService;
use gadk::engine::llm::LlmAgentConfig;
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::launcher::golog::Logger;
use gadk::launcher::{CancellationToken, Config, Launcher, console};
use gadk::model::Backend;
use gadk::vertexai::sandbox::{SandboxCodeExecution, SandboxOptions, SandboxSpec, SandboxTarget};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let engine = std::env::var("GADK_SANDBOX_ENGINE").unwrap_or_default();
    if engine.is_empty() {
        eprintln!(
            "set GADK_SANDBOX_ENGINE to an Agent Engine (projects/{{project}}/locations/{{location}}/reasoningEngines/{{id}})"
        );
        std::process::exit(2);
    }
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
    let tool = SandboxCodeExecution::new(
        SandboxTarget::engine(
            engine,
            SandboxSpec::new().with_ttl(Duration::from_secs(3600)),
        ),
        SandboxOptions::default(),
    )
    .map_err(anyhow::Error::from_boxed)?;
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "sandbox_code_agent".to_string(),
        model: Some(model),
        description: "Answers questions by writing and running Python code in a sandbox."
            .to_string(),
        instruction: "Answer by writing and running Python code with the execute_code tool. Files listed under input_files are in the working directory. Show the result plainly."
            .to_string(),
        tools: vec![Arc::new(tool)],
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
