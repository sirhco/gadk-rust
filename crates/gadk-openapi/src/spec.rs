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

//! A loaded OpenAPI document ([`OpenApiSpec`]).

use std::borrow::Cow;
use std::fmt;
use std::marker::PhantomData;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use gadk_auth::{AuthContext, CredentialProvider, SentCredentials, redact_request_error};
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;
use url::Url;

use crate::call;
use crate::discovery;
use crate::error::Error;
use crate::google;
use crate::operation::SkippedOperation;

/// How long [`OpenApiSpec::fetch`] waits for the whole download.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest document [`OpenApiSpec::fetch`] accepts, in bytes (10 MiB).
pub(crate) const FETCH_MAX_BYTES: usize = 10 * 1024 * 1024;

/// The public Discovery service that [`OpenApiSpec::fetch_discovery`] reads from.
const DISCOVERY_BASE: &str = "https://www.googleapis.com/discovery/v1/apis";

/// How many bytes of a non-2xx response body [`send`] reads into the error message.
const ERROR_EXCERPT_BYTES: usize = 512;

/// One HTTP request made while loading a document; [`send`] runs it.
pub(crate) struct Request<'a> {
    /// The HTTP method.
    pub(crate) method: reqwest::Method,
    /// The absolute URL.
    pub(crate) url: &'a str,
    /// A JSON request body, sent with `Content-Type: application/json`.
    pub(crate) json: Option<&'a Value>,
    /// Extra request headers.
    pub(crate) headers: &'a [(&'a str, &'a str)],
    /// The credentials applied to the request through `gadk_auth::client`, if any.
    pub(crate) credentials: Option<Arc<dyn CredentialProvider>>,
}

impl<'a> Request<'a> {
    /// A GET of `url` with no body, no extra headers and no credentials.
    pub(crate) fn get(url: &'a str) -> Self {
        Self {
            method: reqwest::Method::GET,
            url,
            json: None,
            headers: &[],
            credentials: None,
        }
    }
}

/// Sends `req` (30 s timeout, at most 10 MiB of body) and returns the UTF-8 body and the final
/// URL after redirects. A request with `credentials` does not follow redirects, since reqwest
/// only strips `Authorization` on a cross-host redirect and not an API key header of any name
/// or `x-goog-user-project`; its 3xx is a non-2xx status like any other. Every failure is [`Error::Fetch`] carrying `req.url`. A non-2xx status
/// is `HTTP status {status}`, followed by `: {excerpt}` when the response body's first 512
/// bytes, cut to their longest valid UTF-8 prefix and trimmed, are not empty.
pub(crate) async fn send(req: Request<'_>) -> Result<(String, Url), Error> {
    let url = req.url;
    let fetch_error = |message: String| Error::Fetch {
        url: url.to_string(),
        message,
    };
    let parsed = Url::parse(url).map_err(|err| fetch_error(format!("invalid URL: {err}")))?;
    let mut base = reqwest::Client::builder().timeout(FETCH_TIMEOUT);
    if req.credentials.is_some() {
        base = base.redirect(reqwest::redirect::Policy::none());
    }
    let base = base.build().map_err(|err| fetch_error(err.to_string()))?;
    let client: reqwest_middleware::ClientWithMiddleware = match req.credentials {
        Some(provider) => gadk_auth::client(base, provider, AuthContext::anonymous()),
        None => base.into(),
    };
    // Taken out of the document and of an error: the server can repeat them.
    let sent = SentCredentials::new();
    let mut builder = client
        .request(req.method, parsed)
        .with_extension(sent.clone());
    for (name, value) in req.headers {
        builder = builder.header(*name, *value);
    }
    if let Some(body) = req.json {
        builder = builder
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let mut response = builder
        .send()
        .await
        .map_err(|err| fetch_error(send_error_text(&call::redact_error(&sent, err))))?;
    let redactor = sent.redactor();
    let status = response.status();
    if !status.is_success() {
        let (excerpt, cut) = error_excerpt(&mut response).await;
        // A cut one may end inside a credential.
        let excerpt = if cut {
            redactor.redact_cut_str(&excerpt)
        } else {
            redactor.redact_str(&excerpt)
        };
        return Err(fetch_error(if excerpt.is_empty() {
            format!("HTTP status {status}")
        } else {
            format!("HTTP status {status}: {excerpt}")
        }));
    }
    let final_url = response.url().clone();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| fetch_error(redact_request_error(&redactor, err).to_string()))?
    {
        if body.len() + chunk.len() > FETCH_MAX_BYTES {
            return Err(fetch_error(format!(
                "the document is larger than {FETCH_MAX_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let body = match redactor.redact_body(&body) {
        Cow::Borrowed(_) => body,
        Cow::Owned(clean) => clean,
    };
    let text = String::from_utf8(body)
        .map_err(|err| fetch_error(format!("the document is not UTF-8: {err}")))?;
    Ok((text, final_url))
}

/// The first [`ERROR_EXCERPT_BYTES`] bytes of `response`'s body, cut to their longest valid
/// UTF-8 prefix and trimmed, and whether it may lack the end of the body. A body that cannot be read
/// gives what was read before the failure.
async fn error_excerpt(response: &mut reqwest::Response) -> (String, bool) {
    let mut bytes = Vec::new();
    let mut whole = false;
    while bytes.len() < ERROR_EXCERPT_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(None) => {
                whole = true;
                break;
            }
            Err(_) => break,
        }
    }
    whole &= bytes.len() <= ERROR_EXCERPT_BYTES;
    bytes.truncate(ERROR_EXCERPT_BYTES);
    let valid = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(err) => std::str::from_utf8(&bytes[..err.valid_up_to()]).unwrap_or_default(),
    };
    whole &= valid.len() == bytes.len();
    (valid.trim().to_string(), !whole)
}

/// The text of a failed send. A middleware error (such as a credential that could not be
/// resolved) shows its whole cause chain; a transport error shows as reqwest prints it.
fn send_error_text(err: &reqwest_middleware::Error) -> String {
    match err {
        reqwest_middleware::Error::Middleware(err) => format!("{err:#}"),
        reqwest_middleware::Error::Reqwest(err) => err.to_string(),
    }
}

/// An OpenAPI 3.0 or 3.1 document, parsed from JSON or YAML.
///
/// Build it with [`str::parse`] (through [`FromStr`]), [`from_file`](OpenApiSpec::from_file),
/// [`fetch`](OpenApiSpec::fetch), [`from_discovery`](OpenApiSpec::from_discovery),
/// [`fetch_discovery`](OpenApiSpec::fetch_discovery),
/// [`fetch_discovery_url`](OpenApiSpec::fetch_discovery_url),
/// [`fetch_api_hub`](OpenApiSpec::fetch_api_hub) or
/// [`fetch_integration`](OpenApiSpec::fetch_integration), then turn it into tools with
/// `OpenApiToolset::new`.
#[derive(Debug, Clone)]
pub struct OpenApiSpec {
    doc: Value,
    /// Each path with its keys, both in document order.
    order: Vec<(String, Vec<String>)>,
    source_url: Option<Url>,
    /// Discovery methods that did not convert (see [`OpenApiSpec::conversion_skipped`]).
    conversion_skipped: Vec<SkippedOperation>,
}

impl FromStr for OpenApiSpec {
    type Err = Error;

    /// Parses `text` as JSON, or as YAML when it is not JSON, and checks the version.
    fn from_str(text: &str) -> Result<Self, Error> {
        Self::parse(text, None)
    }
}

impl OpenApiSpec {
    /// Reads the file at `path` and parses it as [`FromStr`] does. A read failure is
    /// [`Error::Parse`] naming the path.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|err| Error::Parse {
            message: format!("cannot read {}: {err}", path.display()),
        })?;
        text.parse()
    }

    /// Downloads the document at `url` (30 s timeout, at most 10 MiB) and parses it as
    /// [`FromStr`] does. A non-2xx status, a transport failure or a larger body is
    /// [`Error::Fetch`]. A non-2xx message ends with up to 512 bytes of the response body.
    /// The URL is kept as the base for a relative server URL.
    pub async fn fetch(url: &str) -> Result<Self, Error> {
        let (text, final_url) = send(Request::get(url)).await?;
        Self::parse(&text, Some(final_url))
    }

    /// Downloads the Discovery document at `url` with the same limits and errors as
    /// [`fetch`](OpenApiSpec::fetch), then converts it as
    /// [`from_discovery`](OpenApiSpec::from_discovery) does.
    /// [`source_url`](OpenApiSpec::source_url) is the final URL, after redirects.
    pub async fn fetch_discovery_url(url: &str) -> Result<Self, Error> {
        let (text, final_url) = send(Request::get(url)).await?;
        Self::discovery(&text, Some(final_url))
    }

    /// Downloads and converts the public Discovery document of a Google API:
    /// `https://www.googleapis.com/discovery/v1/apis/{api}/{version}/rest`.
    ///
    /// `api` and `version` must be non-empty and use only `A-Z a-z 0-9 _ . -`; otherwise the
    /// result is [`Error::Fetch`] with `url` `"{api}/{version}"` and message `invalid API name
    /// or version`, and nothing is downloaded.
    pub async fn fetch_discovery(api: &str, version: &str) -> Result<Self, Error> {
        let valid = |part: &str| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        };
        if !valid(api) || !valid(version) {
            return Err(Error::Fetch {
                url: format!("{api}/{version}"),
                message: "invalid API name or version".to_string(),
            });
        }
        Self::fetch_discovery_url(&format!("{DISCOVERY_BASE}/{api}/{version}/rest")).await
    }

    /// Loads a spec registered in Google API Hub, from `https://apihub.googleapis.com`.
    ///
    /// `resource` is `projects/{p}/locations/{l}/apis/{a}`, optionally followed by
    /// `/versions/{v}` and then `/specs/{s}`. An API resolves to the first version the service
    /// lists, and a version to its first spec. The spec's `:contents` are base64-decoded and
    /// parsed as [`FromStr`] does; their MIME type is ignored. Every request carries
    /// `credentials` (for example `gadk_auth::adc(&[])`, which needs
    /// `roles/apihub.viewer`). These credentials only fetch the spec; the tools' own
    /// credentials go in `OpenApiConfig::auth`.
    ///
    /// Any other name, an API with no versions, a version with no specs, empty or undecodable
    /// contents, and every download failure are [`Error::Fetch`]; the requests do not follow
    /// redirects, so a 3xx is a download failure too. Contents that do not parse are
    /// [`Error::Parse`], and an unsupported document is [`Error::UnsupportedVersion`].
    /// [`source_url`](OpenApiSpec::source_url) is `None`.
    pub async fn fetch_api_hub(
        resource: &str,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Result<Self, Error> {
        Self::fetch_api_hub_at(google::API_HUB_ENDPOINT, resource, credentials).await
    }

    /// [`fetch_api_hub`](OpenApiSpec::fetch_api_hub) against the API Hub service at `endpoint`
    /// (a base URL such as `https://apihub.googleapis.com`, for a private endpoint or a test
    /// server).
    pub async fn fetch_api_hub_at(
        endpoint: &str,
        resource: &str,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Result<Self, Error> {
        let text = google::api_hub(endpoint, resource, credentials).await?;
        Self::parse(&text, None)
    }

    /// Loads the OpenAPI spec that Google Application Integration generates for the API
    /// `triggers` (such as `api_trigger/orders_API_1`) of `integration`, from
    /// `https://{location}-integrations.googleapis.com`.
    ///
    /// The request carries `credentials` (for example `gadk_auth::adc(&[])`) and the header
    /// `x-goog-user-project: {project}`. The tools call the integration's execute endpoint,
    /// so give the toolset Google credentials too:
    /// `OpenApiConfig::new().auth(gadk_auth::adc(&[]))`. The operations are POSTs, which need
    /// confirmation unless the toolset sets `require_confirmation(RequireConfirmation::Never)`.
    ///
    /// An empty `project` or `integration`, or one containing `/`, a `location` that is empty
    /// or uses anything but ASCII `a-z`, `0-9` and `-`, an empty `triggers` or an empty
    /// trigger, a response without an `openApiSpec` string, and every download failure are
    /// [`Error::Fetch`]; nothing is sent for invalid inputs, and the request does not follow
    /// redirects, so a 3xx is a download failure too. Spec text that does not parse is
    /// [`Error::Parse`], and an unsupported document is [`Error::UnsupportedVersion`].
    /// [`source_url`](OpenApiSpec::source_url) is `None`.
    pub async fn fetch_integration(
        project: &str,
        location: &str,
        integration: &str,
        triggers: &[&str],
        credentials: Arc<dyn CredentialProvider>,
    ) -> Result<Self, Error> {
        let endpoint = google::integrations_endpoint(location);
        Self::fetch_integration_at(
            &endpoint,
            project,
            location,
            integration,
            triggers,
            credentials,
        )
        .await
    }

    /// [`fetch_integration`](OpenApiSpec::fetch_integration) against the Application
    /// Integration service at `endpoint` (a base URL, for a private endpoint or a test server).
    pub async fn fetch_integration_at(
        endpoint: &str,
        project: &str,
        location: &str,
        integration: &str,
        triggers: &[&str],
        credentials: Arc<dyn CredentialProvider>,
    ) -> Result<Self, Error> {
        let text = google::integration(
            endpoint,
            project,
            location,
            integration,
            triggers,
            credentials,
        )
        .await?;
        Self::parse(&text, None)
    }

    /// The whole document as JSON.
    pub fn document(&self) -> &Value {
        &self.doc
    }

    /// The document's `openapi` version string.
    pub fn version(&self) -> &str {
        self.doc
            .get("openapi")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// The URL the document was fetched from, for a document loaded by
    /// [`fetch`](OpenApiSpec::fetch).
    pub fn source_url(&self) -> Option<&str> {
        self.source_url.as_ref().map(Url::as_str)
    }

    /// Parses `text` and records `source_url` as the document's origin.
    pub(crate) fn parse(text: &str, source_url: Option<Url>) -> Result<Self, Error> {
        let (doc, order) = match serde_json::from_str::<Value>(text) {
            Ok(doc) => (doc, serde_json::from_str::<DocOrder>(text).ok()),
            Err(json_err) => match serde_saphyr::from_str::<Value>(text) {
                Ok(doc) => (doc, serde_saphyr::from_str::<DocOrder>(text).ok()),
                Err(yaml_err) => {
                    let message = if text.trim_start().starts_with(['{', '[']) {
                        format!("invalid JSON: {json_err}")
                    } else {
                        format!("invalid YAML: {yaml_err}")
                    };
                    return Err(Error::Parse { message });
                }
            },
        };
        if !doc.is_object() {
            return Err(Error::Parse {
                message: "the document is not a JSON or YAML object".to_string(),
            });
        }
        check_version(&doc)?;
        let order = match order {
            Some(order) => order
                .paths
                .0
                .into_iter()
                .map(|(path, item)| (path, item.0.into_iter().map(|(key, _)| key).collect()))
                .collect(),
            None => sorted_order(&doc),
        };
        Ok(Self {
            doc,
            order,
            source_url,
            conversion_skipped: Vec::new(),
        })
    }

    /// Converts a Google Discovery REST description (JSON) into an OpenAPI `3.0.3` spec.
    ///
    /// Each method becomes one operation, named after its `id` without the API name
    /// (`bigquery.datasets.list` → tool `datasets_list`). A `{+name}` path is replaced by the
    /// method's `flatPath`, so each segment (`projectsId`) is its own argument. The API-wide
    /// parameters (`alt`, `fields`, `key`, …) are left out, and media upload and download
    /// methods are plain JSON calls. Methods that cannot be mapped (no or an unsupported
    /// `httpMethod`, a `{+name}` path without a `flatPath`, or a duplicate path and HTTP
    /// method) are listed by [`conversion_skipped`](OpenApiSpec::conversion_skipped).
    ///
    /// Text that is not JSON is [`Error::Parse`] (`invalid JSON: …`), and so is JSON that is not
    /// a Discovery REST description (`not a Google Discovery REST description`).
    pub fn from_discovery(text: &str) -> Result<Self, Error> {
        Self::discovery(text, None)
    }

    /// The Discovery methods that did not become operations, and why: no `httpMethod`
    /// (method `*`), an `httpMethod` other than GET, PUT, POST, DELETE, PATCH, HEAD and
    /// OPTIONS, a `{+name}` path without a `flatPath`, or a second method on the same path and
    /// HTTP method. Empty for a spec not
    /// built from a Discovery document. `OpenApiToolset::skipped_operations` includes them.
    pub fn conversion_skipped(&self) -> &[SkippedOperation] {
        &self.conversion_skipped
    }

    /// Converts the Discovery JSON `text` and records `source_url` as its origin.
    pub(crate) fn discovery(text: &str, source_url: Option<Url>) -> Result<Self, Error> {
        let doc: Value = serde_json::from_str(text).map_err(|err| Error::Parse {
            message: format!("invalid JSON: {err}"),
        })?;
        let converted = discovery::convert(&doc)?;
        Self::from_parts(
            converted.doc,
            converted.order,
            source_url,
            converted.skipped,
        )
    }

    /// A spec from an already-built document and its path order.
    fn from_parts(
        doc: Value,
        order: Vec<(String, Vec<String>)>,
        source_url: Option<Url>,
        conversion_skipped: Vec<SkippedOperation>,
    ) -> Result<Self, Error> {
        check_version(&doc)?;
        Ok(Self {
            doc,
            order,
            source_url,
            conversion_skipped,
        })
    }

    /// Whether the document is OpenAPI 3.0 (whose `nullable` is rewritten into `type`).
    pub(crate) fn is_3_0(&self) -> bool {
        self.version().starts_with("3.0.")
    }

    /// Each path with its keys, both in document order.
    pub(crate) fn path_order(&self) -> &[(String, Vec<String>)] {
        &self.order
    }

    /// The URL the document was fetched from.
    pub(crate) fn source(&self) -> Option<&Url> {
        self.source_url.as_ref()
    }
}

/// Accepts only a string `openapi` field starting with `3.0.` or `3.1.`.
fn check_version(doc: &Value) -> Result<(), Error> {
    let found = match doc.get("openapi") {
        Some(Value::String(version))
            if version.starts_with("3.0.") || version.starts_with("3.1.") =>
        {
            return Ok(());
        }
        Some(Value::String(version)) => version.clone(),
        Some(other) => other.to_string(),
        None => match doc.get("swagger") {
            Some(Value::String(version)) => format!("swagger {version}"),
            Some(other) => format!("swagger {other}"),
            None => "no openapi field".to_string(),
        },
    };
    Err(Error::UnsupportedVersion { found })
}

/// The path order when the document's paths cannot be read in order (a malformed path item):
/// sorted key order, since `serde_json::Map` (built without `preserve_order`) keeps its keys
/// sorted.
fn sorted_order(doc: &Value) -> Vec<(String, Vec<String>)> {
    let Some(paths) = doc.get("paths").and_then(Value::as_object) else {
        return Vec::new();
    };
    paths
        .iter()
        .map(|(path, item)| {
            let keys = item
                .as_object()
                .map(|item| item.keys().cloned().collect())
                .unwrap_or_default();
            (path.clone(), keys)
        })
        .collect()
}

/// The parts of the document whose key order matters: `paths` and each path item's keys.
#[derive(Deserialize, Default)]
struct DocOrder {
    #[serde(default)]
    paths: Keys<Keys<IgnoredAny>>,
}

/// A map's entries in document order.
struct Keys<V>(Vec<(String, V)>);

impl<V> Default for Keys<V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Keys<V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeysVisitor<V>(PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for KeysVisitor<V> {
            type Value = Keys<V>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keys<V>, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, V>()? {
                    entries.push(entry);
                }
                Ok(Keys(entries))
            }
        }

        deserializer.deserialize_map(KeysVisitor(PhantomData))
    }
}

#[cfg(test)]
#[path = "spec_tests.rs"]
pub(crate) mod tests;
