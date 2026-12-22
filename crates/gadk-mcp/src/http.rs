// Copyright 2026 Chris Olson
// Portions derived from ADK-Go (https://github.com/google/adk-go), Copyright 2026 Google LLC.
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

//! The HTTP client of MCP streamable-HTTP sessions: the ADK tracking headers on every request and,
//! with auth, the credential's headers with one refresh on an auth rejection.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures::StreamExt as _;
use gadk_auth::{
    AuthContext, CredentialProvider, SentCredentials, apply_credential, find_consent,
    is_auth_rejected, redact_request_error,
};
use gadk_platform::redact::Redactor;
use http::header::{HeaderMap, USER_AGENT};
use http::{HeaderName, HeaderValue};
use rmcp::model::{ClientJsonRpcMessage, ErrorData, ServerJsonRpcMessage};
use rmcp::transport::common::client_side_sse::BoxedSseResponse;
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, InsufficientScopeError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse,
};
use serde_json::Value;

/// The header that carries the ADK tracking tokens next to `user-agent`.
const X_GOOG_API_CLIENT: HeaderName = HeaderName::from_static("x-goog-api-client");

/// What every delegated `reqwest::Client` call returns on error.
type HttpError = StreamableHttpError<reqwest::Error>;

/// A `reqwest::Client` that adds the tracking headers, the configured headers and (with `auth`)
/// the credential's headers to every MCP request, delegating to rmcp's `reqwest::Client`
/// implementation.
#[derive(Clone)]
pub(crate) struct AdkHttpClient {
    /// The client requests go through.
    pub(crate) inner: reqwest::Client,
    /// The transport's configured headers (`user-agent` and `x-goog-api-client` are merged after
    /// the tracking tokens).
    pub(crate) headers: http::HeaderMap,
    /// The provider and the identity of the session's creator.
    pub(crate) auth: Option<(Arc<dyn CredentialProvider>, AuthContext)>,
    /// The last credentials of the provider, from all requests of the session: a stream that is
    /// open can repeat the credential of a later request. They are taken out of every answer, after
    /// the request's own, of which none is ever dropped.
    pub(crate) recent: SentCredentials,
}

impl AdkHttpClient {
    /// The request's headers before the credential and the tracking step: `custom_headers`
    /// (rmcp's own), then the configured headers, which replace a name rmcp also set and keep
    /// every value they repeat.
    fn request_headers(&self, custom_headers: HashMap<HeaderName, HeaderValue>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in custom_headers {
            headers.insert(name, value);
        }
        for name in self.headers.keys() {
            headers.remove(name);
            for value in self.headers.get_all(name) {
                headers.append(name.clone(), value.clone());
            }
        }
        headers
    }

    /// The tracking step: `custom_headers` (rmcp's own) extended with the configured headers, then
    /// `user-agent` and `x-goog-api-client` set to the ADK tracking tokens followed by the tokens
    /// of the request's values (rmcp's and the configured ones; see [`tracked`]), without
    /// duplicates. A name the configured headers repeat is sent once, its values joined with
    /// `", "`. No credential is applied.
    // `send` applies the credential between the two steps, so only tests call this seam.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn tracked_headers(
        &self,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> HashMap<HeaderName, HeaderValue> {
        tracked(&self.request_headers(custom_headers))
    }

    /// Sends one request through `call` with the credential's headers applied to the request's
    /// headers and then the tracking step, so a `user-agent` or `x-goog-api-client` the credential
    /// writes is merged after the ADK tokens, on the first send and the replay.
    ///
    /// On an auth rejection ([`is_rejection`]) by a refreshing provider, the credential is
    /// refreshed once and the request replayed with the fresh one applied to the request's
    /// headers as they were before the stale credential; a second rejection is returned as is.
    /// Any refresh error degrades to the original rejection unless it carries interactive
    /// consent (then it is returned), and only an error applying the fresh credential is
    /// returned as an apply error. Refresh and
    /// apply run as separate steps, so a provider's refresh error that is itself an
    /// `Error::ApplyCredential` still degrades. Credential errors are [`credential_error`]s.
    ///
    /// The credentials the client sent are taken out of the answer ([`Answer`]). The rejection is
    /// recognized before that.
    async fn send<T, F, Fut>(
        &self,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        call: F,
    ) -> Result<T, HttpError>
    where
        F: Fn(HashMap<HeaderName, HeaderValue>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, HttpError>> + Send,
        T: Answer + Send,
    {
        let own = SentCredentials::new();
        let answered = self.exchange(custom_headers, call, &own).await;
        [&own, &self.recent]
            .into_iter()
            .fold(answered, |answered, sent| match answered {
                Ok(answer) => answer.redacted(sent),
                Err(err) => Err(redact_error(&sent.redactor(), err)),
            })
    }

    /// Records what the provider's credential changed in `request`, giving `applied`.
    fn record(&self, own: &SentCredentials, request: &HeaderMap, applied: &HeaderMap) {
        own.record_applied(request, applied);
        // Without the configured headers, which every request has among its own.
        let changed = applied
            .iter()
            .filter(|(name, value)| !request.get_all(*name).iter().any(|v| v == value))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        self.recent.record_applied(&HeaderMap::new(), &changed);
    }

    /// [`send`](Self::send) without the last step. Records what it sends in `own`.
    async fn exchange<T, F, Fut>(
        &self,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        call: F,
        own: &SentCredentials,
    ) -> Result<T, HttpError>
    where
        F: Fn(HashMap<HeaderName, HeaderValue>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, HttpError>> + Send,
        T: Send,
    {
        let request = self.request_headers(custom_headers);
        own.record_headers(&request);
        let Some((provider, cx)) = &self.auth else {
            return call(tracked(&request)).await;
        };
        let mut first = request.clone();
        let cred = apply_credential(provider.as_ref(), cx, &mut first)
            .await
            .map_err(credential_error)?;
        self.record(own, &request, &first);
        let rejection = match call(tracked(&first)).await {
            Err(err) if is_rejection(&err) => err,
            other => return other,
        };
        let Some(refresher) = provider.as_refreshing() else {
            return Err(rejection);
        };
        let fresh = match refresher.refresh(cx, &cred).await {
            Ok(fresh) => fresh,
            // Interactive consent is something the caller can act on; every other refresh
            // failure degrades to the rejection the server actually sent.
            Err(err) if find_consent(&err).is_some() => return Err(credential_error(err)),
            Err(_) => return Err(rejection),
        };
        // Applying the fresh credential: its apply error is returned.
        let mut replay = request.clone();
        fresh
            .apply(&mut replay)
            .await
            .map_err(|e| credential_error(gadk_auth::Error::ApplyCredential(Box::new(e))))?;
        self.record(own, &request, &replay);
        call(tracked(&replay)).await
    }
}

impl StreamableHttpClient for AdkHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let inner = &self.inner;
        self.send(custom_headers, move |headers| {
            inner.post_message(
                uri.clone(),
                message.clone(),
                session_id.clone(),
                auth_header.clone(),
                headers,
            )
        })
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let inner = &self.inner;
        self.send(custom_headers, move |headers| {
            inner.post_message_with_max_sse_event_size(
                uri.clone(),
                message.clone(),
                session_id.clone(),
                auth_header.clone(),
                headers,
                max_sse_event_size,
            )
        })
        .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let inner = &self.inner;
        self.send(custom_headers, move |headers| {
            inner.delete_session(
                uri.clone(),
                session_id.clone(),
                auth_header.clone(),
                headers,
            )
        })
        .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        let inner = &self.inner;
        self.send(custom_headers, move |headers| {
            inner.get_stream(
                uri.clone(),
                session_id.clone(),
                last_event_id.clone(),
                auth_header.clone(),
                headers,
            )
        })
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        let inner = &self.inner;
        self.send(custom_headers, move |headers| {
            inner.get_stream_with_max_sse_event_size(
                uri.clone(),
                session_id.clone(),
                last_event_id.clone(),
                auth_header.clone(),
                headers,
                max_sse_event_size,
            )
        })
        .await
    }
}

/// The tracked value of one header name: the ADK tracking tokens, then the whitespace-split tokens
/// of `existing` (the request's values, in order) not already present, joined by one space.
pub(crate) fn merge_tracking_tokens(existing: &[&str]) -> String {
    let tracking = gadk_platform::tracking_header();
    let mut tokens: Vec<&str> = tracking.split_whitespace().collect();
    for token in existing.iter().flat_map(|v| v.split_whitespace()) {
        if !tokens.contains(&token) {
            tokens.push(token);
        }
    }
    tokens.join(" ")
}

/// Whether a delegated call's error is an auth rejection (401 or 403) in any of the shapes rmcp's
/// `reqwest::Client` gives it: `AuthRequired`/`InsufficientScope` (with `WWW-Authenticate`),
/// `Client` from `error_for_status` (`get_stream`, `delete_session`), or a POST's
/// `UnexpectedServerResponse("HTTP 401 …")` without a challenge.
pub(crate) fn is_rejection(err: &HttpError) -> bool {
    match err {
        StreamableHttpError::AuthRequired(_) | StreamableHttpError::InsufficientScope(_) => true,
        StreamableHttpError::Client(e) => e.status().is_some_and(is_auth_rejected),
        StreamableHttpError::UnexpectedServerResponse(msg) => {
            msg.starts_with("HTTP 401") || msg.starts_with("HTTP 403")
        }
        _ => false,
    }
}

/// What a request of [`AdkHttpClient`] returns.
trait Answer: Sized {
    /// The answer without the credentials `sent` holds. One without a credential is returned as
    /// it is.
    fn redacted(self, sent: &SentCredentials) -> Result<Self, HttpError>;
}

impl Answer for () {
    fn redacted(self, _sent: &SentCredentials) -> Result<Self, HttpError> {
        Ok(self)
    }
}

impl Answer for StreamableHttpPostResponse {
    // The session ID is left alone: the protocol needs it as it is, and it is not returned.
    fn redacted(self, sent: &SentCredentials) -> Result<Self, HttpError> {
        Ok(match self {
            Self::Json(message, session) => {
                Self::Json(redact_message(&sent.redactor(), message)?, session)
            }
            Self::Sse(events, session) => Self::Sse(events.redacted(sent)?, session),
            other => other,
        })
    }
}

impl Answer for BoxedSseResponse {
    /// Each event is whole here, however the network split it. Its ID is left alone: it only goes
    /// back to the server.
    fn redacted(self, sent: &SentCredentials) -> Result<Self, HttpError> {
        let sent = sent.clone();
        Ok(self
            .map(move |event| {
                let redactor = sent.redactor();
                event.map(|mut event| {
                    if let Some(data) = &mut event.data
                        && let Cow::Owned(clean) = redact_event(&redactor, data)
                    {
                        *data = clean;
                    }
                    if let Some(name) = &mut event.event
                        && let Cow::Owned(clean) = redactor.redact_str(name)
                    {
                        *name = clean;
                    }
                    event
                })
            })
            .boxed())
    }
}

/// How rmcp's own JSON-RPC error for a rejected `server/discover` starts; the first bytes of the
/// HTTP body follow.
const CUT_BODY: &str = "server/discover rejected with HTTP ";

/// `text`, a message of rmcp that ends with what the server sent, without credentials.
///
/// rmcp keeps the first 64 KiB of an error body and the first 256 bytes of an answer that is not
/// JSON-RPC, and does not say whether it cut. A text too short for that is whole. The limits here
/// are lower, because rmcp decodes the bytes and cuts at a character.
fn redact_quote<'a>(redactor: &Redactor, text: &'a str) -> Cow<'a, str> {
    let error_body = text.starts_with("HTTP ") || text.starts_with(CUT_BODY);
    let limit = if error_body { 32 << 10 } else { 250 };
    if text.len() < limit {
        redactor.redact_str(text)
    } else {
        redactor.redact_cut_str(text)
    }
}

/// `value`, a JSON-RPC message, without credentials. Its `id` is left alone: it is the number
/// rmcp gave the request, and without it the answer is lost.
fn redact_rpc(redactor: &Redactor, value: &mut Value) {
    let id = value.get("id").cloned();
    redactor.redact_json(value);
    if let (Some(id), Some(message)) = (id, value.as_object_mut()) {
        message.insert("id".to_owned(), id);
    }
}

fn redact_message(
    redactor: &Redactor,
    mut message: ServerJsonRpcMessage,
) -> Result<ServerJsonRpcMessage, HttpError> {
    // rmcp makes this message from a body it cut.
    if let ServerJsonRpcMessage::Error(e) = &mut message
        && e.error.message.starts_with(CUT_BODY)
        && let Cow::Owned(clean) = redact_quote(redactor, &e.error.message)
    {
        e.error.message = clean.into();
    }
    if !redactor.is_in_json_of(&message) {
        return Ok(message);
    }
    serde_json::to_value(&message)
        .and_then(|mut value| {
            redact_rpc(redactor, &mut value);
            serde_json::from_value(value)
        })
        // The error could quote the message.
        .map_err(|_| {
            StreamableHttpError::UnexpectedServerResponse(
                "the answer repeats the request's credential".into(),
            )
        })
}

fn redact_event<'a>(redactor: &Redactor, data: &'a str) -> Cow<'a, str> {
    if !redactor.is_in(data.as_bytes()) {
        return Cow::Borrowed(data);
    }
    match serde_json::from_str::<Value>(data) {
        Ok(mut value) => {
            redact_rpc(redactor, &mut value);
            Cow::Owned(value.to_string())
        }
        Err(_) => redactor.redact_str(data),
    }
}

/// `err` without the credentials `redactor` knows, wherever it holds what the server sent. rmcp
/// cuts the body it quotes, so the end of that text may be a part of a credential.
fn redact_error(redactor: &Redactor, err: HttpError) -> HttpError {
    let clean = |text: String| match redactor.redact_str(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(clean) => clean,
    };
    match err {
        StreamableHttpError::UnexpectedServerResponse(text) => {
            let clean = match redact_quote(redactor, &text) {
                Cow::Borrowed(_) => None,
                Cow::Owned(clean) => Some(clean),
            };
            StreamableHttpError::UnexpectedServerResponse(clean.map_or(text, Cow::Owned))
        }
        StreamableHttpError::UnexpectedContentType(kind) => {
            StreamableHttpError::UnexpectedContentType(kind.map(clean))
        }
        StreamableHttpError::AuthRequired(e) => StreamableHttpError::AuthRequired(
            AuthRequiredError::new(clean(e.www_authenticate_header)),
        ),
        StreamableHttpError::InsufficientScope(e) => {
            StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                clean(e.www_authenticate_header),
                e.required_scope.map(clean),
            ))
        }
        StreamableHttpError::HttpStatus(mut e) => {
            e.retry_after = e.retry_after.map(clean);
            StreamableHttpError::HttpStatus(e)
        }
        StreamableHttpError::Client(e) => {
            StreamableHttpError::Client(redact_request_error(redactor, e))
        }
        StreamableHttpError::ReinitializationFailed(e) => {
            let data = e.data.map(|mut data| {
                redactor.redact_json(&mut data);
                data
            });
            StreamableHttpError::ReinitializationFailed(ErrorData::new(
                e.code,
                clean(e.message.into_owned()),
                data,
            ))
        }
        other => other,
    }
}

/// A credential error as the transport reports it: `StreamableHttpError::Io` whose message is
/// gadk-auth's text (`auth: resolve credential: …`, `auth: apply credential: …`). Consent stays
/// findable along the `source()` chain.
fn credential_error(err: gadk_auth::Error) -> HttpError {
    StreamableHttpError::Io(std::io::Error::other(err))
}

/// The tracking step over a request's final headers: each name sent once, its values joined with
/// `", "`, and `user-agent`/`x-goog-api-client` set to the ADK tracking tokens followed by the
/// tokens of the request's values (configured or credential-written), without duplicates.
fn tracked(headers: &HeaderMap) -> HashMap<HeaderName, HeaderValue> {
    let mut out = HashMap::new();
    for name in headers.keys() {
        if *name == USER_AGENT || *name == X_GOOG_API_CLIENT {
            continue;
        }
        if let Some(value) = joined(headers.get_all(name).iter()) {
            out.insert(name.clone(), value);
        }
    }
    for name in [USER_AGENT, X_GOOG_API_CLIENT] {
        let existing: Vec<&str> = headers
            .get_all(&name)
            .iter()
            .filter_map(|v| std::str::from_utf8(v.as_bytes()).ok())
            .collect();
        if let Ok(value) = HeaderValue::from_str(&merge_tracking_tokens(&existing)) {
            out.insert(name, value);
        }
    }
    out
}

/// One header value from `values`: the value itself when there is one, else all of them joined
/// with `", "` (RFC 9110 field-line combination). `None` for no values.
fn joined<'a>(values: impl Iterator<Item = &'a HeaderValue>) -> Option<HeaderValue> {
    let values: Vec<&HeaderValue> = values.collect();
    match values.as_slice() {
        [] => None,
        [one] => Some((*one).clone()),
        many => {
            let bytes = many
                .iter()
                .map(|v| v.as_bytes())
                .collect::<Vec<_>>()
                .join(&b", "[..]);
            HeaderValue::from_bytes(&bytes)
                .ok()
                .or_else(|| many.first().map(|v| (*v).clone()))
        }
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "http_redact_tests.rs"]
mod redact_tests;
