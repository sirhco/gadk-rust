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

//! The connection's details and the entity and action schemas, read from the Integration
//! Connectors API.

use std::sync::Arc;
use std::time::Duration;

use gadk_auth::CredentialProvider;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::ConnectorConfig;
use crate::error::Error;
use crate::google::get_json;

/// What every execute request names: the connection's resource name, its service directory and
/// its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionDetails {
    /// `projects/{p}/locations/{l}/connections/{c}`.
    pub(crate) name: String,
    /// `tlsServiceDirectory` when the connection has a host, else `serviceDirectory`.
    pub(crate) service_name: String,
    /// The host; empty when the connection has none.
    pub(crate) host: String,
}

/// One entity's schema and supported operations.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EntityMetadata {
    /// The entity's JSON schema (`{}` when the response has none).
    pub(crate) json_schema: Value,
    /// The operations the entity supports, such as `LIST`.
    pub(crate) operations: Vec<String>,
}

/// One action's input schema and texts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActionMetadata {
    /// The action's input JSON schema (`{}` when the response has none).
    pub(crate) input_schema: Value,
    /// The display name, or the action id when there is none.
    pub(crate) display_name: String,
    /// The description (empty when there is none).
    pub(crate) description: String,
}

/// Reads one connection's details and schemas from the Integration Connectors API.
pub(crate) struct MetadataClient {
    /// The service base URL without a trailing `/`.
    endpoint: String,
    /// `projects/{p}/locations/{l}/connections/{c}`.
    connection: String,
    credentials: Arc<dyn CredentialProvider>,
    interval: Duration,
    timeout: Duration,
}

fn connector_error(message: String) -> Error {
    Error::Connector { message }
}

fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

impl MetadataClient {
    pub(crate) fn new(config: &ConnectorConfig) -> Self {
        Self {
            endpoint: config.connectors_endpoint.trim_end_matches('/').to_string(),
            connection: format!(
                "projects/{}/locations/{}/connections/{}",
                config.project, config.location, config.connection
            ),
            credentials: config.credentials.clone(),
            interval: config.poll_interval,
            timeout: config.poll_timeout,
        }
    }

    /// GET `…/connections/{c}?view=BASIC`: the name, the service name (from
    /// `tlsServiceDirectory` when `host` is set, else `serviceDirectory`) and the host.
    pub(crate) async fn details(&self) -> Result<ConnectionDetails, Error> {
        let url = format!("{}/v1/{}?view=BASIC", self.endpoint, self.connection);
        let body = get_json(&url, &self.credentials).await?;
        let text = |field: &str| {
            body.get(field)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let name = text("name").ok_or_else(|| {
            connector_error(format!(
                "connection {} details have no name",
                self.connection
            ))
        })?;
        let host = text("host").unwrap_or_default();
        let field = if host.is_empty() {
            "serviceDirectory"
        } else {
            "tlsServiceDirectory"
        };
        let service_name = text(field).ok_or_else(|| {
            connector_error(format!(
                "connection {} details have no {field}",
                self.connection
            ))
        })?;
        Ok(ConnectionDetails {
            name,
            service_name,
            host,
        })
    }

    /// The schema and operations of `entity` (`getEntityType`, polled until done).
    pub(crate) async fn entity(&self, entity: &str) -> Result<EntityMetadata, Error> {
        let response = self
            .schema(
                "getEntityType",
                "entityId",
                entity,
                &format!("entity {entity}"),
            )
            .await?;
        Ok(EntityMetadata {
            json_schema: response
                .get("jsonSchema")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({})),
            operations: response
                .get("operations")
                .and_then(Value::as_array)
                .map(|ops| {
                    ops.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// The input schema and texts of `action` (`getAction`, polled until done).
    pub(crate) async fn action(&self, action: &str) -> Result<ActionMetadata, Error> {
        let response = self
            .schema("getAction", "actionId", action, &format!("action {action}"))
            .await?;
        let text = |field: &str| {
            response
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let display_name = Some(text("displayName"))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| action.to_string());
        Ok(ActionMetadata {
            input_schema: response
                .get("inputJsonSchema")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({})),
            display_name,
            description: text("description"),
        })
    }

    /// Starts `connectionSchemaMetadata:{method}?{key}={value}` and waits for the operation;
    /// returns its `response` object. The timeout counts from the first request.
    async fn schema(
        &self,
        method: &str,
        key: &str,
        value: &str,
        label: &str,
    ) -> Result<Map<String, Value>, Error> {
        let deadline = Instant::now() + self.timeout;
        let url = format!(
            "{}/v1/{}/connectionSchemaMetadata:{method}?{key}={}",
            self.endpoint,
            self.connection,
            encode(value)
        );
        let mut operation = get_json(&url, &self.credentials).await?;
        loop {
            if operation.get("done").and_then(Value::as_bool) == Some(true) {
                if let Some(error) = operation.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    return Err(connector_error(format!("{label}: {message}")));
                }
                return Ok(operation
                    .get("response")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default());
            }
            let name = operation
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| connector_error(format!("{label}: the operation has no name")))?
                .to_string();
            let now = Instant::now();
            if now >= deadline {
                return Err(connector_error(format!(
                    "{label}: the schema operation is not done after {:?}",
                    self.timeout
                )));
            }
            tokio::time::sleep(self.interval.min(deadline - now)).await;
            operation =
                get_json(&format!("{}/v1/{name}", self.endpoint), &self.credentials).await?;
        }
    }
}
