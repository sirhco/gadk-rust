// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! One MCP server tool as a gadk tool ([`McpTool`]).

use std::any::Any;
use std::sync::Arc;

use gadk_agent::Context;
use gadk_agent::ToolError;
use gadk_agent::tool::{ConfirmationProvider, RunnableTool, Tool, ToolOriginKind};
use gadk_genai::FunctionDeclaration;
use rmcp::model::{CallToolRequestParams, MetaObject, RequestMetaObject};
use serde_json::{Map, Value};

use crate::client::{CallContext, McpClient};
use crate::config::MetadataProvider;
use crate::error::Error;
use crate::format::format_mcp_content;

/// An MCP server tool. Its declaration carries the server's input and output schemas unchanged;
/// running it calls `tools/call` on the toolset's session, with the server's tool name even when
/// the toolset exposes it under a prefix ([`Config::prefix`](crate::Config::prefix)).
pub struct McpTool {
    /// The exposed name: the server's name, or `<prefix>_<name>`.
    name: String,
    /// The server's name, sent in `tools/call`.
    original_name: String,
    description: String,
    declaration: FunctionDeclaration,
    client: Arc<dyn McpClient>,
    require_confirmation: bool,
    provider: Option<ConfirmationProvider>,
    metadata: Option<MetadataProvider>,
    /// The authorize tool's name when the toolset has `auth`: a call that needs consent points the
    /// model to it.
    authorize: Option<String>,
}

impl McpTool {
    /// Wraps a server tool as a gadk tool.
    pub(crate) fn new(
        tool: rmcp::model::Tool,
        client: Arc<dyn McpClient>,
        require_confirmation: bool,
        provider: Option<ConfirmationProvider>,
        metadata: Option<MetadataProvider>,
        authorize: Option<String>,
    ) -> Self {
        let name = tool.name.to_string();
        let description = tool
            .description
            .as_deref()
            .map(str::to_string)
            .unwrap_or_default();
        // rmcp always decodes `inputSchema` (it is required on the wire); `outputSchema` is
        // optional.
        let declaration = FunctionDeclaration {
            name: name.clone(),
            description: description.clone(),
            parameters_json_schema: Some(Value::Object((*tool.input_schema).clone())),
            response_json_schema: tool
                .output_schema
                .as_deref()
                .map(|schema| Value::Object(schema.clone())),
            ..Default::default()
        };
        Self {
            original_name: name.clone(),
            name,
            description,
            declaration,
            client,
            require_confirmation,
            provider,
            metadata,
            authorize,
        }
    }

    /// The server's tool name.
    pub(crate) fn original_name(&self) -> &str {
        &self.original_name
    }

    /// Exposes the tool under `name` (a [`Config::prefix`](crate::Config::prefix)ed name): the tool
    /// and its declaration take it; calls still use the server's name.
    pub(crate) fn expose_as(&mut self, name: String) {
        self.declaration.name.clone_from(&name);
        self.name = name;
    }

    /// Wraps `err` as the `ToolError::Execution` source the flow receives.
    fn execution(err: Error) -> ToolError {
        ToolError::Execution(Box::new(err))
    }

    /// The `_meta` for the call: the metadata provider's map, checked for reserved keys in sorted
    /// order. `None` (and an empty map) contribute nothing.
    fn request_meta(&self, ctx: &Context) -> Result<Option<RequestMetaObject>, Error> {
        let Some(provider) = &self.metadata else {
            return Ok(None);
        };
        let meta = provider(ctx).map_err(|source| Error::MetadataProvider {
            name: self.name.clone(),
            source,
        })?;
        let Some(meta) = meta else {
            return Ok(None);
        };
        let mut keys: Vec<&String> = meta.keys().collect();
        keys.sort();
        if let Some(key) = keys
            .into_iter()
            .find(|k| *k == "progressToken" || k.starts_with("io.modelcontextprotocol/"))
        {
            return Err(Error::ReservedMetaKey {
                name: self.name.clone(),
                key: key.clone(),
            });
        }
        // An empty `_meta` is omitted from the request.
        if meta.is_empty() {
            return Ok(None);
        }
        Ok(Some(RequestMetaObject(MetaObject(meta))))
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    /// The declaration: name, description, `parameters_json_schema` = the MCP `inputSchema`,
    /// `response_json_schema` = the MCP `outputSchema` when present.
    fn declaration(&self) -> Option<FunctionDeclaration> {
        Some(self.declaration.clone())
    }

    fn as_runnable(&self) -> Option<&dyn RunnableTool> {
        Some(self)
    }

    /// An MCP toolset tool is classified as [`ToolOriginKind::Mcp`].
    fn origin_kind(&self) -> ToolOriginKind {
        ToolOriginKind::Mcp
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl RunnableTool for McpTool {
    /// Runs the tool: confirmation, metadata, `tools/call`, result shaping.
    async fn run(&self, ctx: Context, args: Value) -> Result<Map<String, Value>, ToolError> {
        match ctx.tool_confirmation() {
            Some(confirmation) => {
                if !confirmation.confirmed {
                    return Err(ToolError::ConfirmationRejected);
                }
            }
            None => {
                // The provider, when set, overrides the static flag.
                let require = match &self.provider {
                    Some(provider) => provider(&self.name, &args),
                    None => self.require_confirmation,
                };
                if require {
                    // `request_confirmation` also sets `skip_summarization`.
                    ctx.request_confirmation(
                        &format!(
                            "Please approve or reject the tool call {}() by responding with a FunctionResponse with an expected ToolConfirmation payload.",
                            self.name
                        ),
                        None,
                    )?;
                    return Err(ToolError::ConfirmationRequired);
                }
            }
        }

        // The server is called with its own name, not the exposed one.
        let mut params = CallToolRequestParams::new(self.original_name.clone());
        // rmcp's `arguments` is a JSON object; a non-object `args` (never produced by the flow,
        // which decodes function-call args as an object) is sent as no arguments.
        if let Value::Object(arguments) = args {
            params.arguments = Some(arguments);
        }
        params.meta = self.request_meta(&ctx).map_err(Self::execution)?;

        let cx = CallContext::from(&ctx);
        let res = match self.client.call_tool(&cx, params).await {
            Ok(res) => res,
            Err(err) => {
                if let Some(name) = &self.authorize
                    && gadk_auth::find_consent(&err).is_some()
                {
                    return Ok(authorization_required(name));
                }
                return Err(Self::execution(Error::CallTool {
                    name: self.name.clone(),
                    source: Box::new(err),
                }));
            }
        };

        if res.is_error == Some(true) {
            let details = format_mcp_content(&res.content);
            let mut msg = String::from("Tool execution failed.");
            if !details.is_empty() {
                msg.push_str(" Details: ");
                msg.push_str(&details);
            }
            return Err(Self::execution(Error::ToolExecution(msg)));
        }

        let output = match res.structured_content {
            // A JSON `null` counts as no structured content.
            Some(structured) if !structured.is_null() => structured,
            _ => Value::String(format_mcp_content(&res.content)),
        };
        let mut result = Map::new();
        result.insert("output".to_string(), output);
        Ok(result)
    }
}

/// The result of a call that needs the user's consent: the model is pointed to the authorize
/// tool, which asks the user. The call itself records no credential request, because the engine
/// could not run it again (the user's next listing holds only the authorize tool).
fn authorization_required(name: &str) -> Map<String, Value> {
    Map::from_iter([
        ("status".to_owned(), Value::from("authorization_required")),
        (
            "message".to_owned(),
            Value::from(format!(
                "Access to this server is needed again. Call {name} to ask the user, then retry. \
                 If {name} is not available, tell the user the server refused access and do not \
                 retry."
            )),
        ),
    ])
}

#[cfg(test)]
#[path = "tool_tests.rs"]
mod tests;
