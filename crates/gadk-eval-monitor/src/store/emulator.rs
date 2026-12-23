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

//! A stand-in for Cloud Storage, named by `STORAGE_EMULATOR_HOST`.

use std::sync::Arc;

use bytes::Bytes;
use gadk_model::{BodyStream, HttpClient, ModelError};
use http::Uri;
use http::uri::{Authority, PathAndQuery, Scheme};

use crate::error::MonitorError;

/// The variable that Google's own clients read too.
pub(super) const HOST: &str = "STORAGE_EMULATOR_HOST";

/// Sends every request to one host, whatever host its URL names.
pub(super) struct EmulatorClient {
    scheme: Scheme,
    authority: Authority,
    inner: Arc<dyn HttpClient>,
}

impl EmulatorClient {
    /// `host` is `host[:port]`, reached over plain HTTP, or a URL, whose path is ignored.
    pub(super) fn new(host: &str, inner: Arc<dyn HttpClient>) -> Result<Self, MonitorError> {
        let bad = || MonitorError::Store(format!("{HOST}: not a host or URL: {host:?}"));
        let url = if host.contains("://") {
            host.to_owned()
        } else {
            format!("http://{host}")
        };
        let parts = url.parse::<Uri>().map_err(|_| bad())?.into_parts();
        Ok(Self {
            scheme: parts.scheme.ok_or_else(bad)?,
            authority: parts.authority.ok_or_else(bad)?,
            inner,
        })
    }
}

#[async_trait::async_trait]
impl HttpClient for EmulatorClient {
    async fn send(
        &self,
        mut req: http::Request<Bytes>,
    ) -> Result<http::Response<BodyStream>, ModelError> {
        let path = req.uri().path_and_query().cloned();
        *req.uri_mut() = Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(path.unwrap_or_else(|| PathAndQuery::from_static("/")))
            .build()
            .map_err(|e| ModelError::Config(format!("{HOST}: {e}")))?;
        self.inner.send(req).await
    }
}
