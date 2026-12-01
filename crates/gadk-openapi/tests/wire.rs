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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Wire tests: tool calls against a local test server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Reply, TestServer};
use gadk_agent::tool::{Tool, Toolset};
use gadk_agent::{Context, ContextDelta, ToolError};
use gadk_openapi::{Error, OpenApiConfig, OpenApiSpec, OpenApiToolset, RequireConfirmation};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

const SPEC: &str = r#"
openapi: 3.0.3
info: {title: Items, version: "1"}
paths:
  /items/{id}:
    get:
      operationId: getItem
      parameters:
        - {name: id, in: path, required: true, schema: {type: string}}
        - {name: tag, in: query, schema: {type: array, items: {type: string}}}
        - {name: limit, in: query, schema: {type: integer}}
        - {name: exact, in: query, schema: {type: boolean}}
        - {name: X-Trace, in: header, schema: {type: string}}
  /items:
    post:
      operationId: createItem
      requestBody:
        required: true
        content:
          application/json:
            schema: {type: object}
"#;

const ECHO_3_1: &str = include_str!("fixtures/echo-3.1.json");

fn ctx_with_token(token: CancellationToken) -> Context {
    Context::builder()
        .invocation_id("inv-1")
        .cancellation_token(token)
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("fc-1".into()),
            actions: Some(Default::default()),
            ..Default::default()
        })
}

fn ctx() -> Context {
    ctx_with_token(CancellationToken::new())
}

/// The toolset over `SPEC` at `base`, without confirmation.
fn toolset(base: &str, config: OpenApiConfig) -> OpenApiToolset {
    let spec: OpenApiSpec = SPEC.parse().unwrap();
    OpenApiToolset::new(
        &spec,
        config
            .base_url(base)
            .require_confirmation(RequireConfirmation::Never),
    )
    .unwrap()
}

async fn tool(toolset: &OpenApiToolset, name: &str) -> Arc<dyn Tool> {
    toolset
        .tools(&ctx())
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap()
}

async fn call_with(
    tool: &Arc<dyn Tool>,
    ctx: Context,
    args: Value,
) -> Result<Map<String, Value>, ToolError> {
    tool.as_runnable().unwrap().run(ctx, args).await
}

async fn call(tool: &Arc<dyn Tool>, args: Value) -> Result<Map<String, Value>, ToolError> {
    call_with(tool, ctx(), args).await
}

/// The crate error behind a `ToolError::Execution`.
fn execution(err: &ToolError) -> &Error {
    match err {
        ToolError::Execution(source) => source
            .downcast_ref::<Error>()
            .expect("an Execution source is a gadk_openapi::Error"),
        other => panic!("want ToolError::Execution, got {other:?}"),
    }
}

#[tokio::test]
async fn path_query_headers_and_fixed_headers_reach_the_server() {
    let srv = TestServer::replying(Reply::json(r#"{"ok": true}"#)).await;
    let set = toolset(
        srv.url(),
        OpenApiConfig::new().header("X-Client", "gadk-test"),
    );
    let get = tool(&set, "get_item").await;
    let result = call(
        &get,
        json!({
            "id": "a b/c",
            "tag": ["x", "y"],
            "limit": 5,
            "exact": true,
            "X_Trace": "t-1",
            "unknown": "ignored"
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 200, "body": {"ok": true}})
    );
    let req = &srv.requests()[0];
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/items/a%20b%2Fc");
    assert_eq!(req.query.as_deref(), Some("tag=x&tag=y&limit=5&exact=true"));
    assert_eq!(req.header("x-trace"), Some("t-1"));
    assert_eq!(req.header("x-client"), Some("gadk-test"));
    assert_eq!(req.header("authorization"), None);
}

#[tokio::test]
async fn omitted_optionals_are_left_out() {
    let srv = TestServer::replying(Reply::json("{}")).await;
    let set = toolset(srv.url(), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    call(&get, json!({"id": "1", "tag": null})).await.unwrap();
    let req = &srv.requests()[0];
    assert_eq!(req.path, "/items/1");
    assert_eq!(req.query, None);
    assert_eq!(req.header("x-trace"), None);
}

#[tokio::test]
async fn the_body_is_sent_as_json() {
    let srv = TestServer::replying(Reply::status(201, "")).await;
    let set = toolset(&format!("{}/", srv.url()), OpenApiConfig::new());
    let create = tool(&set, "create_item").await;
    let result = call(&create, json!({"body": {"name": "Rex", "age": 3}}))
        .await
        .unwrap();
    // An empty body is `null`.
    assert_eq!(Value::Object(result), json!({"status": 201, "body": null}));
    let req = &srv.requests()[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/items");
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(req.json(), json!({"name": "Rex", "age": 3}));
}

#[tokio::test]
async fn a_static_token_and_a_query_key_are_sent() {
    let srv = TestServer::replying(Reply::json("{}")).await;
    let set = toolset(
        srv.url(),
        OpenApiConfig::new()
            .auth(gadk_auth::static_token("tok-1"))
            .query_api_key("key", "k&1"),
    );
    let get = tool(&set, "get_item").await;
    call(&get, json!({"id": "1", "limit": 2})).await.unwrap();
    let req = &srv.requests()[0];
    assert_eq!(req.header("authorization"), Some("Bearer tok-1"));
    assert_eq!(req.query.as_deref(), Some("limit=2&key=k%261"));
}

#[tokio::test]
async fn error_statuses_are_results() {
    let srv = TestServer::replying(
        Reply::status(404, r#"{"error": "no such item"}"#)
            .with_header("Content-Type", "application/problem+json"),
    )
    .await;
    let set = toolset(srv.url(), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    let result = call(&get, json!({"id": "9"})).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 404, "body": {"error": "no such item"}})
    );
}

#[tokio::test]
async fn text_and_unparsable_json_bodies_are_strings() {
    let srv = TestServer::replying(
        Reply::ok("plain words").with_header("Content-Type", "text/plain; charset=utf-8"),
    )
    .await;
    let set = toolset(srv.url(), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    let result = call(&get, json!({"id": "1"})).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 200, "body": "plain words"})
    );

    let srv = TestServer::replying(Reply::json("{not json")).await;
    let set = toolset(srv.url(), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    let result = call(&get, json!({"id": "1"})).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 200, "body": "{not json"})
    );
}

#[tokio::test]
async fn a_long_body_is_truncated() {
    let srv = TestServer::replying(Reply::json(format!("[{}]", "1,".repeat(100) + "1"))).await;
    let set = toolset(srv.url(), OpenApiConfig::new().max_response_bytes(10));
    let get = tool(&set, "get_item").await;
    let result = call(&get, json!({"id": "1"})).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 200, "body": "[1,1,1,1,1", "truncated": true})
    );
    // A body of exactly the limit is kept whole.
    let srv = TestServer::replying(Reply::json("[1,2,3,45]")).await;
    let set = toolset(srv.url(), OpenApiConfig::new().max_response_bytes(10));
    let get = tool(&set, "get_item").await;
    let result = call(&get, json!({"id": "1"})).await.unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"status": 200, "body": [1, 2, 3, 45]})
    );
}

#[tokio::test]
async fn a_redirect_is_a_result_and_not_followed() {
    let srv = TestServer::replying(Reply::redirect("/elsewhere", 307)).await;
    let set = toolset(
        srv.url(),
        OpenApiConfig::new().header("X-API-Key", "secret"),
    );
    let create = tool(&set, "create_item").await;
    let result = call(&create, json!({"body": {"name": "Rex"}}))
        .await
        .unwrap();
    assert_eq!(Value::Object(result), json!({"status": 307, "body": null}));
    assert_eq!(srv.calls(), 1);
    assert_eq!(srv.requests()[0].path, "/items");
}

#[tokio::test]
async fn a_missing_required_argument_sends_nothing() {
    let srv = TestServer::replying(Reply::json("{}")).await;
    let set = toolset(srv.url(), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    match call(&get, json!({"limit": 1})).await {
        Err(ToolError::InvalidArgument(message)) => {
            assert_eq!(message, "missing required argument id");
        }
        other => panic!("want InvalidArgument, got {other:?}"),
    }
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn a_server_that_never_answers_times_out() {
    let srv = TestServer::start(|_req| std::future::pending::<Reply>()).await;
    let set = toolset(
        srv.url(),
        OpenApiConfig::new().timeout(Duration::from_millis(200)),
    );
    let get = tool(&set, "get_item").await;
    let err = call(&get, json!({"id": "1"})).await.unwrap_err();
    match execution(&err) {
        Error::Timeout { tool } => assert_eq!(tool, "get_item"),
        other => panic!("want Timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn a_cancelled_invocation_stops_the_call() {
    let srv = TestServer::start(|_req| std::future::pending::<Reply>()).await;
    let set = toolset(srv.url(), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let err = call_with(&get, ctx_with_token(token), json!({"id": "1"}))
        .await
        .unwrap_err();
    match execution(&err) {
        Error::Cancelled { tool } => assert_eq!(tool, "get_item"),
        other => panic!("want Cancelled, got {other:?}"),
    }
}

#[tokio::test]
async fn a_refused_connection_is_a_request_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let set = toolset(&format!("http://{addr}"), OpenApiConfig::new());
    let get = tool(&set, "get_item").await;
    let err = call(&get, json!({"id": "1"})).await.unwrap_err();
    match execution(&err) {
        Error::Request { tool, .. } => assert_eq!(tool, "get_item"),
        other => panic!("want Request, got {other:?}"),
    }
}

#[tokio::test]
async fn a_fetched_spec_resolves_its_relative_server_url() {
    let srv = TestServer::start(|req| async move {
        if req.path == "/specs/echo.json" {
            Reply::json(ECHO_3_1)
        } else {
            Reply::json(req.body.clone())
        }
    })
    .await;
    let url = format!("{}/specs/echo.json", srv.url());
    let spec = OpenApiSpec::fetch(&url).await.unwrap();
    assert_eq!(spec.source_url(), Some(url.as_str()));
    let set = OpenApiToolset::new(
        &spec,
        OpenApiConfig::new().require_confirmation(RequireConfirmation::Never),
    )
    .unwrap();
    let echo = tool(&set, "echo").await;
    let result = call(&echo, json!({"body": "hi"})).await.unwrap();
    assert_eq!(Value::Object(result), json!({"status": 200, "body": "hi"}));
    let req = &srv.requests()[1];
    assert_eq!(
        (req.method.as_str(), req.path.as_str()),
        ("POST", "/v1/echo")
    );
}

#[tokio::test]
async fn a_failed_or_oversized_fetch_is_an_error() {
    let srv = TestServer::replying(Reply::status(404, "missing")).await;
    let url = format!("{}/openapi.yaml", srv.url());
    match OpenApiSpec::fetch(&url).await {
        Err(Error::Fetch { url: got, message }) => {
            assert_eq!(got, url);
            assert_eq!(message, "HTTP status 404 Not Found: missing");
        }
        other => panic!("want Fetch, got {other:?}"),
    }

    let big = format!("openapi: 3.1.0\n#{}\n", "x".repeat(10 * 1024 * 1024));
    let srv = TestServer::replying(Reply::ok(big)).await;
    match OpenApiSpec::fetch(&format!("{}/openapi.yaml", srv.url())).await {
        Err(Error::Fetch { message, .. }) => {
            assert_eq!(message, "the document is larger than 10485760 bytes");
        }
        other => panic!("want Fetch, got {other:?}"),
    }
}

const DISCOVERY: &str = r#"{
  "kind": "discovery#restDescription", "name": "things", "version": "v1",
  "rootUrl": "https://unused.example.com/", "servicePath": "things/v1/",
  "resources": {"projects": {"resources": {"locations": {"resources": {"things": {
    "methods": {"list": {
      "id": "things.projects.locations.things.list",
      "path": "v1/{+parent}/things",
      "flatPath": "v1/projects/{projectsId}/locations/{locationsId}/things",
      "httpMethod": "GET",
      "parameters": {
        "parent": {"type": "string", "location": "path", "required": true},
        "pageSize": {"type": "integer", "location": "query"}
      }
    }}
  }}}}}}
}"#;

#[tokio::test]
async fn a_fetched_discovery_document_builds_flat_path_requests() {
    let srv = TestServer::start(|req| async move {
        if req.path == "/discovery/things/v1/rest" {
            Reply::json(DISCOVERY)
        } else {
            Reply::json(r#"{"things": []}"#)
        }
    })
    .await;
    let url = format!("{}/discovery/things/v1/rest", srv.url());
    let spec = OpenApiSpec::fetch_discovery_url(&url).await.unwrap();
    assert_eq!(spec.source_url(), Some(url.as_str()));
    let set = OpenApiToolset::new(
        &spec,
        OpenApiConfig::new()
            .base_url(srv.url())
            .require_confirmation(RequireConfirmation::Never),
    )
    .unwrap();
    let list = tool(&set, "projects_locations_things_list").await;
    let result = call(
        &list,
        json!({"projectsId": "p1", "locationsId": "l1", "pageSize": 5}),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], 200);
    let req = &srv.requests()[1];
    assert_eq!(
        (req.method.as_str(), req.path.as_str()),
        ("GET", "/v1/projects/p1/locations/l1/things")
    );
    assert_eq!(req.query.as_deref(), Some("pageSize=5"));
}

#[tokio::test]
async fn a_failed_discovery_fetch_or_a_bad_api_name_is_an_error() {
    let srv = TestServer::replying(Reply::status(404, "missing")).await;
    let url = format!("{}/discovery/x/v1/rest", srv.url());
    match OpenApiSpec::fetch_discovery_url(&url).await {
        Err(Error::Fetch { url: got, message }) => {
            assert_eq!(got, url);
            assert_eq!(message, "HTTP status 404 Not Found: missing");
        }
        other => panic!("want Fetch, got {other:?}"),
    }
    for (api, version) in [("bad/api", "v1"), ("", "v1"), ("bigquery", "v2?x")] {
        match OpenApiSpec::fetch_discovery(api, version).await {
            Err(Error::Fetch { url, message }) => {
                assert_eq!(url, format!("{api}/{version}"));
                assert_eq!(message, "invalid API name or version");
            }
            other => panic!("want Fetch, got {other:?}"),
        }
    }
}

async fn fetch_error(reply: Reply) -> String {
    let srv = TestServer::replying(reply).await;
    match OpenApiSpec::fetch(&format!("{}/openapi.yaml", srv.url())).await {
        Err(Error::Fetch { message, .. }) => message,
        other => panic!("want Fetch, got {other:?}"),
    }
}

#[tokio::test]
async fn a_failed_fetch_message_carries_a_trimmed_body_excerpt() {
    let json = r#"{"error": {"status": "PERMISSION_DENIED"}}"#;
    assert_eq!(
        fetch_error(Reply::status(403, format!("  {json}\n"))).await,
        format!("HTTP status 403 Forbidden: {json}")
    );
    assert_eq!(
        fetch_error(Reply::status(500, " \n\t ")).await,
        "HTTP status 500 Internal Server Error"
    );
    assert_eq!(
        fetch_error(Reply::status(502, "")).await,
        "HTTP status 502 Bad Gateway"
    );
    // 1 + 2 * 300 = 601 bytes; the first 512 bytes end inside an `é`, so the excerpt is
    // the 511-byte prefix "a" + 255 × "é".
    let long = format!("a{}", "é".repeat(300));
    assert_eq!(
        fetch_error(Reply::status(400, long)).await,
        format!("HTTP status 400 Bad Request: a{}", "é".repeat(255))
    );
    // Bytes that are not UTF-8 end the excerpt.
    let mut bytes = b"bad gateway ".to_vec();
    bytes.extend_from_slice(&[0xff, 0xfe, b'x']);
    assert_eq!(
        fetch_error(Reply::status(502, bytes)).await,
        "HTTP status 502 Bad Gateway: bad gateway"
    );
}

#[tokio::test]
async fn a_plain_fetch_sends_no_authorization_header() {
    let srv = TestServer::replying(Reply::json(ECHO_3_1)).await;
    OpenApiSpec::fetch(&format!("{}/openapi.json", srv.url()))
        .await
        .unwrap();
    OpenApiSpec::fetch_discovery_url(&format!("{}/openapi.json", srv.url()))
        .await
        .ok();
    let requests = srv.requests();
    assert_eq!(requests.len(), 2);
    for req in &requests {
        assert_eq!(req.header("authorization"), None);
    }
}

/// Standard base64 with padding (tests only; avoids a dev-dependency).
fn b64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

const HUB_API: &str = "projects/p/locations/us-central1/apis/items";
const HUB_VERSION: &str = "projects/p/locations/us-central1/apis/items/versions/v1";
const HUB_SPEC: &str = "projects/p/locations/us-central1/apis/items/versions/v1/specs/oas";

/// An API Hub server: the API lists `HUB_VERSION`, the version lists `HUB_SPEC`, and the
/// spec's contents are `contents` (already base64).
async fn api_hub_server(contents: &'static str) -> TestServer {
    TestServer::start(move |req| async move {
        match req.path.as_str() {
            p if p == format!("/v1/{HUB_API}") => Reply::json(format!(
                r#"{{"name": "{HUB_API}", "versions": ["{HUB_VERSION}"]}}"#
            )),
            p if p == format!("/v1/{HUB_VERSION}") => Reply::json(format!(
                r#"{{"name": "{HUB_VERSION}", "specs": ["{HUB_SPEC}"]}}"#
            )),
            p if p == format!("/v1/{HUB_SPEC}:contents") => Reply::json(format!(
                r#"{{"contents": "{contents}", "mimeType": "application/yaml"}}"#
            )),
            _ => Reply::status(404, "not found"),
        }
    })
    .await
}

fn leaked_b64(text: &str) -> &'static str {
    Box::leak(b64(text.as_bytes()).into_boxed_str())
}

#[tokio::test]
async fn an_api_hub_api_walks_to_its_first_versions_first_spec() {
    let srv = api_hub_server(leaked_b64(SPEC)).await;
    let spec = OpenApiSpec::fetch_api_hub_at(srv.url(), HUB_API, gadk_auth::static_token("t"))
        .await
        .unwrap();
    assert_eq!(spec.source_url(), None);
    assert!(spec.document()["paths"]["/items/{id}"].is_object());
    let requests = srv.requests();
    let paths: Vec<&str> = requests.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            format!("/v1/{HUB_API}"),
            format!("/v1/{HUB_VERSION}"),
            format!("/v1/{HUB_SPEC}:contents"),
        ]
    );
    for req in &requests {
        assert_eq!(req.method, "GET");
        assert_eq!(req.header("authorization"), Some("Bearer t"));
    }
}

#[tokio::test]
async fn an_api_hub_version_or_spec_skips_the_earlier_lookups() {
    let srv = api_hub_server(leaked_b64(SPEC)).await;
    OpenApiSpec::fetch_api_hub_at(srv.url(), HUB_VERSION, gadk_auth::static_token("t"))
        .await
        .unwrap();
    OpenApiSpec::fetch_api_hub_at(srv.url(), HUB_SPEC, gadk_auth::static_token("t"))
        .await
        .unwrap();
    let paths: Vec<String> = srv.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        [
            format!("/v1/{HUB_VERSION}"),
            format!("/v1/{HUB_SPEC}:contents"),
            format!("/v1/{HUB_SPEC}:contents"),
        ]
    );
}

#[tokio::test]
async fn a_credentialed_spec_load_does_not_follow_redirects() {
    let target = TestServer::replying(Reply::json("{}")).await;
    let srv = TestServer::replying(Reply::redirect(format!("{}/x", target.url()), 302)).await;
    let (url, message) = api_hub_error(&srv, HUB_SPEC).await;
    assert_eq!(url, format!("{}/v1/{HUB_SPEC}:contents", srv.url()));
    assert!(message.starts_with("HTTP status 302 Found"), "{message}");
    assert_eq!(srv.calls(), 1);
    assert_eq!(target.calls(), 0);
}

async fn api_hub_error(srv: &TestServer, resource: &str) -> (String, String) {
    match OpenApiSpec::fetch_api_hub_at(srv.url(), resource, gadk_auth::static_token("t")).await {
        Err(Error::Fetch { url, message }) => (url, message),
        other => panic!("want Fetch, got {other:?}"),
    }
}

#[tokio::test]
async fn an_invalid_api_hub_name_sends_nothing() {
    let srv = TestServer::replying(Reply::json("{}")).await;
    let bad = "projects/p/locations/l/apis/a/specs/s";
    assert_eq!(
        api_hub_error(&srv, bad).await,
        (
            bad.to_string(),
            "invalid API Hub resource name; expected projects/P/locations/L/apis/A[/versions/V[/specs/S]]"
                .to_string()
        )
    );
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn an_api_hub_api_without_versions_or_a_version_without_specs_is_an_error() {
    for body in [
        r#"{"versions": []}"#,
        "{}",
        r#"{"versions": [7]}"#,
        "not json",
    ] {
        let srv = TestServer::replying(Reply::json(body)).await;
        assert_eq!(
            api_hub_error(&srv, HUB_API).await,
            (
                format!("{}/v1/{HUB_API}", srv.url()),
                format!("API Hub API {HUB_API} has no versions")
            ),
            "{body}"
        );
    }
    let srv = TestServer::replying(Reply::json(r#"{"specs": []}"#)).await;
    assert_eq!(
        api_hub_error(&srv, HUB_VERSION).await,
        (
            format!("{}/v1/{HUB_VERSION}", srv.url()),
            format!("API Hub version {HUB_VERSION} has no specs")
        )
    );
}

#[tokio::test]
async fn bad_api_hub_contents_are_errors() {
    let contents_url = |srv: &TestServer| format!("{}/v1/{HUB_SPEC}:contents", srv.url());
    for body in [
        r#"{"contents": ""}"#,
        r#"{"mimeType": "application/json"}"#,
        "[]",
    ] {
        let srv = TestServer::replying(Reply::json(body)).await;
        assert_eq!(
            api_hub_error(&srv, HUB_SPEC).await,
            (
                contents_url(&srv),
                format!("API Hub spec {HUB_SPEC} has no contents")
            ),
            "{body}"
        );
    }

    let srv = TestServer::replying(Reply::json(r#"{"contents": "not base64!"}"#)).await;
    let (url, message) = api_hub_error(&srv, HUB_SPEC).await;
    assert_eq!(url, contents_url(&srv));
    assert!(
        message.starts_with(&format!(
            "API Hub spec {HUB_SPEC} contents are not base64: "
        )),
        "{message}"
    );

    let srv = TestServer::replying(Reply::json(format!(
        r#"{{"contents": "{}"}}"#,
        b64(&[0xff, 0xfe])
    )))
    .await;
    let (url, message) = api_hub_error(&srv, HUB_SPEC).await;
    assert_eq!(url, contents_url(&srv));
    assert!(
        message.starts_with(&format!("API Hub spec {HUB_SPEC} contents are not UTF-8: ")),
        "{message}"
    );

    let srv = api_hub_server(leaked_b64(
        "swagger: \"2.0\"\ninfo: {title: x, version: \"1\"}\npaths: {}\n",
    ))
    .await;
    match OpenApiSpec::fetch_api_hub_at(srv.url(), HUB_SPEC, gadk_auth::static_token("t")).await {
        Err(Error::UnsupportedVersion { found }) => assert_eq!(found, "swagger 2.0"),
        other => panic!("want UnsupportedVersion, got {other:?}"),
    }
}

#[tokio::test]
async fn an_api_hub_http_error_or_credential_failure_is_a_fetch_error() {
    let srv = TestServer::replying(Reply::status(403, r#"{"error": "denied"}"#)).await;
    assert_eq!(
        api_hub_error(&srv, HUB_SPEC).await,
        (
            format!("{}/v1/{HUB_SPEC}:contents", srv.url()),
            r#"HTTP status 403 Forbidden: {"error": "denied"}"#.to_string()
        )
    );

    let failing = gadk_auth::ProviderFn::new(
        |_cx: &gadk_auth::AuthContext| -> gadk_auth::CredentialFuture {
            Box::pin(async { Err(gadk_auth::Error::msg("no credentials here")) })
        },
    )
    .into_provider();
    let srv = TestServer::replying(Reply::json("{}")).await;
    match OpenApiSpec::fetch_api_hub_at(srv.url(), HUB_SPEC, failing).await {
        Err(Error::Fetch { message, .. }) => {
            assert!(message.contains("no credentials here"), "{message}");
        }
        other => panic!("want Fetch, got {other:?}"),
    }
    assert_eq!(srv.calls(), 0);
}

/// A generated spec with one POST operation at the integration's execute path, as
/// `generateOpenApiSpec` returns it (as a string) in `openApiSpec`.
const GENERATED: &str = r#"{
  "openapi": "3.0.1",
  "info": {"title": "orders", "version": "1"},
  "servers": [{"url": "https://unused.example.com"}],
  "paths": {"/v1/projects/p/locations/us-central1/integrations/orders:execute": {"post": {
    "operationId": "orders_api_1",
    "requestBody": {"content": {"application/json": {"schema": {"type": "object"}}}},
    "responses": {"200": {"description": "ok"}}
  }}}
}"#;

const TRIGGER: &str = "api_trigger/orders_API_1";

#[tokio::test]
async fn an_integration_spec_is_generated_for_its_triggers() {
    let srv = TestServer::start(|req| async move {
        if req.path == "/v1/projects/p/locations/us-central1:generateOpenApiSpec" {
            Reply::json(json!({"openApiSpec": GENERATED}).to_string())
        } else {
            Reply::json(r#"{"executionId": "e1"}"#)
        }
    })
    .await;
    let spec = OpenApiSpec::fetch_integration_at(
        srv.url(),
        "p",
        "us-central1",
        "orders",
        &[TRIGGER, "api_trigger/orders_API_2"],
        gadk_auth::static_token("t"),
    )
    .await
    .unwrap();
    assert_eq!(spec.source_url(), None);
    let req = &srv.requests()[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.header("authorization"), Some("Bearer t"));
    assert_eq!(req.header("x-goog-user-project"), Some("p"));
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(
        req.json(),
        json!({
            "apiTriggerResources": [{
                "integrationResource": "orders",
                "triggerId": [TRIGGER, "api_trigger/orders_API_2"]
            }],
            "fileFormat": "JSON"
        })
    );

    let set = OpenApiToolset::new(
        &spec,
        OpenApiConfig::new()
            .base_url(srv.url())
            .auth(gadk_auth::static_token("t"))
            .require_confirmation(RequireConfirmation::Never),
    )
    .unwrap();
    let run = tool(&set, "orders_api_1").await;
    let result = call(&run, json!({"body": {}})).await.unwrap();
    assert_eq!(result["status"], 200);
    let executed = &srv.requests()[1];
    assert_eq!(
        (executed.method.as_str(), executed.path.as_str()),
        (
            "POST",
            "/v1/projects/p/locations/us-central1/integrations/orders:execute"
        )
    );
}

async fn integration_error(
    endpoint: &str,
    parts: (&str, &str, &str),
    triggers: &[&str],
) -> (String, String) {
    let (project, location, integration) = parts;
    match OpenApiSpec::fetch_integration_at(
        endpoint,
        project,
        location,
        integration,
        triggers,
        gadk_auth::static_token("t"),
    )
    .await
    {
        Err(Error::Fetch { url, message }) => (url, message),
        other => panic!("want Fetch, got {other:?}"),
    }
}

#[tokio::test]
async fn invalid_integration_inputs_send_nothing() {
    let srv = TestServer::replying(Reply::json("{}")).await;
    let message = "invalid integration request; project and integration must be non-empty without '/', location must use only a-z, 0-9 and '-', and at least one non-empty trigger is required";
    for (parts, triggers) in [
        (("", "l", "i"), &[TRIGGER][..]),
        (("p", "l/x", "i"), &[TRIGGER][..]),
        (("p", "l", ""), &[TRIGGER][..]),
        (("p", "l", "a/b"), &[TRIGGER][..]),
        (("p", "l", "i"), &[][..]),
        (("p", "l", "i"), &[TRIGGER, ""][..]),
        (("p", "", "i"), &[TRIGGER][..]),
        (("p", "evil.example?", "i"), &[TRIGGER][..]),
        (("p", "evil.example#", "i"), &[TRIGGER][..]),
        (("p", "US-CENTRAL1", "i"), &[TRIGGER][..]),
        (("p", "us central1", "i"), &[TRIGGER][..]),
    ] {
        let (project, location, integration) = parts;
        assert_eq!(
            integration_error(srv.url(), parts, triggers).await,
            (
                format!("projects/{project}/locations/{location}/integrations/{integration}"),
                message.to_string()
            ),
            "{parts:?} {triggers:?}"
        );
    }
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn a_response_without_an_open_api_spec_string_is_an_error() {
    for body in ["{}", r#"{"openApiSpec": {"openapi": "3.0.1"}}"#, "not json"] {
        let srv = TestServer::replying(Reply::json(body)).await;
        assert_eq!(
            integration_error(srv.url(), ("p", "us-central1", "orders"), &[TRIGGER]).await,
            (
                format!(
                    "{}/v1/projects/p/locations/us-central1:generateOpenApiSpec",
                    srv.url()
                ),
                "the response has no openApiSpec string".to_string()
            ),
            "{body}"
        );
    }
    let srv = TestServer::replying(Reply::status(404, r#"{"error": "no such integration"}"#)).await;
    assert_eq!(
        integration_error(srv.url(), ("p", "us-central1", "orders"), &[TRIGGER]).await,
        (
            format!(
                "{}/v1/projects/p/locations/us-central1:generateOpenApiSpec",
                srv.url()
            ),
            r#"HTTP status 404 Not Found: {"error": "no such integration"}"#.to_string()
        )
    );
}
