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

//! Live test of session rewind on Firestore with Gemini (ignored by default):
//!
//! ```sh
//! GADK_SESSION_REWIND_LIVE_PROJECT=sirhco-apps cargo test -p gadk \
//!   --features session-firestore,gemini --test session_rewind_live -- --ignored --nocapture
//! ```
//!
//! Uses Application Default Credentials for Firestore (the project's `(default)` database in
//! Native mode) and for Gemini on Vertex AI (`gemini-3.8-flash` at location `us`). Each run
//! writes under its own root `gadk-live/session-rewind-{unix seconds}` and deletes its session
//! afterwards, also when a step fails.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::{FutureExt, StreamExt};
use gadk::agent::{Context, RunConfig, ToolError};
use gadk::engine::llm::LlmAgentConfig;
use gadk::engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk::engine::tool::{FunctionTool, FunctionToolConfig};
use gadk::gemini::{ClientConfig, GeminiModel};
use gadk::genai::{Content, ROLE_USER};
use gadk::model::Backend;
use gadk::platform::Platform;
use gadk::session::{DeleteRequest, GetRequest, ListRequest, SessionService};
use gadk::session_firestore::{FirestoreConfig, FirestoreSessionService};
use serde_json::Value;

const APP_NAME: &str = "session_rewind_live";
const USER_ID: &str = "live_user";
const SESSION_ID: &str = "rewind";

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

async fn set_favorite_color(ctx: Context, args: ColorArgs) -> Result<ColorSaved, ToolError> {
    ctx.state()
        .set("favorite_color", Value::String(args.color.clone()))
        .map_err(|e| ToolError::Execution(Box::new(e)))?;
    Ok(ColorSaved { saved: args.color })
}

/// Runs one turn; returns its invocation ID and the agent's non-thought text.
async fn turn(runner: &Runner, text: &str) -> (String, String) {
    let mut events = runner.run(
        USER_ID,
        SESSION_ID,
        Some(Content::from_text(text, ROLE_USER)),
        RunConfig::default(),
        RunOptions::default(),
    );
    let (mut invocation_id, mut reply) = (String::new(), String::new());
    while let Some(event) = events.next().await {
        let event = event.unwrap();
        if invocation_id.is_empty() {
            invocation_id = event.invocation_id.clone();
        }
        for part in event.response.content.into_iter().flat_map(|c| c.parts) {
            if !part.thought {
                reply.push_str(&part.text);
            }
        }
    }
    eprintln!("{text} -> {reply}");
    (invocation_id, reply)
}

async fn scenario(project: String, sessions: Arc<FirestoreSessionService>) {
    let model = GeminiModel::new(
        "gemini-3.8-flash",
        ClientConfig {
            backend: Some(Backend::VertexAi),
            project: Some(project),
            location: Some("us".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let tool = FunctionTool::new(
        FunctionToolConfig::new("set_favorite_color", "Saves the user's favorite color."),
        set_favorite_color,
    )
    .unwrap();
    let agent = gadk::engine::llm::agent::new(LlmAgentConfig {
        name: "color_keeper".to_string(),
        model: Some(model),
        instruction: "When the user tells you their favorite color, save it with \
                      set_favorite_color, then confirm in one short sentence. Answer questions \
                      from the conversation so far."
            .to_string(),
        tools: vec![tool],
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::new(RunnerConfig {
        app_name: APP_NAME.to_string(),
        agent,
        session_service: sessions.clone(),
        artifact_service: None,
        memory_service: None,
        plugin_config: PluginConfig::default(),
        auto_create_session: true,
        platform: Platform::default(),
        compaction: None,
    })
    .unwrap();

    turn(&runner, "My favorite color is blue.").await;
    let (second, _) = turn(&runner, "Actually, my favorite color is green now.").await;
    let marker = runner.rewind(USER_ID, SESSION_ID, &second).await.unwrap();
    assert_eq!(
        marker.actions.rewind_before_invocation_id.as_deref(),
        Some(second.as_str())
    );
    let (_, reply) = turn(
        &runner,
        "What is my favorite color? Answer with the color only.",
    )
    .await;
    let reply = reply.to_lowercase();
    assert!(
        reply.contains("blue") && !reply.contains("green"),
        "reply: {reply}"
    );
    let session = sessions
        .get(GetRequest {
            app_name: APP_NAME.into(),
            user_id: USER_ID.into(),
            session_id: SESSION_ID.into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        session.state().get("favorite_color").unwrap(),
        Value::String("blue".into())
    );
    runner.close().await.unwrap();
}

#[tokio::test]
#[ignore = "needs GADK_SESSION_REWIND_LIVE_PROJECT (real project, ADC); run with -- --ignored"]
async fn rewind_on_firestore_with_gemini() {
    let project = std::env::var("GADK_SESSION_REWIND_LIVE_PROJECT")
        .expect("set GADK_SESSION_REWIND_LIVE_PROJECT to a real Google Cloud project");
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let root = format!("gadk-live/session-rewind-{secs}");
    eprintln!("root {root}");
    let sessions = Arc::new(
        FirestoreSessionService::new(FirestoreConfig {
            project: project.clone(),
            database: "(default)".into(),
            root: Some(root.clone()),
            ..FirestoreConfig::default()
        })
        .unwrap(),
    );
    let outcome = AssertUnwindSafe(scenario(project, sessions.clone()))
        .catch_unwind()
        .await;
    // The tool writes only session-scoped state, so the session and its events are everything
    // the run stored under `root`.
    let deleted = sessions
        .delete(DeleteRequest {
            app_name: APP_NAME.into(),
            user_id: USER_ID.into(),
            session_id: SESSION_ID.into(),
        })
        .await;
    let left = sessions
        .list(ListRequest {
            app_name: APP_NAME.into(),
            user_id: USER_ID.into(),
        })
        .await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    deleted.unwrap();
    assert!(left.unwrap().is_empty(), "sessions left under {root}");
}
