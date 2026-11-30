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

//! [`VertexEmbedder`]: text embeddings from a Vertex AI publisher model's `:predict` method.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use gadk_bigquery::{Adc, AuthHeaders};
use gadk_model::gcp_auth::credential_headers;
use gadk_model::rest::{
    CallTimeout, RequestHeaders, RestError, RestReply, RestTransport, RetryPolicy,
};
use gadk_model::{HttpClient, ReqwestClient};
use google_cloud_auth::credentials::Credentials;
use http::header::{CONTENT_TYPE, USER_AGENT};
use http::{HeaderMap, HeaderValue, Uri};
use serde_json::{Value, json};

use crate::embed::{EmbedError, EmbedTask, Embedder};

/// The embedding model used unless [`VertexEmbedder::with_model`] says otherwise.
const DEFAULT_MODEL: &str = "gemini-embedding-001";

/// The requests in flight unless [`VertexEmbedder::with_concurrency`] says otherwise.
const DEFAULT_CONCURRENCY: usize = 4;

/// The response-header timeout of the embedder's own HTTP client.
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(60);

/// How requests are authenticated.
enum Auth {
    /// Application Default Credentials, built on the first request.
    Adc(Adc),
    /// The caller's credentials.
    Credentials(Credentials),
}

/// An [`Embedder`] on Vertex AI: it POSTs the texts to
/// `{endpoint}/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:predict`
/// as `{"instances": [{"content": …, "task_type": "RETRIEVAL_DOCUMENT" | "RETRIEVAL_QUERY"}]}` and
/// reads `predictions[i].embeddings.values`.
///
/// Texts go in batches of [`with_batch_size`](Self::with_batch_size) (default 1, since
/// `gemini-embedding-001` takes one input per request), with at most
/// [`with_concurrency`](Self::with_concurrency) requests in flight (default 4); the vectors come
/// back in input order. Requests answered 408, 409, 429 or 5xx, and connection errors, are
/// retried twice with backoff. Without [`with_credentials`](Self::with_credentials),
/// Application Default Credentials with the cloud-platform scope are built on the first request;
/// no credentials are sent to a plain `http://` endpoint (a local test server).
#[non_exhaustive]
pub struct VertexEmbedder {
    project: String,
    location: String,
    model: String,
    dimensions: Option<u32>,
    batch_size: usize,
    concurrency: usize,
    endpoint: String,
    transport: RestTransport,
    auth: Auth,
}

impl VertexEmbedder {
    /// An embedder for `project` at Vertex AI `location` (such as `us-central1`), with model
    /// `gemini-embedding-001` at its default dimension, the location's endpoint, a reqwest
    /// client and Application Default Credentials.
    pub fn new(project: impl Into<String>, location: impl Into<String>) -> Self {
        let location = location.into();
        Self {
            project: project.into(),
            endpoint: vertex_endpoint(&location),
            location,
            model: DEFAULT_MODEL.to_owned(),
            dimensions: None,
            batch_size: 1,
            concurrency: DEFAULT_CONCURRENCY,
            transport: RestTransport {
                http: Arc::new(ReqwestClient::default()),
                policy: RetryPolicy::OPENAI,
                response_header_timeout: Some(RESPONSE_HEADER_TIMEOUT),
            },
            auth: Auth::Adc(Adc::lazy()),
        }
    }

    /// The publisher model, such as `text-embedding-005`; default `gemini-embedding-001`.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// The vector dimension, sent as `parameters.outputDimensionality`; unset uses the model's
    /// default. Every vector of one table must have the same dimension.
    #[must_use]
    pub fn with_dimensions(mut self, dimensions: u32) -> Self {
        self.dimensions = Some(dimensions);
        self
    }

    /// The texts per request (default 1; 0 counts as 1), for models that take several inputs.
    #[must_use]
    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    /// The most requests in flight (default 4; 0 counts as 1).
    #[must_use]
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    /// The base URL, without `/v1`; unset is `https://aiplatform.googleapis.com` for `global`,
    /// `https://aiplatform.{location}.rep.googleapis.com` for `us` and `eu`, and
    /// `https://{location}-aiplatform.googleapis.com` otherwise.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into().trim_end_matches('/').to_owned();
        self
    }

    /// The HTTP client; unset builds a reqwest client with a 60 s response-header timeout.
    #[must_use]
    pub fn with_http_client(mut self, http: Arc<dyn HttpClient>) -> Self {
        self.transport.http = http;
        self.transport.response_header_timeout = None;
        self
    }

    /// The credentials sent with every request; unset uses Application Default Credentials.
    #[must_use]
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.auth = Auth::Credentials(credentials);
        self
    }

    /// The vectors of one batch.
    async fn predict(
        &self,
        texts: &[String],
        task: EmbedTask,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let url = format!(
            "{}/v1/projects/{}/locations/{}/publishers/google/models/{}:predict",
            self.endpoint, self.project, self.location, self.model
        );
        let uri: Uri = url
            .parse()
            .map_err(|e| EmbedError::Transport(format!("url {url}: {e}")))?;
        let instances: Vec<Value> = texts
            .iter()
            .map(|text| json!({ "content": text, "task_type": task.task_type() }))
            .collect();
        let mut body = json!({ "instances": instances });
        if let Some(dimensions) = self.dimensions {
            body["parameters"] = json!({ "outputDimensionality": dimensions });
        }
        let headers = Headers {
            auth: (!self.endpoint.starts_with("http://")).then_some(&self.auth),
        };
        let reply = self
            .transport
            .send(
                &uri,
                Bytes::from(body.to_string()),
                false,
                &headers,
                CallTimeout::None,
            )
            .await
            .map_err(|e| EmbedError::Transport(e.to_string()))?;
        let RestReply::Read(parts, bytes) = reply else {
            return Err(EmbedError::Decode("unexpected streaming reply".into()));
        };
        if !parts.status.is_success() {
            return Err(EmbedError::Http {
                status: parts.status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        let reply: Value =
            serde_json::from_slice(&bytes).map_err(|e| EmbedError::Decode(e.to_string()))?;
        let predictions = reply
            .get("predictions")
            .and_then(Value::as_array)
            .ok_or_else(|| EmbedError::Decode("the reply has no predictions".into()))?;
        if predictions.len() != texts.len() {
            return Err(EmbedError::Count {
                expected: texts.len(),
                got: predictions.len(),
            });
        }
        predictions.iter().enumerate().map(vector).collect()
    }
}

/// The vector of prediction `i`: `embeddings.values` as `f32`s.
fn vector((i, prediction): (usize, &Value)) -> Result<Vec<f32>, EmbedError> {
    let values = prediction
        .pointer("/embeddings/values")
        .and_then(Value::as_array)
        .ok_or_else(|| EmbedError::Decode(format!("prediction {i} has no embeddings.values")))?;
    values
        .iter()
        .map(|v| {
            v.as_f64()
                .map(|f| f as f32)
                .ok_or_else(|| EmbedError::Decode(format!("prediction {i} has a non-number value")))
        })
        .collect()
}

/// The default endpoint of a Vertex AI `location`.
fn vertex_endpoint(location: &str) -> String {
    match location {
        "global" => "https://aiplatform.googleapis.com".to_owned(),
        "us" | "eu" => format!("https://aiplatform.{location}.rep.googleapis.com"),
        _ => format!("https://{location}-aiplatform.googleapis.com"),
    }
}

/// The headers of one attempt: the gadk user agent, JSON, and the credential headers when
/// `auth` is set.
struct Headers<'a> {
    auth: Option<&'a Auth>,
}

#[async_trait]
impl RequestHeaders for Headers<'_> {
    async fn headers(&self) -> Result<HeaderMap, RestError> {
        let mut headers = HeaderMap::new();
        let user_agent = HeaderValue::from_str(&gadk_platform::tracking_header())
            .map_err(|e| RestError::Headers(Box::new(e)))?;
        headers.insert(USER_AGENT, user_agent);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match self.auth {
            Some(Auth::Adc(adc)) => headers.extend(
                adc.headers()
                    .await
                    .map_err(|e| RestError::Headers(format!("credentials: {e}").into()))?,
            ),
            Some(Auth::Credentials(credentials)) => headers.extend(
                credential_headers(credentials)
                    .await
                    .map_err(|e| RestError::Headers(Box::new(e)))?,
            ),
            None => {}
        }
        Ok(headers)
    }
}

#[async_trait]
impl Embedder for VertexEmbedder {
    /// The vectors of `texts`, in batches of the batch size with at most the concurrency in
    /// flight, in input order. No texts send nothing.
    ///
    /// # Errors
    ///
    /// [`EmbedError::Http`] with the status and body of a non-2xx reply,
    /// [`EmbedError::Transport`] when a request cannot be sent or no credentials are available,
    /// [`EmbedError::Decode`] for a reply without `predictions[i].embeddings.values`, and
    /// [`EmbedError::Count`] when a batch gets a different number of predictions than texts.
    /// The first failing batch wins.
    async fn embed(&self, texts: &[String], task: EmbedTask) -> Result<Vec<Vec<f32>>, EmbedError> {
        // The futures are collected first: a stream over a lazy `map` closure is not `Send` for
        // every lifetime, which the boxed future of `async_trait` needs.
        let requests: Vec<_> = texts
            .chunks(self.batch_size)
            .map(|batch| self.predict(batch, task))
            .collect();
        let batches: Vec<Vec<Vec<f32>>> = futures::stream::iter(requests)
            .buffered(self.concurrency)
            .try_collect()
            .await?;
        Ok(batches.into_iter().flatten().collect())
    }
}

impl fmt::Debug for VertexEmbedder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VertexEmbedder")
            .field("project", &self.project)
            .field("location", &self.location)
            .field("model", &self.model)
            .field("dimensions", &self.dimensions)
            .field("batch_size", &self.batch_size)
            .field("concurrency", &self.concurrency)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_follow_the_vertex_host_rule() {
        assert_eq!(
            vertex_endpoint("global"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            vertex_endpoint("us"),
            "https://aiplatform.us.rep.googleapis.com"
        );
        assert_eq!(
            vertex_endpoint("eu"),
            "https://aiplatform.eu.rep.googleapis.com"
        );
        assert_eq!(
            vertex_endpoint("us-central1"),
            "https://us-central1-aiplatform.googleapis.com"
        );
    }

    #[test]
    fn debug_shows_the_settings() {
        let text = format!(
            "{:?}",
            VertexEmbedder::new("p", "us-central1").with_dimensions(768)
        );
        assert_eq!(
            text,
            "VertexEmbedder { project: \"p\", location: \"us-central1\", model: \
             \"gemini-embedding-001\", dimensions: Some(768), batch_size: 1, concurrency: 4, \
             endpoint: \"https://us-central1-aiplatform.googleapis.com\", .. }"
        );
    }
}
