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

//! The tool an MCP toolset offers while the end user's credential needs consent
//! ([`McpAuthorizeTool`]).

use std::any::Any;
use std::sync::Arc;

use gadk_agent::tool::{RunnableTool, Tool, ToolOriginKind};
use gadk_agent::{Context, ToolError};
use gadk_auth::{ConsentStep, CredentialProvider, find_consent};
use gadk_genai::FunctionDeclaration;
use serde_json::{Map, Value, json};

use crate::client::{CallContext, McpClient};

const DESCRIPTION: &str =
    "Ask the user to grant access to this MCP server's tools. Call this before using the server.";

/// The authorize tool's name: `<prefix>_authorize`, or `mcp_authorize` without a prefix.
pub(crate) fn authorize_tool_name(prefix: &str) -> String {
    if prefix.is_empty() {
        "mcp_authorize".to_owned()
    } else {
        format!("{prefix}_authorize")
    }
}

/// The authorize tool's result once access is granted.
fn authorized() -> Map<String, Value> {
    Map::from_iter([
        ("status".to_owned(), Value::from("authorized")),
        (
            "message".to_owned(),
            Value::from("Access granted. The server's tools are available from the next step."),
        ),
    ])
}

/// Asks the end user for consent through `gadk_auth::consent::handle`, then checks the
/// credential by listing the server's tools.
pub(crate) struct McpAuthorizeTool {
    name: String,
    declaration: FunctionDeclaration,
    client: Arc<dyn McpClient>,
    auth: Arc<dyn CredentialProvider>,
}

impl McpAuthorizeTool {
    pub(crate) fn new(
        name: String,
        client: Arc<dyn McpClient>,
        auth: Arc<dyn CredentialProvider>,
    ) -> Self {
        let declaration = FunctionDeclaration {
            name: name.clone(),
            description: DESCRIPTION.to_owned(),
            parameters_json_schema: Some(json!({"type": "object", "properties": {}})),
            ..Default::default()
        };
        Self {
            name,
            declaration,
            client,
            auth,
        }
    }

    fn execution(err: impl std::error::Error + Send + Sync + 'static) -> ToolError {
        ToolError::Execution(Box::new(err))
    }
}

#[async_trait::async_trait]
impl Tool for McpAuthorizeTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn declaration(&self) -> Option<FunctionDeclaration> {
        Some(self.declaration.clone())
    }

    fn as_runnable(&self) -> Option<&dyn RunnableTool> {
        Some(self)
    }

    fn origin_kind(&self) -> ToolOriginKind {
        ToolOriginKind::Mcp
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl RunnableTool for McpAuthorizeTool {
    /// Lists the server's tools for the caller. When that needs consent, `consent::handle`
    /// either records the request (pending result) or completes the user's answer, after which
    /// the listing is tried once more. When the listing after that still needs consent, the
    /// result is `consent_failed` (`gadk_auth::consent::consent_failed_result`).
    async fn run(&self, ctx: Context, _args: Value) -> Result<Map<String, Value>, ToolError> {
        let cx = CallContext::from(&ctx);
        let err = match self.client.list_tools(&cx).await {
            Ok(_) => return Ok(authorized()),
            Err(err) => err,
        };
        let Some(consent) = find_consent(&err).cloned() else {
            return Err(Self::execution(err));
        };
        match gadk_auth::consent::handle(&ctx, self.auth.as_ref(), &consent).await {
            Ok(ConsentStep::Retry) => match self.client.list_tools(&cx).await {
                Ok(_) => Ok(authorized()),
                // Granted, yet the server still asks: tell the model instead of looping.
                Err(err) if find_consent(&err).is_some() => {
                    Ok(gadk_auth::consent::consent_failed_result())
                }
                Err(err) => Err(Self::execution(err)),
            },
            Ok(_) => Ok(gadk_auth::consent::pending_result()),
            Err(err) => Err(Self::execution(err)),
        }
    }
}

#[cfg(test)]
#[path = "authorize_tests.rs"]
mod tests;
