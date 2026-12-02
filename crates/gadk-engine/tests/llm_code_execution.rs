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
//! Files a code-executing Gemini response carries are saved as artifacts.

use std::any::Any;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::BoxStream;
use gadk_agent::{AgentError, Context, RunConfig, StreamingMode, Tool, ToolError};
use gadk_artifact::{
    ArtifactError, ArtifactService, DeleteRequest, GetArtifactVersionRequest,
    GetArtifactVersionResponse, InMemoryArtifactService, ListRequest, ListResponse, LoadRequest,
    LoadResponse, SaveRequest, SaveResponse, VersionsRequest, VersionsResponse,
};
use gadk_engine::llm::LlmAgentConfig;
use gadk_engine::llm::agent as llm_agent;
use gadk_engine::runner::{PluginConfig, RunOptions, Runner, RunnerConfig};
use gadk_genai::{
    Blob, CodeExecutionResult, Content, ExecutableCode, Part, ROLE_MODEL, ROLE_USER,
    ToolCodeExecution,
};
use gadk_model::{Llm, LlmRequest, LlmResponse, ModelError};
use gadk_platform::Platform;
use gadk_session::{CreateRequest, Event, InMemorySessionService, SessionService};

const PNG: &[u8] = b"\x89PNG-test-bytes";
const CSV: &[u8] = b"x,y\n1,1\n";

fn blob_part(mime: &str, data: &'static [u8], sig: &'static [u8]) -> Part {
    Part {
        inline_data: Some(Blob {
            mime_type: mime.into(),
            data: bytes::Bytes::from_static(data),
            ..Default::default()
        }),
        thought_signature: sig.to_vec().into(),
        ..Default::default()
    }
}

fn code_parts() -> Vec<Part> {
    vec![
        Part {
            executable_code: Some(ExecutableCode {
                code: "plot()".into(),
                ..Default::default()
            }),
            ..Default::default()
        },
        Part {
            code_execution_result: Some(CodeExecutionResult {
                output: "done".into(),
                ..Default::default()
            }),
            ..Default::default()
        },
        blob_part("image/png", PNG, b"sig-png"),
        blob_part("text/csv", CSV, b""),
    ]
}

/// Returns `code_parts()`; when streaming, one partial chunk with the same parts first.
struct CodeModel;

impl Llm for CodeModel {
    fn name(&self) -> &str {
        "gemini-3.8-flash"
    }
    fn generate_content(
        &self,
        _req: LlmRequest,
        stream: bool,
    ) -> BoxStream<'static, Result<LlmResponse, ModelError>> {
        let full = LlmResponse {
            content: Some(Content::from_parts(code_parts(), ROLE_MODEL)),
            ..Default::default()
        };
        let mut out = Vec::new();
        if stream {
            out.push(Ok(LlmResponse {
                partial: true,
                ..full.clone()
            }));
        }
        out.push(Ok(full));
        futures::stream::iter(out).boxed()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A tool that only turns on code execution in the request (gadk-engine cannot use
/// `gadk_tools::gemini::CodeExecution`).
struct CodeExecTool;

#[async_trait::async_trait]
impl Tool for CodeExecTool {
    fn name(&self) -> &str {
        "code_execution"
    }
    fn description(&self) -> &str {
        "runs code"
    }
    async fn process_request(&self, _ctx: &Context, req: &mut LlmRequest) -> Result<(), ToolError> {
        req.config
            .get_or_insert_with(Default::default)
            .tools
            .push(gadk_genai::Tool {
                code_execution: Some(ToolCodeExecution {}),
                ..Default::default()
            });
        Ok(())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An artifact service whose `save` always fails (every other call delegates to memory).
struct FailingArtifacts(InMemoryArtifactService);

#[async_trait::async_trait]
impl ArtifactService for FailingArtifacts {
    async fn save(&self, _req: SaveRequest) -> Result<SaveResponse, ArtifactError> {
        Err(ArtifactError::InvalidRequest("disk full".into()))
    }
    async fn load(&self, req: LoadRequest) -> Result<LoadResponse, ArtifactError> {
        self.0.load(req).await
    }
    async fn delete(&self, req: DeleteRequest) -> Result<(), ArtifactError> {
        self.0.delete(req).await
    }
    async fn list(&self, req: ListRequest) -> Result<ListResponse, ArtifactError> {
        self.0.list(req).await
    }
    async fn versions(&self, req: VersionsRequest) -> Result<VersionsResponse, ArtifactError> {
        self.0.versions(req).await
    }
    async fn get_artifact_version(
        &self,
        req: GetArtifactVersionRequest,
    ) -> Result<GetArtifactVersionResponse, ArtifactError> {
        self.0.get_artifact_version(req).await
    }
}

async fn run(
    with_tool: bool,
    artifacts: Option<Arc<dyn ArtifactService>>,
    mode: StreamingMode,
) -> (
    Vec<Result<Event, AgentError>>,
    Arc<dyn SessionService>,
    String,
) {
    let svc: Arc<dyn SessionService> = Arc::new(InMemorySessionService::new());
    let tools: Vec<Arc<dyn Tool>> = if with_tool {
        vec![Arc::new(CodeExecTool)]
    } else {
        vec![]
    };
    let agent = llm_agent::new(LlmAgentConfig {
        name: "coder".into(),
        model: Some(Arc::new(CodeModel)),
        tools,
        ..Default::default()
    })
    .unwrap();
    let runner = Runner::new(RunnerConfig {
        app_name: "app".into(),
        agent,
        session_service: svc.clone(),
        artifact_service: artifacts,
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
    let events = runner
        .run(
            "u",
            &session_id,
            Some(Content::from_text("plot it", ROLE_USER)),
            RunConfig {
                streaming_mode: mode,
                ..Default::default()
            },
            RunOptions::default(),
        )
        .collect::<Vec<_>>()
        .await;
    (events, svc, session_id)
}

fn model_events(events: &[Result<Event, AgentError>]) -> Vec<Event> {
    events
        .iter()
        .filter_map(|e| e.as_ref().ok())
        .filter(|e| e.author == "coder" && e.response.content.is_some())
        .cloned()
        .collect()
}

#[tokio::test]
async fn files_are_saved_as_artifacts_and_replaced_by_notes() {
    let store = Arc::new(InMemoryArtifactService::new());
    let (events, _svc, session_id) = run(true, Some(store.clone()), StreamingMode::None).await;
    let ev = model_events(&events).pop().unwrap();
    let parts = &ev.response.content.as_ref().unwrap().parts;
    let png = format!("code_execution_{}_0.png", ev.id);
    let csv = format!("code_execution_{}_1.csv", ev.id);
    // Code parts kept; files replaced by notes that keep the thought signature.
    assert_eq!(parts[0].executable_code.as_ref().unwrap().code, "plot()");
    assert_eq!(
        parts[1].code_execution_result.as_ref().unwrap().output,
        "done"
    );
    assert_eq!(parts[2].text, format!("Saved as artifact: {png}."));
    assert_eq!(parts[2].thought_signature.as_ref(), b"sig-png");
    assert!(parts[2].inline_data.is_none());
    assert_eq!(parts[3].text, format!("Saved as artifact: {csv}."));
    // Both recorded on the event, at version 1 for a new artifact (use whatever first version
    // InMemoryArtifactService returns).
    let delta = ev.actions.artifact_delta.clone().unwrap_or_default();
    assert!(
        delta.contains_key(&png) && delta.contains_key(&csv),
        "{delta:?}"
    );
    // Stored bytes and MIME types.
    for (name, mime, data) in [(&png, "image/png", PNG), (&csv, "text/csv", CSV)] {
        let loaded = store
            .load(LoadRequest {
                app_name: "app".into(),
                user_id: "u".into(),
                session_id: session_id.clone(),
                file_name: name.clone(),
                version: delta[name],
            })
            .await
            .unwrap();
        let blob = loaded.part.unwrap().inline_data.unwrap();
        assert_eq!((blob.mime_type.as_str(), blob.data.as_ref()), (mime, data));
    }
}

#[tokio::test]
async fn under_sse_partials_stay_and_the_final_event_is_saved() {
    let store = Arc::new(InMemoryArtifactService::new());
    let (events, _svc, _sid) = run(true, Some(store), StreamingMode::Sse).await;
    let evs = model_events(&events);
    let partial = evs.iter().find(|e| e.response.partial).unwrap();
    assert!(
        partial.response.content.as_ref().unwrap().parts[2]
            .inline_data
            .is_some()
    );
    let last = evs.iter().rfind(|e| !e.response.partial).unwrap();
    assert!(
        last.response.content.as_ref().unwrap().parts[2]
            .text
            .starts_with("Saved as artifact: code_execution_")
    );
}

#[tokio::test]
async fn without_an_artifact_service_the_response_is_unchanged() {
    let (events, _svc, _sid) = run(true, None, StreamingMode::None).await;
    let ev = model_events(&events).pop().unwrap();
    assert_eq!(ev.response.content.unwrap().parts, code_parts());
}

#[tokio::test]
async fn without_code_execution_in_the_request_the_response_is_unchanged() {
    let (events, _svc, _sid) = run(
        false,
        Some(Arc::new(InMemoryArtifactService::new())),
        StreamingMode::None,
    )
    .await;
    let ev = model_events(&events).pop().unwrap();
    assert_eq!(ev.response.content.unwrap().parts, code_parts());
}

#[tokio::test]
async fn a_failed_save_fails_the_run() {
    let (events, _svc, _sid) = run(
        true,
        Some(Arc::new(FailingArtifacts(InMemoryArtifactService::new()))),
        StreamingMode::None,
    )
    .await;
    let err = events.iter().find_map(|e| e.as_ref().err()).unwrap();
    assert!(
        err.to_string()
            .contains("failed to save code execution artifact code_execution_")
            && err.to_string().contains("disk full"),
        "{err}"
    );
    for ev in model_events(&events) {
        assert!(
            ev.actions
                .artifact_delta
                .as_ref()
                .is_none_or(|d| d.is_empty()),
            "{:?}",
            ev.actions.artifact_delta
        );
    }
}
