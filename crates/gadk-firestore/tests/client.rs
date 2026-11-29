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

//! `Client`: configuration checks, the emulator rule, headers and reply classification.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;

use gadk_firestore::{Client, FirestoreConfig, FirestoreError};
use gadk_model::rest::test_util::{FakeResponse, FakeServer, bearer_credentials};
use gadk_platform::env::MapEnv;
use http::Method;
use serde_json::json;

fn config(endpoint: Option<String>, env: &[(&str, &str)]) -> FirestoreConfig {
    FirestoreConfig {
        project: "proj".into(),
        endpoint,
        env: Arc::new(MapEnv(
            env.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<HashMap<_, _>>(),
        )),
        ..FirestoreConfig::default()
    }
}

fn rooted(root: &str) -> Result<Client, FirestoreError> {
    Client::new(&FirestoreConfig {
        root: Some(root.into()),
        ..config(Some("http://127.0.0.1:1".into()), &[])
    })
}

#[test]
fn an_empty_project_is_invalid() {
    let r = Client::new(&FirestoreConfig {
        project: String::new(),
        ..config(Some("http://127.0.0.1:1".into()), &[])
    });
    assert_eq!(
        r.err(),
        Some(FirestoreError::Invalid(
            "firestore: project is required".into()
        ))
    );
}

#[test]
fn the_root_must_be_a_document_path_of_plain_segments() {
    assert_eq!(
        rooted("envs").err(),
        Some(FirestoreError::Invalid(
            "firestore root \"envs\" must be a document path (an even number of segments)".into()
        ))
    );
    assert_eq!(
        rooted("envs/pr od").err(),
        Some(FirestoreError::Invalid(
            "firestore root \"envs/pr od\": segment \"pr od\" must match [A-Za-z0-9._-]+ and not be `.` or `..`"
                .into()
        ))
    );
    for root in [
        "envs/../x",
        "./prod",
        "envs/pr%2Fod",
        "envs/pr?od",
        "envs//prod/x",
        "envs/prød",
    ] {
        assert!(
            matches!(rooted(root), Err(FirestoreError::Invalid(_))),
            "{root}"
        );
    }
    let db = "projects/proj/databases/(default)/documents";
    for (root, want) in [
        ("envs/prod", format!("{db}/envs/prod")),
        ("/a.b/c_d-1/", format!("{db}/a.b/c_d-1")),
        ("", db.to_owned()),
    ] {
        let c = rooted(root).unwrap();
        assert_eq!((c.db(), c.root()), (db, want.as_str()), "{root}");
    }
}

#[tokio::test]
async fn requests_carry_the_user_agent_and_no_credentials_over_plain_http() {
    let server = FakeServer::json("{}");
    let c = Client::new(&FirestoreConfig {
        credentials: Some(bearer_credentials("t")),
        ..config(Some(server.url()), &[])
    })
    .unwrap();
    c.call(Method::POST, "x:commit", Some(json!({})))
        .await
        .unwrap();
    let r = server.last_request();
    assert_eq!(r.path, "/v1/x:commit");
    assert_eq!(r.header("user-agent"), gadk_platform::tracking_header());
    assert_eq!(r.header("content-type"), "application/json");
    assert_eq!(r.header("authorization"), "");
}

#[tokio::test]
async fn the_emulator_host_is_used_without_credentials() {
    let server = FakeServer::json("{}");
    let host = server.addr().to_string();
    let c = Client::new(&config(None, &[("FIRESTORE_EMULATOR_HOST", host.as_str())])).unwrap();
    c.call(Method::POST, "x:commit", None).await.unwrap();
    let r = server.last_request();
    assert_eq!(r.header("authorization"), "");
    assert_eq!(r.header("content-type"), "");
}

async fn classified(status: u16, code: &str) -> (FirestoreError, FirestoreError, String) {
    let body = json!({"error": {"code": status, "status": code, "message": "m"}}).to_string();
    let server = FakeServer::always(FakeResponse::json_status(status, body.clone()));
    let c = Client::new(&config(Some(server.url()), &[])).unwrap();
    let classified = c.call(Method::POST, "x:commit", None).await.unwrap_err();
    let raw = c
        .call_unclassified(Method::POST, "x:commit", None)
        .await
        .unwrap_err();
    (classified, raw, body)
}

#[tokio::test]
async fn non_2xx_replies_are_classified_and_keep_status_and_body() {
    for (status, code, want) in [
        (404, "NOT_FOUND", "NotFound"),
        (400, "NOT_FOUND", "NotFound"),
        (404, "OTHER", "NotFound"),
        (409, "ABORTED", "Aborted"),
        (409, "ALREADY_EXISTS", "Aborted"),
        (400, "ABORTED", "Aborted"),
        (400, "FAILED_PRECONDITION", "Aborted"),
        (403, "PERMISSION_DENIED", "Http"),
        (500, "INTERNAL", "Http"),
    ] {
        let (got, raw, body) = classified(status, code).await;
        let b = body.clone();
        let expected = match want {
            "NotFound" => FirestoreError::NotFound { status, body: b },
            "Aborted" => FirestoreError::Aborted { status, body: b },
            _ => FirestoreError::Http { status, body: b },
        };
        assert_eq!(got, expected, "{status} {code}");
        assert_eq!(
            raw,
            FirestoreError::Http { status, body },
            "{status} {code}"
        );
    }
}

#[test]
fn errors_display_their_status_and_body_or_their_message() {
    let e = |s: &str| s.to_owned();
    assert_eq!(
        FirestoreError::NotFound {
            status: 404,
            body: e("b")
        }
        .to_string(),
        "firestore: not found: HTTP 404: b"
    );
    assert_eq!(
        FirestoreError::Aborted {
            status: 409,
            body: e("b")
        }
        .to_string(),
        "firestore: aborted: HTTP 409: b"
    );
    assert_eq!(
        FirestoreError::Http {
            status: 403,
            body: e("b")
        }
        .to_string(),
        "firestore: HTTP 403: b"
    );
    assert_eq!(FirestoreError::Io(e("io")).to_string(), "io");
    assert_eq!(FirestoreError::Decode(e("dec")).to_string(), "dec");
    assert_eq!(FirestoreError::Invalid(e("inv")).to_string(), "inv");
}

#[tokio::test]
async fn a_2xx_reply_that_is_not_json_is_decode() {
    let server = FakeServer::always(FakeResponse::new(200).chunk("not json"));
    let c = Client::new(&config(Some(server.url()), &[])).unwrap();
    assert!(matches!(
        c.call(Method::POST, "x:commit", None).await,
        Err(FirestoreError::Decode(_))
    ));
}
