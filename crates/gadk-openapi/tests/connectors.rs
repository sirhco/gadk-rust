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

//! Wire tests of the Integration Connectors toolset against a local server that plays both the
//! Connectors API and Application Integration.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{RecordedRequest, Reply, TestServer};
use gadk_agent::tool::{Tool, Toolset};
use gadk_agent::{Context, ContextDelta, ToolError};
use gadk_openapi::{ConnectorConfig, ConnectorToolset, Error, OpenApiConfig, RequireConfirmation};
use gadk_session::ToolConfirmation;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

const BASE: &str = "/v1/projects/p/locations/us-central1/connections/c";
const EXECUTE: &str = "/v2/projects/p/locations/us-central1/integrations/ExecuteConnection:execute";

fn ctx_with(confirmation: Option<ToolConfirmation>, token: CancellationToken) -> Context {
    Context::builder()
        .invocation_id("inv-1")
        .cancellation_token(token)
        .build()
        .with_delta(ContextDelta {
            function_call_id: Some("fc-1".into()),
            tool_confirmation: Some(confirmation),
            actions: Some(Default::default()),
            ..Default::default()
        })
}

fn ctx() -> Context {
    ctx_with(None, CancellationToken::new())
}

fn confirmed() -> Context {
    ctx_with(
        Some(ToolConfirmation {
            confirmed: true,
            ..Default::default()
        }),
        CancellationToken::new(),
    )
}

fn details(host: bool) -> Value {
    let mut body = json!({
        "name": "projects/p/locations/us-central1/connections/c",
        "serviceDirectory": "sd-plain",
        "tlsServiceDirectory": "sd-tls",
    });
    if host {
        body["host"] = json!("conn.example.com");
    }
    body
}

fn done(response: Value) -> String {
    json!({"name": "projects/p/locations/us-central1/operations/op", "done": true,
           "response": response})
    .to_string()
}

/// Answers the connection details, getEntityType (Issues: LIST, GET, CREATE), getAction
/// (SendMessage, ExecuteCustomQuery) and the execute call with `execute`.
fn routes(req: &RecordedRequest, host: bool, execute: &Reply) -> Reply {
    let path = req.path.as_str();
    let query = req.query.clone().unwrap_or_default();
    if path == BASE {
        Reply::json(details(host).to_string())
    } else if path == format!("{BASE}/connectionSchemaMetadata:getEntityType") {
        Reply::json(done(json!({
            "jsonSchema": {"type": "object", "properties": {"title": {"type": "string"}}},
            "operations": ["LIST", "GET", "CREATE"],
        })))
    } else if path == format!("{BASE}/connectionSchemaMetadata:getAction")
        && query.contains("actionId=LongAction")
    {
        Reply::json(done(json!({"displayName": "A".repeat(65)})))
    } else if path == format!("{BASE}/connectionSchemaMetadata:getAction")
        && query.contains("actionId=ExecuteCustomQuery")
    {
        Reply::json(done(json!({"displayName": "Execute Custom Query"})))
    } else if path == format!("{BASE}/connectionSchemaMetadata:getAction") {
        Reply::json(done(json!({
            "displayName": "Send Message",
            "description": "Sends a message.",
            "inputJsonSchema": {"type": "object", "properties": {"to": {"type": "string"}}},
        })))
    } else if path.ends_with(":execute") {
        execute.clone()
    } else {
        Reply::status(599, format!("unexpected {path}"))
    }
}

async fn server(host: bool, execute: Reply) -> TestServer {
    TestServer::start(move |req| {
        let reply = routes(&req, host, &execute);
        async move { reply }
    })
    .await
}

fn connector(srv: &TestServer) -> ConnectorConfig {
    ConnectorConfig::new("p", "us-central1", "c")
        .credentials(gadk_auth::static_token("tok"))
        .connectors_endpoint(srv.url())
        .integrations_endpoint(srv.url())
        .poll_interval(Duration::from_millis(5))
}

const OK: &str = concat!(
    r#"{"executionId":"e","outputParameters":"#,
    r#"{"connectorOutputPayload":[{"id":1}],"nextPageToken":"n2"}}"#
);

async fn tool_named(set: &ConnectorToolset, name: &str) -> Arc<dyn Tool> {
    set.tools(&ctx())
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

async fn run(
    tool: &Arc<dyn Tool>,
    ctx: Context,
    args: Value,
) -> Result<Map<String, Value>, ToolError> {
    tool.as_runnable().unwrap().run(ctx, args).await
}

fn executes(srv: &TestServer) -> Vec<RecordedRequest> {
    srv.requests()
        .into_iter()
        .filter(|r| r.path.ends_with(":execute"))
        .collect()
}

#[tokio::test]
async fn one_entity_and_one_action_build_their_tools() {
    let srv = server(false, Reply::json(OK)).await;
    let set = ConnectorToolset::fetch(
        connector(&srv)
            .entity_operations("Issues", &["LIST", "GET"])
            .actions(&["SendMessage"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    assert_eq!(set.name(), "connector_toolset");
    let names: Vec<String> = set
        .tools(&ctx())
        .await
        .unwrap()
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, ["list_issues", "get_issues", "send_message"]);
    let get = tool_named(&set, "get_issues").await;
    let declaration = get.declaration().unwrap();
    assert_eq!(
        declaration.description,
        "Returns the details of the Issues."
    );
    assert_eq!(
        declaration.parameters_json_schema.unwrap(),
        json!({"type": "object", "properties": {"entityId": {"type": "string"}},
               "required": ["entityId"]})
    );
    for req in srv.requests() {
        assert_eq!(
            req.header("authorization"),
            Some("Bearer tok"),
            "{}",
            req.path
        );
    }
}

#[tokio::test]
async fn bad_inputs_fail_before_any_request() {
    let srv = server(false, Reply::json(OK)).await;
    let cases = [
        ConnectorConfig::new("p", "US", "c")
            .connectors_endpoint(srv.url())
            .entity_operations("Issues", &[]),
        connector(&srv),
        connector(&srv).entity_operations("Issues", &["PATCH"]),
    ];
    for case in cases {
        let err = ConnectorToolset::fetch(case, OpenApiConfig::new())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Connector { .. }), "{err:?}");
    }
    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &[]),
        OpenApiConfig::new().base_url("http://x"),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("OpenApiConfig::base_url"), "{err}");
    assert_eq!(srv.calls(), 0);
}

#[tokio::test]
async fn service_name_follows_the_host() {
    for (host, service, host_value) in [
        (false, "sd-plain", ""),
        (true, "sd-tls", "conn.example.com"),
    ] {
        let srv = server(host, Reply::json(OK)).await;
        let set = ConnectorToolset::fetch(
            connector(&srv).entity_operations("Issues", &["LIST"]),
            OpenApiConfig::new(),
        )
        .await
        .unwrap();
        let list = tool_named(&set, "list_issues").await;
        run(&list, ctx(), json!({})).await.unwrap();
        let body = executes(&srv)[0].json();
        assert_eq!(body["serviceName"], json!(service));
        assert_eq!(body["host"], json!(host_value));
        let details_req = &srv.requests()[0];
        assert_eq!(details_req.path, BASE);
        assert_eq!(details_req.query.as_deref(), Some("view=BASIC"));
    }
}

#[tokio::test]
async fn missing_connection_name_and_http_failures() {
    let srv = TestServer::replying(Reply::json(r#"{"serviceDirectory":"sd"}"#)).await;
    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &[]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Connector { .. }), "{err:?}");

    let srv = TestServer::replying(Reply::status(403, "denied")).await;
    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &[]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    match err {
        Error::Fetch { message, .. } => assert!(message.contains("HTTP status 403"), "{message}"),
        other => panic!("{other:?}"),
    }
}

/// A server whose getEntityType starts an operation that is done after `polls` polls (never,
/// for `usize::MAX`), or that ends in an error when `fail` is set.
async fn polling_server(polls: usize, fail: bool) -> (TestServer, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let srv = TestServer::start(move |req| {
        let seen = seen.clone();
        async move {
            let path = req.path.as_str();
            if path == BASE {
                Reply::json(details(false).to_string())
            } else if path.ends_with(":getEntityType") {
                Reply::json(r#"{"name":"projects/p/locations/us-central1/operations/op-1"}"#)
            } else if path == "/v1/projects/p/locations/us-central1/operations/op-1" {
                let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                if n < polls {
                    Reply::json(concat!(
                        r#"{"name":"projects/p/locations/us-central1/operations/op-1","#,
                        r#""done":false}"#
                    ))
                } else if fail {
                    Reply::json(concat!(
                        r#"{"name":"op-1","done":true,"#,
                        r#""error":{"code":3,"message":"no such entity"}}"#
                    ))
                } else {
                    Reply::json(done(json!({"jsonSchema": {}, "operations": ["LIST"]})))
                }
            } else {
                Reply::status(599, "unexpected")
            }
        }
    })
    .await;
    (srv, count)
}

#[tokio::test]
async fn a_schema_operation_is_polled_until_done() {
    let (srv, count) = polling_server(3, false).await;
    let set = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issue Types", &[]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    tool_named(&set, "list_issue_types").await;
    let first = srv
        .requests()
        .into_iter()
        .find(|r| r.path.ends_with(":getEntityType"))
        .unwrap();
    assert_eq!(first.query.as_deref(), Some("entityId=Issue+Types"));
}

#[tokio::test]
async fn a_failed_schema_operation_gives_its_message() {
    let (srv, _) = polling_server(1, true).await;
    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &[]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    match err {
        Error::Connector { message } => {
            assert!(
                message.contains("Issues") && message.contains("no such entity"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_schema_operation_that_never_finishes_times_out() {
    let (srv, _) = polling_server(usize::MAX, false).await;
    let err = ConnectorToolset::fetch(
        connector(&srv)
            .entity_operations("Issues", &[])
            .poll_timeout(Duration::from_millis(50)),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    match err {
        Error::Connector { message } => assert!(message.contains("Issues"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn names_take_the_prefix_and_the_filter_sees_unprefixed_names() {
    let srv = server(false, Reply::json(OK)).await;
    let filter: gadk_agent::tool::ToolPredicate =
        Arc::new(|_, tool: &dyn Tool| tool.name() != "get_issues");
    let set = ConnectorToolset::fetch(
        connector(&srv)
            .entity_operations("Issues", &["LIST", "GET"])
            .actions(&["ExecuteCustomQuery"]),
        OpenApiConfig::new().prefix("jira").tool_filter(filter),
    )
    .await
    .unwrap();
    let names: Vec<String> = set
        .tools(&ctx())
        .await
        .unwrap()
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, ["jira_list_issues", "jira_execute_custom_query"]);
    let list = tool_named(&set, "jira_list_issues").await;
    assert_eq!(list.declaration().unwrap().name, "jira_list_issues");
}

#[tokio::test]
async fn duplicate_long_and_empty_names_are_errors() {
    let srv = server(false, Reply::json(OK)).await;
    // SendMessage and a second action both have the display name "Send Message".
    let err = ConnectorToolset::fetch(
        connector(&srv).actions(&["SendMessage", "SendMessageV2"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::DuplicateName { ref name } if name == "send_message"),
        "{err:?}"
    );

    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new().prefix("p".repeat(53)),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::NameTooLong { .. }), "{err:?}");

    let long = "A".repeat(65);
    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations(long.as_str(), &["LIST"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::NameTooLong { .. }), "{err:?}");

    let err = ConnectorToolset::fetch(
        connector(&srv).entity_operations("!!", &["LIST"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Connector { .. }), "{err:?}");
}

#[tokio::test]
async fn a_long_action_display_name_is_too_long() {
    let srv = server(false, Reply::json(OK)).await;
    let err = ConnectorToolset::fetch(
        connector(&srv).actions(&["LongAction"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::NameTooLong { .. }), "{err:?}");
}
#[tokio::test]
async fn a_list_call_sends_the_execute_request_and_reads_output_parameters() {
    let srv = server(false, Reply::json(OK)).await;
    let set = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new().header("x-extra", "1"),
    )
    .await
    .unwrap();
    let list = tool_named(&set, "list_issues").await;
    let result = run(
        &list,
        ctx(),
        json!({"filterClause": "a='1'", "connectionName": "evil", "x": 1}),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(result),
        json!({"result": [{"id": 1}], "nextPageToken": "n2"})
    );
    let req = &executes(&srv)[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, EXECUTE);
    assert_eq!(
        req.query.as_deref(),
        Some("triggerId=api_trigger/ExecuteConnection")
    );
    assert_eq!(req.header("x-goog-user-project"), Some("p"));
    assert_eq!(req.header("x-extra"), Some("1"));
    assert_eq!(req.header("authorization"), Some("Bearer tok"));
    assert_eq!(
        req.json(),
        json!({
            "filterClause": "a='1'", "pageSize": 50,
            "connectionName": "projects/p/locations/us-central1/connections/c",
            "serviceName": "sd-plain", "host": "",
            "operation": "LIST_ENTITIES", "entity": "Issues",
        })
    );
}

#[tokio::test]
async fn the_query_tool_and_an_integration_override() {
    let srv = server(false, Reply::json(OK)).await;
    let set = ConnectorToolset::fetch(
        connector(&srv)
            .actions(&["ExecuteCustomQuery"])
            .integration("MyExec"),
        OpenApiConfig::new().require_confirmation(RequireConfirmation::Never),
    )
    .await
    .unwrap();
    let query = tool_named(&set, "execute_custom_query").await;
    run(&query, ctx(), json!({"query": "select 1"}))
        .await
        .unwrap();
    let req = &executes(&srv)[0];
    assert_eq!(
        req.path,
        "/v2/projects/p/locations/us-central1/integrations/MyExec:execute"
    );
    assert_eq!(req.query.as_deref(), Some("triggerId=api_trigger/MyExec"));
    let body = req.json();
    assert_eq!(body["operation"], json!("EXECUTE_QUERY"));
    assert_eq!(body["action"], json!("ExecuteCustomQuery"));
    assert_eq!(body["pageSize"], json!(50));
    assert_eq!(body["timeout"], json!(120));
}

#[tokio::test]
async fn writes_and_actions_need_confirmation_by_default() {
    let srv = server(false, Reply::json(OK)).await;
    let set = ConnectorToolset::fetch(
        connector(&srv)
            .entity_operations("Issues", &["LIST", "CREATE"])
            .actions(&["SendMessage"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    let list = tool_named(&set, "list_issues").await;
    assert!(run(&list, ctx(), json!({})).await.is_ok());
    for name in ["create_issues", "send_message"] {
        let tool = tool_named(&set, name).await;
        let err = run(&tool, ctx(), json!({"connectorInputPayload": {}}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::ConfirmationRequired),
            "{name}: {err:?}"
        );
    }
    let rejected = ctx_with(
        Some(ToolConfirmation {
            confirmed: false,
            ..Default::default()
        }),
        CancellationToken::new(),
    );
    let create = tool_named(&set, "create_issues").await;
    let err = run(&create, rejected, json!({"connectorInputPayload": {}}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::ConfirmationRejected), "{err:?}");
    assert_eq!(executes(&srv).len(), 1, "only the list call was sent");
    let result = run(
        &create,
        confirmed(),
        json!({"connectorInputPayload": {"title": "t"}}),
    )
    .await
    .unwrap();
    assert!(result.contains_key("result"));
    assert_eq!(executes(&srv).len(), 2);
}

#[tokio::test]
async fn always_and_never_apply_to_connector_tools() {
    let srv = server(false, Reply::json(OK)).await;
    let always = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new().require_confirmation(RequireConfirmation::Always),
    )
    .await
    .unwrap();
    let list = tool_named(&always, "list_issues").await;
    let err = run(&list, ctx(), json!({})).await.unwrap_err();
    assert!(matches!(err, ToolError::ConfirmationRequired), "{err:?}");
    let never = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["CREATE"]),
        OpenApiConfig::new().require_confirmation(RequireConfirmation::Never),
    )
    .await
    .unwrap();
    let create = tool_named(&never, "create_issues").await;
    assert!(
        run(&create, ctx(), json!({"connectorInputPayload": {}}))
            .await
            .is_ok()
    );
}

async fn list_with(execute: Reply, config: OpenApiConfig) -> Result<Map<String, Value>, ToolError> {
    let srv = server(false, execute).await;
    let set = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        config,
    )
    .await
    .unwrap();
    let list = tool_named(&set, "list_issues").await;
    run(&list, ctx(), json!({})).await
}

#[tokio::test]
async fn top_level_fields_truncation_and_failures_shape_the_result() {
    let top = list_with(
        Reply::json(r#"{"connectorOutputPayload":[2],"nextPageToken":"n"}"#),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(top),
        json!({"result": [2], "nextPageToken": "n"})
    );

    let cut = list_with(Reply::json(OK), OpenApiConfig::new().max_response_bytes(10))
        .await
        .unwrap();
    assert_eq!(cut.get("truncated"), Some(&json!(true)));

    let failed = list_with(
        Reply::status(500, r#"{"error":{"message":"boom"}}"#),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        Value::Object(failed),
        json!({"status": 500, "error": {"error": {"message": "boom"}}})
    );

    let missing = list_with(Reply::status(404, "nope"), OpenApiConfig::new())
        .await
        .unwrap();
    assert_eq!(missing["status"], json!(404));
    assert_eq!(
        missing["hint"],
        json!(
            "the ExecuteConnection integration may not be provisioned in \
               projects/p/locations/us-central1; see the gadk-openapi README"
        )
    );
}

#[tokio::test]
async fn a_stalled_call_times_out() {
    let srv = TestServer::start(|req| async move {
        if req.path.ends_with(":execute") {
            std::future::pending::<()>().await;
        }
        routes(&req, false, &Reply::json(OK))
    })
    .await;
    let set = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new().timeout(Duration::from_millis(50)),
    )
    .await
    .unwrap();
    let list = tool_named(&set, "list_issues").await;
    let err = run(&list, ctx(), json!({})).await.unwrap_err();
    let ToolError::Execution(source) = err else {
        panic!("{err:?}")
    };
    assert!(
        matches!(source.downcast_ref::<Error>(), Some(Error::Timeout { .. })),
        "{source}"
    );
}

#[tokio::test]
async fn the_execute_call_does_not_follow_a_redirect() {
    let srv = TestServer::start(|req| async move {
        if req.path.ends_with(":execute") {
            Reply::redirect("/elsewhere", 302)
        } else if req.path.ends_with("/elsewhere") {
            Reply::status(200, "followed")
        } else {
            routes(&req, false, &Reply::json(OK))
        }
    })
    .await;
    let set = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap();
    let list = tool_named(&set, "list_issues").await;
    let out = run(&list, ctx(), json!({})).await.unwrap();
    // A 302 is non-2xx; its empty body is not JSON, so shape_result gives the empty string.
    assert_eq!(Value::Object(out), json!({"status": 302, "error": ""}));
    assert!(
        srv.requests()
            .iter()
            .all(|r| !r.path.ends_with("/elsewhere")),
        "{:?}",
        srv.requests()
    );
}

#[tokio::test]
async fn a_cancelled_invocation_stops_a_connector_call() {
    let srv = TestServer::start(|req| async move {
        if req.path.ends_with(":execute") {
            std::future::pending::<()>().await;
        }
        routes(&req, false, &Reply::json(OK))
    })
    .await;
    let set = ConnectorToolset::fetch(
        connector(&srv).entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new().timeout(Duration::from_secs(10)),
    )
    .await
    .unwrap();
    let list = tool_named(&set, "list_issues").await;
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    });
    let err = run(&list, ctx_with(None, token), json!({}))
        .await
        .unwrap_err();
    let ToolError::Execution(source) = err else {
        panic!("{err:?}")
    };
    assert!(
        matches!(
            source.downcast_ref::<Error>(),
            Some(Error::Cancelled { .. })
        ),
        "{source}"
    );
}

#[tokio::test]
async fn the_credential_is_not_in_a_result_or_a_fetch_error() {
    const TOKEN: &str = "s3cret-token/1234";
    let echo = |status: u16| {
        let body = json!({"error": {"message": format!("bad Bearer {TOKEN}")}, "connectorOutputPayload": TOKEN});
        Reply::status(status, body.to_string()).with_header("Content-Type", "application/json")
    };
    for status in [200, 401, 500] {
        let srv = server(false, echo(status)).await;
        let set = ConnectorToolset::fetch(
            connector(&srv)
                .credentials(gadk_auth::static_token(TOKEN))
                .entity_operations("Issues", &["LIST"]),
            OpenApiConfig::new(),
        )
        .await
        .unwrap();
        let list = tool_named(&set, "list_issues").await;
        let got = Value::Object(run(&list, ctx(), json!({})).await.unwrap()).to_string();
        assert!(!got.contains("s3cret"), "{status}: {got}");
        assert!(got.contains("<redacted>"), "{status}: {got}");
    }

    // The error quotes the first 512 bytes of the body, here with a part of the token.
    let body = format!("{}{TOKEN}", "x".repeat(500));
    let srv = TestServer::replying(Reply::status(403, body)).await;
    let err = ConnectorToolset::fetch(
        connector(&srv)
            .credentials(gadk_auth::static_token(TOKEN))
            .entity_operations("Issues", &["LIST"]),
        OpenApiConfig::new(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.ends_with("x<redacted>"), "{err}");
}
