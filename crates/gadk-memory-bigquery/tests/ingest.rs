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

//! `BigQueryMemoryService` ingest on a fake `jobs.query` server: construction, `ensure_table`,
//! `add_events` in both embedding modes, statement splitting, validation and error texts.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use gadk_genai::{Content, Part};
use gadk_memory::{AddEventsRequest, EventAdder, MemoryError};
use gadk_memory_bigquery::{
    BigQueryMemoryConfig, BigQueryMemoryService, EmbedError, EmbedTask, Embedder, EmbeddingSource,
};
use gadk_model::rest::test_util::{FakeResponse, FakeServer};
use gadk_session::Event;
use serde_json::{Map, Value, json};

use common::{FakeEmbedder, TABLE, TS_PARAM, bodies, client, done, event, struct_types};

const CREATE_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS `p.d.mem` (
  app_name STRING NOT NULL,
  user_id STRING NOT NULL,
  session_id STRING,
  event_id STRING NOT NULL,
  author STRING,
  timestamp TIMESTAMP,
  text STRING NOT NULL,
  content JSON,
  custom_metadata JSON,
  embedding ARRAY<FLOAT64>
)
CLUSTER BY app_name, user_id";

const MERGE_ROWS_SQL: &str = "MERGE `p.d.mem` AS T
USING (SELECT * FROM UNNEST(@rows)) AS S
ON T.app_name = S.app_name AND T.user_id = S.user_id AND T.event_id = S.event_id
WHEN NOT MATCHED THEN
  INSERT (app_name, user_id, session_id, event_id, author, timestamp, text, content, custom_metadata, embedding)
  VALUES (S.app_name, S.user_id, S.session_id, S.event_id, S.author, S.timestamp, S.text, PARSE_JSON(S.content, wide_number_mode => 'round'), PARSE_JSON(S.custom_metadata, wide_number_mode => 'round'), S.embedding)";

fn embedder_service(server: &FakeServer, embedder: &Arc<FakeEmbedder>) -> BigQueryMemoryService {
    BigQueryMemoryService::new(
        BigQueryMemoryConfig::new(TABLE, EmbeddingSource::Embedder(embedder.clone()))
            .with_client(client(server))
            .with_location("US"),
    )
    .unwrap()
}

fn model_service(server: &FakeServer) -> BigQueryMemoryService {
    BigQueryMemoryService::new(
        BigQueryMemoryConfig::new(TABLE, EmbeddingSource::BigQueryModel("p.d.embed".into()))
            .with_client(client(server))
            .with_location("US")
            .with_output_dimensionality(256),
    )
    .unwrap()
}

fn request(events: Vec<Event>) -> AddEventsRequest {
    AddEventsRequest {
        app_name: "app".into(),
        user_id: "u1".into(),
        session_id: "s1".into(),
        events,
        custom_metadata: Map::new(),
    }
}

fn meta(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

/// The number of rows in the `@rows` parameter of each request.
fn rows_per_request(server: &FakeServer) -> Vec<usize> {
    bodies(server)
        .iter()
        .map(|b| {
            b["queryParameters"][0]["parameterValue"]["arrayValues"]
                .as_array()
                .unwrap()
                .len()
        })
        .collect()
}

#[tokio::test]
async fn ensure_table_runs_one_create_table() {
    let server = FakeServer::always(done());
    embedder_service(&server, &FakeEmbedder::new())
        .ensure_table()
        .await
        .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/bigquery/v2/projects/p/queries");
    let body = requests[0].json();
    assert_eq!(body["query"], CREATE_TABLE_SQL);
    assert_eq!(body["location"], "US");
    assert!(body.get("queryParameters").is_none());
}

#[tokio::test]
async fn add_events_embeds_documents_and_merges_rows() {
    let server = FakeServer::always(done());
    let embedder = FakeEmbedder::new();
    let svc = embedder_service(&server, &embedder);
    let mut e = event("e1", "user", "hello");
    e.response.custom_metadata = meta(json!({ "k": "event" }));
    let mut req = request(vec![e]);
    req.custom_metadata = meta(json!({ "k": "req", "r": "req" }));
    svc.add_events(req).await.unwrap();

    assert_eq!(
        embedder.calls(),
        vec![(vec!["hello".to_owned()], EmbedTask::Document)]
    );
    let body = &bodies(&server)[0];
    assert_eq!(body["query"], MERGE_ROWS_SQL);
    assert_eq!(body["parameterMode"], "NAMED");
    let content = serde_json::to_string(&Content::from_text("hello", "user")).unwrap();
    assert_eq!(
        body["queryParameters"],
        json!([{
            "name": "rows",
            "parameterType": {
                "type": "ARRAY",
                "arrayType": { "type": "STRUCT", "structTypes": struct_types(true) }
            },
            "parameterValue": { "arrayValues": [{ "structValues": {
                "app_name": { "value": "app" },
                "user_id": { "value": "u1" },
                "session_id": { "value": "s1" },
                "event_id": { "value": "e1" },
                "author": { "value": "user" },
                "timestamp": { "value": TS_PARAM },
                "text": { "value": "hello" },
                "content": { "value": content },
                "custom_metadata": { "value": json!({ "k": "event", "r": "req" }).to_string() },
                "embedding": { "arrayValues": [{ "value": "5" }, { "value": "0.5" }] }
            } }] }
        }])
    );
}

#[tokio::test]
async fn model_mode_runs_the_embedding_script_without_vectors() {
    let server = FakeServer::always(done());
    model_service(&server)
        .add_events(request(vec![event("e1", "user", "hello")]))
        .await
        .unwrap();
    let body = &bodies(&server)[0];
    let sql = body["query"].as_str().unwrap();
    assert!(
        sql.starts_with(
            "CREATE TEMP TABLE _emb AS\nSELECT * FROM ML.GENERATE_EMBEDDING(\n  MODEL `p.d.embed`,\n"
        ),
        "{sql}"
    );
    assert!(
        sql.contains("STRUCT('RETRIEVAL_DOCUMENT' AS task_type, 256 AS output_dimensionality)"),
        "{sql}"
    );
    assert!(
        sql.contains("RAISE USING MESSAGE = (SELECT CONCAT('embedding failed: '"),
        "{sql}"
    );
    assert!(sql.contains("MERGE `p.d.mem` AS T\nUSING (SELECT app_name, user_id, session_id, event_id, author, timestamp, text, content_json AS content, custom_metadata, ml_generate_embedding_result AS embedding FROM _emb) AS S"), "{sql}");
    let param = &body["queryParameters"][0];
    assert_eq!(
        param["parameterType"]["arrayType"]["structTypes"],
        struct_types(false)
    );
    let fields = &param["parameterValue"]["arrayValues"][0]["structValues"];
    assert_eq!(fields["text"], json!({ "value": "hello" }));
    assert!(fields.get("embedding").is_none());
}

#[tokio::test]
async fn statements_carry_at_most_500_rows() {
    let server = FakeServer::always(done());
    let embedder = FakeEmbedder::new();
    let svc = embedder_service(&server, &embedder);
    let events = (0..501)
        .map(|i| event(&format!("e{i}"), "user", "hi"))
        .collect();
    svc.add_events(request(events)).await.unwrap();
    let calls = embedder.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0.len(), 501);
    assert_eq!(rows_per_request(&server), [500, 1]);
}

#[tokio::test]
async fn max_rows_per_statement_sets_the_row_cap() {
    let server = FakeServer::always(done());
    let svc = BigQueryMemoryService::new(
        BigQueryMemoryConfig::new(TABLE, EmbeddingSource::Embedder(FakeEmbedder::new()))
            .with_client(client(&server))
            .with_max_rows_per_statement(2),
    )
    .unwrap();
    let events = (0..5)
        .map(|i| event(&format!("e{i}"), "user", "hi"))
        .collect();
    svc.add_events(request(events)).await.unwrap();
    assert_eq!(rows_per_request(&server), [2, 2, 1]);
}

#[tokio::test]
async fn statements_carry_at_most_8_mib_of_rows() {
    let server = FakeServer::always(done());
    let text = "a".repeat(1 << 20);
    let events = (0..5)
        .map(|i| event(&format!("e{i}"), "user", &text))
        .collect();
    model_service(&server)
        .add_events(request(events))
        .await
        .unwrap();
    assert_eq!(rows_per_request(&server), [3, 2]);
}

#[tokio::test]
async fn events_without_text_send_nothing() {
    let server = FakeServer::always(done());
    let embedder = FakeEmbedder::new();
    let thought = Part {
        thought: true,
        ..Part::from_text("thinking")
    };
    let mut thinking = Event::default();
    thinking.response.content = Some(Content::from_parts(vec![thought], "model"));
    embedder_service(&server, &embedder)
        .add_events(request(vec![thinking, Event::default()]))
        .await
        .unwrap();
    assert_eq!(server.hits(), 0);
    assert!(embedder.calls().is_empty());
}

#[tokio::test]
async fn app_and_user_are_required() {
    let server = FakeServer::always(done());
    let svc = embedder_service(&server, &FakeEmbedder::new());
    for (app, user) in [("", "u1"), ("app", "")] {
        let mut req = request(vec![event("e1", "user", "hello")]);
        req.app_name = app.into();
        req.user_id = user.into();
        let err = svc.add_events(req).await.unwrap_err();
        assert!(matches!(err, MemoryError::InvalidRequest(_)), "{err}");
        assert_eq!(
            err.to_string(),
            format!("BigQuery memory: app name {app:?} and user id {user:?} must be non-empty")
        );
    }
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn invalid_configs_are_rejected_by_new() {
    let invalid = |config: BigQueryMemoryConfig| match BigQueryMemoryService::new(config) {
        Err(MemoryError::InvalidRequest(message)) => message,
        other => panic!("unexpected {other:?}"),
    };
    let embedder = || EmbeddingSource::Embedder(FakeEmbedder::new());
    assert_eq!(
        invalid(BigQueryMemoryConfig::new("d.mem", embedder())),
        "invalid BigQuery memory table \"d.mem\": expected project.dataset.table"
    );
    assert_eq!(
        invalid(BigQueryMemoryConfig::new(
            TABLE,
            EmbeddingSource::BigQueryModel("embed".into())
        )),
        "invalid BigQuery embedding model \"embed\": expected project.dataset.model"
    );
    assert_eq!(
        invalid(BigQueryMemoryConfig::new(TABLE, embedder()).with_top_k(0)),
        "BigQuery memory top_k must be at least 1"
    );
}

#[tokio::test]
async fn jobs_run_in_the_compute_project_with_labels() {
    let server = FakeServer::always(done());
    let svc = BigQueryMemoryService::new(
        BigQueryMemoryConfig::new(TABLE, EmbeddingSource::Embedder(FakeEmbedder::new()))
            .with_client(client(&server))
            .with_compute_project("billing-proj")
            .with_labels(BTreeMap::from([("team".to_owned(), "memory".to_owned())])),
    )
    .unwrap();
    svc.ensure_table().await.unwrap();
    let req = server.requests().remove(0);
    assert_eq!(req.path, "/bigquery/v2/projects/billing-proj/queries");
    assert_eq!(req.json()["labels"], json!({ "team": "memory" }));
    assert!(req.json().get("location").is_none());
}

#[tokio::test]
async fn a_bigquery_error_keeps_its_status_and_message() {
    let server = FakeServer::always(FakeResponse::json_status(
        404,
        json!({ "error": {
            "code": 404,
            "message": "Not found: Dataset p:d was not found in location US",
            "errors": [{ "reason": "notFound" }]
        } })
        .to_string(),
    ));
    let err = embedder_service(&server, &FakeEmbedder::new())
        .ensure_table()
        .await
        .unwrap_err();
    assert!(matches!(err, MemoryError::Backend(_)), "{err}");
    assert_eq!(
        err.to_string(),
        "BigQuery: HTTP 404: Not found: Dataset p:d was not found in location US"
    );
}

#[tokio::test]
async fn an_embedder_error_keeps_its_status_and_body() {
    let server = FakeServer::always(done());
    let embedder = FakeEmbedder::failing(EmbedError::Http {
        status: 403,
        body: "{\"error\":{\"code\":403}}".into(),
    });
    let err = embedder_service(&server, &embedder)
        .add_events(request(vec![event("e1", "user", "hello")]))
        .await
        .unwrap_err();
    assert!(matches!(err, MemoryError::Backend(_)), "{err}");
    assert_eq!(
        err.to_string(),
        "embedding request failed: HTTP 403: {\"error\":{\"code\":403}}"
    );
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn an_embedder_returning_too_few_vectors_is_a_count_error() {
    let server = FakeServer::always(done());
    let err = embedder_service(&server, &FakeEmbedder::short())
        .add_events(request(vec![
            event("e1", "user", "one"),
            event("e2", "user", "two"),
        ]))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "embedding returned 1 vector(s) for 2 text(s)"
    );
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn a_failed_embedding_row_surfaces_the_raise_message() {
    let message = "embedding failed: A retryable error occurred: RESOURCE_EXHAUSTED at [6:3]";
    let server = FakeServer::always(FakeResponse::json_status(
        400,
        json!({ "error": { "code": 400, "message": message, "errors": [{ "reason": "invalidQuery" }] } })
            .to_string(),
    ));
    let err = model_service(&server)
        .add_events(request(vec![event("e1", "user", "hello")]))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), format!("BigQuery: HTTP 400: {message}"));
}

#[tokio::test]
async fn a_failed_job_surfaces_its_error_result() {
    let server = FakeServer::always(FakeResponse::json(
        json!({
            "jobComplete": true,
            "jobReference": { "projectId": "p", "jobId": "job_1", "location": "US" },
            "status": { "errorResult": { "reason": "invalidQuery", "message": "embedding failed: quota" } }
        })
        .to_string(),
    ));
    let err = model_service(&server)
        .add_events(request(vec![event("e1", "user", "hello")]))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "BigQuery job failed: embedding failed: quota"
    );
}

/// An embedder that returns `second` for the second text and `[0.5, 0.25]` for the others.
struct SecondVector(Vec<f32>);

#[async_trait::async_trait]
impl Embedder for SecondVector {
    async fn embed(&self, texts: &[String], _: EmbedTask) -> Result<Vec<Vec<f32>>, EmbedError> {
        Ok(texts
            .iter()
            .enumerate()
            .map(|(i, _)| {
                if i == 1 {
                    self.0.clone()
                } else {
                    vec![0.5, 0.25]
                }
            })
            .collect())
    }
}

#[tokio::test]
async fn a_bad_second_vector_is_a_decode_error_and_sends_nothing() {
    for (second, message) in [
        (
            vec![0.5, f32::NAN],
            "embedding response: vector 1 has a non-finite value",
        ),
        (Vec::new(), "embedding response: vector 1 is empty"),
        (
            vec![0.5, 0.25, 0.125],
            "embedding response: vector 1 has 3 values, vector 0 has 2",
        ),
    ] {
        let server = FakeServer::always(done());
        let svc = BigQueryMemoryService::new(
            BigQueryMemoryConfig::new(
                TABLE,
                EmbeddingSource::Embedder(Arc::new(SecondVector(second))),
            )
            .with_client(client(&server)),
        )
        .unwrap();
        let err = svc
            .add_events(request(vec![
                event("e1", "user", "one"),
                event("e2", "user", "two"),
            ]))
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::Backend(_)), "{err}");
        assert_eq!(err.to_string(), message);
        assert_eq!(server.hits(), 0);
    }
}
