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

//! `BigQueryMemoryService` search and session ingest on a fake `jobs.query` server: the SQL and
//! parameters in both embedding modes, result decoding, empty queries and errors.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use gadk_genai::{Content, Part};
use gadk_memory::{
    AddEventsRequest, MemoryEntry, MemoryError, MemoryService, SearchRequest, add_events_to_memory,
};
use gadk_memory_bigquery::{
    BigQueryMemoryConfig, BigQueryMemoryService, EmbedError, EmbedTask, Embedder, EmbeddingSource,
};
use gadk_model::rest::test_util::FakeServer;
use gadk_session::Event;
use serde_json::{Map, Value, json};

use common::{FakeEmbedder, TABLE, bodies, client, done, event, search_reply, session, ts};

const SEARCH_SQL: &str = "SELECT base.event_id, base.author, base.timestamp, base.content, base.custom_metadata, base.session_id, distance
FROM VECTOR_SEARCH(
  (SELECT * FROM `p.d.mem` WHERE app_name = @app AND user_id = @user),
  'embedding',
  (SELECT @qv AS embedding),
  'embedding',
  top_k => 10,
  distance_type => 'COSINE'
)
ORDER BY distance";

const SEARCH_MAX_SQL: &str = "SELECT base.event_id, base.author, base.timestamp, base.content, base.custom_metadata, base.session_id, distance
FROM VECTOR_SEARCH(
  (SELECT * FROM `p.d.mem` WHERE app_name = @app AND user_id = @user),
  'embedding',
  (SELECT @qv AS embedding),
  'embedding',
  top_k => 10,
  distance_type => 'COSINE'
)
WHERE distance <= @max
ORDER BY distance";

const MODEL_SEARCH_SQL: &str = "CREATE TEMP TABLE _q AS
SELECT * FROM ML.GENERATE_EMBEDDING(
  MODEL `p.d.embed`,
  (SELECT @query AS content),
  STRUCT('RETRIEVAL_QUERY' AS task_type, 256 AS output_dimensionality)
);
IF EXISTS (SELECT 1 FROM _q WHERE ml_generate_embedding_status != '') THEN
  RAISE USING MESSAGE = (SELECT CONCAT('embedding failed: ', ml_generate_embedding_status) FROM _q WHERE ml_generate_embedding_status != '' LIMIT 1);
END IF;
SELECT base.event_id, base.author, base.timestamp, base.content, base.custom_metadata, base.session_id, distance
FROM VECTOR_SEARCH(
  (SELECT * FROM `p.d.mem` WHERE app_name = @app AND user_id = @user),
  'embedding',
  (SELECT ml_generate_embedding_result AS embedding FROM _q),
  'embedding',
  top_k => 3,
  distance_type => 'COSINE'
)
ORDER BY distance;";

fn embedder_service(
    server: &FakeServer,
    embedder: &Arc<FakeEmbedder>,
    max_distance: Option<f64>,
) -> BigQueryMemoryService {
    let mut config = BigQueryMemoryConfig::new(TABLE, EmbeddingSource::Embedder(embedder.clone()))
        .with_client(client(server));
    if let Some(max) = max_distance {
        config = config.with_max_distance(max);
    }
    BigQueryMemoryService::new(config).unwrap()
}

fn search(query: &str) -> SearchRequest {
    SearchRequest {
        query: query.into(),
        user_id: "u1".into(),
        app_name: "app".into(),
    }
}

fn scope_params() -> Vec<Value> {
    vec![
        json!({ "name": "app", "parameterType": { "type": "STRING" }, "parameterValue": { "value": "app" } }),
        json!({ "name": "user", "parameterType": { "type": "STRING" }, "parameterValue": { "value": "u1" } }),
    ]
}

/// `[6, 0.5]`: the fake embedder's vector of `temple`.
fn temple_vector() -> Value {
    json!({
        "name": "qv",
        "parameterType": { "type": "ARRAY", "arrayType": { "type": "FLOAT64" } },
        "parameterValue": { "arrayValues": [{ "value": "6" }, { "value": "0.5" }] }
    })
}

fn hello() -> Content {
    Content::from_text("hello", "user")
}

/// The cells of one search result row.
fn reply_row(event_id: &str, session_id: &str, distance: &str, metadata: &str) -> Vec<Value> {
    vec![
        json!(event_id),
        json!("user"),
        json!(gadk_platform::time_unix::micros(ts()).to_string()),
        json!(serde_json::to_string(&hello()).unwrap()),
        json!(metadata),
        json!(session_id),
        json!(distance),
    ]
}

fn entry(event_id: &str, custom_metadata: Value) -> MemoryEntry {
    MemoryEntry {
        id: event_id.into(),
        content: Some(hello()),
        author: "user".into(),
        timestamp: Some(ts()),
        custom_metadata: custom_metadata.as_object().unwrap().clone(),
    }
}

#[tokio::test]
async fn embedder_search_sends_the_query_vector_and_decodes_entries() {
    let server = FakeServer::always(search_reply(vec![
        reply_row("e1", "s1", "0.125", "{\"k\":\"v\",\"distance\":9}"),
        reply_row("e2", "s2", "0.5", "{}"),
    ]));
    let embedder = FakeEmbedder::new();
    let found = embedder_service(&server, &embedder, None)
        .search_memory(search("temple"))
        .await
        .unwrap();

    assert_eq!(
        embedder.calls(),
        vec![(vec!["temple".to_owned()], EmbedTask::Query)]
    );
    let body = &bodies(&server)[0];
    assert_eq!(body["query"], SEARCH_SQL);
    assert_eq!(body["maxResults"], 10);
    let mut params = scope_params();
    params.push(temple_vector());
    assert_eq!(body["queryParameters"], Value::Array(params));
    assert_eq!(
        found.memories,
        vec![
            entry(
                "e1",
                json!({ "k": "v", "session_id": "s1", "distance": 0.125 })
            ),
            entry("e2", json!({ "session_id": "s2", "distance": 0.5 })),
        ]
    );
}

#[tokio::test]
async fn max_distance_filters_with_a_parameter() {
    let server = FakeServer::always(search_reply(Vec::new()));
    let found = embedder_service(&server, &FakeEmbedder::new(), Some(0.4))
        .search_memory(search("temple"))
        .await
        .unwrap();
    assert!(found.memories.is_empty());
    let body = &bodies(&server)[0];
    assert_eq!(body["query"], SEARCH_MAX_SQL);
    let mut params = scope_params();
    params.push(temple_vector());
    params.push(json!({
        "name": "max",
        "parameterType": { "type": "FLOAT64" },
        "parameterValue": { "value": "0.4" }
    }));
    assert_eq!(body["queryParameters"], Value::Array(params));
}

#[tokio::test]
async fn model_search_embeds_the_query_in_the_script() {
    let server = FakeServer::always(search_reply(vec![reply_row("e1", "s1", "0.25", "{}")]));
    let svc = BigQueryMemoryService::new(
        BigQueryMemoryConfig::new(TABLE, EmbeddingSource::BigQueryModel("p.d.embed".into()))
            .with_client(client(&server))
            .with_top_k(3)
            .with_output_dimensionality(256),
    )
    .unwrap();
    let found = svc.search_memory(search("temple")).await.unwrap();
    let body = &bodies(&server)[0];
    assert_eq!(body["query"], MODEL_SEARCH_SQL);
    assert_eq!(body["maxResults"], 3);
    let mut params = scope_params();
    params.push(json!({
        "name": "query",
        "parameterType": { "type": "STRING" },
        "parameterValue": { "value": "temple" }
    }));
    assert_eq!(body["queryParameters"], Value::Array(params));
    assert_eq!(
        found.memories,
        vec![entry("e1", json!({ "session_id": "s1", "distance": 0.25 }))]
    );
}

#[tokio::test]
async fn an_empty_query_sends_nothing() {
    let server = FakeServer::always(search_reply(Vec::new()));
    let embedder = FakeEmbedder::new();
    let found = embedder_service(&server, &embedder, None)
        .search_memory(search(""))
        .await
        .unwrap();
    assert!(found.memories.is_empty());
    assert_eq!(server.hits(), 0);
    assert!(embedder.calls().is_empty());
}

#[tokio::test]
async fn search_requires_app_and_user() {
    let server = FakeServer::always(search_reply(Vec::new()));
    let svc = embedder_service(&server, &FakeEmbedder::new(), None);
    for query in ["temple", ""] {
        let req = SearchRequest {
            app_name: String::new(),
            ..search(query)
        };
        let err = svc.search_memory(req).await.unwrap_err();
        assert!(matches!(err, MemoryError::InvalidRequest(_)), "{err}");
    }
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn an_embedder_without_a_query_vector_is_a_count_error() {
    let server = FakeServer::always(search_reply(Vec::new()));
    let err = embedder_service(&server, &FakeEmbedder::short(), None)
        .search_memory(search("temple"))
        .await
        .unwrap_err();
    assert!(matches!(err, MemoryError::Backend(_)), "{err}");
    assert_eq!(
        err.to_string(),
        "embedding returned 0 vector(s) for 1 text(s)"
    );
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn add_session_to_memory_numbers_events_on_the_whole_session() {
    let server = FakeServer::always(done());
    let svc = embedder_service(&server, &FakeEmbedder::new(), None);
    let thought = Part {
        thought: true,
        ..Part::from_text("thinking")
    };
    let mut thinking = Event::default();
    thinking.response.content = Some(Content::from_parts(vec![thought], "model"));
    let s = session(
        "app",
        "u1",
        "s9",
        vec![
            event("", "user", "one"),
            thinking,
            event("", "model", "two"),
        ],
    );
    svc.add_session_to_memory(&s).await.unwrap();
    let rows = bodies(&server)[0]["queryParameters"][0]["parameterValue"]["arrayValues"].clone();
    let ids: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["structValues"]["event_id"]["value"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["s9:0", "s9:2"]);
    assert_eq!(
        rows[0]["structValues"]["session_id"],
        json!({ "value": "s9" })
    );
    assert_eq!(
        rows[0]["structValues"]["custom_metadata"],
        json!({ "value": "{}" })
    );
}

#[tokio::test]
async fn the_event_adder_is_reachable_through_the_memory_service() {
    let server = FakeServer::always(done());
    let svc = embedder_service(&server, &FakeEmbedder::new(), None);
    assert!(svc.as_event_adder().is_some());
    add_events_to_memory(
        &svc,
        AddEventsRequest {
            app_name: "app".into(),
            user_id: "u1".into(),
            session_id: "s1".into(),
            events: vec![event("e1", "user", "hello")],
            custom_metadata: Map::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(server.hits(), 1);
}

/// An embedder that returns `vector` for every text.
struct FixedEmbedder(Vec<f32>);

#[async_trait]
impl Embedder for FixedEmbedder {
    async fn embed(&self, texts: &[String], _: EmbedTask) -> Result<Vec<Vec<f32>>, EmbedError> {
        Ok(texts.iter().map(|_| self.0.clone()).collect())
    }
}

#[tokio::test]
async fn an_empty_or_non_finite_query_vector_is_rejected_before_sending() {
    for (vector, message) in [
        (Vec::new(), "embedding response: vector 0 is empty"),
        (
            vec![0.5, f32::NAN],
            "embedding response: vector 0 has a non-finite value",
        ),
        (
            vec![f32::INFINITY],
            "embedding response: vector 0 has a non-finite value",
        ),
    ] {
        let server = FakeServer::always(search_reply(Vec::new()));
        let svc = BigQueryMemoryService::new(
            BigQueryMemoryConfig::new(
                TABLE,
                EmbeddingSource::Embedder(Arc::new(FixedEmbedder(vector))),
            )
            .with_client(client(&server)),
        )
        .unwrap();
        let err = svc.search_memory(search("temple")).await.unwrap_err();
        assert!(matches!(err, MemoryError::Backend(_)), "{err}");
        assert_eq!(err.to_string(), message);
        assert_eq!(server.hits(), 0);
    }
}
