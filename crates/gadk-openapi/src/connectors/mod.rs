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

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use gadk_auth::CredentialProvider;

use crate::config::OpenApiConfig;
use crate::error::Error;
use crate::google;
use schema::EntityOp;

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

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
