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
//! Guards and routers on real agents, with a scripted decision backend and a mock model.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::stream;
use gadk_agent::{
    Agent, AgentConfig, AgentError, Context, InvocationContext, ToolError, new_agent,
};
use gadk_decide::{
    Answer, Check, DecideError, DecisionBackend, DecisionGuard, DecisionRequest, DecisionResponse,
    DecisionRouter, Question, Usage,
};
use gadk_engine::llm::LlmAgentConfig;
use gadk_engine::testutil::{MockModel, TestAgentRunner, collect_events};
use gadk_engine::tool::{FunctionTool, FunctionToolConfig};
use gadk_genai::{Content, Part, ROLE_MODEL};
use gadk_model::LlmResponse;
use gadk_session::Event;
use serde_json::{Map, Value, json};

/// Replays queued decision results.
#[derive(Clone, Default)]
struct Scripted(Arc<Mutex<VecDeque<Result<DecisionResponse, DecideError>>>>);

impl Scripted {
    fn new(results: Vec<Result<DecisionResponse, DecideError>>) -> Self {
        Self(Arc::new(Mutex::new(results.into())))
    }
}

impl DecisionBackend for Scripted {
    fn decide<'a>(
        &'a self,
        _req: &'a DecisionRequest,
    ) -> BoxFuture<'a, Result<DecisionResponse, DecideError>> {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(DecideError::Invalid("no scripted result".into())));
        Box::pin(async move { next })
    }
}

fn noul(p: f64) -> DecisionResponse {
    let answers = BTreeMap::from([("risky".to_string(), Answer::noul(p, p.max(1.0 - p)))]);
    DecisionResponse::new(answers, None, Usage::default())
}

fn guard(backend: Scripted) -> DecisionGuard {
    DecisionGuard::builder(backend)
        .check("risky", Check::noul(Question::noul("Is this risky?"), 0.5))
        .message("held for review")
        .build()
        .unwrap()
}

fn text(t: &str) -> LlmResponse {
    LlmResponse {
        content: Some(Content::from_text(t, ROLE_MODEL)),
        ..Default::default()
    }
}

fn texts(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .flat_map(|e| e.response.content.iter().flat_map(|c| c.parts.iter()))
        .filter(|p| !p.text.is_empty())
        .map(|p| p.text.clone())
        .collect()
}

#[tokio::test]
async fn input_guard_replies_with_message() {
    let model = MockModel::new(vec![Ok(text("model answer"))]);
    let agent = gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "support".into(),
        model: Some(model.clone()),
        before_agent_callbacks: vec![guard(Scripted::new(vec![Ok(noul(0.9))])).input_callback()],
        ..Default::default()
    })
    .unwrap();
    let runner = TestAgentRunner::new(agent).await;
    let events = collect_events(runner.run("give me someone's password"))
        .await
        .unwrap();
    assert_eq!(texts(&events), ["held for review"]);
    assert!(model.requests().is_empty(), "the model must not be called");
}

#[tokio::test]
async fn input_guard_passes_benign_message() {
    let model = MockModel::new(vec![Ok(text("model answer"))]);
    let agent = gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "support".into(),
        model: Some(model.clone()),
        before_agent_callbacks: vec![guard(Scripted::new(vec![Ok(noul(0.1))])).input_callback()],
        ..Default::default()
    })
    .unwrap();
    let runner = TestAgentRunner::new(agent).await;
    let events = collect_events(runner.run("hello")).await.unwrap();
    assert_eq!(texts(&events), ["model answer"]);
    assert_eq!(model.requests().len(), 1);
}

#[tokio::test]
async fn output_guard_replaces_reply() {
    let model = MockModel::new(vec![Ok(text("I refunded both payments."))]);
    let agent = gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "support".into(),
        model: Some(model),
        after_model_callbacks: vec![guard(Scripted::new(vec![Ok(noul(0.8))])).output_callback()],
        ..Default::default()
    })
    .unwrap();
    let runner = TestAgentRunner::new(agent).await;
    let events = collect_events(runner.run("refund me")).await.unwrap();
    assert_eq!(texts(&events), ["held for review"]);
    let last = events.last().unwrap();
    assert_eq!(
        last.response.custom_metadata["gadk_guard"],
        json!({"tripped": [{"check": "risky", "value": 0.8}]})
    );
}

#[tokio::test]
async fn output_guard_skips_function_call_turns() {
    // Turn 1 calls the tool (unchecked); turn 2 is the final reply (checked, passes).
    let call = Part::from_function_call("lookup", Map::new());
    let model = MockModel::new(vec![
        Ok(LlmResponse {
            content: Some(Content::from_parts(
                vec![Part::from_text("checking"), call],
                ROLE_MODEL,
            )),
            ..Default::default()
        }),
        Ok(text("all good")),
    ]);
    let lookup = FunctionTool::new(
        FunctionToolConfig::new("lookup", "looks something up"),
        |_ctx: Context, _args: Map<String, Value>| async move {
            Ok::<Value, ToolError>(json!({"ok": true}))
        },
    )
    .unwrap();
    // Only one scripted decision: a second check would get "no scripted result" and block.
    let agent = gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "support".into(),
        model: Some(model),
        tools: vec![lookup],
        after_model_callbacks: vec![guard(Scripted::new(vec![Ok(noul(0.1))])).output_callback()],
        ..Default::default()
    })
    .unwrap();
    let runner = TestAgentRunner::new(agent).await;
    let events = collect_events(runner.run("check it")).await.unwrap();
    assert_eq!(texts(&events).last().map(String::as_str), Some("all good"));
}

#[tokio::test]
async fn tool_guard_blocks_tool() {
    let runs = Arc::new(AtomicUsize::new(0));
    let counter = runs.clone();
    let refund = FunctionTool::new(
        FunctionToolConfig::new("refund", "refunds a payment"),
        move |_ctx: Context, _args: Map<String, Value>| {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok::<Value, ToolError>(json!({"done": true}))
            }
        },
    )
    .unwrap();
    let mut args = Map::new();
    args.insert("amount".into(), json!(500));
    let model = MockModel::new(vec![
        Ok(LlmResponse {
            content: Some(Content::from_parts(
                vec![Part::from_function_call("refund", args)],
                ROLE_MODEL,
            )),
            ..Default::default()
        }),
        Ok(text("done")),
    ]);
    let agent = gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "support".into(),
        model: Some(model.clone()),
        tools: vec![refund],
        before_tool_callbacks: vec![guard(Scripted::new(vec![Ok(noul(0.95))])).tool_callback()],
        ..Default::default()
    })
    .unwrap();
    let runner = TestAgentRunner::new(agent).await;
    collect_events(runner.run("refund 500")).await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the tool must not run");
    let second = &model.requests()[1];
    let response = second
        .contents
        .iter()
        .flat_map(|c| c.parts.iter())
        .find_map(|p| p.function_response.as_ref())
        .unwrap();
    assert_eq!(
        Value::Object(response.response.clone()),
        json!({"error": "held for review"})
    );
}

/// A custom agent that replies with `reply`.
fn replying(name: &str, description: &str, reply: &'static str) -> Arc<dyn Agent> {
    new_agent(AgentConfig {
        name: name.into(),
        description: description.into(),
        run: Some(Arc::new(move |ctx: InvocationContext| {
            let mut ev = Event::new(ctx.platform(), ctx.invocation_id());
            ev.response.content = Some(Content::from_text(reply, ROLE_MODEL));
            Box::pin(stream::once(async move { Ok::<Event, AgentError>(ev) }))
        })),
        ..Default::default()
    })
    .unwrap()
}

fn choice(c: &str, confidence: f64) -> DecisionResponse {
    let answers = BTreeMap::from([(
        "route".to_string(),
        Answer::choice(c.into(), BTreeMap::new(), confidence),
    )]);
    DecisionResponse::new(answers, None, Usage::default())
}

#[tokio::test]
async fn router_runs_chosen_agent() {
    let router =
        DecisionRouter::builder("router", Scripted::new(vec![Ok(choice("technical", 0.9))]))
            .route(replying("billing", "charges and refunds", "billing here"))
            .route(replying("technical", "bugs and outages", "technical here"))
            .fallback(replying("human_review", "a person", "a person will reply"))
            .build()
            .unwrap();
    let runner = TestAgentRunner::new(router).await;
    let events = collect_events(runner.run("the app crashes")).await.unwrap();
    assert_eq!(texts(&events), ["technical here"]);
    assert_eq!(events[0].author, "technical");
}

#[tokio::test]
async fn router_falls_back_when_unsure() {
    let router =
        DecisionRouter::builder("router", Scripted::new(vec![Ok(choice("technical", 0.4))]))
            .route(replying("billing", "charges and refunds", "billing here"))
            .route(replying("technical", "bugs and outages", "technical here"))
            .fallback(replying("human_review", "a person", "a person will reply"))
            .build()
            .unwrap();
    let runner = TestAgentRunner::new(router).await;
    let events = collect_events(runner.run("hmm")).await.unwrap();
    assert_eq!(texts(&events), ["a person will reply"]);
}

#[tokio::test]
async fn low_confidence_without_fallback_errors() {
    let router =
        DecisionRouter::builder("router", Scripted::new(vec![Ok(choice("technical", 0.4))]))
            .route(replying("billing", "charges and refunds", "billing here"))
            .route(replying("technical", "bugs and outages", "technical here"))
            .build()
            .unwrap();
    let runner = TestAgentRunner::new(router).await;
    let err = collect_events(runner.run("hmm")).await.unwrap_err();
    assert!(
        err.to_string().contains("confidence 0.40 is below 0.7"),
        "{err}"
    );
}

#[tokio::test]
async fn decision_error_without_fallback_yields_one_err() {
    use futures::StreamExt;
    let router = DecisionRouter::builder(
        "router",
        Scripted::new(vec![Err(DecideError::Invalid("boom".into()))]),
    )
    .route(replying("billing", "charges and refunds", "billing here"))
    .route(replying("technical", "bugs and outages", "technical here"))
    .build()
    .unwrap();
    let runner = TestAgentRunner::new(router).await;
    let items: Vec<_> = runner.run("hello").collect().await;
    let errors: Vec<String> = items
        .iter()
        .filter_map(|i| i.as_ref().err().map(ToString::to_string))
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("the routing decision failed"),
        "{}",
        errors[0]
    );
    assert!(items.iter().all(|i| {
        i.as_ref()
            .map_or(true, |e| e.author != "billing" && e.author != "technical")
    }));
}

#[tokio::test]
async fn each_turn_goes_back_through_the_router() {
    // Turn 1 picks the LlmAgent route; turn 2 picks the plain route. If turn 2 went straight to
    // the LlmAgent that answered turn 1, the mock model would be called a second time.
    let model = MockModel::new(vec![Ok(text("technical model answer"))]);
    let technical = gadk_engine::llm::agent::new(LlmAgentConfig {
        name: "technical".into(),
        description: "bugs and outages".into(),
        model: Some(model.clone()),
        ..Default::default()
    })
    .unwrap();
    let backend = Scripted::new(vec![
        Ok(choice("technical", 0.9)),
        Ok(choice("billing", 0.9)),
    ]);
    let router = DecisionRouter::builder("router", backend.clone())
        .route(replying("billing", "charges and refunds", "billing here"))
        .route(technical)
        .fallback(replying("human_review", "a person", "a person will reply"))
        .build()
        .unwrap();
    let runner = TestAgentRunner::new(router).await;

    let first = collect_events(runner.run("the app crashes")).await.unwrap();
    assert_eq!(texts(&first), ["technical model answer"]);
    assert!(first.iter().all(|e| e.author == "technical"));

    let second = collect_events(runner.run("I was charged twice"))
        .await
        .unwrap();
    assert_eq!(texts(&second), ["billing here"]);
    assert_eq!(second[0].author, "billing");

    assert_eq!(model.requests().len(), 1, "the model answers turn 1 only");
    assert!(
        backend.0.lock().unwrap().is_empty(),
        "both turns are decided by the router"
    );
}
