// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! Live sequential agents: an idea generator hands over to a story teller when it calls the
//! `task_completed` tool that `SequentialAgent::run_live` injects.
//!
//! Gemini API: `GADK_MODEL=<model> GOOGLE_API_KEY=... cargo run -p gadk --example bidi_sequential`
//!
//! Vertex AI: `GADK_MODEL=<model> GOOGLE_GENAI_USE_VERTEXAI=true GOOGLE_CLOUD_PROJECT=...
//! GOOGLE_CLOUD_LOCATION=<location> cargo run -p gadk --example bidi_sequential`
//!
//! `GADK_MODEL` is required (there is no default) and must name a model that supports the Live
//! API. Which models the Live API serves differs by location (not every model works at `us`), so
//! choose the location together with the model. `gemini-3.8-flash` is not supported for Live.
//!
//! Exit status: 0 when the session ends after stdin is closed; 1 when the session or a send
//! fails (the error, for example the server refusing the model, is printed to stderr); 2 when
//! `GADK_MODEL` is unset or empty.

use std::io::BufRead;

use futures::StreamExt;
use gadk::agent::{AgentConfig, AgentError, LiveRequest, LiveRunConfig};
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{RunOptions, Runner};
use gadk::engine::sequential_agent::{self, SequentialAgentConfig};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{AudioTranscriptionConfig, Content, Modality, ROLE_USER};
use gadk::session::Event;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model_name = live_model_name();
    let model = GeminiModel::new(&model_name, ClientConfig::default()).await?;

    // No Google Search tool is configured: gadk has no Google Search tool yet.
    let idea_generator = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "idea_generator".to_string(),
        description: "Brainstorms creative story ideas with the user.".to_string(),
        model: Some(model.clone()),
        instruction: "You are the Idea Generator. Ask the user for a topic they are \
                      interested in, and brainstorm 3 creative story ideas for them. \
                      Discuss the options and help them choose their favorite idea. \
                      Once the user confirms their choice, call the task_completed \
                      function so the Story Teller agent can take over to narrate the \
                      story."
            .to_string(),
        ..Default::default()
    })?;
    let story_teller = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "story_teller".to_string(),
        description: "Narrates an engaging story based on the chosen idea.".to_string(),
        model: Some(model),
        instruction: "You are the Story Teller. The previous agent has just finalized \
                      a story idea with the user. Greet the user, ask them to remind \
                      you of the chosen idea, and then narrate an exciting, highly \
                      engaging short story about it using your voice."
            .to_string(),
        ..Default::default()
    })?;
    let seq_agent = sequential_agent::new(SequentialAgentConfig {
        agent: AgentConfig {
            name: "bidi-demo".to_string(),
            sub_agents: vec![idea_generator, story_teller],
            ..Default::default()
        },
    })?;

    let runner = Runner::in_memory("bidi-demo", seq_agent)?;
    drive(&runner).await
}

/// The model from `GADK_MODEL`; exits with status 2 when it is unset or empty.
fn live_model_name() -> String {
    match std::env::var("GADK_MODEL") {
        Ok(name) if !name.trim().is_empty() => name,
        _ => {
            eprintln!(
                "GADK_MODEL is not set: set it to a model that supports the Live API in your \
                 location (GOOGLE_CLOUD_LOCATION on Vertex AI)"
            );
            std::process::exit(2);
        }
    }
}

/// Runs one live session. A sender task turns stdin lines into user turns, so this loop keeps
/// reading events while a send is in flight; closing stdin closes the session. An error from the
/// event stream or from a send is printed to stderr and exits with status 1; the function
/// returns when the event stream ends.
async fn drive(runner: &Runner) -> anyhow::Result<()> {
    let cfg = LiveRunConfig {
        response_modalities: vec![Modality::Audio],
        output_audio_transcription: Some(AudioTranscriptionConfig::default()),
        ..Default::default()
    };
    let (session, mut events) = runner
        .run_live("user", "bidi-session", cfg, RunOptions::default())
        .await?;

    let (tx, mut lines) = tokio::sync::mpsc::channel::<String>(8);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });

    // Awaiting a send in the event loop would stop it reading events, and a failed session
    // reports its error on the event stream: the sends run on their own task.
    let (err_tx, mut send_errors) = tokio::sync::mpsc::channel::<AgentError>(1);
    let sender = session.clone();
    tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            let req = LiveRequest {
                content: Some(Content::from_text(line, ROLE_USER)),
                ..Default::default()
            };
            if let Err(e) = sender.send(req).await {
                let _ = err_tx.send(e).await;
                return;
            }
        }
        // stdin is closed: end the session; the event stream then ends.
        if let Err(e) = sender.close().await {
            let _ = err_tx.send(e).await;
        }
    });

    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(event)) => print_event(&event),
                Some(Err(e)) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
                None => return Ok(()),
            },
            Some(e) = send_errors.recv() => {
                eprintln!("send failed: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn print_event(event: &Event) {
    if let Some(t) = &event.response.output_transcription {
        println!("[{}] (transcript) {}", event.author, t.text);
    }
    for part in event.response.content.iter().flat_map(|c| &c.parts) {
        if !part.text.is_empty() {
            println!("[{}] {}", event.author, part.text);
        }
        if let Some(fc) = &part.function_call {
            println!(
                "[{}] call {}({})",
                event.author,
                fc.name,
                serde_json::Value::Object(fc.args.clone())
            );
        }
        if let Some(fr) = &part.function_response {
            println!(
                "[{}] response {}({})",
                event.author,
                fr.name,
                serde_json::Value::Object(fr.response.clone())
            );
        }
    }
}
