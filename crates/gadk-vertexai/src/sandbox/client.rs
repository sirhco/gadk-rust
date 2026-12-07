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

//! The sandbox REST client and its types.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gadk_model::HttpClient;
use gadk_platform::env::{EnvProvider, ProcessEnv};
use google_cloud_auth::credentials::Credentials;
use http::Method;
use serde_json::{Value, json};

use crate::client::VertexClient;
use crate::config::resolve;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "client_tests.rs"]
mod client_tests;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long `create` and `delete` wait for their operation when
/// [`SandboxOptions::operation_timeout`] is `None`.
const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(600);

/// How a [`SandboxClient`] reaches Vertex AI.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct SandboxOptions {
    /// The base URL; `None` (or empty) = `https://{location}-aiplatform.googleapis.com`.
    pub endpoint: Option<String>,
    /// The credentials sent with every request; `None` resolves Application Default
    /// Credentials through [`env`](Self::env) with the `cloud-platform` scope.
    pub credentials: Option<Credentials>,
    /// Send no credentials.
    pub without_authentication: bool,
    /// The HTTP client; `None` builds a reqwest client.
    pub http_client: Option<Arc<dyn HttpClient>>,
    /// Where `GOOGLE_APPLICATION_CREDENTIALS` is read; `None` = the process environment.
    pub env: Option<Arc<dyn EnvProvider>>,
    /// How long `create` and `delete` wait for their operation; `None` = 600 s. A `create` that
    /// times out may still create the sandbox server-side, which then lives until its TTL.
    pub operation_timeout: Option<Duration>,
}

impl SandboxOptions {
    /// Sets [`endpoint`](Self::endpoint).
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Sets [`credentials`](Self::credentials).
    #[must_use]
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// Sets [`without_authentication`](Self::without_authentication): send no credentials.
    #[must_use]
    pub fn without_authentication(mut self) -> Self {
        self.without_authentication = true;
        self
    }

    /// Sets [`http_client`](Self::http_client).
    #[must_use]
    pub fn with_http_client(mut self, http_client: Arc<dyn HttpClient>) -> Self {
        self.http_client = Some(http_client);
        self
    }

    /// Sets [`env`](Self::env).
    #[must_use]
    pub fn with_env(mut self, env: Arc<dyn EnvProvider>) -> Self {
        self.env = Some(env);
        self
    }

    /// Sets [`operation_timeout`](Self::operation_timeout).
    #[must_use]
    pub fn with_operation_timeout(mut self, timeout: Duration) -> Self {
        self.operation_timeout = Some(timeout);
        self
    }
}

impl std::fmt::Debug for SandboxOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxOptions")
            .field("endpoint", &self.endpoint)
            .field("credentials", &self.credentials.is_some())
            .field("without_authentication", &self.without_authentication)
            .field("http_client", &self.http_client.is_some())
            .field("env", &self.env.is_some())
            .field("operation_timeout", &self.operation_timeout)
            .finish()
    }
}

/// The language a sandbox runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxLanguage {
    /// Python (`LANGUAGE_PYTHON`).
    #[default]
    Python,
    /// JavaScript (`LANGUAGE_JAVASCRIPT`).
    JavaScript,
}

impl SandboxLanguage {
    /// The language's name for people: `"Python"` or `"JavaScript"`.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Python => "Python",
            Self::JavaScript => "JavaScript",
        }
    }

    fn wire(self) -> &'static str {
        match self {
            Self::Python => "LANGUAGE_PYTHON",
            Self::JavaScript => "LANGUAGE_JAVASCRIPT",
        }
    }
}

/// The machine a sandbox runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxMachine {
    /// The service's default machine (no `machineConfig` is sent).
    #[default]
    Default,
    /// 4 vCPUs and 4 GiB of RAM (`MACHINE_CONFIG_VCPU4_RAM4GIB`).
    Vcpu4Ram4Gib,
}

/// What [`SandboxClient::create`] creates.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SandboxSpec {
    /// The sandbox's display name.
    pub display_name: String,
    /// The language the sandbox runs.
    pub language: SandboxLanguage,
    /// The machine the sandbox runs on.
    pub machine: SandboxMachine,
    /// The sandbox's time to live (whole seconds are sent); `None` = the service's default.
    pub ttl: Option<Duration>,
}

impl Default for SandboxSpec {
    fn default() -> Self {
        Self {
            display_name: "gadk code execution".to_owned(),
            language: SandboxLanguage::default(),
            machine: SandboxMachine::default(),
            ttl: None,
        }
    }
}

impl SandboxSpec {
    /// The default spec: display name `gadk code execution`, Python, the default machine and
    /// the service's default TTL.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`display_name`](Self::display_name).
    #[must_use]
    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = display_name.into();
        self
    }

    /// Sets [`language`](Self::language).
    #[must_use]
    pub fn with_language(mut self, language: SandboxLanguage) -> Self {
        self.language = language;
        self
    }

    /// Sets [`machine`](Self::machine).
    #[must_use]
    pub fn with_machine(mut self, machine: SandboxMachine) -> Self {
        self.machine = machine;
        self
    }

    /// Sets [`ttl`](Self::ttl). The TTL is sent in whole seconds (rounded down).
    #[must_use]
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = Some(ttl);
        self
    }

    fn body(&self) -> Value {
        let mut env = json!({"codeLanguage": self.language.wire()});
        if self.machine == SandboxMachine::Vcpu4Ram4Gib {
            env["machineConfig"] = json!("MACHINE_CONFIG_VCPU4_RAM4GIB");
        }
        let mut body = json!({
            "displayName": self.display_name,
            "spec": {"codeExecutionEnvironment": env},
        });
        if let Some(ttl) = self.ttl {
            body["ttl"] = json!(format!("{}s", ttl.as_secs()));
        }
        body
    }
}

/// A sandbox's lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxState {
    /// No state was given (`STATE_UNSPECIFIED`, 0).
    Unspecified,
    /// Being set up (`STATE_PROVISIONING`, 1).
    Provisioning,
    /// Ready for executes (`STATE_RUNNING`, 2).
    Running,
    /// Being torn down (`STATE_DEPROVISIONING`, 3).
    Deprovisioning,
    /// Stopped for good (`STATE_TERMINATED`, 4).
    Terminated,
    /// Deleted (`STATE_DELETED`, 5).
    Deleted,
    /// Paused (`STATE_PAUSED`, 6).
    Paused,
    /// Being paused (`STATE_PAUSING`, 7).
    Pausing,
    /// Being resumed (`STATE_RESUMING`, 8).
    Resuming,
    /// Being stopped (`STATE_STOPPING`, 9).
    Stopping,
    /// A state this client does not know: the text of the JSON value (`42` → `"42"`,
    /// `"STATE_NEW"` → `"STATE_NEW"`).
    Other(String),
}

/// The known states in wire order (enum number = index), with their wire names.
const STATES: [(SandboxState, &str); 10] = [
    (SandboxState::Unspecified, "STATE_UNSPECIFIED"),
    (SandboxState::Provisioning, "STATE_PROVISIONING"),
    (SandboxState::Running, "STATE_RUNNING"),
    (SandboxState::Deprovisioning, "STATE_DEPROVISIONING"),
    (SandboxState::Terminated, "STATE_TERMINATED"),
    (SandboxState::Deleted, "STATE_DELETED"),
    (SandboxState::Paused, "STATE_PAUSED"),
    (SandboxState::Pausing, "STATE_PAUSING"),
    (SandboxState::Resuming, "STATE_RESUMING"),
    (SandboxState::Stopping, "STATE_STOPPING"),
];

impl SandboxState {
    /// Running or provisioning: the sandbox can take executes now or soon.
    pub fn is_usable(&self) -> bool {
        matches!(self, Self::Running | Self::Provisioning)
    }

    /// Reads a protojson enum: a number (enum-encoding=int) or a `STATE_*` name. An absent (or
    /// null) state is [`Unspecified`](Self::Unspecified).
    fn from_json(value: Option<&Value>) -> Self {
        let known = match value {
            None | Some(Value::Null) => return Self::Unspecified,
            Some(Value::Number(n)) => n
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| STATES.get(i)),
            Some(Value::String(s)) => STATES.iter().find(|(_, name)| name == s),
            Some(_) => None,
        };
        match (known, value) {
            (Some((state, _)), _) => state.clone(),
            (None, Some(Value::String(s))) => Self::Other(s.clone()),
            (None, Some(v)) => Self::Other(v.to_string()),
            (None, None) => Self::Unspecified,
        }
    }
}

/// A sandbox, as [`SandboxClient::create`] and [`SandboxClient::get`] return it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sandbox {
    /// The resource name,
    /// `projects/*/locations/*/reasoningEngines/*/sandboxEnvironments/*`.
    pub name: String,
    /// The lifecycle state.
    pub state: SandboxState,
    /// When the sandbox expires (RFC 3339), if the service said.
    pub expire_time: Option<String>,
}

impl Sandbox {
    /// A sandbox named `name` in `state`, without an expiry time.
    pub fn new(name: impl Into<String>, state: SandboxState) -> Self {
        Self {
            name: name.into(),
            state,
            expire_time: None,
        }
    }

    /// Sets [`expire_time`](Self::expire_time).
    #[must_use]
    pub fn with_expire_time(mut self, expire_time: impl Into<String>) -> Self {
        self.expire_time = Some(expire_time.into());
        self
    }

    fn from_json(value: &Value) -> Self {
        Self {
            name: value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            state: SandboxState::from_json(value.get("state")),
            expire_time: value
                .get("expireTime")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }
}

/// A file sent to or returned from a sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SandboxFile {
    /// The file name (a path relative to the sandbox's working directory).
    pub name: String,
    /// The MIME type.
    pub mime_type: String,
    /// The content.
    pub data: Vec<u8>,
}

impl SandboxFile {
    /// A file `name` of type `mime_type` holding `data`.
    pub fn new(name: impl Into<String>, mime_type: impl Into<String>, data: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            mime_type: mime_type.into(),
            data,
        }
    }
}

/// What [`SandboxClient::execute`] runs: code plus input files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExecuteRequest {
    /// The source code.
    pub code: String,
    /// Files written to the sandbox before the code runs.
    pub files: Vec<SandboxFile>,
}

impl ExecuteRequest {
    /// A request running `code` with no input files.
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            files: Vec::new(),
        }
    }

    /// Sets [`files`](Self::files).
    #[must_use]
    pub fn with_files(mut self, files: Vec<SandboxFile>) -> Self {
        self.files = files;
        self
    }
}

/// What an execute produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExecuteResult {
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
    /// The exit status, if the sandbox reported one.
    pub exit_status: Option<i64>,
    /// Files the code wrote.
    pub files: Vec<SandboxFile>,
}

impl ExecuteResult {
    /// Decodes an execute response's `outputs`.
    fn from_json(value: &Value) -> Result<Self, BoxError> {
        let mut result = Self::default();
        let Some(outputs) = value.get("outputs").and_then(Value::as_array) else {
            return Ok(result);
        };
        for chunk in outputs {
            let mime_type = chunk
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let file_name = chunk
                .pointer("/metadata/attributes/file_name")
                .and_then(Value::as_str);
            if let Some(encoded_name) = file_name {
                let name = String::from_utf8_lossy(&decode(encoded_name)?).into_owned();
                let data = decode(
                    chunk
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )?;
                let mime_type = if mime_type.is_empty() {
                    gadk_artifact::mime_type_for_file_name(&name).to_owned()
                } else {
                    mime_type.to_owned()
                };
                result.files.push(SandboxFile {
                    name,
                    mime_type,
                    data,
                });
            } else if mime_type == "application/json" {
                let data = decode(
                    chunk
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )?;
                if data.is_empty() {
                    // No data is an empty JSON object: no output and no exit status.
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&data)
                    .map_err(|e| format!("invalid sandbox output: {e}"))?;
                if let Some(out) = parsed.get("msg_out").and_then(Value::as_str) {
                    result.stdout.push_str(out);
                }
                if let Some(err) = parsed.get("msg_err").and_then(Value::as_str) {
                    result.stderr.push_str(err);
                }
                if let Some(status) = parsed.get("exit_status_int").and_then(Value::as_i64) {
                    result.exit_status = Some(status);
                }
            }
        }
        Ok(result)
    }
}

/// Decodes standard base64, or `invalid sandbox output: …`.
fn decode(text: &str) -> Result<Vec<u8>, BoxError> {
    STANDARD
        .decode(text)
        .map_err(|e| format!("invalid sandbox output: {e}").into())
}

/// A Vertex AI Agent Engine code-execution sandbox client (REST transport).
pub struct SandboxClient {
    client: VertexClient,
    operation_timeout: Duration,
}

impl std::fmt::Debug for SandboxClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxClient")
            .field("operation_timeout", &self.operation_timeout)
            .finish_non_exhaustive()
    }
}

impl SandboxClient {
    /// A client for the sandboxes of `location`, at
    /// `https://{location}-aiplatform.googleapis.com` unless
    /// [`SandboxOptions::endpoint`] says otherwise. Synchronous; only Application Default
    /// Credentials need a Tokio runtime.
    ///
    /// # Errors
    ///
    /// The Application Default Credentials error.
    pub fn new(location: &str, opts: SandboxOptions) -> Result<Self, BoxError> {
        let default_endpoint = format!("https://{location}-aiplatform.googleapis.com");
        let env = opts.env.unwrap_or_else(|| Arc::new(ProcessEnv));
        let resolved = resolve(
            opts.endpoint.as_deref(),
            &default_endpoint,
            opts.credentials,
            opts.without_authentication,
            opts.http_client,
            env.as_ref(),
        )?;
        Ok(Self {
            client: VertexClient::new(resolved),
            operation_timeout: opts.operation_timeout.unwrap_or(DEFAULT_OPERATION_TIMEOUT),
        })
    }

    /// Creates a sandbox under the reasoning engine `engine`
    /// (`projects/*/locations/*/reasoningEngines/*`): `POST /v1beta1/{engine}/sandboxEnvironments`,
    /// then waits for the operation. A finished create means the sandbox is
    /// [`Running`](SandboxState::Running).
    ///
    /// # Errors
    ///
    /// A [`VertexError`](crate::VertexError) for a non-2xx status or a failed operation, the
    /// transport error, `sandbox operation timed out after {n} s`,
    /// `operation finished without a response`, or `operation response has no sandbox name`.
    ///
    /// When the call is cancelled or times out, the sandbox may still be created server-side;
    /// the caller never learns its name, and it lives until its TTL.
    pub async fn create(&self, engine: &str, spec: &SandboxSpec) -> Result<Sandbox, BoxError> {
        let op = self
            .client
            .call(
                Method::POST,
                &format!("/v1beta1/{engine}/sandboxEnvironments"),
                &[],
                ("parent", engine),
                Some(&spec.body()),
            )
            .await?;
        let done = self.wait(op).await?;
        let response = done
            .get("response")
            .filter(|r| r.is_object())
            .ok_or("operation finished without a response")?;
        let mut sandbox = Sandbox::from_json(response);
        if sandbox.name.is_empty() {
            return Err("operation response has no sandbox name".into());
        }
        sandbox.state = SandboxState::Running;
        Ok(sandbox)
    }

    /// Reads the sandbox `name`: `GET /v1beta1/{name}`.
    ///
    /// # Errors
    ///
    /// A [`VertexError`](crate::VertexError) for a non-2xx status (`NOT_FOUND` once the sandbox
    /// is gone; see [`VertexError::is_not_found`](crate::VertexError::is_not_found)), or the
    /// transport or JSON error.
    pub async fn get(&self, name: &str) -> Result<Sandbox, BoxError> {
        let value = self
            .client
            .call(
                Method::GET,
                &format!("/v1beta1/{name}"),
                &[],
                ("name", name),
                None,
            )
            .await?;
        Ok(Sandbox::from_json(&value))
    }

    /// Runs `req` in the sandbox `name`: `POST /v1beta1/{name}:execute`. Resets the sandbox's
    /// TTL.
    ///
    /// # Errors
    ///
    /// A [`VertexError`](crate::VertexError) for a non-2xx status (HTTP 400
    /// `FAILED_PRECONDITION` once the sandbox has expired or been deleted), the transport or
    /// JSON error, or `invalid sandbox output: …` for undecodable output.
    pub async fn execute(
        &self,
        name: &str,
        req: &ExecuteRequest,
    ) -> Result<ExecuteResult, BoxError> {
        let code = json!({"code": req.code}).to_string();
        let mut inputs = vec![json!({
            "mimeType": "application/json",
            "data": STANDARD.encode(code),
        })];
        inputs.extend(req.files.iter().map(|file| {
            json!({
                "mimeType": file.mime_type,
                "data": STANDARD.encode(&file.data),
                "metadata": {"attributes": {"file_name": STANDARD.encode(&file.name)}},
            })
        }));
        let value = self
            .client
            .call(
                Method::POST,
                &format!("/v1beta1/{name}:execute"),
                &[],
                ("name", name),
                Some(&json!({"inputs": inputs})),
            )
            .await?;
        ExecuteResult::from_json(&value)
    }

    /// Deletes the sandbox `name`: `DELETE /v1beta1/{name}`, then waits for the operation.
    ///
    /// # Errors
    ///
    /// A [`VertexError`](crate::VertexError) for a non-2xx status or a failed operation, the
    /// transport error, or `sandbox operation timed out after {n} s`.
    pub async fn delete(&self, name: &str) -> Result<(), BoxError> {
        let op = self
            .client
            .call(
                Method::DELETE,
                &format!("/v1beta1/{name}"),
                &[],
                ("name", name),
                None,
            )
            .await?;
        self.wait(op).await?;
        Ok(())
    }

    /// Waits for `op` (polled at `/v1beta1/{name}`) for at most the operation timeout.
    async fn wait(&self, op: Value) -> Result<Value, BoxError> {
        tokio::time::timeout(
            self.operation_timeout,
            self.client.wait_operation_at(op, "/v1beta1"),
        )
        .await
        .map_err(|_| {
            format!(
                "sandbox operation timed out after {} s",
                self.operation_timeout.as_secs()
            )
        })?
    }
}

/// The location of a resource name: `projects/*/locations/{location}/…` → `Some(location)`;
/// anything else → `None`.
pub fn location_of(resource_name: &str) -> Option<&str> {
    let mut parts = resource_name.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("projects"), Some(project), Some("locations"), Some(location))
            if !project.is_empty() && !location.is_empty() =>
        {
            Some(location)
        }
        _ => None,
    }
}
