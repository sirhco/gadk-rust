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

//! Unit and wire tests of [`OAuth2UserProvider`] and [`UserToken`], against a local token
//! endpoint.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gadk_platform::time_text;
use jiff::{SignedDuration, Timestamp};
use pretty_assertions::assert_eq;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use super::*;
use crate::testserver::{RecordedRequest, Reply, TestServer};

const SECRET: &str = "client-secret-marker";
const REDIRECT: &str = "http://localhost:8085/callback";
/// `oauth2_` + the first 16 hex digits of SHA-256("client-1 s1 s2").
const DEFAULT_KEY: &str = "oauth2_1e158e60a2a06f83";
const TOKEN_JSON: &str =
    r#"{"access_token": "at-1", "expires_in": 3600, "refresh_token": "rt-1", "id_token": "idt-1"}"#;

fn t0() -> Timestamp {
    time_text::parse("2030-01-01T00:00:00Z").unwrap()
}

/// A clock the test moves by hand, starting at `t0()`.
fn manual_clock() -> (
    Arc<parking_lot::Mutex<Timestamp>>,
    Arc<dyn gadk_platform::TimeProvider>,
) {
    let now = Arc::new(parking_lot::Mutex::new(t0()));
    let read = Arc::clone(&now);
    (now, Arc::new(move || *read.lock()))
}

fn user(user_id: &str) -> AuthContext {
    AuthContext::for_identity(Identity {
        user_id: user_id.into(),
        app_name: "app".into(),
        session_id: "s".into(),
    })
}

fn alice() -> AuthContext {
    user("alice")
}

fn key(user_id: &str) -> CredentialKey {
    CredentialKey {
        app_name: "app".into(),
        user_id: user_id.into(),
        key: DEFAULT_KEY.into(),
    }
}

fn builder() -> OAuth2UserProviderBuilder {
    OAuth2UserProvider::builder()
        .client_id("client-1")
        .client_secret(SECRET)
        .auth_url("https://accounts.example/authorize")
        .token_url("https://accounts.example/token")
        .scopes(["s2", "s1"])
        .redirect_uri(REDIRECT)
}

/// A provider whose token endpoint is `{token_base}/token`, with a manual clock shared with its
/// in-memory store.
struct Fixture {
    provider: OAuth2UserProvider,
    store: Arc<InMemoryCredentialStore>,
    now: Arc<parking_lot::Mutex<Timestamp>>,
}

fn fixture(token_base: &str) -> Fixture {
    let (now, clock) = manual_clock();
    let store = Arc::new(InMemoryCredentialStore::with_time_provider(clock.clone()));
    let provider = builder()
        .token_url(format!("{token_base}/token"))
        .store(store.clone())
        .time_provider(clock)
        .build()
        .unwrap();
    Fixture {
        provider,
        store,
        now,
    }
}

async fn token_server(reply: Reply) -> TestServer {
    TestServer::start(move |_req: RecordedRequest| {
        let reply = reply.clone();
        async move { reply }
    })
    .await
}

fn consent(err: Error) -> ConsentRequiredError {
    match err {
        Error::Consent(c) => c,
        other => panic!("want a consent error, got {other:?}"),
    }
}

fn query(uri: &str) -> BTreeMap<String, String> {
    Url::parse(uri)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn form(req: &RecordedRequest) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(&req.body)
        .into_owned()
        .collect()
}

fn strings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

async fn bearer_of(cred: Arc<dyn Credential>) -> String {
    let mut headers = http::HeaderMap::new();
    cred.apply(&mut headers).await.unwrap();
    headers["authorization"].to_str().unwrap().to_owned()
}

async fn seed(f: &Fixture, user_id: &str, token: UserToken) {
    f.store
        .set(
            &key(user_id),
            Arc::new(token),
            t0() + SignedDuration::from_hours(24 * 30),
        )
        .await
        .unwrap();
}

// ---- R1 -----------------------------------------------------------------------------------

#[test]
fn the_builder_sets_the_key_and_debug_hides_the_secret() {
    let p = builder().build().unwrap();
    assert_eq!(p.credential_key(), DEFAULT_KEY);
    // The default key does not depend on the scopes' order.
    let reordered = builder().scopes(["s1", "s2"]).build().unwrap();
    assert_eq!(reordered.credential_key(), DEFAULT_KEY);
    let keyed = builder().credential_key("calendar").build().unwrap();
    assert_eq!(keyed.credential_key(), "calendar");

    let debug = format!("{p:?} {p:#?}");
    assert!(!debug.contains(SECRET), "{debug}");
    assert!(debug.contains("client-1"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

#[test]
fn a_missing_field_or_a_bad_url_is_an_error() {
    let cases = [
        (
            builder().client_id(""),
            "OAuth2UserProvider: the client ID is required",
        ),
        (
            builder().client_secret(""),
            "OAuth2UserProvider: the client secret is required",
        ),
        (
            builder().auth_url(""),
            "OAuth2UserProvider: the authorization URL is required",
        ),
        (
            builder().token_url(""),
            "OAuth2UserProvider: the token URL is required",
        ),
        (
            builder().redirect_uri(""),
            "OAuth2UserProvider: the redirect URI is required",
        ),
        (
            builder().auth_url("not a url"),
            "OAuth2UserProvider: invalid authorization URL: relative URL without a base",
        ),
        (
            builder().token_url("not a url"),
            "OAuth2UserProvider: invalid token URL: relative URL without a base",
        ),
    ];
    for (b, want) in cases {
        assert_eq!(b.build().unwrap_err().to_string(), want);
    }
    let no_scopes = OAuth2UserProvider::builder()
        .client_id("client-1")
        .client_secret(SECRET)
        .auth_url("https://accounts.example/authorize")
        .token_url("https://accounts.example/token")
        .redirect_uri(REDIRECT)
        .build()
        .unwrap_err();
    assert_eq!(
        no_scopes.to_string(),
        "OAuth2UserProvider: at least one scope is required"
    );
}

// ---- R2 -----------------------------------------------------------------------------------

#[tokio::test]
async fn no_identity_is_an_error_and_asks_for_no_consent() {
    let f = fixture("http://127.0.0.1:9");
    let err = f
        .provider
        .credential(&AuthContext::anonymous())
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "per-user OAuth needs an invocation identity"
    );
    assert!(crate::find_consent(&err).is_none());
    assert_eq!(f.provider.pending_len(), 0);
    let err = f
        .provider
        .complete_consent(
            &AuthContext::anonymous(),
            &ConsentResponse::new("", "code", "state"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "per-user OAuth needs an invocation identity"
    );
}

// ---- R4 -----------------------------------------------------------------------------------

#[tokio::test]
async fn the_consent_url_carries_every_parameter_and_an_s256_challenge() {
    let f = fixture("http://127.0.0.1:9");
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    assert_eq!(c.key, DEFAULT_KEY);
    assert!(
        c.auth_uri
            .starts_with("https://accounts.example/authorize?"),
        "{}",
        c.auth_uri
    );
    assert!(!c.auth_uri.contains(SECRET));
    let q = query(&c.auth_uri);
    assert_eq!(q.len(), 9, "{q:?}");
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], "client-1");
    assert_eq!(q["redirect_uri"], REDIRECT);
    assert_eq!(q["scope"], "s2 s1");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["access_type"], "offline");
    assert_eq!(q["prompt"], "consent");
    assert_eq!(q["state"], c.nonce);
    assert_eq!(URL_SAFE_NO_PAD.decode(&c.nonce).unwrap().len(), 32);
    let verifier = f.provider.pending_verifier(&c.nonce).unwrap();
    assert_eq!(URL_SAFE_NO_PAD.decode(&verifier).unwrap().len(), 32);
    assert_eq!(
        q["code_challenge"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()).as_slice())
    );
    assert_eq!(f.provider.pending_len(), 1);

    let again = consent(f.provider.credential(&alice()).await.unwrap_err());
    assert_ne!(again.nonce, c.nonce);
    assert_eq!(f.provider.pending_len(), 2);
}

#[test]
fn the_consent_scheme_names_both_urls_and_the_scopes() {
    let f = fixture("http://127.0.0.1:9");
    let scheme = f.provider.consent_scheme().unwrap();
    assert_eq!(
        serde_json::to_value(&scheme).unwrap(),
        json!({"type": "oauth2", "flows": {"authorizationCode": {
            "authorizationUrl": "https://accounts.example/authorize",
            "tokenUrl": "http://127.0.0.1:9/token",
            "scopes": {"s1": "", "s2": ""}
        }}})
    );
}

// ---- R3 -----------------------------------------------------------------------------------

#[tokio::test]
async fn a_fresh_token_is_used_without_any_request() {
    let srv = token_server(Reply::status(500, "unused")).await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-fresh", "rt-1", t0() + SignedDuration::from_secs(61), ""),
    )
    .await;
    let cred = f.provider.credential(&alice()).await.unwrap();
    assert_eq!(bearer_of(cred).await, "Bearer at-fresh");
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn a_token_about_to_expire_is_refreshed_and_keeps_its_refresh_token() {
    let srv = token_server(Reply::json(
        r#"{"access_token": "at-2", "expires_in": 3600}"#,
    ))
    .await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-1", "rt-1", t0() + SignedDuration::from_secs(30), ""),
    )
    .await;
    let cred = f.provider.credential(&alice()).await.unwrap();
    assert_eq!(bearer_of(cred).await, "Bearer at-2");
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/token");
    assert_eq!(
        reqs[0].header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(
        form(&reqs[0]),
        strings(&[
            ("client_id", "client-1"),
            ("client_secret", SECRET),
            ("grant_type", "refresh_token"),
            ("refresh_token", "rt-1"),
        ])
    );
    assert_eq!(
        f.provider.stored(&key("alice")).await.unwrap(),
        Some(UserToken::new(
            "at-2",
            "rt-1",
            t0() + SignedDuration::from_secs(3600),
            ""
        ))
    );
}

#[tokio::test]
async fn an_expired_token_without_a_refresh_token_asks_for_consent() {
    let srv = token_server(Reply::json(TOKEN_JSON)).await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-1", "", t0() - SignedDuration::from_secs(1), ""),
    )
    .await;
    consent(f.provider.credential(&alice()).await.unwrap_err());
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn a_rejected_refresh_deletes_the_token_and_asks_for_consent() {
    let srv = token_server(Reply::status(400, r#"{"error": "invalid_grant"}"#)).await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-1", "rt-1", t0() + SignedDuration::from_secs(30), ""),
    )
    .await;
    consent(f.provider.credential(&alice()).await.unwrap_err());
    assert_eq!(srv.calls(), 1);
    assert!(f.store.get(&key("alice")).await.unwrap().is_none());
}

#[tokio::test]
async fn another_refresh_failure_is_an_error_with_the_status_and_an_excerpt() {
    let srv = token_server(Reply::status(500, "  boom  ")).await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-1", "rt-1", t0() + SignedDuration::from_secs(30), ""),
    )
    .await;
    let err = f.provider.credential(&alice()).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "token refresh failed: HTTP status 500 Internal Server Error: boom"
    );
    assert!(f.store.get(&key("alice")).await.unwrap().is_some());
}

#[tokio::test]
async fn parallel_refreshes_of_one_token_share_one_request() {
    // A second refresh POST would be rejected, as a server rotating refresh tokens does.
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&posts);
    let srv = TestServer::start(move |_req: RecordedRequest| {
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if n == 0 {
                Reply::json(
                    r#"{"access_token": "at-2", "expires_in": 3600, "refresh_token": "rt-2"}"#,
                )
            } else {
                Reply::status(400, r#"{"error": "invalid_grant"}"#)
            }
        }
    })
    .await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-1", "rt-1", t0() + SignedDuration::from_secs(30), ""),
    )
    .await;
    let cx = alice();
    let (a, b) = tokio::join!(f.provider.credential(&cx), f.provider.credential(&cx));
    assert_eq!(bearer_of(a.unwrap()).await, "Bearer at-2");
    assert_eq!(bearer_of(b.unwrap()).await, "Bearer at-2");
    assert_eq!(srv.calls(), 1);
    assert_eq!(
        f.provider.stored(&key("alice")).await.unwrap(),
        Some(UserToken::new(
            "at-2",
            "rt-2",
            t0() + SignedDuration::from_secs(3600),
            ""
        ))
    );
    assert_eq!(f.provider.key_locks_len(), 0);
}

#[tokio::test]
async fn a_rejected_refresh_keeps_a_token_stored_meanwhile() {
    let srv = TestServer::start(|_req: RecordedRequest| async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Reply::status(400, r#"{"error": "invalid_grant"}"#)
    })
    .await;
    let f = fixture(srv.url());
    seed(
        &f,
        "alice",
        UserToken::new("at-1", "rt-1", t0() + SignedDuration::from_secs(30), ""),
    )
    .await;
    let cx = alice();
    let newer = UserToken::new(
        "at-new",
        "rt-new",
        t0() + SignedDuration::from_secs(3600),
        "",
    );
    let (cred, ()) = tokio::join!(f.provider.credential(&cx), async {
        // Another writer (another process, say) stores a new token while the refresh is out.
        tokio::time::sleep(Duration::from_millis(20)).await;
        seed(&f, "alice", newer.clone()).await;
    });
    assert_eq!(bearer_of(cred.unwrap()).await, "Bearer at-new");
    assert_eq!(srv.calls(), 1);
    assert_eq!(f.provider.stored(&key("alice")).await.unwrap(), Some(newer));
}

// ---- R5 -----------------------------------------------------------------------------------

#[tokio::test]
async fn a_valid_response_exchanges_the_code_and_stores_the_token() {
    let srv = token_server(Reply::json(TOKEN_JSON)).await;
    let f = fixture(srv.url());
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    let verifier = f.provider.pending_verifier(&c.nonce).unwrap();
    let uri = format!("{REDIRECT}?code=code-1&state={}&scope=s2%20s1", c.nonce);
    f.provider
        .complete_consent(&alice(), &ConsentResponse::new(uri, "", ""))
        .await
        .unwrap();
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        form(&reqs[0]),
        strings(&[
            ("client_id", "client-1"),
            ("client_secret", SECRET),
            ("code", "code-1"),
            ("code_verifier", verifier.as_str()),
            ("grant_type", "authorization_code"),
            ("redirect_uri", REDIRECT),
        ])
    );
    assert_eq!(
        f.provider.stored(&key("alice")).await.unwrap(),
        Some(UserToken::new(
            "at-1",
            "rt-1",
            t0() + SignedDuration::from_secs(3600),
            "idt-1"
        ))
    );
    let cred = f.provider.credential(&alice()).await.unwrap();
    assert_eq!(bearer_of(cred).await, "Bearer at-1");
    assert_eq!(srv.calls(), 1);
}

#[tokio::test]
async fn the_code_and_state_may_come_in_the_fields() {
    let srv = token_server(Reply::json(TOKEN_JSON)).await;
    let f = fixture(srv.url());
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    f.provider
        .complete_consent(
            &alice(),
            &ConsentResponse::new("", "code-2", c.nonce.clone()),
        )
        .await
        .unwrap();
    assert_eq!(form(&srv.requests()[0])["code"], "code-2");
}

#[tokio::test]
async fn an_unknown_foreign_or_expired_state_is_refused() {
    let srv = token_server(Reply::json(TOKEN_JSON)).await;
    let f = fixture(srv.url());
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    let by_fields = |state: &str| ConsentResponse::new("", "code-1", state);
    let want = "consent state is unknown, expired or for another user";

    let err = f
        .provider
        .complete_consent(&alice(), &by_fields("nope"))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), want);
    let err = f
        .provider
        .complete_consent(&user("bob"), &by_fields(&c.nonce))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), want);
    // Ten minutes after the request, the state has expired.
    *f.now.lock() = t0() + SignedDuration::from_mins(10);
    let err = f
        .provider
        .complete_consent(&alice(), &by_fields(&c.nonce))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), want);
    assert_eq!(srv.calls(), 0);
    // The next consent request sweeps the expired one.
    consent(f.provider.credential(&alice()).await.unwrap_err());
    assert_eq!(f.provider.pending_len(), 1);
}

#[tokio::test]
async fn a_used_state_without_a_stored_token_is_refused() {
    let srv = token_server(Reply::status(400, r#"{"error": "invalid_grant"}"#)).await;
    let f = fixture(srv.url());
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    let response = ConsentResponse::new("", "code-1", c.nonce.clone());
    let err = f
        .provider
        .complete_consent(&alice(), &response)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"token exchange failed: HTTP status 400 Bad Request: {"error": "invalid_grant"}"#
    );
    // The failed exchange used the state up.
    let err = f
        .provider
        .complete_consent(&alice(), &response)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "consent state is unknown, expired or for another user"
    );
    assert_eq!(srv.calls(), 1);
}

#[tokio::test]
async fn a_declined_or_empty_response_fails_without_an_exchange() {
    let srv = token_server(Reply::json(TOKEN_JSON)).await;
    let f = fixture(srv.url());
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    let denied = format!("{REDIRECT}?error=access_denied&state={}", c.nonce);
    let err = f
        .provider
        .complete_consent(&alice(), &ConsentResponse::new(denied, "", ""))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "user consent failed: access_denied");
    let err = f
        .provider
        .complete_consent(&alice(), &ConsentResponse::new("", "", c.nonce.clone()))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "user consent failed: the response has no authorization code"
    );
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn parallel_completions_of_one_state_share_one_exchange() {
    let srv = TestServer::start(|_req: RecordedRequest| async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        Reply::json(TOKEN_JSON)
    })
    .await;
    let f = fixture(srv.url());
    let c = consent(f.provider.credential(&alice()).await.unwrap_err());
    let response = ConsentResponse::new("", "code-1", c.nonce.clone());
    let cx = alice();
    let (a, b) = tokio::join!(
        f.provider.complete_consent(&cx, &response),
        f.provider.complete_consent(&cx, &response),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(srv.calls(), 1);
}

// ---- R6 -----------------------------------------------------------------------------------

#[tokio::test]
async fn a_user_token_sends_a_bearer_and_hides_its_tokens() {
    let token = UserToken::new("at-marker", "rt-marker", t0(), "id-marker");
    let mut headers = http::HeaderMap::new();
    token.apply(&mut headers).await.unwrap();
    assert_eq!(headers["authorization"], "Bearer at-marker");
    let debug = format!("{token:?} {token:#?}");
    for secret in ["at-marker", "rt-marker", "id-marker"] {
        assert!(!debug.contains(secret), "{debug}");
    }
    assert!(debug.contains("2030-01-01"), "{debug}");
}

#[test]
fn the_store_keeps_a_token_until_its_refresh_token_expires_or_for_30_days() {
    assert_eq!(
        store_expires_at(t0(), Some(7200)),
        t0() + SignedDuration::from_secs(7200)
    );
    assert_eq!(
        store_expires_at(t0(), None),
        t0() + SignedDuration::from_hours(24 * 30)
    );
    assert_eq!(
        store_expires_at(t0(), Some(0)),
        t0() + SignedDuration::from_hours(24 * 30)
    );
}

/// The outcomes of gadk 0.5.x: a sum in years -262143 to 262142 counts as a time that far away, and
/// any other sum, in either direction, as the end of the range.
#[test]
fn after_keeps_the_outcome_of_far_away_sums() {
    // `-262143-01-01T00:00:00Z` and `+262142-12-31T23:59:59Z`.
    const FIRST: i64 = -8_334_601_228_800;
    const LAST: i64 = 8_210_266_876_799;
    let now = t0() + SignedDuration::from_nanos(1);
    let secs = time_unix::secs(now);
    for (add, want) in [
        (0, now),
        (-1, now - SignedDuration::from_secs(1)),
        (3600, now + SignedDuration::from_secs(3600)),
        // Past year 9999 and before year -9999.
        (1_000_000_000_000, Timestamp::MAX),
        (-1_000_000_000_000, Timestamp::MIN),
        (LAST - secs, Timestamp::MAX),
        (LAST - secs + 1, Timestamp::MAX),
        (FIRST - secs, Timestamp::MIN),
        (FIRST - secs - 1, Timestamp::MAX),
        (i64::MAX / 1_000, Timestamp::MAX),
        (i64::MAX, Timestamp::MAX),
        (i64::MIN, Timestamp::MAX),
    ] {
        assert_eq!(after(now, add), want, "after(now, {add})");
    }
    assert_eq!(after(Timestamp::MAX, 1), Timestamp::MAX);
    assert_eq!(after(Timestamp::MIN, -1), Timestamp::MIN);
    assert_eq!(after(Timestamp::MIN, 0), Timestamp::MIN);
    assert_eq!(after(Timestamp::MAX, 0), Timestamp::MAX);
    assert_eq!(store_expires_at(t0(), Some(i64::MAX)), Timestamp::MAX);
    assert_eq!(
        store_expires_at(t0(), Some(i64::MIN)),
        t0() + SignedDuration::from_hours(24 * 30)
    );
}

/// A token expiring at the limit is used until a minute before it, also when a minute from now is
/// past the limit.
#[test]
fn token_freshness_at_the_end_of_the_range() {
    let f = fixture("https://accounts.example");
    let token = UserToken::new("at", "", Timestamp::MAX, "");
    for (secs_left, want) in [(61, true), (60, false), (59, false), (0, false)] {
        *f.now.lock() = Timestamp::MAX - SignedDuration::from_secs(secs_left);
        assert_eq!(f.provider.fresh(&token), want, "{secs_left} s left");
    }
}

/// Whether a token with an extreme lifetime is used again a day after it was issued, as in gadk
/// 0.5.x.
#[tokio::test]
async fn token_lifetimes_at_the_limits() {
    for (expires_in, refresh_token_expires_in, reused) in [
        (1_000_000_000_000, 1_000_000_000_000, true),
        (i64::MAX, i64::MAX, true),
        (0, i64::MAX, false),
        (-1, i64::MAX, false),
        (-1_000_000_000_000, i64::MAX, false),
        (i64::MIN, i64::MAX, true),
    ] {
        let name = format!("expires_in {expires_in}");
        let body = json!({
            "access_token": "at-2",
            "expires_in": expires_in,
            "refresh_token_expires_in": refresh_token_expires_in,
        });
        let srv = token_server(Reply::json(body.to_string())).await;
        let f = fixture(srv.url());
        let spent = UserToken::new("at-1", "rt-1", Timestamp::MIN, "");
        seed(&f, "alice", spent).await;
        f.provider.credential(&alice()).await.unwrap();
        assert_eq!(srv.calls(), 1, "{name}: an expired token was not refreshed");

        *f.now.lock() = t0() + SignedDuration::from_hours(24);
        let cred = f.provider.credential(&alice()).await.unwrap();
        assert_eq!(bearer_of(cred).await, "Bearer at-2", "{name}");
        assert_eq!(srv.calls(), if reused { 1 } else { 2 }, "{name}");
    }
}

/// A consent request made at the end of the range can be answered until the clock reaches the
/// limit, and one made at its start expires ten minutes later.
#[test]
fn pending_requests_at_the_limits() {
    let pending = |created_at| Pending {
        verifier: String::new(),
        app_name: String::new(),
        user_id: String::new(),
        created_at,
        used: false,
        lock: Arc::default(),
    };
    let late = Timestamp::MAX - SignedDuration::from_secs(1);
    assert!(!pending(late).expired(late));
    assert!(pending(late).expired(Timestamp::MAX));
    let ten_minutes = SignedDuration::from_secs(PENDING_SECS);
    let early = pending(Timestamp::MIN);
    assert!(!early.expired(Timestamp::MIN));
    assert!(!early.expired(Timestamp::MIN + ten_minutes - SignedDuration::from_nanos(1)));
    assert!(early.expired(Timestamp::MIN + ten_minutes));
}

#[tokio::test]
async fn an_error_does_not_quote_what_the_form_holds() {
    let long = "x".repeat(ERROR_EXCERPT_BYTES - 10);
    for body in [
        "bad rt-secret-refresh/1".to_owned(),
        "bad rt-secret-refresh%2F1".to_owned(),
        format!("{long}rt-secret-refresh/1"),
    ] {
        let srv = token_server(Reply::status(500, body.clone())).await;
        let f = fixture(srv.url());
        seed(
            &f,
            "alice",
            UserToken::new(
                "at-1",
                "rt-secret-refresh/1",
                t0() + SignedDuration::from_secs(30),
                "",
            ),
        )
        .await;
        let err = f.provider.credential(&alice()).await.unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("rt-secret"), "{text}");
        assert!(text.ends_with("<redacted>"), "{text}");
    }
}
