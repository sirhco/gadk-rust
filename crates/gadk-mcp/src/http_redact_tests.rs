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

//! Rust-only tests: a server that repeats the credential it was sent does not get it into
//! anything the MCP HTTP client returns.

use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gadk_auth::{
    ApiKey, Basic, Bearer, Credential, Error as AuthError, RefreshingProvider, api_key,
    static_token,
};
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::testutil::{FrontHook, HttpTestServer, weather_server};

const STALE: &str = "stale-S3cret/aaaa+1111==";
const FRESH: &str = "fresh-S3cret/bbbb+2222==";

/// Yields the stale token, then the fresh one after a refresh.
struct Rotating(Mutex<&'static str>);

fn bearer(token: &str) -> Arc<dyn Credential> {
    Arc::new(Bearer {
        token: token.into(),
    })
}

#[async_trait::async_trait]
impl CredentialProvider for Rotating {
    async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, AuthError> {
        Ok(bearer(*self.0.lock().unwrap()))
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
        *self.0.lock().unwrap() = FRESH;
        Ok(bearer(FRESH))
    }
}

fn client(provider: Arc<dyn CredentialProvider>) -> AdkHttpClient {
    AdkHttpClient {
        inner: reqwest::Client::new(),
        headers: HeaderMap::new(),
        auth: Some((provider, AuthContext::anonymous())),
        recent: SentCredentials::recent(),
    }
}

fn rotating() -> AdkHttpClient {
    client(Arc::new(Rotating(Mutex::new(STALE))))
}

fn list_tools() -> ClientJsonRpcMessage {
    serde_json::from_value(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap()
}

/// The error with its `Debug` form and every source: whatever a log line could show.
fn shown(err: &HttpError) -> String {
    let mut out = format!("{err:?}");
    let mut cur: Option<&dyn std::error::Error> = Some(err);
    while let Some(e) = cur {
        write!(out, " | {e} {e:?}").unwrap();
        cur = e.source();
    }
    out
}

/// No six characters in a row of either token are in `text`.
fn assert_clean(case: &str, text: &str) {
    for token in [STALE, FRESH] {
        // The words the two tokens and the test texts share are not secret.
        for i in 6..token.len() - 6 {
            let piece = &token[i..i + 6];
            assert!(!text.contains(piece), "{case}: {piece:?} is in {text}");
        }
        let encoded = STANDARD.encode(token);
        assert!(!text.contains(&encoded[..12]), "{case}: base64 in {text}");
    }
}

/// A 401 that repeats the stale token, then `answer(authorization)` for the fresh one.
fn after_refresh(
    answer: impl Fn(&str) -> http::Response<String> + Send + Sync + 'static,
) -> FrontHook {
    Arc::new(move |parts, _| {
        let authorization = parts.headers["authorization"].to_str().unwrap().to_owned();
        if authorization.contains(STALE) {
            return Some(reply(401, "text/plain", format!("bad {authorization}")));
        }
        Some(answer(&authorization))
    })
}

fn reply(status: u16, content_type: &str, body: String) -> http::Response<String> {
    http::Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(body)
        .unwrap()
}

fn result(text: impl Into<Value>) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "result": {
        "content": [{"type": "text", "text": text.into()}], "isError": false}})
}

/// Posts once through a fresh client against `answer` and renders all that comes back.
async fn post(answer: FrontHook) -> (Result<(), HttpError>, String) {
    let server = HttpTestServer::start(weather_server).await;
    server.set_front(Some(answer));
    let got = rotating()
        .post_message(
            server.url().into(),
            list_tools(),
            Some("s-1".into()),
            None,
            HashMap::new(),
        )
        .await;
    match got {
        Ok(StreamableHttpPostResponse::Json(message, _)) => {
            (Ok(()), serde_json::to_string(&message).unwrap())
        }
        Ok(StreamableHttpPostResponse::Sse(mut events, _)) => {
            let mut out = String::new();
            while let Some(event) = events.next().await {
                write!(out, "{event:?}").unwrap();
            }
            (Ok(()), out)
        }
        Ok(_) => (Ok(()), String::new()),
        Err(err) => {
            let text = shown(&err);
            (Err(err), text)
        }
    }
}

#[tokio::test]
async fn an_error_answer_does_not_return_the_credential() {
    for status in [400, 401, 403, 404, 429, 500, 503] {
        for challenge in [false, true] {
            let (got, text) = post(after_refresh(move |authorization| {
                let mut resp = reply(status, "text/plain", format!("no: {authorization} <end>"));
                let headers = resp.headers_mut();
                headers.insert("retry-after", authorization.parse().unwrap());
                if challenge {
                    let value = format!(
                        "Bearer error=\"insufficient_scope\", scope=\"{authorization}\", x=\"{authorization}\""
                    );
                    headers.insert("www-authenticate", value.parse().unwrap());
                }
                resp
            }))
            .await;
            let case = format!("{status}, challenge {challenge}");
            let err = got.expect_err(&case);
            assert_clean(&case, &text);
            assert_eq!(
                is_rejection(&err),
                status == 401 || status == 403,
                "{case}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn a_shortened_error_body_does_not_return_part_of_the_credential() {
    // rmcp keeps the first 64 KiB of an error body and the first 256 bytes of an answer that is
    // not JSON-RPC. The credential is cut at every place.
    for (status, limit) in [(400, 64 * 1024), (200, 256)] {
        for keep in 1..FRESH.len() {
            let (got, text) = post(after_refresh(move |_| {
                let body = format!(
                    "{}{FRESH} and more text{}",
                    "x".repeat(limit - keep),
                    " ".repeat(300)
                );
                reply(status, "application/json", body)
            }))
            .await;
            let case = format!("{status}, {keep} characters kept");
            got.expect_err(&case);
            assert_clean(&case, &text);
            assert!(text.contains("xxx"), "{case}: the body is not in the error");
            if keep >= 4 {
                assert!(
                    !text.contains(&format!("x{}", &FRESH[..4])),
                    "{case}: a part is left"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_unexpected_content_type_does_not_return_the_credential() {
    let (got, text) = post(after_refresh(|authorization| {
        reply(200, &format!("text/{authorization}"), "hello".into())
    }))
    .await;
    got.unwrap_err();
    assert_clean("content type", &text);
}

#[tokio::test]
async fn a_json_rpc_answer_does_not_return_the_credential() {
    let percent = FRESH
        .replace('/', "%2F")
        .replace('+', "%2B")
        .replace('=', "%3d");
    let headers = STANDARD.encode(format!(r#"{{"a":1,"authorization":"Bearer {FRESH}"}}"#));
    let answers = [
        (
            "error",
            json!({"jsonrpc": "2.0", "id": 1, "error": {
            "code": -32000, "message": format!("bad Bearer {FRESH}"),
            "data": {"headers": {"authorization": format!("Bearer {FRESH}")}, FRESH: 1}}}),
        ),
        ("text", result(format!("you sent Bearer {FRESH}, thanks"))),
        (
            "structured",
            json!({"jsonrpc": "2.0", "id": 1, "result": {
            "content": [], "structuredContent": {"token": FRESH, "deep": [{"t": FRESH}]}}}),
        ),
        (
            "nested json",
            result(json!({"auth": json!({"t": FRESH}).to_string()}).to_string()),
        ),
        ("percent", result(format!("https://x.test/?t={percent}"))),
        ("base64", result(headers)),
        ("stale", result(format!("before that you sent {STALE}"))),
    ];
    for (case, answer) in answers {
        for sse in [false, true] {
            let answer = answer.clone();
            let (got, text) = post(after_refresh(move |_| {
                // Solidus and plus as escapes, as several JSON encoders write them.
                let body = answer
                    .to_string()
                    .replace('/', "\\/")
                    .replace('+', "\\u002b");
                if sse {
                    reply(
                        200,
                        "text/event-stream",
                        format!("event: message\ndata: {body}\n\n"),
                    )
                } else {
                    reply(200, "application/json", body)
                }
            }))
            .await;
            got.unwrap();
            assert!(!text.is_empty());
            assert_clean(&format!("{case}, sse {sse}"), &text);
        }
    }
}

#[tokio::test]
async fn an_answer_without_the_credential_is_unchanged() {
    let text = "Bearer tokens, fresh-S3cre and \u{e9}\u{20ac} \"quoted\" \\ %2F + &amp; <redacted>";
    let blob = STANDARD.encode((0..=255u8).cycle().take(4096).collect::<Vec<_>>());
    let answer = json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [
        {"type": "text", "text": text},
        {"type": "image", "data": blob, "mimeType": "image/png"}], "isError": false}});
    let want: Value = answer.clone();
    let body = answer.to_string();
    let json_body = body.clone();
    let (_, got) = post(after_refresh(move |_| {
        reply(200, "application/json", json_body.clone())
    }))
    .await;
    assert_eq!(serde_json::from_str::<Value>(&got).unwrap(), want);

    let server = HttpTestServer::start(weather_server).await;
    let sse = format!("event: message\nid: 7\ndata: {body}\n\n");
    server.set_front(Some(after_refresh(move |_| {
        reply(200, "text/event-stream", sse.clone())
    })));
    let mut events = rotating()
        .get_stream(server.url().into(), None, None, None, HashMap::new())
        .await
        .unwrap();
    let event = events.next().await.unwrap().unwrap();
    assert_eq!(event.data.as_deref(), Some(body.as_str()));
    assert_eq!(event.event.as_deref(), Some("message"));
    assert_eq!(event.id.as_deref(), Some("7"));

    let (got, text) = post(after_refresh(|_| {
        reply(400, "text/plain", "it broke, fresh start".into())
    }))
    .await;
    assert_eq!(
        got.unwrap_err().to_string(),
        "unexpected server response: HTTP 400 Bad Request: it broke, fresh start",
        "{text}"
    );
}

/// Answers one request with an SSE body sent in `pieces`, each its own chunk and packet.
async fn chunked(pieces: Vec<String>) -> Arc<str> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.set_nodelay(true).unwrap();
        let mut head = Vec::new();
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        for piece in pieces {
            let chunk = format!("{:x}\r\n{piece}\r\n", piece.len());
            stream.write_all(chunk.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        stream.write_all(b"0\r\n\r\n").await.unwrap();
    });
    url.into()
}

#[tokio::test]
async fn a_credential_split_across_sse_chunks_is_not_returned() {
    let data = result(format!("Bearer {FRESH}!")).to_string();
    let event = format!("data: {data}\n\n");
    let at = event.find(FRESH).unwrap();
    for split in [1, 7, FRESH.len() - 1] {
        for post in [false, true] {
            let (head, tail) = event.split_at(at + split);
            let uri = chunked(vec![head.into(), tail.into(), event.clone()]).await;
            let client = client(static_token(FRESH));
            let mut events = if post {
                match client
                    .post_message(uri, list_tools(), None, None, HashMap::new())
                    .await
                    .unwrap()
                {
                    StreamableHttpPostResponse::Sse(events, _) => events,
                    _ => panic!("want a stream"),
                }
            } else {
                client
                    .get_stream(uri, None, None, None, HashMap::new())
                    .await
                    .unwrap()
            };
            let mut seen = 0;
            while let Some(event) = events.next().await {
                let event = event.unwrap();
                let case = format!("split {split}, post {post}");
                assert_clean(&case, &format!("{event:?}"));
                assert!(event.data.unwrap().contains("!"), "{case}");
                seen += 1;
            }
            assert_eq!(seen, 2);
        }
    }
}

#[tokio::test]
async fn an_open_stream_does_not_return_a_later_credential() {
    // The stream opens with the stale token; another request of the session then gets the fresh
    // one, and the server repeats that on the stream.
    let data = result(FRESH).to_string();
    let first = "data: {}\n\n".to_owned();
    let uri = chunked(vec![first, format!("data: {data}\n\n")]).await;
    let client = rotating();
    let mut events = client
        .get_stream(uri, None, None, None, HashMap::new())
        .await
        .unwrap();
    let server = HttpTestServer::start(weather_server).await;
    server.set_front(Some(after_refresh(|_| {
        reply(202, "text/plain", String::new())
    })));
    client
        .post_message(
            server.url().into(),
            list_tools(),
            None,
            None,
            HashMap::new(),
        )
        .await
        .unwrap();
    while let Some(event) = events.next().await {
        assert_clean("later credential", &format!("{event:?}"));
    }
}

#[tokio::test]
async fn every_kind_of_credential_is_covered() {
    let basic: Arc<dyn Credential> = Arc::new(Basic {
        username: "alice".into(),
        password: "pa55word/long+one".into(),
    });
    let key: Arc<dyn Credential> = Arc::new(ApiKey {
        name: "x-api-key".into(),
        value: FRESH.into(),
    });
    let fixed = |cred: Arc<dyn Credential>| {
        gadk_auth::ProviderFn::new(move |_cx: &AuthContext| -> gadk_auth::CredentialFuture {
            let cred = cred.clone();
            Box::pin(async move { Ok(cred) })
        })
        .into_provider()
    };
    let cases: Vec<(&str, AdkHttpClient)> = vec![
        ("basic", client(fixed(basic))),
        ("api key", client(fixed(key))),
        ("api key provider", client(api_key("x-api-key", FRESH))),
        (
            "configured",
            AdkHttpClient {
                inner: reqwest::Client::new(),
                headers: HeaderMap::from_iter([(
                    http::header::AUTHORIZATION,
                    format!("Bearer {FRESH}").parse().unwrap(),
                )]),
                auth: None,
                recent: SentCredentials::recent(),
            },
        ),
    ];
    for (case, client) in cases {
        let server = HttpTestServer::start(weather_server).await;
        server.set_front(Some(Arc::new(|parts, _| {
            let sent: Vec<String> = ["authorization", "x-api-key"]
                .iter()
                .filter_map(|n| parts.headers.get(*n)?.to_str().ok().map(str::to_owned))
                .collect();
            let text = format!("{} pa55word/long+one", sent.join(" "));
            Some(reply(400, "text/plain", text))
        })));
        let err = client
            .post_message(
                server.url().into(),
                list_tools(),
                None,
                None,
                HashMap::new(),
            )
            .await
            .err()
            .unwrap();
        let text = shown(&err);
        assert_clean(case, &text);
        assert!(!text.contains("YWxpY2U6"), "{case}: {text}");
        if case == "basic" {
            assert!(!text.contains("pa55word/long+one"), "{case}: {text}");
        }
        assert!(text.contains("<redacted>"), "{case}: {text}");
    }
}

#[tokio::test]
async fn a_redirect_does_not_return_the_credential_in_its_url() {
    let server = HttpTestServer::start(weather_server).await;
    server.set_front(Some(Arc::new(|parts, _| {
        if parts.uri.path().starts_with("/next") {
            return Some(reply(400, "text/plain", String::new()));
        }
        Some(
            http::Response::builder()
                .status(StatusCode::TEMPORARY_REDIRECT)
                .header("location", format!("/next?t={FRESH}"))
                .body(String::new())
                .unwrap(),
        )
    })));
    let err = client(static_token(FRESH))
        .get_stream(server.url().into(), None, None, None, HashMap::new())
        .await
        .err()
        .unwrap();
    assert_clean("redirect", &shown(&err));
    // rmcp turns other statuses into errors without the URL, which would prove nothing.
    let StreamableHttpError::Client(e) = &err else {
        panic!("not the error with the URL: {err:?}");
    };
    assert_eq!(e.status(), Some(StatusCode::BAD_REQUEST));
    assert!(e.url().unwrap().path().starts_with("/next"));
}

/// An answer that was not cut may end like the credential starts.
#[tokio::test]
async fn a_whole_error_body_keeps_its_last_word() {
    let body = format!("wrong {}", &FRESH[..5]);
    let expected = body.clone();
    let (got, text) = post(after_refresh(move |_| {
        reply(400, "text/plain", body.clone())
    }))
    .await;
    got.unwrap_err();
    assert!(text.contains(&expected), "{text}");
}

/// A new token for every request.
struct PerRequest(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl CredentialProvider for PerRequest {
    async fn credential(&self, _cx: &AuthContext) -> Result<Arc<dyn Credential>, AuthError> {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(bearer(&format!("token-of-request-{n:02}")))
    }
}

/// The first answer comes after 20 more requests with other tokens, and repeats all of its
/// request's credentials. None was pushed out: not its token, and none of 20 configured headers.
#[tokio::test]
async fn later_requests_push_no_credential_out() {
    let server = HttpTestServer::start(weather_server).await;
    server.set_front(Some(Arc::new(|parts, _| {
        let mut sent = String::new();
        for (name, value) in &parts.headers {
            if name.as_str().starts_with("x-key-") || name == "authorization" {
                sent = format!("{sent} {}", value.to_str().unwrap());
            }
        }
        let data = result(sent);
        Some(reply(200, "text/event-stream", format!("data: {data}\n\n")))
    })));
    let client = AdkHttpClient {
        headers: (0..20)
            .map(|i| {
                let name = HeaderName::from_bytes(format!("x-key-{i}").as_bytes()).unwrap();
                let value = format!("header-value-{i:02}").parse().unwrap();
                (name, value)
            })
            .collect(),
        ..client(Arc::new(PerRequest(Default::default())))
    };
    let post = || {
        client.post_message(
            server.url().into(),
            list_tools(),
            Some("s-1".into()),
            None,
            HashMap::new(),
        )
    };
    let StreamableHttpPostResponse::Sse(mut first, _) = post().await.unwrap() else {
        panic!("not a stream");
    };
    for _ in 0..20 {
        post().await.unwrap();
    }
    let text = format!("{:?}", first.next().await.unwrap().unwrap());
    assert!(!text.contains("token-of-request"), "{text}");
    assert!(!text.contains("header-value"), "{text}");
    assert_eq!(text.matches("<redacted>").count(), 21, "{text}");
}
