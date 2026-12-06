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

//! Tests of the `execute_code` tool against gadk-model's in-process `ScriptedClient`, using the
//! response shapes recorded from the live sandbox API.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gadk_agent::{ContextDelta, RunnableTool};
use gadk_model::rest::test_util::{FakeResponse, RecordedRequest, ScriptedClient};
use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;

const ENGINE: &str = "projects/p/locations/us-central1/reasoningEngines/123";
const SB1: &str = "projects/p/locations/us-central1/reasoningEngines/123/sandboxEnvironments/1";
const SB2: &str = "projects/p/locations/us-central1/reasoningEngines/123/sandboxEnvironments/2";
const OP: &str = "projects/p/locations/us-central1/operations/7";

/// The 400 body an expired or deleted sandbox's execute gets.
const FAILED_PRECONDITION: &str = r#"{"error":{"code":400,"message":"Precondition check failed.","status":"FAILED_PRECONDITION"}}"#;
const NOT_FOUND: &str =
    r#"{"error":{"code":404,"message":"Sandbox not found.","status":"NOT_FOUND"}}"#;
const PERMISSION_DENIED: &str =
    r#"{"error":{"code":403,"message":"Permission denied.","status":"PERMISSION_DENIED"}}"#;

/// A successful execute response printing `out`.
fn exec_ok(out: &str) -> FakeResponse {
    let chunk = json!({"exit_status_int": 0, "msg_err": "", "msg_out": out}).to_string();
    FakeResponse::json(
        json!({"outputs": [{"mimeType": "application/json", "data": STANDARD.encode(chunk)}]})
            .to_string(),
    )
}

fn create_op() -> FakeResponse {
    FakeResponse::json(json!({"name": OP}).to_string())
}

fn done_op(name: &str) -> FakeResponse {
    FakeResponse::json(
        json!({
            "name": OP,
            "done": true,
            "response": {
                "@type": "type.googleapis.com/google.cloud.aiplatform.v1beta1.SandboxEnvironment",
                "name": name,
                "displayName": "gadk code execution",
            },
        })
        .to_string(),
    )
}

fn opts(client: &Arc<ScriptedClient>) -> SandboxOptions {
    SandboxOptions::default()
        .without_authentication()
        .with_http_client(client.clone())
}

fn engine_tool(client: &Arc<ScriptedClient>) -> SandboxCodeExecution {
    SandboxCodeExecution::new(
        SandboxTarget::engine(ENGINE, SandboxSpec::new()),
        opts(client),
    )
    .unwrap()
}

fn fixed_tool(client: &Arc<ScriptedClient>) -> SandboxCodeExecution {
    SandboxCodeExecution::new(SandboxTarget::sandbox(SB1), opts(client)).unwrap()
}

fn tool_ctx() -> Context {
    Context::builder().build().with_delta(ContextDelta {
        function_call_id: Some("call-1".into()),
        ..Default::default()
    })
}

fn is_create(r: &RecordedRequest) -> bool {
    r.method == "POST" && r.path.ends_with("/sandboxEnvironments")
}

fn creates(client: &ScriptedClient) -> usize {
    client.requests().iter().filter(|r| is_create(r)).count()
}

fn stored(ctx: &Context) -> Value {
    ctx.state().get(SANDBOX_STATE_KEY).unwrap()
}

async fn run(
    tool: &SandboxCodeExecution,
    ctx: &Context,
    args: Value,
) -> Result<Map<String, Value>, ToolError> {
    RunnableTool::run(tool, ctx.clone(), args).await
}

fn execution_text(result: Result<Map<String, Value>, ToolError>) -> String {
    match result {
        Err(ToolError::Execution(e)) => e.to_string(),
        other => panic!("expected an execution error, got {other:?}"),
    }
}

#[test]
fn declaration_and_description() {
    let client = ScriptedClient::json("{}");
    let tool = engine_tool(&client);
    assert_eq!(tool.name(), "execute_code");
    let decl = tool.declaration().unwrap();
    assert_eq!(decl.name, "execute_code");
    assert_eq!(decl.description, tool.description());
    assert_eq!(
        decl.parameters_json_schema,
        Some(json!({
            "type": "object",
            "properties": {
                "code": {"type": "string"},
                "input_files": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["code"],
        }))
    );
    assert_eq!(
        tool.description(),
        "Runs Python code in a stateful sandbox and returns its printed output. Variables and \
         files persist between calls in this session. Files the code writes are saved as \
         artifacts."
    );
    let js = fixed_tool(&client).with_language(SandboxLanguage::JavaScript);
    assert!(js.description().contains("JavaScript"));
    assert_eq!(js.declaration().unwrap().description, js.description());
}

#[test]
fn malformed_name_is_rejected() {
    let client = ScriptedClient::json("{}");
    let err =
        SandboxCodeExecution::new(SandboxTarget::sandbox("bogus"), opts(&client)).unwrap_err();
    assert_eq!(err.to_string(), "invalid sandbox resource name: bogus");
    let err = SandboxCodeExecution::new(
        SandboxTarget::engine("bogus", SandboxSpec::new()),
        opts(&client),
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "invalid sandbox resource name: bogus");
}

#[tokio::test(start_paused = true)]
async fn invalid_arguments_are_error_results() {
    let client = ScriptedClient::json("{}");
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    for args in [json!("x"), json!({}), json!({"code": 1})] {
        let result = run(&tool, &ctx, args).await.unwrap();
        assert_eq!(
            Value::Object(result),
            json!({
                "error": "execute_code needs a string \"code\" argument",
                "error_code": "INVALID_ARGUMENTS",
            })
        );
    }
    for args in [
        json!({"code": "1", "input_files": "a"}),
        json!({"code": "1", "input_files": [1]}),
    ] {
        let result = run(&tool, &ctx, args).await.unwrap();
        assert_eq!(
            Value::Object(result),
            json!({
                "error": "\"input_files\" must be a list of artifact names",
                "error_code": "INVALID_ARGUMENTS",
            })
        );
    }
    assert_eq!(client.hits(), 0);
}

#[tokio::test(start_paused = true)]
async fn engine_target_creates_once_and_reuses() {
    let client = ScriptedClient::sequence(vec![
        create_op(),
        done_op(SB1),
        exec_ok("a\n"),
        exec_ok("b\n"),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    let first = run(&tool, &ctx, json!({"code": "print('a')"}))
        .await
        .unwrap();
    assert_eq!(
        Value::Object(first),
        json!({"stdout": "a\n", "stderr": "", "exit_status": 0, "files": []})
    );
    let second = run(
        &tool,
        &ctx,
        json!({"code": "print('b')", "input_files": []}),
    )
    .await
    .unwrap();
    assert_eq!(second["stdout"], json!("b\n"));
    assert_eq!(stored(&ctx), json!(SB1));
    assert_eq!(creates(&client), 1);
    let requests = client.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2].path, format!("/v1beta1/{SB1}:execute"));
    assert_eq!(requests[3].path, format!("/v1beta1/{SB1}:execute"));
}

#[tokio::test(start_paused = true)]
async fn concurrent_first_calls_create_one_sandbox() {
    let client = ScriptedClient::new(|req| {
        if is_create(req) {
            // The delay makes the first call yield inside its create, so the second call
            // reaches the session lock while the first holds it.
            create_op().delay(Duration::from_millis(10))
        } else if req.path == format!("/v1beta1/{OP}") {
            done_op(SB1)
        } else if req.path.ends_with(":execute") {
            exec_ok("ok\n")
        } else {
            FakeResponse::json_status(500, "{}")
        }
    });
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    let (a, b) = tokio::join!(
        run(&tool, &ctx, json!({"code": "1"})),
        run(&tool, &ctx, json!({"code": "2"})),
    );
    assert_eq!(a.unwrap()["stdout"], json!("ok\n"));
    assert_eq!(b.unwrap()["stdout"], json!("ok\n"));
    assert_eq!(creates(&client), 1);
    assert_eq!(stored(&ctx), json!(SB1));
    assert_eq!(tool.lock_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn fixed_target_never_creates() {
    let client = ScriptedClient::sequence(vec![exec_ok("a\n"), exec_ok("b\n")]);
    let tool = fixed_tool(&client);
    let ctx = tool_ctx();
    run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    run(&tool, &ctx, json!({"code": "2"})).await.unwrap();
    let paths: Vec<String> = client.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        vec![
            format!("/v1beta1/{SB1}:execute"),
            format!("/v1beta1/{SB1}:execute")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn not_found_recreates_and_retries() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(404, NOT_FOUND),
        create_op(),
        done_op(SB2),
        exec_ok("x\n"),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let result = run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    assert_eq!(result["stdout"], json!("x\n"));
    assert_eq!(stored(&ctx), json!(SB2));
    let requests = client.requests();
    assert_eq!(requests[0].path, format!("/v1beta1/{SB1}:execute"));
    assert_eq!(requests[3].path, format!("/v1beta1/{SB2}:execute"));
    assert_eq!(tool.lock_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn failed_precondition_with_terminated_state_recreates() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(400, FAILED_PRECONDITION),
        FakeResponse::json(json!({"name": SB1, "state": 4}).to_string()),
        create_op(),
        done_op(SB2),
        exec_ok("x\n"),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let result = run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    assert_eq!(result["stdout"], json!("x\n"));
    assert_eq!(stored(&ctx), json!(SB2));
    let requests = client.requests();
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path, format!("/v1beta1/{SB1}"));
}

#[tokio::test(start_paused = true)]
async fn failed_precondition_with_get_not_found_recreates() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(400, FAILED_PRECONDITION),
        FakeResponse::json_status(404, NOT_FOUND),
        create_op(),
        done_op(SB2),
        exec_ok("x\n"),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let result = run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    assert_eq!(result["stdout"], json!("x\n"));
    assert_eq!(stored(&ctx), json!(SB2));
}

#[tokio::test(start_paused = true)]
async fn failed_precondition_while_running_is_an_error() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(400, FAILED_PRECONDITION),
        FakeResponse::json(json!({"state": 2}).to_string()),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let text = execution_text(run(&tool, &ctx, json!({"code": "1"})).await);
    assert!(text.starts_with("sandbox execute failed: "), "{text}");
    assert_eq!(creates(&client), 0);
    assert_eq!(client.hits(), 2);
}

#[tokio::test(start_paused = true)]
async fn failed_precondition_with_get_failure_is_an_error() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(400, FAILED_PRECONDITION),
        FakeResponse::json_status(403, PERMISSION_DENIED),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let text = execution_text(run(&tool, &ctx, json!({"code": "1"})).await);
    assert!(text.starts_with("sandbox get failed: "), "{text}");
    assert_eq!(creates(&client), 0);
}

#[tokio::test(start_paused = true)]
async fn second_failure_is_returned() {
    let client = ScriptedClient::sequence(vec![
        FakeResponse::json_status(404, NOT_FOUND),
        create_op(),
        done_op(SB2),
        FakeResponse::json_status(404, NOT_FOUND),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let text = execution_text(run(&tool, &ctx, json!({"code": "1"})).await);
    assert!(text.starts_with("sandbox execute failed: "), "{text}");
    assert_eq!(creates(&client), 1);
    assert_eq!(client.hits(), 4);
}

#[tokio::test(start_paused = true)]
async fn fixed_target_not_found_is_an_error() {
    let client = ScriptedClient::always(FakeResponse::json_status(404, NOT_FOUND));
    let tool = fixed_tool(&client);
    let ctx = tool_ctx();
    let text = execution_text(run(&tool, &ctx, json!({"code": "1"})).await);
    assert!(text.starts_with("sandbox execute failed: "), "{text}");
    assert_eq!(creates(&client), 0);
    assert_eq!(client.hits(), 1);
}

#[tokio::test(start_paused = true)]
async fn create_failure_is_a_tool_error() {
    let client = ScriptedClient::always(FakeResponse::json_status(403, PERMISSION_DENIED));
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    let text = execution_text(run(&tool, &ctx, json!({"code": "1"})).await);
    assert!(text.starts_with("sandbox create failed: "), "{text}");
    assert_eq!(client.hits(), 1);
    assert_eq!(tool.lock_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn lock_entries_are_pruned() {
    let client = ScriptedClient::sequence(vec![
        create_op(),
        done_op(SB1),
        exec_ok("a\n"),
        exec_ok("b\n"),
    ]);
    let tool = engine_tool(&client);
    let ctx = tool_ctx();
    run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    run(&tool, &ctx, json!({"code": "2"})).await.unwrap();
    assert_eq!(tool.lock_count(), 0);
}

#[test]
fn debug_shows_target_and_language() {
    let client = ScriptedClient::json("{}");
    let text = format!("{:?}", fixed_tool(&client));
    assert!(text.contains("SandboxCodeExecution"), "{text}");
    assert!(text.contains(SB1), "{text}");
    assert!(text.contains("Python"), "{text}");
}
