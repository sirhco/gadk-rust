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

//! `Authorizer::can_write_app_state`: which requests may bring `app:` state, which every user of
//! the application shares.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use futures::StreamExt as _;
use gadk_agent::{AgentConfig, SingleLoader};
use gadk_server::authn::Caller;
use gadk_server::authz::{self, Authorizer, AuthzError};
use gadk_server::rest::testutil::{authenticate_as, record};
use gadk_server::rest::{Server, ServerConfig};
use gadk_session::{
    CreateRequest, Event, GetRequest, InMemorySessionService, ListRequest, SessionService,
};
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::{Map, Value, json};

const APP: &str = "app";
/// The authenticated caller of every request.
const CALLER: &str = "mallory";
/// A session of [`CALLER`] that exists before each request.
const SESSION: &str = "existing";
const SECRET: &str = "do-not-echo-this-value";

/// A server whose agent counts its runs, and in each writes `app:from_callback` through a
/// callback's state and `app:from_agent` through an event.
struct Fixture {
    server: Server,
    sessions: Arc<InMemorySessionService>,
    runs: Arc<AtomicUsize>,
}

impl Fixture {
    async fn new(authorizer: Option<Arc<dyn Authorizer>>) -> Self {
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        let agent = gadk_agent::new_agent(AgentConfig {
            name: APP.into(),
            before_agent_callbacks: vec![Arc::new(|ctx| {
                Box::pin(async move {
                    ctx.state().set("app:from_callback", json!(1))?;
                    Ok(None)
                })
            })],
            run: Some(Arc::new(move |ctx| {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut event = Event::new(ctx.platform(), ctx.invocation_id());
                event.author = APP.into();
                event.actions.state_delta = Some(object(json!({"app:from_agent": 1})));
                futures::stream::iter([Ok(event)]).boxed()
            })),
            ..Default::default()
        })
        .unwrap();
        let sessions = Arc::new(InMemorySessionService::new());
        sessions
            .create(CreateRequest {
                app_name: APP.into(),
                user_id: CALLER.into(),
                session_id: Some(SESSION.into()),
                state: None,
            })
            .await
            .unwrap();
        let mut cfg = ServerConfig::new(sessions.clone());
        cfg.agent_loader = Some(Arc::new(SingleLoader::new(agent)));
        cfg.authenticator = Some(authenticate_as(CALLER));
        cfg.authorizer = authorizer;
        Self {
            server: Server::new(cfg).unwrap(),
            sessions,
            runs,
        }
    }

    async fn post(&self, target: &str, body: &Value) -> (StatusCode, String) {
        let req = http::Request::post(target)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        record(&self.server.router(), req).await
    }

    /// What another user's new session sees of the state of the app.
    async fn state_of_another_user(&self) -> Map<String, Value> {
        let session = self
            .sessions
            .create(CreateRequest {
                app_name: APP.into(),
                user_id: "alice".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        session.state().all().into_iter().collect()
    }

    /// The IDs of the caller's sessions, with the number of events and the state of each.
    async fn stored(&self) -> Vec<(String, usize, Map<String, Value>)> {
        let listed = self
            .sessions
            .list(ListRequest {
                app_name: APP.into(),
                user_id: CALLER.into(),
            })
            .await
            .unwrap();
        let mut out = Vec::new();
        for s in listed {
            let s = self
                .sessions
                .get(GetRequest {
                    app_name: APP.into(),
                    user_id: CALLER.into(),
                    session_id: s.id().into(),
                    ..Default::default()
                })
                .await
                .unwrap();
            let state = s.state().all().into_iter().collect();
            out.push((s.id().to_owned(), s.events().len(), state));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

fn object(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

/// Every request of the REST API that stores the state it brings: its name, target and body, with
/// `state` as that state.
fn requests(state: &Value) -> Vec<(&'static str, String, Value)> {
    let sessions = format!("/apps/{APP}/users/{CALLER}/sessions");
    let run = json!({
        "appName": APP, "userId": CALLER, "sessionId": SESSION,
        "newMessage": {"role": "user", "parts": [{"text": "hi"}]},
        "stateDelta": state,
    });
    let events = json!({"events": [
        {"author": "user", "actions": {"stateDelta": {"harmless": 1}}},
        {"author": APP, "actions": {"stateDelta": state}},
    ]});
    vec![
        ("create", sessions.clone(), json!({"state": state})),
        (
            "create with ID",
            format!("{sessions}/new"),
            json!({"state": state}),
        ),
        ("create with events", sessions, events),
        ("run", "/run".into(), run.clone()),
        ("run_sse", "/run_sse".into(), run),
    ]
}

#[tokio::test]
async fn strict_refuses_app_state_and_stores_nothing() {
    let state = json!({"app:policy": SECRET, "app:\n": SECRET, "user:u": 1, "plain": 1});
    for (name, target, body) in requests(&state) {
        let f = Fixture::new(Some(authz::strict())).await;
        let before = f.stored().await;
        let (status, text) = f.post(&target, &body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {text}");
        assert_eq!(
            text,
            "forbidden: authz: unauthorized: caller may not write app state; \
             remove the state keys [\"app:\\n\" \"app:policy\"]\n",
            "{name}"
        );
        assert_eq!(f.stored().await, before, "{name}");
        assert_eq!(f.state_of_another_user().await, Map::new(), "{name}");
        assert_eq!(f.runs.load(Ordering::SeqCst), 0, "{name}");
    }
}

/// The key decides, not its value, and JSON escapes in it change nothing.
#[tokio::test]
async fn strict_refuses_app_keys_however_they_are_sent() {
    let f = Fixture::new(Some(authz::strict())).await;
    let target = format!("/apps/{APP}/users/{CALLER}/sessions");
    for state in [
        r#"{"app:policy":null}"#,
        r#"{"app:":1}"#,
        r#"{"app:user:x":1}"#,
        r#"{"\u0061pp\u003apolicy":1}"#,
        r#"{"plain":1,"app:policy":1}"#,
    ] {
        let body = format!(r#"{{"state":{state}}}"#);
        let req = http::Request::post(&target)
            .body(Body::from(body.clone()))
            .unwrap();
        let (status, text) = record(&f.server.router(), req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}: {text}");
    }
    assert_eq!(f.stored().await.len(), 1);
}

/// Only the exact prefix `app:` writes app state, so keys that merely look like it are allowed:
/// they stay in the session.
#[tokio::test]
async fn keys_that_look_like_app_keys_stay_in_the_session() {
    let state = json!({"App:policy": 1, "APP:policy": 1, " app:policy": 1, "app :policy": 1, "app": 1, "session:app:policy": 1});
    for (name, target, body) in requests(&state) {
        let f = Fixture::new(Some(authz::strict())).await;
        let (status, text) = f.post(&target, &body).await;
        assert_eq!(status, StatusCode::OK, "{name}: {text}");
        let mut seen = f.state_of_another_user().await;
        // The agent's own.
        seen.retain(|k, _| !k.starts_with("app:from_"));
        assert_eq!(seen, Map::new(), "{name}");
    }
}

#[tokio::test]
async fn strict_allows_user_and_session_state_of_the_caller() {
    let state = json!({"user:u": "mine", "temp:t": 1, "plain": "p"});
    for (name, target, body) in requests(&state) {
        let f = Fixture::new(Some(authz::strict())).await;
        let (status, text) = f.post(&target, &body).await;
        assert_eq!(status, StatusCode::OK, "{name}: {text}");
        let stored = f.stored().await;
        assert!(
            stored
                .iter()
                .any(|(_, _, s)| s.get("user:u") == Some(&json!("mine"))
                    && s.get("plain") == Some(&json!("p"))),
            "{name}: {stored:?}"
        );
        assert_eq!(
            f.state_of_another_user().await.get("user:u"),
            None,
            "{name}"
        );
    }
}

/// The state that the agent itself writes, in callbacks and events, is not the caller's.
#[tokio::test]
async fn strict_leaves_the_agents_own_app_state_alone() {
    for (name, target, body) in requests(&json!({"plain": 1})) {
        if !name.starts_with("run") {
            continue;
        }
        let f = Fixture::new(Some(authz::strict())).await;
        let (status, text) = f.post(&target, &body).await;
        assert_eq!(status, StatusCode::OK, "{name}: {text}");
        assert_eq!(f.runs.load(Ordering::SeqCst), 1, "{name}");
        assert_eq!(
            f.state_of_another_user().await,
            object(json!({"app:from_callback": 1, "app:from_agent": 1})),
            "{name}"
        );
    }
}

/// An authorizer written before `can_write_app_state` existed.
struct OnlyUsers;

impl Authorizer for OnlyUsers {
    fn can_act_as_user(&self, _: Option<&Caller>, _: &str) -> Result<(), AuthzError> {
        Ok(())
    }
}

#[tokio::test]
async fn other_authorizers_allow_app_state_as_before() {
    let authorizers: [(&str, Option<Arc<dyn Authorizer>>); 3] = [
        ("none", None),
        ("noop", Some(authz::noop())),
        ("without the method", Some(Arc::new(OnlyUsers))),
    ];
    for (which, authorizer) in authorizers {
        for (name, target, body) in requests(&json!({"app:policy": "p"})) {
            let f = Fixture::new(authorizer.clone()).await;
            let (status, text) = f.post(&target, &body).await;
            assert_eq!(status, StatusCode::OK, "{which}, {name}: {text}");
            assert_eq!(
                f.state_of_another_user().await.get("app:policy"),
                Some(&json!("p")),
                "{which}, {name}"
            );
        }
    }
}

/// Lets one caller write the state of one app.
struct Operator;

impl Authorizer for Operator {
    fn can_act_as_user(&self, _: Option<&Caller>, _: &str) -> Result<(), AuthzError> {
        Ok(())
    }

    fn can_write_app_state(
        &self,
        caller: Option<&Caller>,
        app_name: &str,
    ) -> Result<(), AuthzError> {
        if caller.is_some_and(|c| c.user_id == CALLER) && app_name == APP {
            return Ok(());
        }
        Err(AuthzError(None))
    }
}

#[tokio::test]
async fn an_authorizer_decides_by_caller_and_app() {
    let f = Fixture::new(Some(Arc::new(Operator))).await;
    for (name, target, body) in requests(&json!({"app:policy": "p"})) {
        let (status, text) = f.post(&target, &body).await;
        assert_eq!(status, StatusCode::OK, "{name}: {text}");
    }
    let mut run = requests(&json!({"app:policy": "p"})).remove(3).2;
    run["appName"] = json!("other");
    for (target, body) in [
        (
            format!("/apps/other/users/{CALLER}/sessions"),
            json!({"state": {"app:policy": "p"}}),
        ),
        ("/run".to_owned(), run.clone()),
        ("/run_sse".to_owned(), run),
    ] {
        let (status, text) = f.post(&target, &body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{target}");
        assert_eq!(
            text,
            "forbidden: authz: unauthorized; remove the state keys [\"app:policy\"]\n"
        );
    }
}

/// PATCH never writes app state: it refuses a changed key for every authorizer, and ignores one
/// that repeats the stored value, which the web UI sends when it renames a session.
#[tokio::test]
async fn patch_is_as_before() {
    for authorizer in [authz::strict(), authz::noop()] {
        let f = Fixture::new(Some(authorizer)).await;
        f.sessions
            .create(CreateRequest {
                app_name: APP.into(),
                user_id: "alice".into(),
                state: Some(object(json!({"app:policy": "p"}))),
                ..Default::default()
            })
            .await
            .unwrap();
        for (value, want) in [("p", StatusCode::OK), ("q", StatusCode::BAD_REQUEST)] {
            let body = json!({"stateDelta": {"app:policy": value, "title": "t"}});
            let req =
                http::Request::patch(format!("/apps/{APP}/users/{CALLER}/sessions/{SESSION}"))
                    .body(Body::from(body.to_string()))
                    .unwrap();
            let (status, text) = record(&f.server.router(), req).await;
            assert_eq!(status, want, "{value}: {text}");
        }
        assert_eq!(
            f.state_of_another_user().await.get("app:policy"),
            Some(&json!("p"))
        );
    }
}
