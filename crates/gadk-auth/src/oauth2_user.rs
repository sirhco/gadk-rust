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

//! Per-user OAuth 2.0 credentials: the authorization-code flow with PKCE
//! ([`OAuth2UserProvider`]) and the token it keeps for each end user ([`UserToken`]).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gadk_agent::Identity;
use gadk_platform::redact::Redactor;
use gadk_platform::time_unix;
use gadk_session::toolauth::{OAuthFlow, OAuthFlows, Scheme, SchemeType};
use jiff::Timestamp;
use sha2::{Digest, Sha256};
use url::Url;

use crate::consent::ConsentResponse;
use crate::credential::{Bearer, Credential, redacted};
use crate::error::{ConsentRequiredError, Error};
use crate::go_fmt::hex_encode;
use crate::provider::{AuthContext, CredentialProvider};
use crate::store::{CredentialKey, CredentialStore, InMemoryCredentialStore};

/// How long a consent request waits for its response, in seconds.
const PENDING_SECS: i64 = 10 * 60;
/// A stored access token is used while it has more than this many seconds left.
const ACCESS_TOKEN_MARGIN_SECS: i64 = 60;
/// The access-token lifetime assumed when a token response has no `expires_in`.
const DEFAULT_ACCESS_TOKEN_SECS: i64 = 60 * 60;
/// How long a token is stored when its response has no `refresh_token_expires_in`.
const DEFAULT_STORE_SECS: i64 = 30 * 24 * 60 * 60;
/// The timeout of each token-endpoint request.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How many bytes of a failed token response's body an error quotes.
const ERROR_EXCERPT_BYTES: usize = 512;

const NO_IDENTITY: &str = "per-user OAuth needs an invocation identity";
const UNKNOWN_STATE: &str = "consent state is unknown, expired or for another user";
const NO_CODE: &str = "user consent failed: the response has no authorization code";

/// The token [`OAuth2UserProvider`] keeps for one end user. As a [`Credential`] it sends
/// `Authorization: Bearer <access token>`. `Debug` shows the expiry and redacts every token.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UserToken {
    /// The access token.
    pub access_token: String,
    /// The refresh token; empty when the server issued none.
    pub refresh_token: String,
    /// When the access token expires.
    pub expires_at: Timestamp,
    /// The OpenID Connect ID token; empty when the server issued none. It is not verified.
    pub id_token: String,
}

impl UserToken {
    /// A token with the given fields.
    pub fn new(
        access_token: impl Into<String>,
        refresh_token: impl Into<String>,
        expires_at: Timestamp,
        id_token: impl Into<String>,
    ) -> Self {
        Self {
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            expires_at,
            id_token: id_token.into(),
        }
    }
}

impl fmt::Debug for UserToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserToken")
            .field("access_token", &redacted(&self.access_token))
            .field("refresh_token", &redacted(&self.refresh_token))
            .field("expires_at", &self.expires_at)
            .field("id_token", &redacted(&self.id_token))
            .finish()
    }
}

#[async_trait::async_trait]
impl Credential for UserToken {
    async fn apply(&self, headers: &mut http::HeaderMap) -> Result<(), Error> {
        Bearer {
            token: self.access_token.clone(),
        }
        .apply(headers)
        .await
    }
}

/// One consent request waiting for its response, keyed by its `state`.
struct Pending {
    verifier: String,
    app_name: String,
    user_id: String,
    created_at: Timestamp,
    /// Set by the first `complete_consent` with this state, whatever its outcome.
    used: bool,
    /// Serializes the `complete_consent` calls with this state.
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Pending {
    fn expired(&self, now: Timestamp) -> bool {
        now >= after(self.created_at, PENDING_SECS)
    }

    fn is_for(&self, identity: &Identity) -> bool {
        self.app_name == identity.app_name && self.user_id == identity.user_id
    }
}

/// Calls an API as the end user, with the OAuth 2.0 authorization-code flow and PKCE (S256).
///
/// [`credential`](CredentialProvider::credential) needs an invocation identity. It returns the
/// user's stored token while it has more than 60 seconds left, and refreshes it when it has a
/// refresh token. Otherwise it fails with a [`ConsentRequiredError`] whose `auth_uri` is the
/// consent URL (`access_type=offline` and `prompt=consent` included, so the server issues a
/// refresh token) and whose `nonce` is the request's `state`.
/// [`complete_consent`](CredentialProvider::complete_consent) takes the user's answer, checks
/// its `state` against the pending request, exchanges the code and stores the token in the
/// [`CredentialStore`] under `(app, user, credential key)`.
///
/// Calls for one user's token that find it about to expire share one refresh request: the
/// first one refreshes, the others wait and use what it stored. A refresh the server rejects
/// with 400 or 401 deletes the stored token only when it still holds the refresh token that
/// was sent, so a token stored meanwhile survives. This protects one provider value in one
/// process; several processes sharing one store can still refresh one token at the same time.
///
/// A token response without `expires_in` gets a one-hour access token. The token is kept in
/// the store until its refresh token expires (`refresh_token_expires_in`), or for 30 days.
///
/// Pending requests (state, PKCE verifier, app and user) live in this value for 10 minutes, so
/// a consent started in one process cannot complete in another. `Debug` redacts the client
/// secret. A tool drives the consent through the `adk_request_credential` round trip with
/// `gadk_auth::consent::handle`.
#[non_exhaustive]
pub struct OAuth2UserProvider {
    client_id: String,
    client_secret: String,
    auth_url: Url,
    token_url: Url,
    scopes: Vec<String>,
    redirect_uri: String,
    credential_key: String,
    store: Arc<dyn CredentialStore>,
    clock: Arc<dyn gadk_platform::TimeProvider>,
    http: reqwest::Client,
    pending: parking_lot::Mutex<HashMap<String, Pending>>,
    /// One lock per store key, held while that key's token is refreshed or stored.
    key_locks: KeyLocks,
}

/// The per-store-key locks of an [`OAuth2UserProvider`].
type KeyLocks = parking_lot::Mutex<HashMap<CredentialKey, Arc<tokio::sync::Mutex<()>>>>;

/// Holds one store key's lock; dropping it releases the lock and removes the map entry when
/// no one else holds or waits for it.
struct KeyGuard<'a> {
    locks: &'a KeyLocks,
    key: CredentialKey,
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for KeyGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = self.locks.lock();
        // The map's entry and `self.lock` are the only references left: no other holder or
        // waiter, and new ones clone the entry only under the map lock held here.
        if Arc::strong_count(&self.lock) == 2
            && locks
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.lock))
        {
            locks.remove(&self.key);
        }
    }
}

/// Builds an [`OAuth2UserProvider`]. The client ID and secret, the authorization and token
/// URLs, at least one scope and the redirect URI are required.
#[derive(Default)]
#[non_exhaustive]
pub struct OAuth2UserProviderBuilder {
    client_id: String,
    client_secret: String,
    auth_url: String,
    token_url: String,
    scopes: Vec<String>,
    redirect_uri: String,
    credential_key: Option<String>,
    store: Option<Arc<dyn CredentialStore>>,
    clock: Option<Arc<dyn gadk_platform::TimeProvider>>,
}

impl OAuth2UserProviderBuilder {
    /// The OAuth client ID.
    pub fn client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = client_id.into();
        self
    }

    /// The OAuth client secret.
    pub fn client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = client_secret.into();
        self
    }

    /// The authorization endpoint the end user is sent to, such as
    /// `https://accounts.google.com/o/oauth2/v2/auth`.
    pub fn auth_url(mut self, url: impl Into<String>) -> Self {
        self.auth_url = url.into();
        self
    }

    /// The token endpoint, such as `https://oauth2.googleapis.com/token`.
    pub fn token_url(mut self, url: impl Into<String>) -> Self {
        self.token_url = url.into();
        self
    }

    /// The scopes to ask for, sent space-separated in this order.
    pub fn scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// The redirect URI registered on the OAuth client.
    pub fn redirect_uri(mut self, uri: impl Into<String>) -> Self {
        self.redirect_uri = uri.into();
        self
    }

    /// The credential key: the store slot and the key of the `adk_request_credential` request.
    /// Defaults to `oauth2_` followed by the first 16 hex digits of the SHA-256 of the client
    /// ID, a space, and the scopes sorted and joined with spaces.
    pub fn credential_key(mut self, key: impl Into<String>) -> Self {
        self.credential_key = Some(key.into());
        self
    }

    /// Where the users' tokens are kept. Defaults to an [`InMemoryCredentialStore`].
    pub fn store(mut self, store: Arc<dyn CredentialStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// The clock behind the pending-request expiry, the 60-second access-token check and the
    /// store expiry. Defaults to the wall clock.
    pub fn time_provider(mut self, clock: Arc<dyn gadk_platform::TimeProvider>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// The provider, or an error naming the missing field or the URL that does not parse.
    pub fn build(self) -> Result<OAuth2UserProvider, Error> {
        let required = [
            ("client ID", &self.client_id),
            ("client secret", &self.client_secret),
            ("authorization URL", &self.auth_url),
            ("token URL", &self.token_url),
            ("redirect URI", &self.redirect_uri),
        ];
        for (name, value) in required {
            if value.is_empty() {
                return Err(Error::msg(format!(
                    "OAuth2UserProvider: the {name} is required"
                )));
            }
        }
        if self.scopes.is_empty() {
            return Err(Error::msg(
                "OAuth2UserProvider: at least one scope is required",
            ));
        }
        let auth_url = Url::parse(&self.auth_url).map_err(|err| {
            Error::msg(format!(
                "OAuth2UserProvider: invalid authorization URL: {err}"
            ))
        })?;
        let token_url = Url::parse(&self.token_url)
            .map_err(|err| Error::msg(format!("OAuth2UserProvider: invalid token URL: {err}")))?;
        // No redirects: a redirected POST would carry the client secret, code and verifier
        // to another location.
        let http = reqwest::Client::builder()
            .timeout(TOKEN_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                Error::msg(format!(
                    "OAuth2UserProvider: cannot build the HTTP client: {err}"
                ))
            })?;
        let credential_key = match self.credential_key {
            Some(key) if !key.is_empty() => key,
            _ => default_credential_key(&self.client_id, &self.scopes),
        };
        Ok(OAuth2UserProvider {
            client_id: self.client_id,
            client_secret: self.client_secret,
            auth_url,
            token_url,
            scopes: self.scopes,
            redirect_uri: self.redirect_uri,
            credential_key,
            store: self
                .store
                .unwrap_or_else(|| Arc::new(InMemoryCredentialStore::new())),
            clock: self.clock.unwrap_or_else(|| Arc::new(Timestamp::now)),
            http,
            pending: parking_lot::Mutex::new(HashMap::new()),
            key_locks: parking_lot::Mutex::new(HashMap::new()),
        })
    }
}

impl fmt::Debug for OAuth2UserProviderBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2UserProviderBuilder")
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted(&self.client_secret))
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("scopes", &self.scopes)
            .field("redirect_uri", &self.redirect_uri)
            .field("credential_key", &self.credential_key)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for OAuth2UserProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2UserProvider")
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted(&self.client_secret))
            .field("auth_url", &self.auth_url.as_str())
            .field("token_url", &self.token_url.as_str())
            .field("scopes", &self.scopes)
            .field("redirect_uri", &self.redirect_uri)
            .field("credential_key", &self.credential_key)
            .finish_non_exhaustive()
    }
}

/// A failed token-endpoint request: the HTTP status when the server answered, and the text.
struct TokenFailure {
    status: Option<reqwest::StatusCode>,
    message: String,
}

impl TokenFailure {
    fn other(message: String) -> Self {
        Self {
            status: None,
            message,
        }
    }
}

/// The fields of a token response this provider reads.
#[derive(serde::Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    refresh_token_expires_in: Option<i64>,
    #[serde(default)]
    id_token: Option<String>,
}

impl OAuth2UserProvider {
    /// A builder with nothing set.
    pub fn builder() -> OAuth2UserProviderBuilder {
        OAuth2UserProviderBuilder::default()
    }

    /// The credential key: the store slot of each user's token and the key of the
    /// `adk_request_credential` request.
    pub fn credential_key(&self) -> &str {
        &self.credential_key
    }

    fn store_key(&self, identity: &Identity) -> CredentialKey {
        CredentialKey {
            app_name: identity.app_name.clone(),
            user_id: identity.user_id.clone(),
            key: self.credential_key.clone(),
        }
    }

    /// The user's stored token; `None` when there is none or the entry is another credential.
    async fn stored(&self, key: &CredentialKey) -> Result<Option<UserToken>, Error> {
        Ok(self
            .store
            .get(key)
            .await?
            .and_then(|cred| cred.downcast_ref::<UserToken>().cloned()))
    }

    /// Whether `token`'s access token has more than 60 seconds left.
    fn fresh(&self, token: &UserToken) -> bool {
        token.expires_at > after(self.clock.now(), ACCESS_TOKEN_MARGIN_SECS)
    }

    /// Records a pending request for `identity` (sweeping expired ones) and returns the
    /// consent error carrying its URL and state.
    fn begin_consent(&self, identity: &Identity) -> ConsentRequiredError {
        let state = random_token();
        let verifier = random_token();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()).as_slice());
        let mut auth_uri = self.auth_url.clone();
        auth_uri
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", &self.scopes.join(" "))
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent");
        let now = self.clock.now();
        {
            let mut pending = self.pending.lock();
            pending.retain(|_, p| !p.expired(now));
            pending.insert(
                state.clone(),
                Pending {
                    verifier,
                    app_name: identity.app_name.clone(),
                    user_id: identity.user_id.clone(),
                    created_at: now,
                    used: false,
                    lock: Arc::default(),
                },
            );
        }
        ConsentRequiredError {
            auth_uri: auth_uri.into(),
            nonce: state,
            key: self.credential_key.clone(),
        }
    }

    /// Takes the lock of store key `key`.
    async fn lock_key(&self, key: &CredentialKey) -> KeyGuard<'_> {
        let lock = Arc::clone(self.key_locks.lock().entry(key.clone()).or_default());
        let mut held = KeyGuard {
            locks: &self.key_locks,
            key: key.clone(),
            lock: Arc::clone(&lock),
            guard: None,
        };
        held.guard = Some(lock.lock_owned().await);
        held
    }

    /// The user's token after a refresh, one refresh per key at a time: under the key's lock,
    /// the stored token is read again and returned when another call already refreshed it.
    /// `Ok(None)` when there is no usable token and the user has to consent.
    async fn refresh_once(&self, key: &CredentialKey) -> Result<Option<UserToken>, Error> {
        let _held = self.lock_key(key).await;
        let Some(token) = self.stored(key).await? else {
            return Ok(None);
        };
        if self.fresh(&token) {
            return Ok(Some(token));
        }
        if token.refresh_token.is_empty() {
            return Ok(None);
        }
        self.refresh(key, &token).await
    }

    /// Refreshes `token`. When the server rejects the refresh token with 400 or 401, the
    /// entry is deleted if it still holds that refresh token and `Ok(None)` is returned;
    /// a fresh token stored meanwhile is returned instead.
    async fn refresh(
        &self,
        key: &CredentialKey,
        token: &UserToken,
    ) -> Result<Option<UserToken>, Error> {
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", token.refresh_token.as_str()),
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ];
        match self.post_token(&form).await {
            Ok(response) => self
                .save(key, response, &token.refresh_token)
                .await
                .map(Some),
            Err(TokenFailure {
                status: Some(status),
                ..
            }) if status == reqwest::StatusCode::BAD_REQUEST
                || status == reqwest::StatusCode::UNAUTHORIZED =>
            {
                match self.stored(key).await? {
                    Some(current) if current.refresh_token != token.refresh_token => {
                        Ok(self.fresh(&current).then_some(current))
                    }
                    _ => {
                        self.store.delete(key).await?;
                        Ok(None)
                    }
                }
            }
            Err(failure) => Err(Error::msg(format!(
                "token refresh failed: {}",
                failure.message
            ))),
        }
    }

    /// Stores the token in `response` for `key`; a response without a refresh token keeps
    /// `previous_refresh_token`.
    async fn save(
        &self,
        key: &CredentialKey,
        response: TokenResponse,
        previous_refresh_token: &str,
    ) -> Result<UserToken, Error> {
        let now = self.clock.now();
        let refresh_token = response
            .refresh_token
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| previous_refresh_token.to_owned());
        let token = UserToken::new(
            response.access_token,
            refresh_token,
            after(
                now,
                response.expires_in.unwrap_or(DEFAULT_ACCESS_TOKEN_SECS),
            ),
            response.id_token.unwrap_or_default(),
        );
        self.store
            .set(
                key,
                Arc::new(token.clone()),
                store_expires_at(now, response.refresh_token_expires_in),
            )
            .await?;
        Ok(token)
    }

    /// Posts `form` (URL-encoded, client credentials in the body) to the token endpoint.
    async fn post_token(&self, form: &[(&str, &str)]) -> Result<TokenResponse, TokenFailure> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let response = self
            .http
            .post(self.token_url.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|err| TokenFailure::other(err.to_string()))?;
        let status = response.status();
        // The endpoint can repeat what the form holds.
        let mut redactor = Redactor::new();
        for (name, value) in form {
            if matches!(
                *name,
                "client_secret" | "refresh_token" | "code" | "code_verifier"
            ) {
                redactor.add_secret(value);
            }
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|err| TokenFailure::other(err.to_string()))?;
        if !status.is_success() {
            let (excerpt, cut) = excerpt(&bytes);
            // A cut one may end inside a secret.
            let excerpt = if cut {
                redactor.redact_cut_str(&excerpt)
            } else {
                redactor.redact_str(&excerpt)
            };
            let message = if excerpt.is_empty() {
                format!("HTTP status {status}")
            } else {
                format!("HTTP status {status}: {excerpt}")
            };
            return Err(TokenFailure {
                status: Some(status),
                message,
            });
        }
        let parsed: TokenResponse = serde_json::from_slice(&bytes).map_err(|err| {
            let err = err.to_string();
            let err = redactor.redact_str(&err);
            TokenFailure::other(format!("the token response does not decode: {err}"))
        })?;
        if parsed.access_token.is_empty() {
            return Err(TokenFailure::other(
                "the token response has no access_token".to_owned(),
            ));
        }
        Ok(parsed)
    }
}

#[async_trait::async_trait]
impl CredentialProvider for OAuth2UserProvider {
    /// The user's token: the stored one while it has more than 60 seconds left, else a
    /// refreshed one, else a [`ConsentRequiredError`] (as [`Error::Consent`]).
    async fn credential(&self, cx: &AuthContext) -> Result<Arc<dyn Credential>, Error> {
        let identity = cx
            .identity
            .as_ref()
            .ok_or_else(|| Error::msg(NO_IDENTITY))?;
        let key = self.store_key(identity);
        if let Some(token) = self.stored(&key).await? {
            if self.fresh(&token) {
                return Ok(Arc::new(token));
            }
            if !token.refresh_token.is_empty()
                && let Some(refreshed) = self.refresh_once(&key).await?
            {
                return Ok(Arc::new(refreshed));
            }
        }
        Err(Error::Consent(self.begin_consent(identity)))
    }

    /// Exchanges the code in `response` for the user in `cx` and stores the token.
    ///
    /// The code and state come from `auth_response_uri`'s query when it is set, otherwise from
    /// `auth_code` and `state`. An `error` parameter fails with `user consent failed: <error>`
    /// and an empty code with `user consent failed: the response has no authorization code`;
    /// both checks run before the state is looked up and do not use up the pending request,
    /// so the user can still answer it. The state must name a pending, unexpired request for the same app and user. Calls with
    /// one state run one at a time; the first one uses the request up, whatever its outcome,
    /// and a later one succeeds only when the earlier one left a usable token.
    async fn complete_consent(
        &self,
        cx: &AuthContext,
        response: &ConsentResponse,
    ) -> Result<(), Error> {
        let identity = cx
            .identity
            .as_ref()
            .ok_or_else(|| Error::msg(NO_IDENTITY))?;
        let (code, state, error) = response_parts(response)?;
        if let Some(error) = error {
            return Err(Error::msg(format!("user consent failed: {error}")));
        }
        if code.is_empty() {
            return Err(Error::msg(NO_CODE));
        }
        let lock = {
            let pending = self.pending.lock();
            let now = self.clock.now();
            match pending.get(&state) {
                Some(p) if p.is_for(identity) && !p.expired(now) => Arc::clone(&p.lock),
                _ => return Err(Error::msg(UNKNOWN_STATE)),
            }
        };
        let _serialized = lock.lock().await;
        let (verifier, already_used) = {
            let mut pending = self.pending.lock();
            let now = self.clock.now();
            match pending.get_mut(&state) {
                Some(p) if p.is_for(identity) && !p.expired(now) => {
                    (p.verifier.clone(), std::mem::replace(&mut p.used, true))
                }
                _ => return Err(Error::msg(UNKNOWN_STATE)),
            }
        };
        let key = self.store_key(identity);
        if already_used {
            return match self.stored(&key).await? {
                Some(token) if self.fresh(&token) => Ok(()),
                _ => Err(Error::msg(UNKNOWN_STATE)),
            };
        }
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ];
        let token = self
            .post_token(&form)
            .await
            .map_err(|failure| Error::msg(format!("token exchange failed: {}", failure.message)))?;
        let _held = self.lock_key(&key).await;
        self.save(&key, token, "").await?;
        Ok(())
    }

    /// An `oauth2` scheme whose authorization-code flow names the authorization URL, the token
    /// URL and the scopes.
    fn consent_scheme(&self) -> Option<Scheme> {
        Some(Scheme {
            r#type: SchemeType::OAUTH2,
            flows: Some(OAuthFlows {
                authorization_code: Some(OAuthFlow {
                    authorization_url: self.auth_url.to_string(),
                    token_url: self.token_url.to_string(),
                    scopes: self
                        .scopes
                        .iter()
                        .map(|scope| (scope.clone(), String::new()))
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

/// The code, the state and the `error` parameter of a consent response.
fn response_parts(response: &ConsentResponse) -> Result<(String, String, Option<String>), Error> {
    if response.auth_response_uri.is_empty() {
        return Ok((response.auth_code.clone(), response.state.clone(), None));
    }
    let url = Url::parse(&response.auth_response_uri).map_err(|err| {
        Error::msg(format!(
            "user consent failed: the redirect address does not parse: {err}"
        ))
    })?;
    let (mut code, mut state, mut error) = (String::new(), String::new(), None);
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "code" => code = value.into_owned(),
            "state" => state = value.into_owned(),
            "error" => error = Some(value.into_owned()),
            _ => {}
        }
    }
    Ok((code, state, error))
}

/// The default credential key (see [`OAuth2UserProviderBuilder::credential_key`]).
fn default_credential_key(client_id: &str, scopes: &[String]) -> String {
    let mut sorted: Vec<&str> = scopes.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let digest = Sha256::digest(format!("{client_id} {}", sorted.join(" ")).as_bytes());
    format!("oauth2_{}", hex_encode(&digest.as_slice()[..8]))
}

/// 32 random bytes, base64url without padding: a `state` or a PKCE verifier.
fn random_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// `now` plus `secs` seconds, capped to what [`Timestamp`] holds. A sum outside the years
/// [`time_unix::from_unix`] accepts is [`Timestamp::MAX`], whatever the sign of `secs`.
fn after(now: Timestamp, secs: i64) -> Timestamp {
    time_unix::secs(now)
        .checked_add(secs)
        .and_then(|sum| time_unix::from_unix(sum, time_unix::subsec_nanos(now)))
        .unwrap_or(Timestamp::MAX)
}

/// When a token stored at `now` leaves the store: when its refresh token expires, or 30 days
/// later when the response did not say.
fn store_expires_at(now: Timestamp, refresh_token_expires_in: Option<i64>) -> Timestamp {
    after(
        now,
        refresh_token_expires_in
            .filter(|secs| *secs > 0)
            .unwrap_or(DEFAULT_STORE_SECS),
    )
}

/// The first [`ERROR_EXCERPT_BYTES`] bytes of `body`, cut to valid UTF-8 and trimmed, and
/// whether some of `body` was cut off.
fn excerpt(body: &[u8]) -> (String, bool) {
    let head = &body[..body.len().min(ERROR_EXCERPT_BYTES)];
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        Err(err) => std::str::from_utf8(&head[..err.valid_up_to()]).unwrap_or_default(),
    };
    (text.trim().to_owned(), text.len() < body.len())
}

#[cfg(test)]
impl OAuth2UserProvider {
    /// The number of pending requests, expired ones included.
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.lock().len()
    }

    /// The PKCE verifier of the pending request `state`.
    pub(crate) fn pending_verifier(&self, state: &str) -> Option<String> {
        self.pending.lock().get(state).map(|p| p.verifier.clone())
    }

    /// The number of store-key locks in the map.
    pub(crate) fn key_locks_len(&self) -> usize {
        self.key_locks.lock().len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "oauth2_user_tests.rs"]
mod tests;
