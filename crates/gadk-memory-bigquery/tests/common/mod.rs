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

//! Helpers the service tests share: a BigQuery client on a fake `jobs.query` server, canned
//! replies, a recording embedder and a test session.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gadk_bigquery::{BigQueryClient, NoAuth};
use gadk_genai::Content;
use gadk_memory_bigquery::{EmbedError, EmbedTask, Embedder};
use gadk_model::ReqwestClient;
use gadk_model::rest::test_util::{FakeResponse, FakeServer};
use gadk_session::{Event, Session, SessionError, State, zero_time};
use serde_json::{Value, json};

/// The memory table of the wire tests.
pub const TABLE: &str = "p.d.mem";

/// A client that sends to `server` without credentials.
pub fn client(server: &FakeServer) -> BigQueryClient {
    BigQueryClient::with_parts(
        Arc::new(ReqwestClient::default()),
        Arc::new(NoAuth),
        format!("{}/bigquery/v2", server.url()),
    )
}

/// A completed `jobs.query` reply without rows (DDL, DML and scripts).
pub fn done() -> FakeResponse {
    FakeResponse::json(
        json!({
            "jobComplete": true,
            "jobReference": { "projectId": "p", "jobId": "job_1", "location": "US" }
        })
        .to_string(),
    )
}

/// A completed search reply: each row holds the cells of `event_id`, `author`, `timestamp`
/// (int64 microseconds as a string), `content` and `custom_metadata` (JSON text), `session_id`
/// and `distance`.
pub fn search_reply(rows: Vec<Vec<Value>>) -> FakeResponse {
    let total = rows.len().to_string();
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|cells| {
            let cells: Vec<Value> = cells.into_iter().map(|v| json!({ "v": v })).collect();
            json!({ "f": cells })
        })
        .collect();
    FakeResponse::json(
        json!({
            "jobComplete": true,
            "jobReference": { "projectId": "p", "jobId": "job_1", "location": "US" },
            "schema": { "fields": [
                { "name": "event_id", "type": "STRING", "mode": "NULLABLE" },
                { "name": "author", "type": "STRING", "mode": "NULLABLE" },
                { "name": "timestamp", "type": "TIMESTAMP", "mode": "NULLABLE" },
                { "name": "content", "type": "JSON", "mode": "NULLABLE" },
                { "name": "custom_metadata", "type": "JSON", "mode": "NULLABLE" },
                { "name": "session_id", "type": "STRING", "mode": "NULLABLE" },
                { "name": "distance", "type": "FLOAT", "mode": "NULLABLE" }
            ] },
            "rows": rows,
            "totalRows": total
        })
        .to_string(),
    )
}

/// The JSON bodies of every request `server` received, in order.
pub fn bodies(server: &FakeServer) -> Vec<Value> {
    server.requests().iter().map(|r| r.json()).collect()
}

/// The timestamp of the test events: `2026-01-02T03:04:05.123456Z`.
pub fn ts() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// [`ts`] as a TIMESTAMP query-parameter value.
pub const TS_PARAM: &str = "2026-01-02 03:04:05.123456+00:00";

/// An event with one text part, at [`ts`]; the role is `user` for author `user`, else `model`.
pub fn event(id: &str, author: &str, text: &str) -> Event {
    let mut e = Event {
        id: id.into(),
        author: author.into(),
        timestamp: ts(),
        ..Default::default()
    };
    let role = if author == "user" { "user" } else { "model" };
    e.response.content = Some(Content::from_text(text, role));
    e
}

/// The `structTypes` of the `@rows` parameter.
pub fn struct_types(with_embedding: bool) -> Value {
    let mut types = vec![
        json!({ "name": "app_name", "type": { "type": "STRING" } }),
        json!({ "name": "user_id", "type": { "type": "STRING" } }),
        json!({ "name": "session_id", "type": { "type": "STRING" } }),
        json!({ "name": "event_id", "type": { "type": "STRING" } }),
        json!({ "name": "author", "type": { "type": "STRING" } }),
        json!({ "name": "timestamp", "type": { "type": "TIMESTAMP" } }),
        json!({ "name": "text", "type": { "type": "STRING" } }),
        json!({ "name": "content", "type": { "type": "STRING" } }),
        json!({ "name": "custom_metadata", "type": { "type": "STRING" } }),
    ];
    if with_embedding {
        types.push(json!({
            "name": "embedding",
            "type": { "type": "ARRAY", "arrayType": { "type": "FLOAT64" } }
        }));
    }
    Value::Array(types)
}

/// An embedder that records its calls and returns `[chars, 0.5]` per text.
#[derive(Default)]
pub struct FakeEmbedder {
    calls: Mutex<Vec<(Vec<String>, EmbedTask)>>,
    fail: Option<EmbedError>,
    short: bool,
}

impl FakeEmbedder {
    /// Answers every text.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Fails every call with `error`.
    pub fn failing(error: EmbedError) -> Arc<Self> {
        Arc::new(Self {
            fail: Some(error),
            ..Self::default()
        })
    }

    /// Returns one vector fewer than texts.
    pub fn short() -> Arc<Self> {
        Arc::new(Self {
            short: true,
            ..Self::default()
        })
    }

    /// The texts and task of every call, in order.
    pub fn calls(&self) -> Vec<(Vec<String>, EmbedTask)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Embedder for FakeEmbedder {
    async fn embed(&self, texts: &[String], task: EmbedTask) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.calls.lock().unwrap().push((texts.to_vec(), task));
        if let Some(error) = &self.fail {
            return Err(error.clone());
        }
        let mut out: Vec<Vec<f32>> = texts
            .iter()
            .map(|t| vec![t.chars().count() as f32, 0.5])
            .collect();
        if self.short {
            out.pop();
        }
        Ok(out)
    }
}

struct NoState;

impl State for NoState {
    fn get(&self, _: &str) -> Result<Value, SessionError> {
        Err(SessionError::StateKeyNotExist)
    }
    fn set(&self, _: &str, _: Value) -> Result<(), SessionError> {
        Ok(())
    }
    fn all(&self) -> Vec<(String, Value)> {
        Vec::new()
    }
}

/// A session with fixed identity and events.
pub struct TestSession {
    app: String,
    user: String,
    id: String,
    events: Vec<Event>,
}

impl Session for TestSession {
    fn id(&self) -> &str {
        &self.id
    }
    fn app_name(&self) -> &str {
        &self.app
    }
    fn user_id(&self) -> &str {
        &self.user
    }
    fn state(&self) -> &dyn State {
        &NoState
    }
    fn events(&self) -> Vec<Event> {
        self.events.clone()
    }
    fn last_update_time(&self) -> DateTime<Utc> {
        zero_time()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A [`TestSession`].
pub fn session(app: &str, user: &str, id: &str, events: Vec<Event>) -> TestSession {
    TestSession {
        app: app.into(),
        user: user.into(),
        id: id.into(),
        events,
    }
}
