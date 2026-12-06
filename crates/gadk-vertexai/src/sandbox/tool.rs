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

//! The `execute_code` tool: runs model-written code in an Agent Engine sandbox, one sandbox per
//! session.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use gadk_agent::{Context, RunnableTool, Tool, ToolError};
use gadk_genai::{FunctionDeclaration, Part};
use serde_json::{Map, Value, json};

use super::client::{
    ExecuteRequest, ExecuteResult, SandboxClient, SandboxFile, SandboxLanguage, SandboxOptions,
    SandboxSpec, location_of,
};
use crate::VertexError;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A session's identity: `(app_name, user_id, session_id)`.
type SessionKey = (String, String, String);

/// The per-session create locks.
type LockMap = parking_lot::Mutex<HashMap<SessionKey, Arc<tokio::sync::Mutex<()>>>>;

/// The session state key that holds the session's sandbox name.
pub const SANDBOX_STATE_KEY: &str = "code_execution_sandbox";

/// The tool's name.
const NAME: &str = "execute_code";

/// Where [`SandboxCodeExecution`] runs code.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxTarget {
    /// One existing sandbox (`projects/*/locations/*/reasoningEngines/*/sandboxEnvironments/*`)
    /// shared by every session. It is never created or replaced.
    #[non_exhaustive]
    Sandbox(String),
    /// A sandbox per session, created under the reasoning engine `engine`
    /// (`projects/*/locations/*/reasoningEngines/*`) from `spec` on the session's first call.
    /// Its name is kept in the session state under [`SANDBOX_STATE_KEY`], and an expired or
    /// deleted sandbox is replaced by a new one.
    #[non_exhaustive]
    Engine {
        /// The reasoning engine resource name.
        engine: String,
        /// The spec new sandboxes are created from.
        spec: SandboxSpec,
    },
}

impl SandboxTarget {
    /// The fixed sandbox `name`.
    pub fn sandbox(name: impl Into<String>) -> Self {
        Self::Sandbox(name.into())
    }

    /// A sandbox per session under the reasoning engine `engine`, created from `spec`.
    pub fn engine(engine: impl Into<String>, spec: SandboxSpec) -> Self {
        Self::Engine {
            engine: engine.into(),
            spec,
        }
    }

    /// The sandbox or engine resource name.
    fn resource_name(&self) -> &str {
        match self {
            Self::Sandbox(name) => name,
            Self::Engine { engine, .. } => engine,
        }
    }
}

/// The `execute_code` tool: runs the model's code in a Vertex AI Agent Engine sandbox and returns
/// `{"stdout", "stderr", "exit_status", "files"}`.
///
/// With [`SandboxTarget::Engine`] each session gets its own sandbox, created on its first call
/// (concurrent first calls of one session create one sandbox) and recreated when it has expired.
/// The one-sandbox-per-session guarantee holds for calls through one tool instance in one
/// process: separate tool instances, processes, or concurrent invocations that each load their
/// own copy of the session may create more than one. If a call is cancelled or `create` hits
/// the [operation timeout](SandboxOptions::operation_timeout), the sandbox may still be created
/// server-side without its name being stored, and lives until its TTL.
/// With [`SandboxTarget::Sandbox`] every call runs in that one sandbox.
pub struct SandboxCodeExecution {
    client: Arc<SandboxClient>,
    target: SandboxTarget,
    language: SandboxLanguage,
    description: String,
    locks: LockMap,
}

impl std::fmt::Debug for SandboxCodeExecution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxCodeExecution")
            .field("target", &self.target)
            .field("language", &self.language)
            .finish_non_exhaustive()
    }
}

impl SandboxCodeExecution {
    /// A tool running code at `target`, with a [`SandboxClient`] for the target's location built
    /// from `opts`. The language is the engine spec's language, or Python for a fixed sandbox
    /// (see [`with_language`](Self::with_language)).
    ///
    /// # Errors
    ///
    /// `invalid sandbox resource name: <name>` when the target's name has no location, or the
    /// [`SandboxClient::new`] error.
    pub fn new(target: SandboxTarget, opts: SandboxOptions) -> Result<Self, BoxError> {
        let name = target.resource_name();
        let location =
            location_of(name).ok_or_else(|| format!("invalid sandbox resource name: {name}"))?;
        let client = SandboxClient::new(location, opts)?;
        let language = match &target {
            SandboxTarget::Engine { spec, .. } => spec.language,
            SandboxTarget::Sandbox(_) => SandboxLanguage::Python,
        };
        Ok(Self {
            client: Arc::new(client),
            target,
            language,
            description: describe(language),
            locks: LockMap::default(),
        })
    }

    /// Sets the language the tool tells the model to write: a fixed sandbox's language. For an
    /// engine target it also becomes the language of the sandboxes the tool creates.
    #[must_use]
    pub fn with_language(mut self, language: SandboxLanguage) -> Self {
        self.language = language;
        self.description = describe(language);
        if let SandboxTarget::Engine { spec, .. } = &mut self.target {
            spec.language = language;
        }
        self
    }

    /// Runs `req` in the session's sandbox, creating it first if the session has none, and
    /// replacing it once if it has expired.
    async fn execute_in_session(
        &self,
        ctx: &Context,
        engine: &str,
        spec: &SandboxSpec,
        req: &ExecuteRequest,
    ) -> Result<ExecuteResult, ToolError> {
        let name = match stored_name(ctx) {
            Some(name) => name,
            None => self.ensure_sandbox(ctx, engine, spec, None).await?,
        };
        let err = match self.client.execute(&name, req).await {
            Ok(result) => return Ok(result),
            Err(err) => err,
        };
        if !self.is_expired(&name, err.as_ref()).await? {
            return Err(execute_failed(err));
        }
        let name = self.ensure_sandbox(ctx, engine, spec, Some(&name)).await?;
        self.client
            .execute(&name, req)
            .await
            .map_err(execute_failed)
    }

    /// Under the session lock: the stored sandbox name, unless it is absent or equals `dead`, in
    /// which case a new sandbox is created and its name stored.
    async fn ensure_sandbox(
        &self,
        ctx: &Context,
        engine: &str,
        spec: &SandboxSpec,
        dead: Option<&str>,
    ) -> Result<String, ToolError> {
        let lease = self.session_lock(ctx);
        let _guard = lease.entry.lock().await;
        match stored_name(ctx) {
            Some(name) if dead != Some(name.as_str()) => Ok(name),
            _ => self.create(ctx, engine, spec).await,
        }
        // `_guard` drops before `lease`, which then prunes the entry.
    }

    /// Creates a sandbox and stores its name in the session state.
    async fn create(
        &self,
        ctx: &Context,
        engine: &str,
        spec: &SandboxSpec,
    ) -> Result<String, ToolError> {
        let sandbox = self
            .client
            .create(engine, spec)
            .await
            .map_err(|e| ToolError::Execution(format!("sandbox create failed: {e}").into()))?;
        ctx.state()
            .set(SANDBOX_STATE_KEY, Value::String(sandbox.name.clone()))
            .map_err(|e| {
                ToolError::Execution(format!("failed to store the sandbox name: {e}").into())
            })?;
        Ok(sandbox.name)
    }

    /// Whether `err` from executing in `name` means the sandbox is gone: a 404, or a
    /// `FAILED_PRECONDITION` while `get` says the sandbox is gone or no longer usable.
    async fn is_expired(
        &self,
        name: &str,
        err: &(dyn std::error::Error + Send + Sync + 'static),
    ) -> Result<bool, ToolError> {
        let Some(vertex) = err.downcast_ref::<VertexError>() else {
            return Ok(false);
        };
        if vertex.is_not_found() {
            return Ok(true);
        }
        if vertex.code.as_deref() != Some("FAILED_PRECONDITION") {
            return Ok(false);
        }
        match self.client.get(name).await {
            Ok(sandbox) => Ok(!sandbox.state.is_usable()),
            Err(e)
                if e.downcast_ref::<VertexError>()
                    .is_some_and(VertexError::is_not_found) =>
            {
                Ok(true)
            }
            Err(e) => Err(ToolError::Execution(
                format!("sandbox execute failed: {err}; sandbox get failed: {e}").into(),
            )),
        }
    }

    /// The create lock of `ctx`'s session, cloned from the map or inserted into it.
    fn session_lock(&self, ctx: &Context) -> SessionLease<'_> {
        let key = (
            ctx.app_name().to_string(),
            ctx.user_id().to_string(),
            ctx.session_id().to_string(),
        );
        let entry = self.locks.lock().entry(key.clone()).or_default().clone();
        SessionLease {
            locks: &self.locks,
            key,
            entry,
        }
    }

    /// The number of sessions with a create lock in the map.
    #[cfg(test)]
    fn lock_count(&self) -> usize {
        self.locks.lock().len()
    }
}

/// A session's create lock, removed from the map on drop when no one else holds it.
struct SessionLease<'a> {
    locks: &'a LockMap,
    key: SessionKey,
    entry: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for SessionLease<'_> {
    fn drop(&mut self) {
        let mut locks = self.locks.lock();
        // The map's reference and this one: no other caller holds or waits for the lock.
        if Arc::strong_count(&self.entry) == 2 {
            locks.remove(&self.key);
        }
        // Release this reference while the map is locked too, so every count change of an
        // entry happens under the map lock and the last holder always sees 2.
        drop(std::mem::take(&mut self.entry));
    }
}

#[async_trait]
impl Tool for SandboxCodeExecution {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn declaration(&self) -> Option<FunctionDeclaration> {
        Some(FunctionDeclaration {
            name: NAME.into(),
            description: self.description.clone(),
            parameters_json_schema: Some(json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string"},
                    "input_files": {"type": "array", "items": {"type": "string"}},
                },
                "required": ["code"],
            })),
            ..Default::default()
        })
    }

    fn as_runnable(&self) -> Option<&dyn RunnableTool> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait]
impl RunnableTool for SandboxCodeExecution {
    /// Runs `args.code` and returns `{"stdout", "stderr", "exit_status", "files"}`. `files` lists
    /// the artifact names of the files the code wrote; when files were written and there is no
    /// artifact service, the result has `files_not_saved` (the sandbox file names) instead of
    /// saving them. Failures the model can correct come back as `{"error", "error_code"}`
    /// results: `INVALID_ARGUMENTS` for malformed arguments, `INPUT_FILE_NOT_FOUND` when an
    /// input file is not an artifact, and `NO_ARTIFACT_SERVICE` when input files are requested
    /// without an artifact service.
    async fn run(&self, ctx: Context, args: Value) -> Result<Map<String, Value>, ToolError> {
        let Some(code) = args.get("code").and_then(Value::as_str) else {
            return Ok(error_result(
                "INVALID_ARGUMENTS",
                "execute_code needs a string \"code\" argument",
            ));
        };
        let names = match input_files(&args) {
            Some(names) => names,
            None => {
                return Ok(error_result(
                    "INVALID_ARGUMENTS",
                    "\"input_files\" must be a list of artifact names",
                ));
            }
        };
        let files = match load_input_files(&ctx, &names).await? {
            Ok(files) => files,
            Err(result) => return Ok(result),
        };
        let req = ExecuteRequest::new(code).with_files(files);
        let mut result = match &self.target {
            SandboxTarget::Sandbox(name) => self
                .client
                .execute(name, &req)
                .await
                .map_err(execute_failed)?,
            SandboxTarget::Engine { engine, spec } => {
                self.execute_in_session(&ctx, engine, spec, &req).await?
            }
        };
        let outputs = std::mem::take(&mut result.files);
        let mut saved = Vec::new();
        let mut not_saved = Vec::new();
        match ctx.artifacts() {
            Some(artifacts) => {
                let call_id = ctx.function_call_id();
                for (i, file) in outputs.into_iter().enumerate() {
                    let name = format!(
                        "code_execution_{call_id}_{i}.{}",
                        gadk_artifact::file_extension(&file.mime_type)
                    );
                    let part = Part::from_bytes(Bytes::from(file.data), &file.mime_type);
                    artifacts.save(&name, part).await.map_err(|e| {
                        ToolError::Execution(
                            format!("failed to save code execution artifact {name}: {e}").into(),
                        )
                    })?;
                    saved.push(Value::String(name));
                }
            }
            None => not_saved.extend(outputs.into_iter().map(|f| Value::String(f.name))),
        }
        let mut map = result_map(result, saved);
        if !not_saved.is_empty() {
            map.insert("files_not_saved".into(), Value::Array(not_saved));
        }
        Ok(map)
    }
}

/// Loads the artifacts `names` as sandbox files. The inner `Err` is an error result for the
/// model: no artifact service, or a name that is not an artifact of the session.
async fn load_input_files(
    ctx: &Context,
    names: &[String],
) -> Result<Result<Vec<SandboxFile>, Map<String, Value>>, ToolError> {
    if names.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let Some(artifacts) = ctx.artifacts() else {
        return Ok(Err(error_result(
            "NO_ARTIFACT_SERVICE",
            "input_files needs an artifact service",
        )));
    };
    let listed = artifacts
        .list()
        .await
        .map_err(|e| ToolError::Execution(format!("failed to list artifacts: {e}").into()))?;
    if let Some(name) = names.iter().find(|n| !listed.file_names.contains(n)) {
        return Ok(Err(error_result(
            "INPUT_FILE_NOT_FOUND",
            &format!("input file \"{name}\" is not an artifact of this session"),
        )));
    }
    let mut files = Vec::with_capacity(names.len());
    for name in names {
        let failed = |why: &dyn std::fmt::Display| {
            ToolError::Execution(format!("failed to load input file {name}: {why}").into())
        };
        let loaded = artifacts.load(name).await.map_err(|e| failed(&e))?;
        let part = loaded.part.ok_or_else(|| failed(&"artifact has no data"))?;
        let file = match part.inline_data {
            Some(blob) => SandboxFile::new(name, blob.mime_type, blob.data.to_vec()),
            None if !part.text.is_empty() => {
                SandboxFile::new(name, "text/plain", part.text.into_bytes())
            }
            None => return Err(failed(&"artifact has no data")),
        };
        files.push(file);
    }
    Ok(Ok(files))
}

/// The tool description for `language`.
fn describe(language: SandboxLanguage) -> String {
    format!(
        "Runs {} code in a stateful sandbox and returns its printed output. Variables and files \
         persist between calls in this session. Files the code writes are saved as artifacts.",
        language.display_name()
    )
}

/// The `input_files` artifact names (empty when absent); `None` for anything but a list of
/// strings.
fn input_files(args: &Value) -> Option<Vec<String>> {
    match args.get("input_files") {
        None => Some(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_string))
            .collect(),
        Some(_) => None,
    }
}

/// The session's stored sandbox name, when it is a non-empty string.
fn stored_name(ctx: &Context) -> Option<String> {
    match ctx.state().get(SANDBOX_STATE_KEY) {
        Ok(Value::String(name)) if !name.is_empty() => Some(name),
        _ => None,
    }
}

/// `sandbox execute failed: {e}`.
fn execute_failed(e: BoxError) -> ToolError {
    ToolError::Execution(format!("sandbox execute failed: {e}").into())
}

/// The tool result: `stdout`, `stderr`, `exit_status` (when known) and `files`.
fn result_map(result: ExecuteResult, files: Vec<Value>) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("stdout".into(), Value::String(result.stdout));
    map.insert("stderr".into(), Value::String(result.stderr));
    if let Some(status) = result.exit_status {
        map.insert("exit_status".into(), Value::from(status));
    }
    map.insert("files".into(), Value::Array(files));
    map
}

/// `{"error": text, "error_code": code}`.
fn error_result(code: &str, text: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("error".into(), Value::String(text.into()));
    map.insert("error_code".into(), Value::String(code.into()));
    map
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "tool_tests.rs"]
mod tool_tests;
