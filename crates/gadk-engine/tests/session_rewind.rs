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

//! Session rewind through the runner: what the model sees after a rewind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use futures::StreamExt;
use gadk_agent::{Context, RunConfig};
use gadk_engine::agents::workflow_agent::{self, WorkflowAgentConfig};
use gadk_engine::llm::{LlmAgentConfig, agent as llm_agent};
use gadk_engine::runner::{RunOptions, Runner};
use gadk_engine::testutil::MockModel;
use gadk_engine::workflow::{
    Emit, Node, NodeConfig, START, WORKFLOW_INPUT_FUNCTION_CALL_NAME, chain,
    emitting_function_node, function_node, new_request_input_event,
};
use gadk_engine::{WorkflowError, WorkflowErrorKind};
use gadk_genai::{Content, FinishReason, FunctionResponse, Part, ROLE_MODEL, ROLE_USER};
use gadk_model::{Llm, LlmResponse};
use gadk_session::{Event, RequestInput};
use parking_lot::Mutex;
use serde_json::{Value, json};

fn text(t: &str) -> Result<LlmResponse, gadk_model::ModelError> {
    Ok(LlmResponse {
        content: Some(Content::from_text(t, ROLE_MODEL)),
        finish_reason: Some(FinishReason::Stop),
        ..Default::default()
    })
}

/// Runs `msg` as user `user` in session `s` and returns the yielded events.
async fn turn(runner: &Runner, msg: &str) -> Vec<Event> {
    send(runner, Content::from_text(msg, ROLE_USER)).await
}

async fn send(runner: &Runner, msg: Content) -> Vec<Event> {
    runner
        .run(
            "user",
            "s",
            Some(msg),
            RunConfig::default(),
            RunOptions::default(),
        )
        .map(|r| r.unwrap())
        .collect()
        .await
}

/// Each content as (role, concatenated text).
fn role_texts(contents: &[Content]) -> Vec<(String, String)> {
    contents
        .iter()
        .map(|c| {
            (
                c.role.clone(),
                c.parts.iter().map(|p| p.text.as_str()).collect(),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_prompt_after_a_rewind_has_only_the_turns_before_it() {
    let mock = MockModel::new(vec![text("r1"), text("r2"), text("r3")]);
    let model: Arc<dyn Llm> = mock.clone();
    let agent = llm_agent::new(LlmAgentConfig {
        name: "root".into(),
        model: Some(model),
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::in_memory("app", agent).unwrap();
    turn(&runner, "one").await;
    let second = turn(&runner, "two").await;
    runner
        .rewind("user", "s", &second[0].invocation_id)
        .await
        .unwrap();
    turn(&runner, "three").await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let want: Vec<(String, String)> = [("user", "one"), ("model", "r1"), ("user", "three")]
        .into_iter()
        .map(|(r, t)| (r.to_owned(), t.to_owned()))
        .collect();
    assert_eq!(role_texts(&requests[2].contents), want);
}

/// The model's call of `transfer_to_agent` to `agent`.
fn transfer_to(agent: &str) -> Content {
    let mut args = serde_json::Map::new();
    args.insert("agent_name".into(), serde_json::Value::from(agent));
    Content::from_parts(
        vec![Part::from_function_call("transfer_to_agent", args)],
        ROLE_MODEL,
    )
}

#[tokio::test]
async fn after_rewinding_a_transfer_the_agent_before_it_answers() {
    let mock = MockModel::from_contents(vec![
        Content::from_text("r1", ROLE_MODEL),
        transfer_to("b"),
        Content::from_text("b2", ROLE_MODEL),
        Content::from_text("r3", ROLE_MODEL),
    ]);
    let model: Arc<dyn Llm> = mock;
    let b = llm_agent::new(LlmAgentConfig {
        name: "b".into(),
        model: Some(model.clone()),
        ..Default::default()
    })
    .unwrap();
    let root = llm_agent::new(LlmAgentConfig {
        name: "root".into(),
        model: Some(model),
        sub_agents: vec![b],
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::in_memory("app", root).unwrap();
    let first = turn(&runner, "one").await;
    assert_eq!(first.last().unwrap().author, "root");
    let second = turn(&runner, "two").await;
    assert_eq!(second.last().unwrap().author, "b");
    runner
        .rewind("user", "s", &second[0].invocation_id)
        .await
        .unwrap();
    let third = turn(&runner, "three").await;
    let last = third.last().unwrap();
    assert_eq!(last.author, "root");
    assert_eq!(last.response.content.as_ref().unwrap().parts[0].text, "r3");
}

/// A workflow resumes from the events that a rewind left: a pause that was answered in a rewound
/// turn is open again, and what ran after that answer runs again.
#[tokio::test]
async fn a_pause_answered_in_a_rewound_turn_can_be_answered_again() {
    let ran = Arc::new(Mutex::new(Vec::<String>::new()));
    let step = |name: &'static str| -> Arc<dyn Node> {
        let ran = ran.clone();
        function_node::<Value, Value, _, _>(
            name,
            move |_ctx: Context, input: Value| {
                ran.lock().push(format!("{name}({input})"));
                async move { Ok(json!(name)) }
            },
            NodeConfig::default(),
        )
    };
    let ask = |name: &'static str| {
        emitting_function_node::<Value, Value, _, _>(
            name,
            move |ctx: Context, _input: Value, emit: Emit| async move {
                // A new ID for each request; the engine draws one.
                let request = RequestInput {
                    message: name.into(),
                    ..Default::default()
                };
                emit(new_request_input_event(ctx.as_invocation(), request)).await?;
                Err::<Value, _>(WorkflowError::sentinel(WorkflowErrorKind::NodeInterrupted).into())
            },
            NodeConfig::default(),
        )
    };
    let root = workflow_agent::new(WorkflowAgentConfig {
        name: "root".into(),
        edges: chain(&[
            Arc::clone(&START),
            step("one"),
            ask("ask1"),
            step("mid"),
            ask("ask2"),
            step("last"),
        ]),
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::in_memory("app", root).unwrap();
    let pause = |events: &[Event]| -> String {
        let request = events.iter().rev().find_map(|e| e.requested_input.clone());
        request.expect("the run waits").interrupt_id
    };
    let answer = |id: &str, value: &str| {
        Content::from_function_response(
            FunctionResponse {
                id: id.into(),
                name: WORKFLOW_INPUT_FUNCTION_CALL_NAME.into(),
                response: json!({"payload": value}).as_object().cloned().unwrap(),
                ..Default::default()
            },
            ROLE_USER,
        )
    };

    let ask1 = pause(&turn(&runner, "go").await);
    // Another run, so that a rewind can go back to a point after the first pause.
    let other = turn(&runner, "go on the side").await;
    let ask2 = pause(&send(&runner, answer(&ask1, "first")).await);
    send(&runner, answer(&ask2, "yes")).await;
    assert_eq!(
        std::mem::take(&mut *ran.lock()),
        [
            "one(\"go\")",
            "one(\"go on the side\")",
            "mid(\"first\")",
            "last(\"yes\")"
        ]
    );

    let before = &other[0].invocation_id;
    runner.rewind("user", "s", before).await.unwrap();
    let ask2 = pause(&send(&runner, answer(&ask1, "second")).await);
    assert_eq!(*ran.lock(), ["mid(\"second\")"]);
    send(&runner, answer(&ask2, "yes")).await;
    assert_eq!(*ran.lock(), ["mid(\"second\")", "last(\"yes\")"]);
}
