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

//! The credentials sent with requests, kept to take them out of the answers
//! ([`SentCredentials`]).

use std::sync::Arc;

pub use gadk_platform::redact::Redactor;
use gadk_platform::redact::is_credential_header;
use http::{HeaderMap, HeaderName, HeaderValue};
use parking_lot::Mutex;

/// How many different credentials [`SentCredentials::recent`] keeps; the one unused for the longest
/// time goes first. Looking for one takes time with every answer, so few are kept.
const MAX_RECENT: usize = 8;

/// The credentials sent with one request ([`new`](Self::new)), or the last ones of many requests
/// ([`recent`](Self::recent)).
///
/// A server can repeat them in its answer. Record each one when it is applied, and pass what the
/// server answered through [`redactor`](Self::redactor) before it is returned. As an extension of
/// a `reqwest_middleware` request it is filled by [`Transport`](crate::Transport):
///
/// ```no_run
/// # async fn demo(http: reqwest_middleware::ClientWithMiddleware)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use gadk_auth::SentCredentials;
///
/// let sent = SentCredentials::new();
/// let resp = http
///     .get("https://api.example.com/v1/items")
///     .with_extension(sent.clone())
///     .send()
///     .await?;
/// let body = resp.bytes().await?;
/// let body = sent.redactor().redact_body(&body).into_owned();
/// # Ok(())
/// # }
/// ```
///
/// Clones share what is recorded. Make a new one for each request: it keeps everything recorded, so
/// one that lives longer grows with each new token. `Debug` shows none
/// of them. See [`gadk_platform::redact`] for what is found and for the rule on credentials
/// shorter than 8 bytes.
#[derive(Clone, Default)]
pub struct SentCredentials(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    /// The least recently used first.
    kept: Vec<Kept>,
    /// Whether only the last [`MAX_RECENT`] are kept.
    recent: bool,
    /// Built from `kept`.
    redactor: Arc<Redactor>,
}

#[derive(PartialEq, Eq)]
enum Kept {
    Header(HeaderName, HeaderValue),
    Secret(String),
}

impl std::fmt::Debug for SentCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SentCredentials").finish_non_exhaustive()
    }
}

impl SentCredentials {
    /// For one request: keeps everything that is recorded. Nothing is yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// For many requests, such as those of a session: keeps the last 8 different credentials, or
    /// all of the last call if it recorded more. A later request can push out one whose answer is
    /// still to come, so record each request's credentials in its own [`new`](Self::new) too.
    pub fn recent() -> Self {
        SentCredentials(Arc::new(Mutex::new(Inner {
            recent: true,
            ..Default::default()
        })))
    }

    /// Records what a credential changed: the headers of `after` that `before` does not have with
    /// the same value, and those [`record_headers`](Self::record_headers) takes.
    pub fn record_applied(&self, before: &HeaderMap, after: &HeaderMap) {
        self.record(after.iter().filter_map(|(name, value)| {
            let applied = !before.get_all(name).iter().any(|v| v == value);
            (applied || is_credential(name, value)).then(|| header(name, value))
        }));
    }

    /// Records the headers that carry a credential: those marked sensitive or with a name that
    /// says so ([`is_credential_header`]).
    pub fn record_headers(&self, headers: &HeaderMap) {
        self.record(
            headers
                .iter()
                .filter(|(name, value)| is_credential(name, value))
                .map(|(name, value)| header(name, value)),
        );
    }

    /// Records a credential sent outside of the headers, such as a key in the query.
    pub fn record_secret(&self, secret: impl Into<String>) {
        self.record(std::iter::once(Kept::Secret(secret.into())));
    }

    fn record(&self, new: impl Iterator<Item = Kept>) {
        let mut inner = self.0.lock();
        let mut changed = false;
        let mut used_now = 0;
        for kept in new {
            used_now += 1;
            match inner.kept.iter().position(|k| *k == kept) {
                Some(at) => {
                    let used = inner.kept.remove(at);
                    inner.kept.push(used);
                }
                None => {
                    inner.kept.push(kept);
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
        if inner.recent {
            let extra = inner.kept.len().saturating_sub(MAX_RECENT.max(used_now));
            inner.kept.drain(..extra);
        }
        let mut redactor = Redactor::new();
        for kept in &inner.kept {
            match kept {
                Kept::Header(name, value) => redactor.add_header(name.as_str(), value.as_bytes()),
                Kept::Secret(secret) => redactor.add_secret(secret),
            }
        }
        inner.redactor = Arc::new(redactor);
    }

    /// The redactor for everything recorded until now.
    pub fn redactor(&self) -> Arc<Redactor> {
        Arc::clone(&self.0.lock().redactor)
    }
}

fn header(name: &HeaderName, value: &HeaderValue) -> Kept {
    Kept::Header(name.clone(), value.clone())
}

fn is_credential(name: &HeaderName, value: &HeaderValue) -> bool {
    value.is_sensitive() || is_credential_header(name.as_str())
}

/// `err` with every credential `redactor` knows taken out of its URL, which holds the query and,
/// after a redirect, what the server put there. A URL that cannot be cleaned is removed.
pub fn redact_request_error(redactor: &Redactor, mut err: reqwest::Error) -> reqwest::Error {
    let Some(url) = err.url_mut() else {
        return err;
    };
    let clean = match redactor.redact_str(url.as_str()) {
        std::borrow::Cow::Borrowed(_) => return err,
        std::borrow::Cow::Owned(clean) => clean,
    };
    match reqwest::Url::parse(&clean) {
        Ok(clean) => {
            *url = clean;
            err
        }
        Err(_) => err.without_url(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::testserver::{Reply, TestServer};
    use crate::{
        AuthContext, Bearer, Credential, CredentialProvider, Error, RefreshingProvider, client,
    };

    struct Rotating(AtomicBool);

    fn token(fresh: bool) -> Arc<dyn Credential> {
        let token = if fresh { "fresh-token" } else { "stale-token" };
        Arc::new(Bearer {
            token: token.into(),
        })
    }

    #[async_trait::async_trait]
    impl CredentialProvider for Rotating {
        async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, Error> {
            Ok(token(self.0.load(Ordering::SeqCst)))
        }

        fn as_refreshing(&self) -> Option<&dyn RefreshingProvider> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl RefreshingProvider for Rotating {
        async fn refresh(
            &self,
            _cx: &AuthContext,
            _rejected: &Arc<dyn Credential>,
        ) -> Result<Arc<dyn Credential>, Error> {
            Ok(token(true))
        }
    }

    #[tokio::test]
    async fn the_transport_records_both_credentials() {
        let server = TestServer::start(|_req| async { Reply::status(401, "no") }).await;
        let http = client(
            server.client(),
            Arc::new(Rotating(AtomicBool::new(false))),
            AuthContext::anonymous(),
        );
        let sent = SentCredentials::new();
        http.get(server.url())
            .header("x-client", "client-name")
            .with_extension(sent.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(
            sent.redactor()
                .redact_str("client-name stale-token fresh-token"),
            "client-name <redacted> <redacted>"
        );
        assert_eq!(format!("{sent:?}"), "SentCredentials { .. }");
    }

    #[test]
    fn recent_keeps_the_last_8_credentials() {
        let sent = SentCredentials::recent();
        sent.record_secret("always-used");
        for i in 0..100 {
            sent.record_secret(format!("secret-{i:03}"));
            sent.record_secret("always-used");
        }
        let redactor = sent.redactor();
        assert!(redactor.is_in(b"always-used"));
        assert!(redactor.is_in(b"secret-099"));
        assert!(redactor.is_in(b"secret-093"));
        assert!(!redactor.is_in(b"secret-092"));
    }

    #[test]
    fn all_credentials_of_one_request_are_kept() {
        let headers = HeaderMap::from_iter((0..12).map(|i| {
            let name = HeaderName::from_bytes(format!("x-key-{i}").as_bytes()).unwrap();
            let value = HeaderValue::from_str(&format!("key-value-{i:02}")).unwrap();
            (name, value)
        }));
        // In one call, or in one for each.
        let (one_call, sent) = (SentCredentials::recent(), SentCredentials::new());
        one_call.record_headers(&headers);
        for (name, value) in &headers {
            sent.record_headers(&HeaderMap::from_iter([(name.clone(), value.clone())]));
        }
        for i in 0..12 {
            let value = format!("key-value-{i:02}");
            assert!(one_call.redactor().is_in(value.as_bytes()));
            assert!(sent.redactor().is_in(value.as_bytes()));
        }
    }

    #[test]
    fn only_credential_headers_are_recorded() {
        let mut headers = HeaderMap::new();
        headers.insert("x-client", HeaderValue::from_static("client-name"));
        headers.insert("x-api-key", HeaderValue::from_static("key-value-1"));
        let mut marked = HeaderValue::from_static("marked-value");
        marked.set_sensitive(true);
        headers.insert("x-other", marked);
        let sent = SentCredentials::new();
        sent.record_headers(&headers);
        assert_eq!(
            sent.redactor()
                .redact_str("client-name key-value-1 marked-value"),
            "client-name <redacted> <redacted>"
        );
    }
}
