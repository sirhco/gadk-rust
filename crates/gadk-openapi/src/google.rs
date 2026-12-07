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

//! Spec sources on Google Cloud: API Hub and Application Integration.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gadk_auth::CredentialProvider;
use serde_json::{Value, json};

use crate::error::Error;
use crate::spec::{Request, send};

/// The API Hub service that [`OpenApiSpec::fetch_api_hub`](crate::OpenApiSpec::fetch_api_hub)
/// reads from.
pub(crate) const API_HUB_ENDPOINT: &str = "https://apihub.googleapis.com";

/// The message for an API Hub name that is not one of the three forms.
const INVALID_API_HUB_NAME: &str =
    "invalid API Hub resource name; expected projects/P/locations/L/apis/A[/versions/V[/specs/S]]";

/// A valid API Hub resource name, by what it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiHubName {
    /// `projects/{p}/locations/{l}/apis/{a}`.
    Api(String),
    /// `…/apis/{a}/versions/{v}`.
    Version(String),
    /// `…/apis/{a}/versions/{v}/specs/{s}`.
    Spec(String),
}

/// `resource` as an [`ApiHubName`], or `None` when it is not one of the three forms.
pub(crate) fn api_hub_name(resource: &str) -> Option<ApiHubName> {
    let parts: Vec<&str> = resource.split('/').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let keys = ["projects", "locations", "apis", "versions", "specs"];
    let pairs = parts.len() / 2;
    if !parts.len().is_multiple_of(2) || !(3..=5).contains(&pairs) {
        return None;
    }
    if (0..pairs).any(|i| parts[2 * i] != keys[i]) {
        return None;
    }
    let name = resource.to_string();
    Some(match pairs {
        3 => ApiHubName::Api(name),
        4 => ApiHubName::Version(name),
        _ => ApiHubName::Spec(name),
    })
}

/// Loads the text of the API Hub spec that `resource` names, resolving an API to its first
/// version and a version to its first spec. `endpoint` is the service base URL.
pub(crate) async fn api_hub(
    endpoint: &str,
    resource: &str,
    credentials: Arc<dyn CredentialProvider>,
) -> Result<String, Error> {
    let Some(name) = api_hub_name(resource) else {
        return Err(Error::Fetch {
            url: resource.to_string(),
            message: INVALID_API_HUB_NAME.to_string(),
        });
    };
    let endpoint = endpoint.trim_end_matches('/');
    let spec = match name {
        ApiHubName::Api(api) => {
            let version = first_listed(endpoint, &api, "versions", &credentials, || {
                format!("API Hub API {api} has no versions")
            })
            .await?;
            first_listed(endpoint, &version, "specs", &credentials, || {
                format!("API Hub version {version} has no specs")
            })
            .await?
        }
        ApiHubName::Version(version) => {
            first_listed(endpoint, &version, "specs", &credentials, || {
                format!("API Hub version {version} has no specs")
            })
            .await?
        }
        ApiHubName::Spec(spec) => spec,
    };
    let url = format!("{endpoint}/v1/{spec}:contents");
    let body = get_json(&url, &credentials).await?;
    let fail = |message: String| Error::Fetch {
        url: url.clone(),
        message,
    };
    let contents = body
        .get("contents")
        .and_then(Value::as_str)
        .filter(|contents| !contents.is_empty())
        .ok_or_else(|| fail(format!("API Hub spec {spec} has no contents")))?;
    let bytes = STANDARD.decode(contents).map_err(|err| {
        fail(format!(
            "API Hub spec {spec} contents are not base64: {err}"
        ))
    })?;
    String::from_utf8(bytes)
        .map_err(|err| fail(format!("API Hub spec {spec} contents are not UTF-8: {err}")))
}

/// GETs `{endpoint}/v1/{name}` and returns the first string of its `field` array, or
/// [`Error::Fetch`] with `missing()` and that URL when there is none.
async fn first_listed(
    endpoint: &str,
    name: &str,
    field: &str,
    credentials: &Arc<dyn CredentialProvider>,
    missing: impl FnOnce() -> String,
) -> Result<String, Error> {
    let url = format!("{endpoint}/v1/{name}");
    let body = get_json(&url, credentials).await?;
    match body
        .get(field)
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(Value::as_str)
    {
        Some(first) => Ok(first.to_string()),
        None => Err(Error::Fetch {
            url,
            message: missing(),
        }),
    }
}

/// GETs `url` with `credentials` and parses the body as JSON; a body that is not JSON is
/// `Value::Null`, so every field lookup on it finds nothing.
pub(crate) async fn get_json(
    url: &str,
    credentials: &Arc<dyn CredentialProvider>,
) -> Result<Value, Error> {
    let (text, _) = send(Request {
        credentials: Some(credentials.clone()),
        ..Request::get(url)
    })
    .await?;
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// The regional Application Integration service for `location`. Only [`integration`]'s
/// location check makes the result safe to send to, so nothing is sent before that check.
pub(crate) fn integrations_endpoint(location: &str) -> String {
    format!("https://{location}-integrations.googleapis.com")
}

/// The message for integration inputs that fail the checks in [`integration`].
const INVALID_INTEGRATION: &str = "invalid integration request; project and integration must be non-empty without '/', location must use only a-z, 0-9 and '-', and at least one non-empty trigger is required";

/// Asks Application Integration at `endpoint` to generate the OpenAPI spec of `integration`'s
/// API `triggers`, and returns the spec text.
pub(crate) async fn integration(
    endpoint: &str,
    project: &str,
    location: &str,
    integration: &str,
    triggers: &[&str],
    credentials: Arc<dyn CredentialProvider>,
) -> Result<String, Error> {
    let part = |value: &str| !value.is_empty() && !value.contains('/');
    // The location becomes part of the default endpoint's host name, so it may only hold the
    // characters of a region name; anything else could move the credentials to another host.
    let region = !location.is_empty()
        && location
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !(part(project) && region && part(integration))
        || triggers.is_empty()
        || triggers.iter().any(|trigger| trigger.is_empty())
    {
        return Err(Error::Fetch {
            url: format!("projects/{project}/locations/{location}/integrations/{integration}"),
            message: INVALID_INTEGRATION.to_string(),
        });
    }
    let url = format!(
        "{}/v1/projects/{project}/locations/{location}:generateOpenApiSpec",
        endpoint.trim_end_matches('/')
    );
    let body = json!({
        "apiTriggerResources": [{"integrationResource": integration, "triggerId": triggers}],
        "fileFormat": "JSON",
    });
    let (text, _) = send(Request {
        method: reqwest::Method::POST,
        url: &url,
        json: Some(&body),
        headers: &[("x-goog-user-project", project)],
        credentials: Some(credentials),
    })
    .await?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|response| {
            response
                .get("openApiSpec")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .ok_or(Error::Fetch {
            url,
            message: "the response has no openApiSpec string".to_string(),
        })
}

#[cfg(test)]
#[path = "google_tests.rs"]
mod tests;
