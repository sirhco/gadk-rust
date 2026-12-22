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

//! A server that repeats the credential it was sent does not get it into a tool result or error.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{RecordedRequest, Reply, TestServer};
use gadk_agent::tool::Toolset;
use gadk_agent::{Context, ContextDelta};
use gadk_auth::{
    AuthContext, Basic, Bearer, Credential, CredentialFuture, CredentialProvider,
    Error as AuthError, ProviderFn, RefreshingProvider, api_key, static_token,
};
use gadk_openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset};
use serde_json::{Value, json};

const TOKEN: &str = "fresh S3cret/bbbb+2222&x==";
const HEADER_TOKEN: &str = "fresh-S3cret/bbbb+2222==";
const SPEC: &str = r#"
openapi: 3.0.3
info: {title: Items, version: "1"}
paths:
  /items:
    get: {operationId: getItems}
"#;

/// Calls `getItems` at `base` once; the result as JSON, or the error with everything it holds.
async fn call(base: &str, config: OpenApiConfig) -> Result<Value, String> {
    let spec: OpenApiSpec = SPEC.parse().unwrap();
    let set = OpenApiToolset::new(&spec, config.base_url(base)).unwrap();
    let ctx = Context::builder()
        .invocation_id("inv-1")
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("fc-1".into()),
            actions: Some(Default::default()),
            ..Default::default()
        });
    let tool = set.tools(&ctx).await.unwrap().remove(0);
    match tool.as_runnable().unwrap().run(ctx, json!({})).await {
        Ok(result) => Ok(Value::Object(result)),
        Err(err) => {
            let mut out = format!("{err:?}");
            let mut cur: Option<&dyn std::error::Error> = Some(&err);
            while let Some(e) = cur {
                out.push_str(&format!(" | {e} {e:?}"));
                cur = e.source();
            }
            Err(out)
        }
    }
}

/// What the server saw: the query as sent and decoded, and the credential headers.
fn seen(req: &RecordedRequest) -> String {
    let query = req.query.clone().unwrap_or_default();
    let decoded: Vec<String> = url_decode(&query);
    let mut out = format!("{query} | {}", decoded.join("&"));
    for name in ["authorization", "x-api-key", "cookie"] {
        if let Some(value) = req.header(name) {
            out.push_str(&format!(" | {name}: {value}"));
        }
    }
    out
}

fn url_decode(query: &str) -> Vec<String> {
    reqwest::Url::parse(&format!("http://x/?{query}"))
        .unwrap()
        .query_pairs()
        .map(|(k, v)| format!("{k}={v}"))
        .collect()
}

fn assert_clean(case: &str, text: &str) {
    for piece in ["S3cret", "bbbb", "2222", "pa55word", "YWxpY2U6"] {
        assert!(!text.contains(piece), "{case}: {piece:?} is in {text}");
    }
}

fn fixed(cred: Arc<dyn Credential>) -> Arc<dyn CredentialProvider> {
    ProviderFn::new(move |_cx: &AuthContext| -> CredentialFuture {
        let cred = cred.clone();
        Box::pin(async move { Ok(cred) })
    })
    .into_provider()
}

fn configs() -> Vec<(&'static str, OpenApiConfig)> {
    let basic = Basic {
        username: "alice".into(),
        password: "pa55word/long".into(),
    };
    let config = OpenApiConfig::new;
    vec![
        ("bearer", config().auth(static_token(HEADER_TOKEN))),
        ("basic", config().auth(fixed(Arc::new(basic)))),
        ("api key", config().auth(api_key("x-api-key", HEADER_TOKEN))),
        (
            "cookie",
            config().auth(api_key("cookie", format!("sid={HEADER_TOKEN}; theme=dark"))),
        ),
        ("query", config().query_api_key("key", TOKEN)),
        (
            "fixed header",
            config().header("Authorization", format!("Bearer {HEADER_TOKEN}")),
        ),
    ]
}

#[tokio::test]
async fn an_answer_does_not_return_the_credential() {
    for status in [200, 400, 401, 500] {
        for json in [false, true] {
            let srv = TestServer::start(move |req| async move {
                let text = format!("you sent {} <end>", seen(&req));
                if json {
                    let nested = json!({"in": text}).to_string();
                    let body = json!({"error": text, "nested": nested, &text: 1});
                    let body = body.to_string().replace('/', "\\/");
                    Reply::status(status, body).with_header("Content-Type", "application/json")
                } else {
                    Reply::status(status, text)
                }
            })
            .await;
            for (name, config) in configs() {
                let case = format!("{name}, {status}, json {json}");
                let got = call(srv.url(), config).await.unwrap();
                assert_eq!(got["status"], status, "{case}");
                let text = got.to_string();
                assert_clean(&case, &text);
                assert!(text.contains("<redacted>"), "{case}: {text}");
                assert!(text.contains("<end>"), "{case}: {text}");
            }
        }
    }
}

#[tokio::test]
async fn a_cut_body_does_not_return_part_of_the_credential() {
    let srv =
        TestServer::replying(Reply::ok(format!("{}{HEADER_TOKEN} more", "x".repeat(50)))).await;
    for keep in 1..HEADER_TOKEN.len() {
        let config = OpenApiConfig::new()
            .auth(static_token(HEADER_TOKEN))
            .max_response_bytes(50 + keep);
        let got = call(srv.url(), config).await.unwrap();
        assert_eq!(got["truncated"], true);
        let body = got["body"].as_str().unwrap();
        let left = body.trim_start_matches('x');
        assert!(
            left == "<redacted>" || (keep < 4 && left.len() == keep),
            "{keep}: {body}"
        );
    }
}

#[tokio::test]
async fn an_error_does_not_return_the_query_key() {
    // Nothing listens on the port of a listener that was dropped.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let config = OpenApiConfig::new().query_api_key("key", TOKEN);
    let text = call(&base, config).await.unwrap_err();
    assert_clean("refused", &text);
    assert!(text.contains(&base), "{text}");
}

/// The stale token until it is refreshed.
struct Rotating(AtomicBool);

fn token(fresh: bool) -> Arc<dyn Credential> {
    let token = if fresh {
        HEADER_TOKEN
    } else {
        "stale-S3cret-bbbb"
    };
    Arc::new(Bearer {
        token: token.into(),
    })
}

#[async_trait::async_trait]
impl CredentialProvider for Rotating {
    async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, AuthError> {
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
    ) -> Result<Arc<dyn Credential>, AuthError> {
        self.0.store(true, Ordering::SeqCst);
        Ok(token(true))
    }
}

#[tokio::test]
async fn a_refreshed_credential_is_not_returned() {
    let srv = TestServer::start(|req| async move {
        let sent = req.header("authorization").unwrap().to_owned();
        if sent.contains("stale") {
            return Reply::status(401, sent);
        }
        Reply::ok(format!("first Bearer stale-S3cret-bbbb, then {sent}"))
    })
    .await;
    let config = OpenApiConfig::new().auth(Arc::new(Rotating(AtomicBool::new(false))));
    let got = call(srv.url(), config).await.unwrap();
    assert_eq!(srv.requests().len(), 2);
    assert_clean("refreshed", &got.to_string());
}

#[tokio::test]
async fn an_answer_without_the_credential_is_unchanged() {
    let body = json!({"a": "Bearer x, fresh-S3cre \u{e9} %2F \"q\" \\", "n": 1.50, "big": 12345678901234u64});
    let srv = TestServer::replying(Reply::json(body.to_string())).await;
    let config = OpenApiConfig::new().auth(static_token(HEADER_TOKEN));
    assert_eq!(call(srv.url(), config).await.unwrap()["body"], body);

    // A short key is not looked for on its own.
    let srv = TestServer::replying(Reply::ok("a test is a test")).await;
    let config = OpenApiConfig::new().auth(api_key("x-api-key", "test"));
    let got = call(srv.url(), config).await.unwrap();
    assert_eq!(got["body"], "a test is a test");
}

/// However many headers are configured, every credential of the request is found: the query key,
/// the provider's token and each header.
#[tokio::test]
async fn many_headers_push_no_credential_out() {
    let srv = TestServer::start(|req: RecordedRequest| async move {
        let keys: Vec<String> = (0..20)
            .filter_map(|i| req.header(&format!("x-key-{i}")).map(str::to_owned))
            .collect();
        Reply::ok(format!("{} {}", seen(&req), keys.join(" ")))
    })
    .await;
    let mut config = OpenApiConfig::new()
        .query_api_key("key", "query-S3cret-1")
        .auth(static_token(HEADER_TOKEN));
    for i in 0..20 {
        config = config.header(format!("x-key-{i}"), format!("header-value-{i:02}"));
    }
    let text = call(srv.url(), config).await.unwrap().to_string();
    assert_clean("many headers", &text);
    assert!(!text.contains("header-value"), "{text}");
    assert_eq!(text.matches("<redacted>").count(), 23, "{text}");
}
