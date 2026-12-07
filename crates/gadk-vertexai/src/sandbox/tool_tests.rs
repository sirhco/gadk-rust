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

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gadk_agent::{AgentError, Artifacts, ContextDelta, RunnableTool};
use gadk_artifact::{
    ArtifactService, InMemoryArtifactService, ListRequest, ListResponse, LoadRequest, LoadResponse,
    SaveRequest, SaveResponse,
};
use gadk_genai::Part;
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

/// Runs one call with a fresh session and asserts the tool describes JavaScript and creates a
/// `LANGUAGE_JAVASCRIPT` sandbox.
async fn assert_creates_javascript(client: &ScriptedClient, tool: &SandboxCodeExecution) {
    assert!(
        tool.description().contains("JavaScript"),
        "{}",
        tool.description()
    );
    assert!(
        !tool.description().contains("Python"),
        "{}",
        tool.description()
    );
    run(tool, &tool_ctx(), json!({"code": "console.log(1)"}))
        .await
        .unwrap();
    let requests = client.requests();
    let create = requests.iter().find(|r| is_create(r)).unwrap();
    assert_eq!(
        create.json()["spec"]["codeExecutionEnvironment"]["codeLanguage"],
        json!("LANGUAGE_JAVASCRIPT")
    );
}

#[tokio::test(start_paused = true)]
async fn javascript_engine_spec_creates_javascript_sandboxes() {
    let client = ScriptedClient::sequence(vec![create_op(), done_op(SB1), exec_ok("1\n")]);
    let tool = SandboxCodeExecution::new(
        SandboxTarget::engine(
            ENGINE,
            SandboxSpec::new().with_language(SandboxLanguage::JavaScript),
        ),
        opts(&client),
    )
    .unwrap();
    assert_creates_javascript(&client, &tool).await;
}

#[tokio::test(start_paused = true)]
async fn with_language_javascript_on_engine_creates_javascript_sandboxes() {
    let client = ScriptedClient::sequence(vec![create_op(), done_op(SB1), exec_ok("1\n")]);
    let tool = engine_tool(&client).with_language(SandboxLanguage::JavaScript);
    assert_creates_javascript(&client, &tool).await;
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
    assert!(text.starts_with("sandbox execute failed: "), "{text}");
    assert!(text.contains("Precondition check failed."), "{text}");
    assert!(text.contains("; sandbox get failed: "), "{text}");
    assert!(text.contains("Permission denied."), "{text}");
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

/// An [`Artifacts`] over an in-memory service for one fixed session.
struct TestArtifacts {
    service: InMemoryArtifactService,
}

#[async_trait]
impl Artifacts for TestArtifacts {
    async fn save(&self, name: &str, data: Part) -> Result<SaveResponse, AgentError> {
        Ok(self
            .service
            .save(SaveRequest {
                app_name: "app".into(),
                user_id: "user".into(),
                session_id: "session".into(),
                file_name: name.into(),
                part: Some(data),
                ..Default::default()
            })
            .await?)
    }

    async fn list(&self) -> Result<ListResponse, AgentError> {
        Ok(self
            .service
            .list(ListRequest {
                app_name: "app".into(),
                user_id: "user".into(),
                session_id: "session".into(),
            })
            .await?)
    }

    async fn load(&self, name: &str) -> Result<LoadResponse, AgentError> {
        self.load_version(name, 0).await
    }

    async fn load_version(&self, name: &str, version: i64) -> Result<LoadResponse, AgentError> {
        Ok(self
            .service
            .load(LoadRequest {
                app_name: "app".into(),
                user_id: "user".into(),
                session_id: "session".into(),
                file_name: name.into(),
                version,
            })
            .await?)
    }
}

fn artifact_ctx() -> Context {
    Context::builder()
        .artifacts(Arc::new(TestArtifacts {
            service: InMemoryArtifactService::new(),
        }))
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("call-1".into()),
            ..Default::default()
        })
}

/// An [`Artifacts`] that lists `names` and fails or misbehaves on load and save.
struct FaultyArtifacts {
    names: Vec<String>,
    /// `true`: load fails; `false`: load returns no part.
    load_fails: bool,
}

#[async_trait]
impl Artifacts for FaultyArtifacts {
    async fn save(&self, _name: &str, _data: Part) -> Result<SaveResponse, AgentError> {
        Err(AgentError::other("disk full"))
    }

    async fn list(&self) -> Result<ListResponse, AgentError> {
        Ok(ListResponse {
            file_names: self.names.clone(),
        })
    }

    async fn load(&self, name: &str) -> Result<LoadResponse, AgentError> {
        self.load_version(name, 0).await
    }

    async fn load_version(&self, _name: &str, _version: i64) -> Result<LoadResponse, AgentError> {
        if self.load_fails {
            Err(AgentError::other("store down"))
        } else {
            Ok(LoadResponse::default())
        }
    }
}

fn faulty_ctx(names: &[&str], load_fails: bool) -> Context {
    Context::builder()
        .artifacts(Arc::new(FaultyArtifacts {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            load_fails,
        }))
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("call-1".into()),
            ..Default::default()
        })
}

/// The recorded execute response: stdout/stderr plus `dot.png` and `out.txt`.
fn exec_with_files() -> FakeResponse {
    FakeResponse::json(
        r#"{"outputs":[
 {"mimeType":"application/json","data":"eyJleGl0X3N0YXR1c19pbnQiOjAsIm1zZ19lcnIiOiJoZWxsbyBlcnJcbiIsIm1zZ19vdXQiOiJoZWxsbyBvdXRcbiJ9"},
 {"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==","metadata":{"attributes":{"file_name":"ZG90LnBuZw=="}}},
 {"data":"SEVMTE8gSU5QVVQ=","metadata":{"attributes":{"file_name":"b3V0LnR4dA=="}}}
]}"#,
    )
}

#[tokio::test(start_paused = true)]
async fn input_artifacts_are_sent_as_files() {
    let client = ScriptedClient::sequence(vec![exec_ok("x\n")]);
    let tool = fixed_tool(&client);
    let ctx = artifact_ctx();
    let arts = ctx.artifacts().unwrap();
    arts.save("in.txt", Part::from_text("hello input"))
        .await
        .unwrap();
    arts.save(
        "pic.png",
        Part::from_bytes(bytes::Bytes::from_static(&[1, 2, 3]), "image/png"),
    )
    .await
    .unwrap();
    run(
        &tool,
        &ctx,
        json!({"code": "1", "input_files": ["in.txt", "pic.png"]}),
    )
    .await
    .unwrap();
    let reqs = client.requests();
    assert_eq!(reqs.len(), 1);
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let inputs = body["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 3);
    assert_eq!(
        inputs[1],
        json!({"mimeType":"text/plain","data":"aGVsbG8gaW5wdXQ=","metadata":{"attributes":{"file_name":"aW4udHh0"}}})
    );
    assert_eq!(
        inputs[2],
        json!({"mimeType":"image/png","data":"AQID","metadata":{"attributes":{"file_name":STANDARD.encode("pic.png")}}})
    );
}

#[tokio::test(start_paused = true)]
async fn missing_input_artifact_is_an_error_result() {
    let client = ScriptedClient::json("{}");
    let tool = fixed_tool(&client);
    let ctx = artifact_ctx();
    let result = run(
        &tool,
        &ctx,
        json!({"code": "1", "input_files": ["nope.txt"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(result),
        json!({
            "error": "input file \"nope.txt\" is not an artifact of this session",
            "error_code": "INPUT_FILE_NOT_FOUND",
        })
    );
    assert_eq!(client.hits(), 0);
}

#[tokio::test(start_paused = true)]
async fn input_files_without_artifact_service() {
    let client = ScriptedClient::json("{}");
    let tool = fixed_tool(&client);
    let result = run(
        &tool,
        &tool_ctx(),
        json!({"code": "1", "input_files": ["a.txt"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(result),
        json!({
            "error": "input_files needs an artifact service",
            "error_code": "NO_ARTIFACT_SERVICE",
        })
    );
    assert_eq!(client.hits(), 0);
}

#[tokio::test(start_paused = true)]
async fn output_files_are_saved_as_artifacts() {
    let client = ScriptedClient::sequence(vec![exec_with_files()]);
    let tool = fixed_tool(&client);
    let ctx = artifact_ctx();
    let result = run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    assert_eq!(
        result["files"],
        json!(["code_execution_call-1_0.png", "code_execution_call-1_1.txt"])
    );
    assert!(!result.contains_key("files_not_saved"));
    let loaded = ctx
        .artifacts()
        .unwrap()
        .load("code_execution_call-1_1.txt")
        .await
        .unwrap();
    let blob = loaded.part.unwrap().inline_data.unwrap();
    assert_eq!(blob.mime_type, "text/plain");
    assert_eq!(blob.data.as_ref(), b"HELLO INPUT");
}

#[tokio::test(start_paused = true)]
async fn output_files_without_artifact_service_are_listed() {
    let client = ScriptedClient::sequence(vec![exec_with_files()]);
    let tool = fixed_tool(&client);
    let result = run(&tool, &tool_ctx(), json!({"code": "1"})).await.unwrap();
    assert_eq!(result["files"], json!([]));
    assert_eq!(result["files_not_saved"], json!(["dot.png", "out.txt"]));
}

#[tokio::test(start_paused = true)]
async fn no_output_files_no_files_not_saved_key() {
    let client = ScriptedClient::sequence(vec![exec_ok("x\n")]);
    let tool = fixed_tool(&client);
    let result = run(&tool, &tool_ctx(), json!({"code": "1"})).await.unwrap();
    assert!(!result.contains_key("files_not_saved"));
}

#[tokio::test(start_paused = true)]
async fn input_artifact_load_error_is_a_tool_error() {
    let client = ScriptedClient::json("{}");
    let tool = fixed_tool(&client);
    let ctx = faulty_ctx(&["in.txt"], true);
    let text =
        execution_text(run(&tool, &ctx, json!({"code": "1", "input_files": ["in.txt"]})).await);
    assert!(
        text.starts_with("failed to load input file in.txt: "),
        "{text}"
    );
    assert_eq!(client.hits(), 0);
}

#[tokio::test(start_paused = true)]
async fn input_artifact_without_data_is_a_tool_error() {
    let client = ScriptedClient::json("{}");
    let tool = fixed_tool(&client);
    let ctx = faulty_ctx(&["in.txt"], false);
    let text =
        execution_text(run(&tool, &ctx, json!({"code": "1", "input_files": ["in.txt"]})).await);
    assert_eq!(
        text,
        "failed to load input file in.txt: artifact has no data"
    );
    assert_eq!(client.hits(), 0);
}

#[tokio::test(start_paused = true)]
async fn output_artifact_save_error_is_a_tool_error() {
    let client = ScriptedClient::sequence(vec![exec_with_files()]);
    let tool = fixed_tool(&client);
    let ctx = faulty_ctx(&[], false);
    let text = execution_text(run(&tool, &ctx, json!({"code": "1"})).await);
    assert!(
        text.starts_with("failed to save code execution artifact code_execution_call-1_0.png: "),
        "{text}"
    );
}

/// The stored sandbox is gone, but another call already stored a new one: that one is used and
/// no sandbox is created.
#[tokio::test(start_paused = true)]
async fn recovery_uses_a_name_another_call_stored() {
    let ctx = tool_ctx();
    ctx.state().set(SANDBOX_STATE_KEY, json!(SB1)).unwrap();
    let other_call = ctx.clone();
    let client = ScriptedClient::new(move |r| {
        if r.path == format!("/v1beta1/{SB1}:execute") {
            // Another call replaced the sandbox while this execute was in flight.
            other_call
                .state()
                .set(SANDBOX_STATE_KEY, json!(SB2))
                .unwrap();
            FakeResponse::json_status(404, NOT_FOUND)
        } else {
            exec_ok("y\n")
        }
    });
    let tool = engine_tool(&client);
    let result = run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    assert_eq!(result["stdout"], json!("y\n"));
    assert_eq!(creates(&client), 0);
    assert_eq!(stored(&ctx), json!(SB2));
    let requests = client.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path, format!("/v1beta1/{SB2}:execute"));
}

#[tokio::test(start_paused = true)]
async fn saved_png_artifact_has_the_exact_bytes_and_type() {
    let client = ScriptedClient::sequence(vec![exec_with_files()]);
    let tool = fixed_tool(&client);
    let ctx = artifact_ctx();
    run(&tool, &ctx, json!({"code": "1"})).await.unwrap();
    let loaded = ctx
        .artifacts()
        .unwrap()
        .load("code_execution_call-1_0.png")
        .await
        .unwrap();
    let blob = loaded.part.unwrap().inline_data.unwrap();
    assert_eq!(blob.mime_type, "image/png");
    let want = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
        .unwrap();
    assert_eq!(blob.data.as_ref(), want.as_slice());
}
