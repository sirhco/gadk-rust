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

//! The session rewind route: `POST /apps/{app_name}/users/{user_id}/sessions/{session_id}/rewind`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use gadk_artifact::{ArtifactService, InMemoryArtifactService, SaveRequest};
use gadk_genai::Part;
use gadk_server::authn::Caller;
use gadk_server::rest::controllers::SessionsApiController;
use gadk_server::rest::{PathVars, Server, ServerConfig};
use gadk_session::{CreateRequest, Event, EventActions, InMemorySessionService, SessionService};
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

type Request = http::Request<Body>;
type Response = axum::response::Response;

const APP: &str = "app";
const USER: &str = "user";
const SESSION: &str = "s";

fn request(method: Method, body: &str, caller: &str) -> Request {
    let mut req = http::Request::builder()
        .method(method)
        .uri("/")
        .body(Body::from(body.to_owned()))
        .unwrap();
    req.extensions_mut().insert(PathVars(BTreeMap::from([
        ("app_name".to_owned(), APP.to_owned()),
        ("user_id".to_owned(), USER.to_owned()),
        ("session_id".to_owned(), SESSION.to_owned()),
    ])));
    req.extensions_mut().insert(Caller {
        user_id: caller.into(),
        claims: None,
    });
    req
}

fn rewind_body(invocation_id: &str) -> String {
    json!({ "invocationId": invocation_id }).to_string()
}

async fn read(resp: Response) -> (StatusCode, String) {
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// An event of `invocation_id` setting `k` and recording `artifacts`.
fn turn(invocation_id: &str, k: i64, artifacts: &[(&str, i64)]) -> Event {
    Event {
        invocation_id: invocation_id.into(),
        author: "agent".into(),
        actions: EventActions {
            state_delta: Some(json!({ "k": k }).as_object().cloned().unwrap()),
            artifact_delta: (!artifacts.is_empty()).then(|| {
                artifacts
                    .iter()
                    .map(|(n, v)| ((*n).to_owned(), *v))
                    .collect()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn service_with(events: Vec<Event>) -> Arc<InMemorySessionService> {
    let svc = Arc::new(InMemorySessionService::new());
    let s = svc
        .create(CreateRequest {
            app_name: APP.into(),
            user_id: USER.into(),
            session_id: Some(SESSION.into()),
            state: None,
        })
        .await
        .unwrap();
    for mut ev in events {
        svc.append_event(&*s, &mut ev).await.unwrap();
    }
    svc
}

/// Artifact `a` with versions 1 (`one`) and 2 (`two`), and a session recording them in
/// invocations `inv-1` and `inv-2`.
async fn with_artifacts() -> (Arc<InMemorySessionService>, Arc<InMemoryArtifactService>) {
    let arts = Arc::new(InMemoryArtifactService::new());
    for text in ["one", "two"] {
        arts.save(SaveRequest {
            app_name: APP.into(),
            user_id: USER.into(),
            session_id: SESSION.into(),
            file_name: "a".into(),
            part: Some(Part::from_text(text)),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    let svc = service_with(vec![
        turn("inv-1", 1, &[("a", 1)]),
        turn("inv-2", 2, &[("a", 2)]),
    ])
    .await;
    (svc, arts)
}

#[tokio::test]
async fn rewind_answers_the_event_and_get_shows_the_marker() {
    let svc = service_with(vec![turn("inv-1", 1, &[]), turn("inv-2", 2, &[])]).await;
    let c = SessionsApiController::new(svc);
    let (status, body) = read(
        c.rewind_session_handler(request(Method::POST, &rewind_body("inv-2"), USER))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ev: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ev["author"], json!("user"));
    assert_eq!(ev["actions"]["rewindBeforeInvocationId"], json!("inv-2"));
    assert_eq!(ev["actions"]["stateDelta"], json!({"k": 1}));

    let (status, body) = read(c.get_session_handler(request(Method::GET, "", USER)).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let s: Value = serde_json::from_str(&body).unwrap();
    let events = s["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2]["id"], ev["id"]);
    assert_eq!(
        events[2]["actions"]["rewindBeforeInvocationId"],
        json!("inv-2")
    );
    assert_eq!(s["state"]["k"], json!(1));
}

#[tokio::test]
async fn bad_bodies_are_400() {
    let c = SessionsApiController::new(service_with(vec![turn("inv-1", 1, &[])]).await);
    for (body, want) in [
        ("{", "unexpected EOF\n"),
        ("", "invocationId is required\n"),
        ("{}", "invocationId is required\n"),
        (r#"{"invocationId":""}"#, "invocationId is required\n"),
    ] {
        let got = read(
            c.rewind_session_handler(request(Method::POST, body, USER))
                .await,
        )
        .await;
        assert_eq!(
            got,
            (StatusCode::BAD_REQUEST, want.to_owned()),
            "body {body:?}"
        );
    }
    let (status, _) = read(
        c.rewind_session_handler(request(Method::POST, "x", USER))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_missing_session_or_invocation_is_404_and_a_second_rewind_409() {
    let missing = SessionsApiController::new(Arc::new(InMemorySessionService::new()));
    let got = read(
        missing
            .rewind_session_handler(request(Method::POST, &rewind_body("inv-1"), USER))
            .await,
    )
    .await;
    assert_eq!(
        got,
        (StatusCode::NOT_FOUND, "session not found\n".to_owned())
    );

    let c = SessionsApiController::new(
        service_with(vec![turn("inv-1", 1, &[]), turn("inv-2", 2, &[])]).await,
    );
    let got = read(
        c.rewind_session_handler(request(Method::POST, &rewind_body("inv-9"), USER))
            .await,
    )
    .await;
    assert_eq!(
        got,
        (
            StatusCode::NOT_FOUND,
            "invocation inv-9 is not in the session\n".to_owned()
        )
    );
    let (status, _) = read(
        c.rewind_session_handler(request(Method::POST, &rewind_body("inv-2"), USER))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let got = read(
        c.rewind_session_handler(request(Method::POST, &rewind_body("inv-2"), USER))
            .await,
    )
    .await;
    assert_eq!(
        got,
        (
            StatusCode::CONFLICT,
            "invocation inv-2 was already rewound\n".to_owned()
        )
    );
}

#[tokio::test]
async fn a_caller_acting_as_another_user_is_refused() {
    let c = SessionsApiController::new(service_with(vec![turn("inv-1", 1, &[])]).await)
        .with_authorizer(gadk_server::authz::strict());
    let got = read(
        c.rewind_session_handler(request(Method::POST, &rewind_body("inv-1"), "mallory"))
            .await,
    )
    .await;
    assert_eq!(
        got,
        (
            StatusCode::FORBIDDEN,
            "forbidden: authz: unauthorized: caller doesn't match the provided userID\n".to_owned()
        )
    );
}

#[tokio::test]
async fn artifacts_need_the_artifact_service() {
    let (svc, arts) = with_artifacts().await;
    let without = SessionsApiController::new(svc.clone());
    let got = read(
        without
            .rewind_session_handler(request(Method::POST, &rewind_body("inv-2"), USER))
            .await,
    )
    .await;
    assert_eq!(
        got,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "artifacts changed after the rewind point but no artifact service is configured\n"
                .to_owned()
        )
    );
    let with = SessionsApiController::new(svc)
        .with_artifact_service(Some(arts as Arc<dyn ArtifactService>));
    let (status, body) = read(
        with.rewind_session_handler(request(Method::POST, &rewind_body("inv-2"), USER))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ev: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ev["actions"]["artifactDelta"], json!({"a": 3}));
}

#[tokio::test]
async fn the_server_routes_rewind_with_its_artifact_service() {
    let (svc, arts) = with_artifacts().await;
    let mut cfg = ServerConfig::new(svc);
    cfg.artifact_service = Some(arts as Arc<dyn ArtifactService>);
    let router = Server::new(cfg).unwrap().router();
    let req = http::Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/apps/{APP}/users/{USER}/sessions/{SESSION}/rewind"
        ))
        .header("Content-Type", "application/json")
        .body(Body::from(rewind_body("inv-2")))
        .unwrap();
    let (status, body) = read(router.oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ev: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ev["actions"]["rewindBeforeInvocationId"], json!("inv-2"));
    assert_eq!(ev["actions"]["artifactDelta"], json!({"a": 3}));
}
