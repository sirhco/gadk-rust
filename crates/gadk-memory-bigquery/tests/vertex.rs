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

//! `VertexEmbedder` against a fake `:predict` server: URL, body, task types, dimensions,
//! batching, the concurrency bound, order and errors.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gadk_memory_bigquery::{EmbedError, EmbedTask, Embedder, VertexEmbedder};
use gadk_model::rest::test_util::{FakeResponse, FakeServer, RecordedRequest, bearer_credentials};
use serde_json::{Value, json};

/// A `:predict` reply with one prediction per instance: `[n, 0.5]`, `n` being the instance's
/// `content` parsed as a number.
fn predictions_for(req: &RecordedRequest) -> FakeResponse {
    let body = req.json();
    let predictions: Vec<Value> = body["instances"]
        .as_array()
        .unwrap()
        .iter()
        .map(|instance| {
            let n: f64 = instance["content"].as_str().unwrap().parse().unwrap();
            json!({
                "embeddings": {
                    "values": [n, 0.5],
                    "statistics": { "token_count": 1, "truncated": false }
                }
            })
        })
        .collect();
    FakeResponse::json(
        json!({ "predictions": predictions, "metadata": { "billableCharacterCount": 1 } })
            .to_string(),
    )
}

/// `"0"`, `"1"`, … `"{n-1}"`.
fn texts(n: usize) -> Vec<String> {
    (0..n).map(|i| i.to_string()).collect()
}

fn embedder(server: &FakeServer) -> VertexEmbedder {
    VertexEmbedder::new("proj-1", "us-central1").with_endpoint(server.url())
}

/// The first element of each vector.
fn firsts(vectors: &[Vec<f32>]) -> Vec<f32> {
    vectors.iter().map(|v| v[0]).collect()
}

#[tokio::test]
async fn documents_are_posted_to_the_predict_url() {
    let server = FakeServer::start(predictions_for);
    let out = embedder(&server)
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap();
    assert_eq!(out, vec![vec![0.0, 0.5]]);
    let req = server.requests().remove(0);
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.path,
        "/v1/projects/proj-1/locations/us-central1/publishers/google/models/gemini-embedding-001:predict"
    );
    assert_eq!(
        req.json(),
        json!({ "instances": [{ "content": "0", "task_type": "RETRIEVAL_DOCUMENT" }] })
    );
    assert_eq!(req.header("content-type"), "application/json");
    assert_eq!(req.header("user-agent"), gadk_platform::tracking_header());
    assert_eq!(req.header("authorization"), "");
}

#[tokio::test]
async fn queries_use_retrieval_query_and_the_chosen_model() {
    let server = FakeServer::start(predictions_for);
    embedder(&server)
        .with_model("text-embedding-005")
        .embed(&texts(1), EmbedTask::Query)
        .await
        .unwrap();
    let req = server.requests().remove(0);
    assert_eq!(
        req.path,
        "/v1/projects/proj-1/locations/us-central1/publishers/google/models/text-embedding-005:predict"
    );
    assert_eq!(req.json()["instances"][0]["task_type"], "RETRIEVAL_QUERY");
}

#[tokio::test]
async fn dimensions_are_sent_as_output_dimensionality() {
    let server = FakeServer::start(predictions_for);
    embedder(&server)
        .with_dimensions(768)
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap();
    assert_eq!(
        server.requests()[0].json()["parameters"],
        json!({ "outputDimensionality": 768 })
    );
}

#[tokio::test]
async fn no_dimensions_send_no_parameters() {
    let server = FakeServer::start(predictions_for);
    embedder(&server)
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap();
    assert!(server.requests()[0].json().get("parameters").is_none());
}

#[tokio::test]
async fn texts_are_sent_in_batches_of_batch_size() {
    let server = FakeServer::start(predictions_for);
    let out = embedder(&server)
        .with_batch_size(2)
        .with_concurrency(1)
        .embed(&texts(5), EmbedTask::Document)
        .await
        .unwrap();
    assert_eq!(firsts(&out), [0.0, 1.0, 2.0, 3.0, 4.0]);
    let batches: Vec<Vec<String>> = server
        .requests()
        .iter()
        .map(|r| {
            r.json()["instances"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["content"].as_str().unwrap().to_owned())
                .collect()
        })
        .collect();
    assert_eq!(batches, [vec!["0", "1"], vec!["2", "3"], vec!["4"]]);
}

#[tokio::test]
async fn at_most_concurrency_requests_are_in_flight() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (now, high) = (in_flight.clone(), peak.clone());
    let server = FakeServer::start_async(move |req: RecordedRequest| {
        let (now, high) = (now.clone(), high.clone());
        async move {
            let current = now.fetch_add(1, Ordering::SeqCst) + 1;
            high.fetch_max(current, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            now.fetch_sub(1, Ordering::SeqCst);
            predictions_for(&req)
        }
    });
    let out = embedder(&server)
        .with_concurrency(2)
        .embed(&texts(6), EmbedTask::Document)
        .await
        .unwrap();
    assert_eq!(out.len(), 6);
    assert_eq!(server.hits(), 6);
    assert_eq!(peak.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn vectors_keep_input_order_when_replies_arrive_out_of_order() {
    let server = FakeServer::start_async(|req: RecordedRequest| async move {
        let n: u64 = req.json()["instances"][0]["content"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        // The first texts answer last.
        tokio::time::sleep(Duration::from_millis((7 - n) * 20)).await;
        predictions_for(&req)
    });
    let out = embedder(&server)
        .with_concurrency(8)
        .embed(&texts(8), EmbedTask::Document)
        .await
        .unwrap();
    assert_eq!(firsts(&out), [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
}

#[tokio::test]
async fn a_non_2xx_reply_keeps_its_status_and_body() {
    let body =
        r#"{"error":{"code":403,"message":"Permission denied on resource project proj-1."}}"#;
    let server = FakeServer::always(FakeResponse::json_status(403, body));
    let err = embedder(&server)
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        EmbedError::Http {
            status: 403,
            body: body.to_owned()
        }
    );
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
async fn a_wrong_prediction_count_is_a_count_error() {
    let server = FakeServer::json(
        json!({ "predictions": [
            { "embeddings": { "values": [1.0] } },
            { "embeddings": { "values": [2.0] } }
        ] })
        .to_string(),
    );
    let err = embedder(&server)
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        EmbedError::Count {
            expected: 1,
            got: 2
        }
    );
}

#[tokio::test]
async fn a_prediction_without_values_is_a_decode_error() {
    let server = FakeServer::json(json!({ "predictions": [{ "embeddings": {} }] }).to_string());
    let err = embedder(&server)
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap_err();
    assert!(matches!(err, EmbedError::Decode(_)), "{err}");
}

#[tokio::test]
async fn no_texts_send_nothing() {
    let server = FakeServer::start(predictions_for);
    let out = embedder(&server)
        .embed(&[], EmbedTask::Document)
        .await
        .unwrap();
    assert!(out.is_empty());
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
async fn credentials_are_never_sent_to_a_plain_http_endpoint() {
    let server = FakeServer::start(predictions_for);
    embedder(&server)
        .with_credentials(bearer_credentials("secret"))
        .embed(&texts(1), EmbedTask::Document)
        .await
        .unwrap();
    assert_eq!(server.requests()[0].header("authorization"), "");
}
