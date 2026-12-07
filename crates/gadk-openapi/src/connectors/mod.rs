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

//! Integration Connectors: a connection's entity operations and actions as tools
//! ([`ConnectorConfig`], and the toolset built from it).

pub(crate) mod metadata;
pub(crate) mod schema;
pub(crate) mod tool;

use std::any::Any;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use gadk_agent::tool::{Tool, ToolPredicate, Toolset};
use gadk_agent::{ReadonlyContext, ToolError};
use gadk_auth::CredentialProvider;
use serde_json::Value;

use crate::config::OpenApiConfig;
use crate::error::Error;
use crate::google;
use crate::operation::{MAX_NAME_BYTES, snake_case};
use metadata::MetadataClient;
use schema::{
    EntityOp, QUERY_ACTION, action_description, action_parameters, action_tool_name,
    entity_description, entity_parameters, entity_tool_name, query_parameters,
};
use tool::{ConnectorShared, ConnectorTool, ToolKind};

/// The default limit on waiting for one entity's or action's schema (300 s).
pub const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(300);

/// How often a schema operation is polled by default.
pub(crate) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The Integration Connectors service.
pub(crate) const CONNECTORS_ENDPOINT: &str = "https://connectors.googleapis.com";

/// The integration every call goes through, unless [`ConnectorConfig::integration`] names another.
pub(crate) const DEFAULT_INTEGRATION: &str = "ExecuteConnection";

/// Which connection, entity operations and actions become tools, and how their schemas are
/// read. Start from [`ConnectorConfig::new`] and chain the builder methods.
#[derive(Clone)]
#[non_exhaustive]
pub struct ConnectorConfig {
    pub(crate) project: String,
    pub(crate) location: String,
    pub(crate) connection: String,
    pub(crate) entities: Vec<(String, Vec<String>)>,
    pub(crate) actions: Vec<String>,
    pub(crate) tool_instructions: Option<String>,
    pub(crate) credentials: Arc<dyn CredentialProvider>,
    pub(crate) integration: String,
    pub(crate) poll_interval: Duration,
    pub(crate) poll_timeout: Duration,
    pub(crate) connectors_endpoint: String,
    pub(crate) integrations_endpoint: Option<String>,
}

impl ConnectorConfig {
    /// The connection `projects/{project}/locations/{location}/connections/{connection}`, with
    /// no entities or actions yet, Application Default Credentials (`gadk_auth::adc(&[])`), the
    /// `ExecuteConnection` integration, a 1 s poll interval and a 300 s poll timeout.
    pub fn new(
        project: impl Into<String>,
        location: impl Into<String>,
        connection: impl Into<String>,
    ) -> Self {
        Self {
            project: project.into(),
            location: location.into(),
            connection: connection.into(),
            entities: Vec::new(),
            actions: Vec::new(),
            tool_instructions: None,
            credentials: gadk_auth::adc(&[]),
            integration: DEFAULT_INTEGRATION.to_string(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            poll_timeout: DEFAULT_POLL_TIMEOUT,
            connectors_endpoint: CONNECTORS_ENDPOINT.to_string(),
            integrations_endpoint: None,
        }
    }

    /// Tools for `entity`'s `operations` (`LIST`, `GET`, `CREATE`, `UPDATE`, `DELETE`); empty
    /// means every operation the entity supports. Naming an entity again replaces its list.
    pub fn entity_operations(mut self, entity: impl Into<String>, operations: &[&str]) -> Self {
        let entity = entity.into();
        let operations: Vec<String> = operations.iter().map(|op| op.to_string()).collect();
        match self.entities.iter_mut().find(|(name, _)| *name == entity) {
            Some((_, existing)) => *existing = operations,
            None => self.entities.push((entity, operations)),
        }
        self
    }

    /// Tools for these action ids (appended). `ExecuteCustomQuery` becomes the query tool.
    pub fn actions(mut self, actions: &[&str]) -> Self {
        self.actions.extend(actions.iter().map(|a| a.to_string()));
        self
    }

    /// Text added after a blank line to every tool's description.
    pub fn tool_instructions(mut self, text: impl Into<String>) -> Self {
        self.tool_instructions = Some(text.into());
        self
    }

    /// The Google credentials for the schema requests and every call (default
    /// `gadk_auth::adc(&[])`).
    pub fn credentials(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credentials = provider;
        self
    }

    /// The Application Integration integration the calls go through (default
    /// `ExecuteConnection`); it is also the API trigger name, `api_trigger/{name}`.
    pub fn integration(mut self, name: impl Into<String>) -> Self {
        self.integration = name.into();
        self
    }

    /// How often a schema operation is polled (default 1 s).
    pub fn poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// The limit on waiting for one entity's or action's schema (default
    /// [`DEFAULT_POLL_TIMEOUT`]).
    pub fn poll_timeout(mut self, timeout: Duration) -> Self {
        self.poll_timeout = timeout;
        self
    }

    /// The Integration Connectors service base URL (default
    /// `https://connectors.googleapis.com`), for a private endpoint or a test server.
    pub fn connectors_endpoint(mut self, url: impl Into<String>) -> Self {
        self.connectors_endpoint = url.into();
        self
    }

    /// The Application Integration service base URL (default
    /// `https://{location}-integrations.googleapis.com`), for a private endpoint or a test
    /// server.
    pub fn integrations_endpoint(mut self, url: impl Into<String>) -> Self {
        self.integrations_endpoint = Some(url.into());
        self
    }

    /// The Application Integration base URL without a trailing `/`.
    pub(crate) fn integrations_url(&self) -> String {
        match &self.integrations_endpoint {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => google::integrations_endpoint(&self.location),
        }
    }

    /// Checks the inputs before any request (all failures are [`Error::Connector`]).
    pub(crate) fn validate(&self, config: &OpenApiConfig) -> Result<(), Error> {
        let fail = |message: String| Err(Error::Connector { message });
        let part = |value: &str| !value.is_empty() && !value.contains('/');
        // The location becomes part of the default host name, so only region characters pass.
        let region = !self.location.is_empty()
            && self
                .location
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !part(&self.project) {
            return fail(format!(
                "invalid project {:?}: must be non-empty without '/'",
                self.project
            ));
        }
        if !region {
            return fail(format!(
                "invalid location {:?}: must use only a-z, 0-9 and '-'",
                self.location
            ));
        }
        if !part(&self.connection) {
            return fail(format!(
                "invalid connection {:?}: must be non-empty without '/'",
                self.connection
            ));
        }
        if !part(&self.integration) {
            return fail(format!(
                "invalid integration {:?}: must be non-empty without '/'",
                self.integration
            ));
        }
        if self.entities.is_empty() && self.actions.is_empty() {
            return fail("no entities or actions: name at least one".to_string());
        }
        for (entity, operations) in &self.entities {
            if entity.is_empty() {
                return fail("an entity name is empty".to_string());
            }
            if let Some(op) = operations.iter().find(|op| EntityOp::parse(op).is_none()) {
                return fail(format!(
                    "entity {entity}: unknown operation {op:?}; use LIST, GET, CREATE, UPDATE or \
                     DELETE"
                ));
            }
        }
        if self.actions.iter().any(String::is_empty) {
            return fail("an action name is empty".to_string());
        }
        if config.base_url.is_some() {
            return fail(
                "OpenApiConfig::base_url is not used by ConnectorToolset; set \
                 ConnectorConfig::integrations_endpoint instead"
                    .to_string(),
            );
        }
        if config.auth.is_some() {
            return fail(
                "OpenApiConfig::auth is not used by ConnectorToolset; set \
                 ConnectorConfig::credentials instead"
                    .to_string(),
            );
        }
        if config.query_api_key.is_some() {
            return fail(
                "OpenApiConfig::query_api_key is not used by ConnectorToolset; set \
                 ConnectorConfig::credentials instead"
                    .to_string(),
            );
        }
        Ok(())
    }
}

impl fmt::Debug for ConnectorConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectorConfig")
            .field("project", &self.project)
            .field("location", &self.location)
            .field("connection", &self.connection)
            .field("entities", &self.entities)
            .field("actions", &self.actions)
            .field("tool_instructions", &self.tool_instructions)
            .field("integration", &self.integration)
            .field("poll_interval", &self.poll_interval)
            .field("poll_timeout", &self.poll_timeout)
            .field("connectors_endpoint", &self.connectors_endpoint)
            .field("integrations_endpoint", &self.integrations_endpoint)
            .finish_non_exhaustive()
    }
}

/// The operations to build for `entity`: `requested` in its order (each must be in `supported`),
/// or, when it is empty, every supported operation in the order LIST, GET, CREATE, UPDATE,
/// DELETE.
pub(crate) fn select_operations(
    entity: &str,
    requested: &[String],
    supported: &[String],
) -> Result<Vec<EntityOp>, Error> {
    let supports = |op: EntityOp| supported.iter().any(|s| s == op.as_str());
    if requested.is_empty() {
        let ops: Vec<EntityOp> = EntityOp::ALL
            .into_iter()
            .filter(|op| supports(*op))
            .collect();
        if ops.is_empty() {
            return Err(Error::Connector {
                message: format!("entity {entity} supports no operations"),
            });
        }
        return Ok(ops);
    }
    requested
        .iter()
        .map(|name| match EntityOp::parse(name) {
            Some(op) if supports(op) => Ok(op),
            _ => Err(Error::Connector {
                message: format!(
                    "entity {entity} does not support {name} (supported: {})",
                    if supported.is_empty() {
                        "none".to_string()
                    } else {
                        supported.join(", ")
                    }
                ),
            }),
        })
        .collect()
}

/// The entity operations and actions of one Integration Connectors connection as a
/// [`Toolset`] named `connector_toolset`. Build it with [`ConnectorToolset::fetch`].
///
/// Every call is a POST to the project's `ExecuteConnection` Application Integration
/// integration. The connection, service, host, operation and entity or action are filled in by
/// the tool; the model only sets the operation's own fields. A call returns
/// `{"result": <connectorOutputPayload>}`, plus `"nextPageToken"` when there are more records. An
/// error status comes back as `{"status", "error"}` (with a `"hint"` for a 404).
pub struct ConnectorToolset {
    tools: Vec<ConnectorTool>,
    prefix: String,
    tool_filter: Option<ToolPredicate>,
}

impl ConnectorToolset {
    /// Reads the connection's details and each entity's and action's schema, then builds one
    /// tool per entity operation and per action.
    ///
    /// `config` supplies the tool name prefix, the tool filter, confirmation (by default, LIST
    /// and GET run straight away; everything else needs confirmation), extra headers, the call
    /// timeout and the response cap. Its `base_url`, `auth` and `query_api_key` must not be set.
    ///
    /// Each schema is a long-running operation polled every `poll_interval` for up to
    /// `poll_timeout`, one entity or action after another, so the first build of a cold
    /// connection can take a while.
    ///
    /// Errors:
    /// - Invalid inputs, unsupported operations, failed or unfinished schema operations, and
    ///   empty tool names are [`Error::Connector`].
    /// - Request failures are [`Error::Fetch`].
    /// - Name clashes are [`Error::DuplicateName`], and names over 64 bytes are
    ///   [`Error::NameTooLong`].
    /// - An HTTP client that cannot be built is [`Error::HttpClient`].
    pub async fn fetch(connector: ConnectorConfig, config: OpenApiConfig) -> Result<Self, Error> {
        connector.validate(&config)?;
        let meta = MetadataClient::new(&connector);
        let details = meta.details().await?;
        let instructions = connector.tool_instructions.as_deref();
        let mut planned: Vec<(String, String, Value, ToolKind)> = Vec::new();
        for (entity, requested) in &connector.entities {
            let metadata = meta.entity(entity).await?;
            if snake_case(entity).is_empty() {
                return Err(Error::Connector {
                    message: format!("entity {entity:?} gives an empty tool name"),
                });
            }
            for op in select_operations(entity, requested, &metadata.operations)? {
                planned.push((
                    entity_tool_name(op, entity),
                    entity_description(op, entity, instructions),
                    entity_parameters(op, &metadata.json_schema),
                    ToolKind::Entity {
                        entity: entity.clone(),
                        op,
                    },
                ));
            }
        }
        for action in &connector.actions {
            let metadata = meta.action(action).await?;
            let name = action_tool_name(&metadata.display_name);
            if name.is_empty() {
                return Err(Error::Connector {
                    message: format!(
                        "action {action}: display name {:?} gives an empty tool name",
                        metadata.display_name
                    ),
                });
            }
            let (kind, parameters) = if action == QUERY_ACTION {
                (ToolKind::Query, query_parameters())
            } else {
                (
                    ToolKind::Action {
                        action: action.clone(),
                    },
                    action_parameters(&metadata.input_schema),
                )
            };
            planned.push((
                name,
                action_description(action, &metadata.description, instructions),
                parameters,
                kind,
            ));
        }
        let mut seen = HashSet::new();
        for (name, ..) in &planned {
            if !seen.insert(name.clone()) {
                return Err(Error::DuplicateName { name: name.clone() });
            }
            let exposed = if config.prefix.is_empty() {
                name.clone()
            } else {
                format!("{}_{name}", config.prefix)
            };
            if exposed.len() > MAX_NAME_BYTES {
                return Err(Error::NameTooLong { name: exposed });
            }
        }
        let integration = &connector.integration;
        let shared = Arc::new(ConnectorShared {
            // Redirects are not followed, so the credentials and the body never reach another
            // host.
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|err| Error::HttpClient {
                    source: Box::new(err),
                })?,
            credentials: connector.credentials.clone(),
            execute_url: format!(
                "{}/v2/projects/{}/locations/{}/integrations/{integration}:execute{}",
                connector.integrations_url(),
                connector.project,
                connector.location,
                format_args!("?triggerId=api_trigger/{integration}"),
            ),
            project: connector.project.clone(),
            not_found_hint: format!(
                "the {integration} integration may not be provisioned in projects/{}/locations/{}; \
                 see the gadk-openapi README",
                connector.project, connector.location
            ),
            details,
            headers: config.headers,
            timeout: config.timeout,
            max_response_bytes: config.max_response_bytes,
            require_confirmation: config.require_confirmation,
            confirmation_provider: config.confirmation_provider,
        });
        let tools = planned
            .into_iter()
            .map(|(name, description, parameters, kind)| {
                ConnectorTool::new(name, description, parameters, kind, shared.clone())
            })
            .collect();
        Ok(Self {
            tools,
            prefix: config.prefix,
            tool_filter: config.tool_filter,
        })
    }
}

impl fmt::Debug for ConnectorToolset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectorToolset")
            .field(
                "tools",
                &self
                    .tools
                    .iter()
                    .map(ConnectorTool::original_name)
                    .collect::<Vec<_>>(),
            )
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl Toolset for ConnectorToolset {
    /// `connector_toolset`.
    fn name(&self) -> &str {
        "connector_toolset"
    }

    /// The tools in build order, filtered by `tool_filter` (which sees the unprefixed names),
    /// then renamed `<prefix>_<name>` when `prefix` is set.
    async fn tools(&self, ctx: &ReadonlyContext) -> Result<Vec<Arc<dyn Tool>>, ToolError> {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::with_capacity(self.tools.len());
        for tool in &self.tools {
            if let Some(filter) = &self.tool_filter
                && !filter(ctx, tool)
            {
                continue;
            }
            let mut tool = tool.clone();
            if !self.prefix.is_empty() {
                tool.expose_as(format!("{}_{}", self.prefix, tool.original_name()));
            }
            tools.push(Arc::new(tool));
        }
        Ok(tools)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
