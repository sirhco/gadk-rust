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
//! Planners through the engine: request and response processing, and answers without planning text.

use std::sync::{Arc, Mutex};

use futures::StreamExt;
use gadk_agent::{AgentError, Context, ContextDelta, Mode, RunConfig, StreamingMode};
use gadk_engine::llm::LlmAgentConfig;
use gadk_engine::llm::agent as llm_agent;
use gadk_engine::llm::run_llm_agent_as_node;
use gadk_engine::planner::{PLAN_RE_ACT_INSTRUCTION, PlanReActPlanner, Planner};
use gadk_engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk_engine::testutil::MockModel;
use gadk_engine::tool::AgentTool;
use gadk_genai::{Content, ROLE_MODEL, ROLE_USER};
use gadk_model::{LlmRequest, LlmResponse};
use gadk_platform::Platform;
use gadk_session::{CreateRequest, Event, InMemorySessionService, SessionService};
use serde_json::{Value, json};

const TAGGED: &str = "/*PLANNING*/ add\n/*FINAL_ANSWER*/ 42";

fn text_resp(t: &str) -> LlmResponse {
    LlmResponse {
        content: Some(Content::from_text(t, ROLE_MODEL)),
        ..Default::default()
    }
}

fn partial_resp(t: &str) -> LlmResponse {
    LlmResponse {
        partial: true,
        ..text_resp(t)
    }
}

#[derive(Default)]
struct Recording(Mutex<Vec<LlmRequest>>);
impl Planner for Recording {
    fn process_request(&self, _ctx: &gadk_agent::InvocationContext, req: &mut LlmRequest) {
        self.0.lock().unwrap().push(req.clone());
    }
}

struct Noop;
impl Planner for Noop {}

async fn run(
    agent: Arc<dyn gadk_agent::Agent>,
    mode: StreamingMode,
) -> Vec<Result<Event, AgentError>> {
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
    runner
        .run(
            "u",
            &session_id,
            Some(Content::from_text("question", ROLE_USER)),
            RunConfig {
                streaming_mode: mode,
                ..Default::default()
            },
            RunOptions::default(),
        )
        .collect::<Vec<_>>()
        .await
}

fn agent_events(events: &[Result<Event, AgentError>], author: &str) -> Vec<Event> {
    events
        .iter()
        .filter_map(|e| e.as_ref().ok())
        .filter(|e| e.author == author && e.response.content.is_some())
        .cloned()
        .collect()
}

fn system_text(req: &LlmRequest) -> String {
    req.config
        .as_ref()
        .and_then(|c| c.system_instruction.as_ref())
        .map(|c| c.parts.iter().map(|p| p.text.clone()).collect::<String>())
        .unwrap_or_default()
}

fn plan_agent(
    name: &str,
    model: Arc<MockModel>,
    mode: Mode,
    output_key: &str,
) -> Arc<dyn gadk_agent::Agent> {
    llm_agent::new(LlmAgentConfig {
        name: name.into(),
        description: "Solves math problems.".into(),
        model: Some(model),
        mode,
        output_key: output_key.into(),
        planner: Some(Arc::new(PlanReActPlanner::new())),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn the_planner_sees_the_request_after_contents() {
    let planner = Arc::new(Recording::default());
    let agent = llm_agent::new(LlmAgentConfig {
        name: "a".into(),
        instruction: "Be brief.".into(),
        model: Some(MockModel::new(vec![Ok(text_resp("hi"))])),
        planner: Some(planner.clone()),
        ..Default::default()
    })
    .unwrap();
    run(agent, StreamingMode::None).await;
    let reqs = planner.0.lock().unwrap();
    let req = &reqs[0];
    assert_eq!(req.contents.last().unwrap().parts[0].text, "question");
    assert!(system_text(req).contains("Be brief."));
}

#[tokio::test]
async fn an_agent_without_a_planner_sends_the_same_request() {
    let mut seen = Vec::new();
    for planner in [None, Some(Arc::new(Noop) as Arc<dyn Planner>)] {
        let model = MockModel::new(vec![Ok(text_resp("hi"))]);
        let agent = llm_agent::new(LlmAgentConfig {
            name: "a".into(),
            instruction: "Be brief.".into(),
            model: Some(model.clone()),
            planner,
            ..Default::default()
        })
        .unwrap();
        run(agent, StreamingMode::None).await;
        let req = model.requests().remove(0);
        seen.push((
            serde_json::to_value(&req.contents).unwrap(),
            serde_json::to_value(&req.config).unwrap(),
        ));
    }
    assert_eq!(seen[0], seen[1]);
}

#[tokio::test]
async fn plan_re_act_marks_the_final_response_but_not_partials() {
    let model = MockModel::with_stream(vec![vec![Ok(partial_resp(TAGGED)), Ok(text_resp(TAGGED))]]);
    let agent = plan_agent("a", model.clone(), Mode::default(), "");
    let events = run(agent, StreamingMode::Sse).await;
    let evs = agent_events(&events, "a");
    let partial = evs.iter().find(|e| e.response.partial).unwrap();
    let parts = &partial.response.content.as_ref().unwrap().parts;
    assert_eq!(parts.len(), 1);
    assert!(!parts[0].thought);
    assert_eq!(parts[0].text, TAGGED);
    let last = evs.iter().rfind(|e| !e.response.partial).unwrap();
    let got: Vec<(String, bool)> = last
        .response
        .content
        .as_ref()
        .unwrap()
        .parts
        .iter()
        .map(|p| (p.text.clone(), p.thought))
        .collect();
    assert_eq!(
        got,
        vec![
            ("/*PLANNING*/ add\n".to_string(), true),
            ("42".to_string(), false)
        ]
    );
    assert!(system_text(&model.requests()[0]).ends_with(PLAN_RE_ACT_INSTRUCTION));
}

#[tokio::test]
async fn output_key_gets_only_the_final_answer() {
    let model = MockModel::new(vec![Ok(text_resp(TAGGED))]);
    let agent = plan_agent("a", model, Mode::default(), "answer");
    let events = run(agent, StreamingMode::None).await;
    let last = agent_events(&events, "a").pop().unwrap();
    assert_eq!(
        last.actions.state_delta.as_ref().unwrap().get("answer"),
        Some(&json!("42"))
    );
}

#[tokio::test]
async fn an_agent_tool_returns_only_the_final_answer() {
    let child = plan_agent(
        "math_agent",
        MockModel::new(vec![Ok(text_resp(TAGGED))]),
        Mode::default(),
        "",
    );
    let tool = AgentTool::new(child, None);
    let svc = InMemorySessionService::new();
    let sess = svc
        .create(CreateRequest {
            app_name: "testApp".into(),
            user_id: "testUser".into(),
            session_id: Some("testSession".into()),
            state: None,
        })
        .await
        .unwrap();
    let ctx = Context::builder()
        .session(sess)
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some(String::new()),
            ..Default::default()
        });
    let result = tool
        .as_runnable()
        .unwrap()
        .run(ctx, json!({"request": "question"}))
        .await
        .unwrap();
    assert_eq!(Value::Object(result), json!({"result": "42"}));
}

#[tokio::test]
async fn a_workflow_node_outputs_only_the_final_answer() {
    let a = plan_agent(
        "worker",
        MockModel::new(vec![Ok(text_resp(TAGGED))]),
        Mode::SingleTurn,
        "out",
    );
    let ctx = Context::builder().agent(a.clone()).build();
    let mut s = run_llm_agent_as_node(ctx, a, json!("question"));
    let mut events = Vec::new();
    while let Some(e) = s.next().await {
        events.push(e.unwrap());
    }
    let last = events.last().unwrap();
    assert_eq!(last.output, Some(json!("42")));
    assert_eq!(
        last.actions.state_delta.as_ref().unwrap().get("out"),
        Some(&json!("42"))
    );
}
