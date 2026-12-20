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

//! Helpers shared by the integration tests.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;

use gadk_firestore::FirestoreConfig;
use gadk_firestore::fake::Fake;
use gadk_model::rest::test_util::RecordedRequest;
use gadk_platform::Platform;
use gadk_platform::env::MapEnv;
use gadk_platform::time_text;
use gadk_session::{CreateRequest, Event, GetRequest, Session, SessionError};
use gadk_session_firestore::FirestoreSessionService;
use jiff::Timestamp;
use serde_json::{Map, Value};

/// The root document every test service writes under.
pub const ROOT: &str = "projects/proj/databases/(default)/documents/envs/t";

/// The fake at `endpoint`, root `envs/t`, no credentials.
pub fn config(endpoint: String) -> FirestoreConfig {
    FirestoreConfig {
        project: "proj".into(),
        root: Some("envs/t".into()),
        endpoint: Some(endpoint),
        env: Arc::new(MapEnv(HashMap::new())),
        ..FirestoreConfig::default()
    }
}

/// A service on `fake` with `Platform::deterministic(7)`: its first `now()` is
/// 2000-01-01T00:00:07Z, each later one 1 ms more.
pub fn service(fake: &Fake) -> FirestoreSessionService {
    FirestoreSessionService::new(config(fake.server.url()))
        .unwrap()
        .with_platform(Platform::deterministic(7))
}

pub fn create_req(app: &str, user: &str, id: &str) -> CreateRequest {
    CreateRequest {
        app_name: app.into(),
        user_id: user.into(),
        session_id: Some(id.into()),
        state: None,
    }
}

pub fn get_req(app: &str, user: &str, id: &str) -> GetRequest {
    GetRequest {
        app_name: app.into(),
        user_id: user.into(),
        session_id: id.into(),
        ..GetRequest::default()
    }
}

pub fn ts(s: &str) -> Timestamp {
    time_text::parse(s).unwrap()
}

pub fn event(id: &str, at: Timestamp) -> Event {
    Event {
        id: id.into(),
        timestamp: at,
        invocation_id: "inv".into(),
        author: "user".into(),
        ..Event::default()
    }
}

pub fn map(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

/// Every request since the last call, oldest first; forgets them.
pub fn take(fake: &Fake) -> Vec<RecordedRequest> {
    std::mem::take(&mut *fake.requests.lock().unwrap())
}

/// `(operation, body)` of every request since the last call, the operation being the text after
/// the path's last `:`; forgets them.
pub fn drain(fake: &Fake) -> Vec<(String, Value)> {
    take(fake)
        .iter()
        .map(|r| {
            let op = r.path.rsplit(':').next().unwrap_or_default().to_owned();
            (op, r.json())
        })
        .collect()
}

pub fn ops(reqs: &[(String, Value)]) -> Vec<&str> {
    reqs.iter().map(|(op, _)| op.as_str()).collect()
}

pub fn count(reqs: &[(String, Value)], op: &str) -> usize {
    reqs.iter().filter(|(o, _)| o == op).count()
}

/// The stored fields of document `name`.
pub fn fields(fake: &Fake, name: &str) -> Value {
    fake.state.lock().unwrap().docs[name].0.clone()
}

/// The `state` field of document `name`, parsed.
pub fn stored_state(fake: &Fake, name: &str) -> Value {
    serde_json::from_str(fields(fake, name)["state"]["stringValue"].as_str().unwrap()).unwrap()
}

/// A session's state as one JSON object.
pub fn state(s: &dyn Session) -> Value {
    Value::Object(s.state().all().into_iter().collect())
}

/// The error of `r`; panics on `Ok`.
pub fn err<T>(r: Result<T, SessionError>) -> SessionError {
    match r {
        Ok(_) => panic!("want an error, got Ok"),
        Err(e) => e,
    }
}

/// Stores `n` event documents with empty fields under `session` (a full document name), as a
/// session its TTL removed before its events would leave them.
pub fn seed_events(fake: &Fake, session: &str, n: usize) {
    let mut st = fake.state.lock().unwrap();
    for i in 0..n {
        st.docs.insert(
            format!("{session}/events/{i:020}"),
            (Value::Object(Map::new()), 1),
        );
    }
}
