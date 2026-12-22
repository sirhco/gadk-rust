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

//! One connector entity operation or action as a gadk tool.

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use gadk_agent::tool::{ConfirmationProvider, RunnableTool, Tool};
use gadk_agent::{Context, ToolError};
use gadk_auth::{AuthContext, CredentialProvider, SentCredentials, redact_request_error};
use gadk_genai::FunctionDeclaration;
use serde_json::{Map, Value, json};

use super::metadata::ConnectionDetails;
use super::schema::{EntityOp, QUERY_ACTION};
use crate::call;
use crate::config::RequireConfirmation;
use crate::error::Error;
use crate::operation::is_json;

/// What a tool does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ToolKind {
    /// One operation of one entity.
    Entity { entity: String, op: EntityOp },
    /// One action other than the query action.
    Action { action: String },
    /// The `ExecuteCustomQuery` action.
    Query,
}

impl ToolKind {
    /// Whether a call can change data: everything but LIST and GET.
    pub(crate) fn mutating(&self) -> bool {
        match self {
            ToolKind::Entity { op, .. } => op.mutating(),
            ToolKind::Action { .. } | ToolKind::Query => true,
        }
    }

    /// The argument names the model may set.
    fn allowed(&self) -> &'static [&'static str] {
        match self {
            ToolKind::Entity {
                op: EntityOp::List, ..
            } => &["filterClause", "pageSize", "pageToken", "sortByColumns"],
            ToolKind::Entity {
                op: EntityOp::Get, ..
            } => &["entityId"],
            ToolKind::Entity {
                op: EntityOp::Create,
                ..
            } => &["connectorInputPayload"],
            ToolKind::Entity {
                op: EntityOp::Update,
                ..
            } => &["connectorInputPayload", "entityId", "filterClause"],
            ToolKind::Entity {
                op: EntityOp::Delete,
                ..
            } => &["entityId", "filterClause"],
            ToolKind::Action { .. } => &["connectorInputPayload"],
            ToolKind::Query => &["query", "pageSize", "timeout"],
        }
    }
}

/// The execute request body. It holds the allowed arguments and the defaults (LIST `pageSize`
/// 50; query `pageSize` 50 and `timeout` 120). The connection, service, host, operation and
/// entity or action are then set over anything the model sent.
pub(crate) fn build_body(kind: &ToolKind, args: &Value, details: &ConnectionDetails) -> Value {
    let mut body = Map::new();
    if let Some(args) = args.as_object() {
        for key in kind.allowed() {
            if let Some(value) = args.get(*key) {
                body.insert((*key).to_string(), value.clone());
            }
        }
    }
    let mut default = |key: &str, value: Value| {
        body.entry(key.to_string()).or_insert(value);
    };
    match kind {
        ToolKind::Entity {
            op: EntityOp::List, ..
        } => default("pageSize", json!(50)),
        ToolKind::Query => {
            default("pageSize", json!(50));
            default("timeout", json!(120));
        }
        _ => {}
    }
    body.insert("connectionName".to_string(), json!(details.name));
    body.insert("serviceName".to_string(), json!(details.service_name));
    body.insert("host".to_string(), json!(details.host));
    match kind {
        ToolKind::Entity { entity, op } => {
            body.insert("operation".to_string(), json!(op.operation()));
            body.insert("entity".to_string(), json!(entity));
        }
        ToolKind::Action { action } => {
            body.insert("operation".to_string(), json!("EXECUTE_ACTION"));
            body.insert("action".to_string(), json!(action));
        }
        ToolKind::Query => {
            body.insert("operation".to_string(), json!("EXECUTE_QUERY"));
            body.insert("action".to_string(), json!(QUERY_ACTION));
        }
    }
    Value::Object(body)
}

/// The tool result for an execute response.
/// - **2xx with a body that parses as a JSON object and was not cut:** `{"result": …}` from
///   `outputParameters` (or the top level), plus a non-empty `nextPageToken`.
/// - **Any other 2xx:** [`call::status_body`].
/// - **Otherwise:** `{"status", "error"}`, plus `"hint"` for a 404.
pub(crate) fn shape_result(
    status: u16,
    bytes: &[u8],
    truncated: bool,
    json: bool,
    not_found_hint: &str,
) -> Map<String, Value> {
    if (200..300).contains(&status) {
        if !truncated && let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(bytes) {
            let out = match body.get("outputParameters") {
                Some(Value::Object(out)) => out.clone(),
                _ => body,
            };
            let mut result = Map::new();
            result.insert(
                "result".to_string(),
                out.get("connectorOutputPayload")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            if let Some(Value::String(token)) = out.get("nextPageToken")
                && !token.is_empty()
            {
                result.insert("nextPageToken".to_string(), json!(token));
            }
            return result;
        }
        return call::status_body(status, bytes, truncated, json);
    }
    let error = serde_json::from_slice::<Value>(bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned()));
    let mut result = Map::new();
    result.insert("status".to_string(), json!(status));
    result.insert("error".to_string(), error);
    if status == 404 {
        result.insert("hint".to_string(), json!(not_found_hint));
    }
    result
}

/// What every tool of one connector toolset shares.
pub(crate) struct ConnectorShared {
    pub(crate) client: reqwest::Client,
    pub(crate) credentials: Arc<dyn CredentialProvider>,
    /// The execute URL of the integration `i`:
    /// `{integrations}/v2/projects/{p}/locations/{l}/integrations/{i}:execute`, with the query
    /// `triggerId=api_trigger/{i}`.
    pub(crate) execute_url: String,
    pub(crate) project: String,
    pub(crate) not_found_hint: String,
    pub(crate) details: ConnectionDetails,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) timeout: Duration,
    pub(crate) max_response_bytes: usize,
    pub(crate) require_confirmation: RequireConfirmation,
    pub(crate) confirmation_provider: Option<ConfirmationProvider>,
}

/// One entity operation or action as a tool. Cloning is cheap.
#[derive(Clone)]
pub(crate) struct ConnectorTool {
    /// The exposed name.
    name: String,
    /// The unprefixed name.
    original: Arc<str>,
    description: Arc<str>,
    declaration: FunctionDeclaration,
    kind: Arc<ToolKind>,
    shared: Arc<ConnectorShared>,
}

impl ConnectorTool {
    pub(crate) fn new(
        name: String,
        description: String,
        parameters: Value,
        kind: ToolKind,
        shared: Arc<ConnectorShared>,
    ) -> Self {
        let declaration = FunctionDeclaration {
            name: name.clone(),
            description: description.clone(),
            parameters_json_schema: Some(parameters),
            ..Default::default()
        };
        Self {
            original: Arc::from(name.as_str()),
            name,
            description: Arc::from(description),
            declaration,
            kind: Arc::new(kind),
            shared,
        }
    }

    /// The unprefixed name.
    pub(crate) fn original_name(&self) -> &str {
        &self.original
    }

    /// Exposes the tool under `name`; the declaration takes it too.
    pub(crate) fn expose_as(&mut self, name: String) {
        self.declaration.name.clone_from(&name);
        self.name = name;
    }

    fn confirmation_required(&self, args: &Value) -> bool {
        call::confirmation_required(
            self.shared.confirmation_provider.as_ref(),
            self.shared.require_confirmation,
            &self.name,
            args,
            self.kind.mutating(),
        )
    }

    fn request_error(&self, source: Box<dyn std::error::Error + Send + Sync>) -> Error {
        Error::Request {
            tool: self.name.clone(),
            source,
        }
    }

    /// POSTs `body` to the execute URL and shapes the response.
    async fn send(&self, ctx: &Context, body: &Value) -> Result<Map<String, Value>, Error> {
        let shared = &self.shared;
        // Taken out of the result and of an error: the server can repeat them.
        let sent = SentCredentials::new();
        call::record_headers(&sent, &shared.headers);
        let client = gadk_auth::client(
            shared.client.clone(),
            shared.credentials.clone(),
            AuthContext::from(ctx),
        );
        let mut request = client
            .post(&shared.execute_url)
            .with_extension(sent.clone())
            .header("x-goog-user-project", shared.project.as_str());
        for (name, value) in &shared.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let mut response = request
            .json(body)
            .send()
            .await
            .map_err(|err| self.request_error(Box::new(call::redact_error(&sent, err))))?;
        let status = response.status().as_u16();
        let json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(is_json);
        let (bytes, truncated) = call::read_capped(&mut response, shared.max_response_bytes)
            .await
            .map_err(|err| {
                self.request_error(Box::new(redact_request_error(&sent.redactor(), err)))
            })?;
        let bytes = call::redact_body(&sent.redactor(), &bytes, truncated);
        Ok(shape_result(
            status,
            &bytes,
            truncated,
            json,
            &shared.not_found_hint,
        ))
    }
}

#[async_trait::async_trait]
impl Tool for ConnectorTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn declaration(&self) -> Option<FunctionDeclaration> {
        Some(self.declaration.clone())
    }

    fn as_runnable(&self) -> Option<&dyn RunnableTool> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl RunnableTool for ConnectorTool {
    /// Checks confirmation, builds the execute body from `args`, and sends it, racing the
    /// timeout and the invocation's cancellation. A credential failure, including one that asks
    /// for the user's consent, is [`Error::Request`]; the connector tool has no consent flow.
    async fn run(&self, ctx: Context, args: Value) -> Result<Map<String, Value>, ToolError> {
        call::check_confirmation(&ctx, &self.name, || self.confirmation_required(&args))?;
        let body = build_body(&self.kind, &args, &self.shared.details);
        call::with_deadline(&ctx, &self.name, self.shared.timeout, async {
            self.send(&ctx, &body)
                .await
                .map_err(|err| ToolError::Execution(Box::new(err)))
        })
        .await
    }
}

#[cfg(test)]
#[path = "tool_tests.rs"]
mod tests;
