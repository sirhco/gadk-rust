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

//! Firestore REST calls on gadk's REST transport.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use gadk_model::ReqwestClient;
use gadk_model::gcp_auth::{adc_credentials, credential_headers};
use gadk_model::rest::{
    CallTimeout, RequestHeaders, RestError, RestReply, RestTransport, RetryPolicy,
};
use google_cloud_auth::credentials::Credentials;
use http::header::{CONTENT_TYPE, USER_AGENT};
use http::{HeaderMap, HeaderValue, Method, Uri};
use serde_json::Value;

use crate::config::{FirestoreConfig, SCOPES};
use crate::error::FirestoreError;

/// Backend-level retries only: the transport never retries.
const POLICY: RetryPolicy = RetryPolicy {
    max_retries: 0,
    ..RetryPolicy::OPENAI
};

struct Headers {
    credentials: Option<Credentials>,
    json: bool,
}

#[async_trait::async_trait]
impl RequestHeaders for Headers {
    async fn headers(&self) -> Result<HeaderMap, RestError> {
        let mut h = HeaderMap::new();
        let ua = HeaderValue::from_str(&gadk_platform::tracking_header())
            .map_err(|e| RestError::Headers(Box::new(e)))?;
        h.insert(USER_AGENT, ua);
        if self.json {
            h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        if let Some(c) = &self.credentials {
            h.extend(
                credential_headers(c)
                    .await
                    .map_err(|e| RestError::Headers(Box::new(e)))?,
            );
        }
        Ok(h)
    }
}

/// A Firestore REST v1 client for one database and root.
#[non_exhaustive]
pub struct Client {
    transport: RestTransport,
    credentials: Option<Credentials>,
    /// `{endpoint}/v1/`
    base: String,
    /// `projects/{p}/databases/{d}/documents`
    db: String,
    /// `db` or `db/{root}`
    root: String,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client as `config` says.
    ///
    /// # Errors
    ///
    /// `Invalid` for an empty project, or a root with an odd number of segments or a segment
    /// outside `[A-Za-z0-9._-]+` (or `.` / `..`); `Io` when Application Default Credentials
    /// are needed and cannot be resolved.
    pub fn new(config: &FirestoreConfig) -> Result<Self, FirestoreError> {
        if config.project.is_empty() {
            return Err(FirestoreError::Invalid(
                "firestore: project is required".into(),
            ));
        }
        let root_path = config.root_path()?;
        let (endpoint, no_auth) = config.resolve_endpoint();
        let credentials = match (no_auth, &config.credentials) {
            (true, _) => None,
            (false, Some(c)) => Some(c.clone()),
            (false, None) => {
                let file = config.env.var("GOOGLE_APPLICATION_CREDENTIALS");
                Some(
                    adc_credentials(file.as_deref(), &SCOPES)
                        .map_err(|e| FirestoreError::Io(format!("firestore credentials: {e}")))?,
                )
            }
        };
        let db = format!(
            "projects/{}/databases/{}/documents",
            config.project, config.database
        );
        let root = if root_path.is_empty() {
            db.clone()
        } else {
            format!("{db}/{root_path}")
        };
        let own = config.http_client.is_none();
        Ok(Self {
            transport: RestTransport {
                http: config
                    .http_client
                    .clone()
                    .unwrap_or_else(|| Arc::new(ReqwestClient::default())),
                policy: POLICY,
                response_header_timeout: own.then_some(Duration::from_secs(60)),
            },
            credentials,
            base: format!("{}/v1/", endpoint.trim_end_matches('/')),
            db,
            root,
        })
    }

    /// `projects/{project}/databases/{database}/documents`.
    pub fn db(&self) -> &str {
        &self.db
    }

    /// The root's full document name: [`db`](Self::db), or `{db}/{root}`.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// `method` on `{endpoint}/v1/{path}` (`path` already URL-escaped), JSON body if any. A
    /// non-2xx reply is classified for the transactional paths: 404 / `NOT_FOUND` →
    /// `NotFound`; 409 / `ABORTED` / `FAILED_PRECONDITION` → `Aborted`; anything else →
    /// `Http`, each with the status and body.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, FirestoreError> {
        match self.send(method, path, body).await? {
            Ok(v) => Ok(v),
            Err((status, text)) => {
                let code = serde_json::from_slice::<Value>(text.as_bytes())
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/status")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                Err(match (status, code.as_str()) {
                    (404, _) | (_, "NOT_FOUND") => FirestoreError::NotFound { status, body: text },
                    (409, _) | (_, "ABORTED" | "FAILED_PRECONDITION") => {
                        FirestoreError::Aborted { status, body: text }
                    }
                    _ => FirestoreError::Http { status, body: text },
                })
            }
        }
    }

    /// Like [`call`](Self::call), but every non-2xx reply is `Http { status, body }` with the
    /// server's body kept (a missing database, a required index, …), for reads that are not
    /// part of a transaction.
    pub async fn call_unclassified(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, FirestoreError> {
        self.send(method, path, body)
            .await?
            .map_err(|(status, body)| FirestoreError::Http { status, body })
    }

    /// The decoded 2xx body, or `(status, body)` for a non-2xx reply.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Result<Value, (u16, String)>, FirestoreError> {
        let url = format!("{}{path}", self.base);
        let uri: Uri = url
            .parse()
            .map_err(|e| FirestoreError::Invalid(format!("url {url}: {e}")))?;
        let bytes = body.map(|b| Bytes::from(b.to_string())).unwrap_or_default();
        let headers = Headers {
            credentials: self.credentials.clone(),
            json: !bytes.is_empty(),
        };
        let reply = self
            .transport
            .send_method(method, &uri, bytes, false, &headers, CallTimeout::None)
            .await
            .map_err(|e| FirestoreError::Io(e.to_string()))?;
        let RestReply::Read(parts, body) = reply else {
            return Err(FirestoreError::Decode("unexpected streaming reply".into()));
        };
        if parts.status.is_success() {
            return serde_json::from_slice(&body)
                .map(Ok)
                .map_err(|e| FirestoreError::Decode(e.to_string()));
        }
        Ok(Err((
            parts.status.as_u16(),
            String::from_utf8_lossy(&body).into_owned(),
        )))
    }
}
