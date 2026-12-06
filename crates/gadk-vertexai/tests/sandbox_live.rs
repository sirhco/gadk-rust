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

//! Live round trip of the `execute_code` tool against a real Agent Engine sandbox.
//!
//! Set `GADK_SANDBOX_ENGINE` to a reasoning engine the Application Default Credentials can use
//! (`projects/*/locations/*/reasoningEngines/*`). The test runs three calls in one session: a
//! print, a read of the state the first call left behind, and a run that reads an input artifact
//! and writes an output file. It then deletes the session's sandbox, even when an assertion
//! fails. With the variable unset it prints a skip line and returns.
//!
//! `GADK_SANDBOX_ENGINE=projects/my-project/locations/us-central1/reasoningEngines/123 \
//! cargo test -p gadk-vertexai --test sandbox_live -- --ignored --nocapture`

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::FutureExt as _;
use gadk_agent::{AgentError, Artifacts, Context, ContextDelta, RunnableTool};
use gadk_artifact::{
    ArtifactService, InMemoryArtifactService, ListRequest, ListResponse, LoadRequest, LoadResponse,
    SaveRequest, SaveResponse,
};
use gadk_genai::Part;
use gadk_vertexai::VertexError;
use gadk_vertexai::sandbox::{
    SANDBOX_STATE_KEY, SandboxClient, SandboxCodeExecution, SandboxOptions, SandboxSpec,
    SandboxState, SandboxTarget, location_of,
};
use serde_json::{Map, Value, json};

/// An in-memory artifact service behind the [`Artifacts`] interface the tool sees.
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

/// A context for one tool call. Contexts made by `with_delta` from the same base share its
/// session, so the sandbox name stored by the first call is found by the later ones.
fn call_ctx(base: &Context, call_id: &str) -> Context {
    base.with_delta(ContextDelta {
        function_call_id: Some(call_id.into()),
        ..Default::default()
    })
}

async fn run(tool: &SandboxCodeExecution, ctx: &Context, args: Value) -> Map<String, Value> {
    let result = RunnableTool::run(tool, ctx.clone(), args).await;
    let map = result.expect("execute_code returned a tool error");
    println!("result: {map:?}");
    map
}

fn stdout(map: &Map<String, Value>) -> &str {
    map.get("stdout")
        .and_then(Value::as_str)
        .expect("result has a stdout string")
}

/// The three calls of the round trip, in one session.
async fn run_steps(tool: &SandboxCodeExecution, base: &Context, artifacts: &Arc<dyn Artifacts>) {
    // 1. Set a variable and print.
    let first = run(
        tool,
        &call_ctx(base, "call-1"),
        json!({"code": "x = 41\nprint(\"ready\")"}),
    )
    .await;
    assert!(stdout(&first).contains("ready"), "step 1 stdout: {first:?}");

    // 2. The variable from step 1 is still there.
    let second = run(
        tool,
        &call_ctx(base, "call-2"),
        json!({"code": "print(x + 1)"}),
    )
    .await;
    assert!(stdout(&second).contains("42"), "step 2 stdout: {second:?}");

    // 3. Read an input artifact and write an output file.
    artifacts
        .save(
            "in.txt",
            Part::from_bytes(Bytes::from_static(b"hello input"), "text/plain"),
        )
        .await
        .expect("saving the input artifact");
    let third = run(
        tool,
        &call_ctx(base, "call-3"),
        json!({
            "code": "print(open(\"in.txt\").read().upper())\n\
                     open(\"out.txt\", \"w\").write(\"done\")",
            "input_files": ["in.txt"],
        }),
    )
    .await;
    assert!(
        stdout(&third).contains("HELLO INPUT"),
        "step 3 stdout: {third:?}"
    );
    assert_eq!(
        third.get("files"),
        Some(&json!(["code_execution_call-3_0.txt"])),
        "step 3 files: {third:?}"
    );
    let saved = artifacts
        .load("code_execution_call-3_0.txt")
        .await
        .expect("loading the output artifact")
        .part
        .expect("output artifact has a part");
    let data = saved.inline_data.expect("output artifact is inline data");
    assert_eq!(std::str::from_utf8(&data.data).unwrap(), "done");
}

/// Asserts `ok` when no step panicked. When one did, the check only prints, so the original
/// panic is the one that reaches the harness.
fn verify(steps_panicked: bool, ok: bool, msg: String) {
    if ok {
        return;
    }
    if steps_panicked {
        println!("cleanup check failed (a step already failed): {msg}");
    } else {
        panic!("{msg}");
    }
}

/// Deletes the session's sandbox and checks it is gone: a typed not-found get, or a terminated
/// or deleted state. With `steps_panicked` the outcome is only printed.
async fn cleanup(base: &Context, steps_panicked: bool) {
    let Some(name) = base
        .state()
        .get(SANDBOX_STATE_KEY)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
    else {
        println!("no sandbox name in session state; nothing to delete");
        return;
    };
    let location = location_of(&name).expect("sandbox name has a location");
    let client = SandboxClient::new(location, SandboxOptions::default()).expect("sandbox client");
    if let Err(e) = client.delete(&name).await {
        println!("delete {name} failed: {e}");
        verify(
            steps_panicked,
            false,
            format!("deleting the sandbox {name}: {e}"),
        );
        return;
    }
    println!("deleted {name}");
    match client.get(&name).await {
        Err(e) => {
            println!("get after delete: {e}");
            let not_found = e
                .downcast_ref::<VertexError>()
                .is_some_and(VertexError::is_not_found);
            verify(
                steps_panicked,
                not_found,
                format!("get after delete failed with an unexpected error: {e}"),
            );
        }
        Ok(sandbox) => {
            println!("state after delete: {:?}", sandbox.state);
            let gone = matches!(
                sandbox.state,
                SandboxState::Terminated | SandboxState::Deleted
            );
            verify(
                steps_panicked,
                gone,
                format!("sandbox still usable after delete: {sandbox:?}"),
            );
        }
    }
}

#[tokio::test]
#[ignore = "live: needs GADK_SANDBOX_ENGINE and ADC"]
async fn sandbox_code_execution_live() {
    let Some(engine) = std::env::var("GADK_SANDBOX_ENGINE")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipping sandbox_code_execution_live: GADK_SANDBOX_ENGINE is not set");
        return;
    };

    let artifacts: Arc<dyn Artifacts> = Arc::new(TestArtifacts {
        service: InMemoryArtifactService::new(),
    });
    let base = Context::builder().artifacts(artifacts.clone()).build();
    let spec = SandboxSpec::new().with_ttl(Duration::from_secs(900));
    let tool = SandboxCodeExecution::new(
        SandboxTarget::engine(engine, spec),
        SandboxOptions::default(),
    )
    .expect("building the execute_code tool");

    // Clean up even when a step fails, then rethrow the failure.
    let outcome = AssertUnwindSafe(run_steps(&tool, &base, &artifacts))
        .catch_unwind()
        .await;
    cleanup(&base, outcome.is_err()).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}
