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
    /// `host` is `host[:port]`, reached over plain HTTP, or an `http` or `https` URL, whose path
    /// is ignored. A user name and password are dropped, and no error repeats `host`.
    pub(super) fn new(host: &str, inner: Arc<dyn HttpClient>) -> Result<Self, MonitorError> {
        let bad = || {
            MonitorError::Store(format!(
                "{HOST}: expected host[:port] or an http:// or https:// URL"
            ))
        };
        let url = if host.contains("://") {
            host.to_owned()
        } else {
            format!("http://{host}")
        };
        let uri = url.parse::<Uri>().map_err(|_| bad())?;
        let authority = uri.authority().ok_or_else(bad)?.as_str();
        let address = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
        // `Uri` takes an empty host and any port; the parser that `reqwest` uses does not.
        let scheme = uri.scheme_str().ok_or_else(bad)?;
        let origin = reqwest::Url::parse(&format!("{scheme}://{address}")).map_err(|_| bad())?;
        Ok(Self {
            scheme: match origin.scheme() {
                "http" => Scheme::HTTP,
                "https" => Scheme::HTTPS,
                _ => return Err(bad()),
            },
            authority: address.parse().map_err(|_| bad())?,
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::StreamExt as _;

    use super::*;

    /// Keeps the URL of each request and answers 200.
    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl HttpClient for Recording {
        async fn send(
            &self,
            req: http::Request<Bytes>,
        ) -> Result<http::Response<BodyStream>, ModelError> {
            self.0.lock().unwrap().push(req.uri().to_string());
            Ok(http::Response::new(futures::stream::empty().boxed()))
        }
    }

    /// Where a request goes when `host` is the stand-in.
    async fn sent_to(host: &str) -> String {
        let inner = Arc::new(Recording::default());
        let client = EmulatorClient::new(host, inner.clone()).unwrap();
        let req = http::Request::get("https://storage.googleapis.com/storage/v1/b/evals/o?a=b%2Fc")
            .body(Bytes::new())
            .unwrap();
        client.send(req).await.unwrap();
        let urls = inner.0.lock().unwrap();
        assert_eq!(urls.len(), 1);
        urls[0].clone()
    }

    #[tokio::test]
    async fn a_url_keeps_its_scheme_and_loses_its_path_and_credentials() {
        for (host, origin) in [
            ("https://host:1/some/path", "https://host:1"),
            ("https://user:pw@host:1/some/path", "https://host:1"),
            ("http://host", "http://host"),
            ("host:1", "http://host:1"),
            ("user:pw@[::1]:1", "http://[::1]:1"),
        ] {
            assert_eq!(
                sent_to(host).await,
                format!("{origin}/storage/v1/b/evals/o?a=b%2Fc"),
                "{host}"
            );
        }
    }
}
