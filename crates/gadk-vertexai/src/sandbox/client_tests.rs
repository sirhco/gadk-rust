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

//! Wire tests of `SandboxClient` against gadk-model's fakes, using the request and response
//! shapes recorded from the live sandbox API. `FakeServer` (a real socket) needs real time; the
//! timeout test uses `ScriptedClient` under paused time.

use gadk_model::rest::test_util::{FakeResponse, FakeServer, ScriptedClient};
use pretty_assertions::assert_eq;

use super::*;
use crate::VertexError;

const ENGINE: &str = "projects/p/locations/us-central1/reasoningEngines/123";
const SANDBOX: &str = "projects/p/locations/us-central1/reasoningEngines/123/sandboxEnvironments/9";
const OP: &str = "projects/p/locations/us-central1/operations/7";

/// The `$alt` pair every call sends.
const ALT_QUERY: &str = "%24alt=json%3Benum-encoding%3Dint";

/// The execute response recorded from the live API, verbatim.
const RECORDED_EXECUTE: &str = r#"{"outputs":[
 {"mimeType":"application/json","data":"eyJleGl0X3N0YXR1c19pbnQiOjAsIm1zZ19lcnIiOiJoZWxsbyBlcnJcbiIsIm1zZ19vdXQiOiJoZWxsbyBvdXRcbiJ9"},
 {"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==","metadata":{"attributes":{"file_name":"ZG90LnBuZw=="}}},
 {"data":"SEVMTE8gSU5QVVQ=","metadata":{"attributes":{"file_name":"b3V0LnR4dA=="}}}
]}"#;

/// The 400 body an expired or deleted sandbox's execute gets.
const FAILED_PRECONDITION: &str = r#"{"error":{"code":400,"message":"Precondition check failed.","status":"FAILED_PRECONDITION"}}"#;

fn b64(bytes: impl AsRef<[u8]>) -> String {
    STANDARD.encode(bytes)
}

/// A client sending to `server` without credentials.
fn fake_client(server: &FakeServer) -> SandboxClient {
    SandboxClient::new(
        "us-central1",
        SandboxOptions::default()
            .with_endpoint(server.url())
            .without_authentication(),
    )
    .unwrap()
}

fn done_create_op() -> Value {
    json!({
        "name": OP,
        "done": true,
        "response": {
            "@type": "type.googleapis.com/google.cloud.aiplatform.v1beta1.SandboxEnvironment",
            "name": SANDBOX,
            "displayName": "d",
            "spec": {"codeExecutionEnvironment": {"codeLanguage": 1}},
            "expireTime": "2026-12-06T02:00:45Z",
        },
    })
}

#[tokio::test]
async fn create_posts_spec_and_waits_for_the_operation() {
    let server = FakeServer::sequence(vec![
        FakeResponse::json(json!({"name": OP}).to_string()),
        FakeResponse::json(done_create_op().to_string()),
    ]);
    let client = fake_client(&server);
    let spec = SandboxSpec::new()
        .with_display_name("d")
        .with_language(SandboxLanguage::JavaScript)
        .with_machine(SandboxMachine::Vcpu4Ram4Gib)
        .with_ttl(Duration::from_secs(600));
    let sandbox = client.create(ENGINE, &spec).await.unwrap();
    assert_eq!(
        sandbox,
        Sandbox::new(SANDBOX, SandboxState::Running).with_expire_time("2026-12-06T02:00:45Z")
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let create = &requests[0];
    assert_eq!(create.method, "POST");
    assert_eq!(
        create.path,
        format!("/v1beta1/{ENGINE}/sandboxEnvironments")
    );
    assert_eq!(create.query.as_deref(), Some(ALT_QUERY));
    assert_eq!(
        create.header("x-goog-request-params"),
        "parent=projects%2Fp%2Flocations%2Fus-central1%2FreasoningEngines%2F123"
    );
    assert_eq!(
        create.json(),
        json!({
            "displayName": "d",
            "spec": {"codeExecutionEnvironment": {
                "codeLanguage": "LANGUAGE_JAVASCRIPT",
                "machineConfig": "MACHINE_CONFIG_VCPU4_RAM4GIB",
            }},
            "ttl": "600s",
        })
    );
    let poll = &requests[1];
    assert_eq!(poll.method, "GET");
    assert_eq!(poll.path, format!("/v1beta1/{OP}"));
}

#[tokio::test]
async fn create_default_spec_omits_optional_fields() {
    let server = FakeServer::json(done_create_op().to_string());
    let client = fake_client(&server);
    client.create(ENGINE, &SandboxSpec::new()).await.unwrap();
    assert_eq!(
        server.requests()[0].json(),
        json!({
            "displayName": "gadk code execution",
            "spec": {"codeExecutionEnvironment": {"codeLanguage": "LANGUAGE_PYTHON"}},
        })
    );
}

#[tokio::test]
async fn create_without_a_response_fails() {
    let server = FakeServer::json(json!({"name": OP, "done": true}).to_string());
    let client = fake_client(&server);
    let err = client
        .create(ENGINE, &SandboxSpec::new())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "operation finished without a response");
}

#[tokio::test]
async fn create_without_a_name_is_an_error() {
    for response in [json!({}), json!({"name": ""}), json!({"name": 1})] {
        let server =
            FakeServer::json(json!({"name": OP, "done": true, "response": response}).to_string());
        let client = fake_client(&server);
        let err = client
            .create(ENGINE, &SandboxSpec::new())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "operation response has no sandbox name");
    }
}

#[tokio::test]
async fn get_reads_numeric_and_string_states() {
    let server = FakeServer::sequence(vec![
        FakeResponse::json(
            json!({"name": SANDBOX, "state": 2, "expireTime": "2026-12-06T02:00:45Z"}).to_string(),
        ),
        FakeResponse::json(json!({"name": SANDBOX, "state": "STATE_TERMINATED"}).to_string()),
        FakeResponse::json(json!({"name": SANDBOX, "state": 42}).to_string()),
        FakeResponse::json(json!({"name": SANDBOX, "state": "STATE_NEW"}).to_string()),
        FakeResponse::json(json!({"name": SANDBOX}).to_string()),
    ]);
    let client = fake_client(&server);
    let running = client.get(SANDBOX).await.unwrap();
    assert_eq!(
        running,
        Sandbox::new(SANDBOX, SandboxState::Running).with_expire_time("2026-12-06T02:00:45Z")
    );
    assert_eq!(
        client.get(SANDBOX).await.unwrap().state,
        SandboxState::Terminated
    );
    assert_eq!(
        client.get(SANDBOX).await.unwrap().state,
        SandboxState::Other("42".into())
    );
    assert_eq!(
        client.get(SANDBOX).await.unwrap().state,
        SandboxState::Other("STATE_NEW".into())
    );
    assert_eq!(
        client.get(SANDBOX).await.unwrap().state,
        SandboxState::Unspecified
    );

    let get = &server.requests()[0];
    assert_eq!(get.method, "GET");
    assert_eq!(get.path, format!("/v1beta1/{SANDBOX}"));
    assert_eq!(
        get.header("x-goog-request-params"),
        "name=projects%2Fp%2Flocations%2Fus-central1%2FreasoningEngines%2F123%2FsandboxEnvironments%2F9"
    );

    assert!(SandboxState::Running.is_usable());
    assert!(SandboxState::Provisioning.is_usable());
    assert!(!SandboxState::Terminated.is_usable());
}

#[test]
fn every_numbered_state_is_read() {
    let want = [
        SandboxState::Unspecified,
        SandboxState::Provisioning,
        SandboxState::Running,
        SandboxState::Deprovisioning,
        SandboxState::Terminated,
        SandboxState::Deleted,
        SandboxState::Paused,
        SandboxState::Pausing,
        SandboxState::Resuming,
        SandboxState::Stopping,
    ];
    for (i, state) in want.iter().enumerate() {
        assert_eq!(&SandboxState::from_json(Some(&json!(i))), state);
    }
    assert_eq!(
        SandboxState::from_json(Some(&json!("STATE_PAUSING"))),
        SandboxState::Pausing
    );
    assert_eq!(
        SandboxState::from_json(Some(&json!(-1))),
        SandboxState::Other("-1".into())
    );
}

#[tokio::test]
async fn execute_sends_code_and_files_and_parses_outputs() {
    let server = FakeServer::json(RECORDED_EXECUTE);
    let client = fake_client(&server);
    let req = ExecuteRequest::new("print(1)").with_files(vec![SandboxFile::new(
        "in.txt",
        "text/plain",
        b"hello input".to_vec(),
    )]);
    let result = client.execute(SANDBOX, &req).await.unwrap();

    let request = server.last_request();
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, format!("/v1beta1/{SANDBOX}:execute"));
    assert_eq!(request.query.as_deref(), Some(ALT_QUERY));
    assert_eq!(
        request.header("x-goog-request-params"),
        "name=projects%2Fp%2Flocations%2Fus-central1%2FreasoningEngines%2F123%2FsandboxEnvironments%2F9"
    );
    assert_eq!(
        request.json(),
        json!({"inputs": [
            {"mimeType": "application/json", "data": b64("{\"code\":\"print(1)\"}")},
            {
                "mimeType": "text/plain",
                "data": "aGVsbG8gaW5wdXQ=",
                "metadata": {"attributes": {"file_name": "aW4udHh0"}},
            },
        ]})
    );

    let png = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
        .unwrap();
    let want = ExecuteResult {
        stdout: "hello out\n".into(),
        stderr: "hello err\n".into(),
        exit_status: Some(0),
        files: vec![
            SandboxFile::new("dot.png", "image/png", png),
            SandboxFile::new("out.txt", "text/plain", b"HELLO INPUT".to_vec()),
        ],
    };
    assert_eq!(result, want);
}

#[tokio::test]
async fn execute_empty_file_chunk_and_no_outputs() {
    let server = FakeServer::sequence(vec![
        FakeResponse::json(r#"{"outputs":[{"metadata":{"attributes":{"file_name":"ZS50eHQ="}}}]}"#),
        FakeResponse::json("{}"),
    ]);
    let client = fake_client(&server);
    let result = client
        .execute(SANDBOX, &ExecuteRequest::new("open('e.txt','w')"))
        .await
        .unwrap();
    assert_eq!(result.stdout, "");
    assert_eq!(
        result.files,
        vec![SandboxFile::new("e.txt", "text/plain", Vec::new())]
    );
    let empty = client
        .execute(SANDBOX, &ExecuteRequest::new("pass"))
        .await
        .unwrap();
    assert_eq!(empty, ExecuteResult::default());
}

#[tokio::test]
async fn execute_rejects_undecodable_output() {
    let server = FakeServer::sequence(vec![
        FakeResponse::json(r#"{"outputs":[{"mimeType":"application/json","data":"!!"}]}"#),
        FakeResponse::json(format!(
            r#"{{"outputs":[{{"mimeType":"application/json","data":"{}"}}]}}"#,
            b64("not json")
        )),
    ]);
    let client = fake_client(&server);
    for _ in 0..2 {
        let err = client
            .execute(SANDBOX, &ExecuteRequest::new("pass"))
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("invalid sandbox output: "),
            "{err}"
        );
    }
}

#[tokio::test]
async fn delete_waits_and_ignores_empty_response() {
    let server = FakeServer::sequence(vec![
        FakeResponse::json(json!({"name": OP}).to_string()),
        FakeResponse::json(
            json!({
                "name": OP,
                "done": true,
                "response": {"@type": "type.googleapis.com/google.protobuf.Empty"},
            })
            .to_string(),
        ),
    ]);
    let client = fake_client(&server);
    client.delete(SANDBOX).await.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, format!("/v1beta1/{SANDBOX}"));
    assert_eq!(
        requests[0].header("x-goog-request-params"),
        "name=projects%2Fp%2Flocations%2Fus-central1%2FreasoningEngines%2F123%2FsandboxEnvironments%2F9"
    );
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path, format!("/v1beta1/{OP}"));
}

#[tokio::test]
async fn api_error_keeps_status() {
    let server = FakeServer::always(FakeResponse::json_status(400, FAILED_PRECONDITION));
    let client = fake_client(&server);
    let err = client
        .execute(SANDBOX, &ExecuteRequest::new("pass"))
        .await
        .unwrap_err();
    let vertex = err.downcast_ref::<VertexError>().unwrap();
    assert_eq!(vertex.status, 400);
    assert_eq!(vertex.code.as_deref(), Some("FAILED_PRECONDITION"));
}

#[tokio::test(start_paused = true)]
async fn operation_timeout_is_reported() {
    let scripted = ScriptedClient::always(FakeResponse::json(
        json!({"name": OP, "done": false}).to_string(),
    ));
    let client = SandboxClient::new(
        "us-central1",
        SandboxOptions::default()
            .without_authentication()
            .with_http_client(scripted.clone())
            .with_operation_timeout(Duration::from_secs(5)),
    )
    .unwrap();
    let err = client
        .create(ENGINE, &SandboxSpec::new())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "sandbox operation timed out after 5 s");
    assert!(scripted.requests().len() >= 2, "the operation was polled");
    assert_eq!(
        client.delete(SANDBOX).await.unwrap_err().to_string(),
        "sandbox operation timed out after 5 s"
    );
}

#[test]
fn location_is_read_from_resource_names() {
    assert_eq!(location_of(SANDBOX), Some("us-central1"));
    assert_eq!(location_of(OP), Some("us-central1"));
    assert_eq!(location_of("bogus"), None);
    assert_eq!(location_of("projects/p"), None);
}

#[test]
fn options_debug_hides_secrets() {
    let opts = SandboxOptions::default()
        .with_endpoint("http://127.0.0.1:1")
        .with_operation_timeout(Duration::from_secs(5));
    assert_eq!(
        format!("{opts:?}"),
        "SandboxOptions { endpoint: Some(\"http://127.0.0.1:1\"), credentials: false, \
         without_authentication: false, http_client: false, env: false, \
         operation_timeout: Some(5s) }"
    );
    assert_eq!(SandboxLanguage::Python.display_name(), "Python");
    assert_eq!(SandboxLanguage::JavaScript.display_name(), "JavaScript");
}

/// A JSON output chunk with no or empty `data` yields empty output.
#[tokio::test]
async fn execute_json_chunk_without_data_is_empty() {
    let server = FakeServer::sequence(vec![
        FakeResponse::json(r#"{"outputs":[{"mimeType":"application/json"}]}"#),
        FakeResponse::json(r#"{"outputs":[{"mimeType":"application/json","data":""}]}"#),
    ]);
    let client = fake_client(&server);
    for _ in 0..2 {
        let result = client
            .execute(SANDBOX, &ExecuteRequest::new("pass"))
            .await
            .unwrap();
        assert_eq!(result, ExecuteResult::default());
    }
}
