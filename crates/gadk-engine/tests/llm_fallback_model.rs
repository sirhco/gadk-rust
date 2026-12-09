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

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! An agent whose model is a `FallbackLlm` answers from the backup when the primary fails.

use std::sync::Arc;

use futures::StreamExt;
use gadk_agent::{AgentError, RunConfig};
use gadk_engine::llm::LlmAgentConfig;
use gadk_engine::llm::agent as llm_agent;
use gadk_engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk_engine::testutil::MockModel;
use gadk_genai::{Content, ROLE_MODEL, ROLE_USER};
use gadk_model::{FALLBACK_MODEL_KEY, FallbackLlm, LlmResponse, ModelError};
use gadk_platform::Platform;
use gadk_session::{CreateRequest, Event, GetRequest, InMemorySessionService, SessionService};
use serde_json::Value;

#[tokio::test]
async fn fallback_agent_answers_from_backup() {
    let primary = MockModel::new(vec![Err(ModelError::Api {
        code: 503,
        status: "UNAVAILABLE".into(),
        message: "overloaded".into(),
        details: Vec::new(),
    })])
    .name_as("primary");
    let backup = MockModel::new(vec![Ok(LlmResponse {
        content: Some(Content::from_text("from backup", ROLE_MODEL)),
        ..Default::default()
    })])
    .name_as("backup");
    let model = FallbackLlm::new(primary.clone()).with_fallback(backup.clone());
    let agent = llm_agent::new(LlmAgentConfig {
        name: "helper".into(),
        model: Some(Arc::new(model)),
        ..Default::default()
    })
    .unwrap();

    let svc: Arc<dyn SessionService> = Arc::new(InMemorySessionService::new());
    let runner = Runner::new(RunnerConfig {
        app_name: "app".into(),
        agent,
        session_service: svc.clone(),
        artifact_service: None,
        memory_service: None,
        plugin_config: PluginConfig::default(),
        auto_create_session: false,
        platform: Platform::default(),
        compaction: None,
    })
    .unwrap();
    let created = svc
        .create(CreateRequest {
            app_name: "app".into(),
            user_id: "u".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let session_id = created.id().to_string();
    let events: Vec<Result<Event, AgentError>> = runner
        .run(
            "u",
            &session_id,
            Some(Content::from_text("question", ROLE_USER)),
            RunConfig::default(),
            RunOptions::default(),
        )
        .collect()
        .await;

    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert!(
        events
            .iter()
            .flatten()
            .all(|e| e.response.error_code.is_empty())
    );
    let answers: Vec<&Event> = events
        .iter()
        .filter_map(|e| e.as_ref().ok())
        .filter(|e| e.author == "helper" && e.response.content.is_some())
        .collect();
    assert_eq!(answers.len(), 1);
    let ev = answers[0];
    assert!(ev.response.error_code.is_empty());
    assert_eq!(
        ev.response.content.as_ref().unwrap().parts[0].text,
        "from backup"
    );
    assert_eq!(
        ev.response.custom_metadata.get(FALLBACK_MODEL_KEY),
        Some(&Value::String("backup".into()))
    );
    assert_eq!(backup.requests()[0].model, "backup");
    assert_eq!(primary.requests().len(), 1);

    // The saved model event keeps the key too.
    let stored = svc
        .get(GetRequest {
            app_name: "app".into(),
            user_id: "u".into(),
            session_id: session_id.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .events();
    let saved: Vec<&Event> = stored
        .iter()
        .filter(|e| e.author == "helper" && e.response.content.is_some())
        .collect();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].response.custom_metadata.get(FALLBACK_MODEL_KEY),
        Some(&Value::String("backup".into()))
    );
}
