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

//! The transaction calls, batch reads, queries and commits against the in-memory fake.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gadk_firestore::fake::{self, Fake};
use gadk_firestore::value::{get_string, string};
use gadk_firestore::{Client, Document, FirestoreConfig, FirestoreError};
use gadk_platform::env::MapEnv;
use serde_json::{Value, json};

const DB: &str = "projects/proj/databases/(default)/documents";

fn client(fake: &Fake) -> Client {
    Client::new(&FirestoreConfig {
        project: "proj".into(),
        endpoint: Some(fake.server.url()),
        env: Arc::new(MapEnv(HashMap::new())),
        ..FirestoreConfig::default()
    })
    .unwrap()
}

fn doc(id: &str) -> String {
    format!("{DB}/c/{id}")
}

fn put(id: &str, v: &str) -> Value {
    json!({"update": {"name": doc(id), "fields": {"v": string(v)}}})
}

fn v(d: &Option<Document>) -> String {
    get_string(&d.as_ref().unwrap().fields, "v").unwrap()
}

fn names(docs: Vec<Document>) -> Vec<String> {
    docs.into_iter().map(|d| d.name).collect()
}

#[tokio::test]
async fn a_commit_without_a_transaction_applies_its_writes() {
    let fake = fake::start();
    let c = client(&fake);
    c.commit(None, vec![put("a", "1"), put("b", "2")])
        .await
        .unwrap();
    let got = c
        .batch_get(None, &[doc("b"), doc("x"), doc("a")])
        .await
        .unwrap();
    assert_eq!(v(&got[0]), "2");
    assert!(got[1].is_none());
    assert_eq!(got[2].as_ref().unwrap().name, doc("a"));
    let reqs = fake.requests.lock().unwrap();
    let commit = reqs.iter().find(|r| r.path.ends_with(":commit")).unwrap();
    assert_eq!(commit.path, format!("/v1/{DB}:commit"));
    assert!(
        commit.json().get("transaction").is_none(),
        "{}",
        commit.body_text()
    );
}

#[tokio::test]
async fn a_transaction_aborts_when_a_document_it_read_changed() {
    let fake = fake::start();
    let c = client(&fake);
    let tx = c.begin().await.unwrap();
    assert!(c.batch_get(Some(&tx), &[doc("a")]).await.unwrap()[0].is_none());
    c.commit(None, vec![put("a", "other")]).await.unwrap();
    let err = c
        .commit(Some(&tx), vec![put("a", "mine")])
        .await
        .unwrap_err();
    assert!(
        matches!(err, FirestoreError::Aborted { status: 409, .. }),
        "{err:?}"
    );
    let tx = c.begin().await.unwrap();
    assert_eq!(
        v(&c.batch_get(Some(&tx), &[doc("a")]).await.unwrap()[0]),
        "other"
    );
    c.commit(Some(&tx), vec![put("a", "mine")]).await.unwrap();
    assert_eq!(v(&c.batch_get(None, &[doc("a")]).await.unwrap()[0]), "mine");
    let reqs = fake.requests.lock().unwrap();
    let begin = reqs
        .iter()
        .find(|r| r.path.ends_with(":beginTransaction"))
        .unwrap();
    assert_eq!(begin.json(), json!({"options": {"readWrite": {}}}));
}

#[tokio::test]
async fn abort_next_aborts_only_transactional_commits() {
    let fake = fake::start();
    let c = client(&fake);
    fake.abort_next.store(1, Ordering::SeqCst);
    c.commit(None, vec![put("a", "1")]).await.unwrap();
    let tx = c.begin().await.unwrap();
    let err = c.commit(Some(&tx), vec![put("b", "1")]).await.unwrap_err();
    assert!(matches!(err, FirestoreError::Aborted { .. }), "{err:?}");
    assert_eq!(fake.abort_next.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_failed_precondition_applies_no_write_of_the_commit() {
    let fake = fake::start();
    let c = client(&fake);
    c.commit(None, vec![put("a", "1")]).await.unwrap();
    let mut create_a = put("a", "2");
    create_a["currentDocument"] = json!({"exists": false});
    // Outside a transaction nothing is aborted: the reply is `Http`.
    let err = c
        .commit(None, vec![put("b", "1"), create_a.clone()])
        .await
        .unwrap_err();
    assert!(
        matches!(err, FirestoreError::Http { status: 400, .. }),
        "{err:?}"
    );
    // In a transaction it is `Aborted`, so the transaction can be retried.
    let tx = c.begin().await.unwrap();
    let err = c
        .commit(Some(&tx), vec![put("b", "1"), create_a])
        .await
        .unwrap_err();
    assert!(
        matches!(err, FirestoreError::Aborted { status: 400, .. }),
        "{err:?}"
    );
    let got = c.batch_get(None, &[doc("a"), doc("b")]).await.unwrap();
    assert_eq!(v(&got[0]), "1");
    assert!(got[1].is_none());
}

#[tokio::test]
async fn reads_outside_a_transaction_are_unclassified() {
    let reply = r#"{"error": {"code": 400, "status": "FAILED_PRECONDITION", "message": "The query requires an index."}}"#;
    let server = gadk_model::rest::test_util::FakeServer::always(
        gadk_model::rest::test_util::FakeResponse::json_status(400, reply),
    );
    let c = Client::new(&FirestoreConfig {
        project: "proj".into(),
        endpoint: Some(server.url()),
        env: Arc::new(MapEnv(HashMap::new())),
        ..FirestoreConfig::default()
    })
    .unwrap();
    let http = FirestoreError::Http {
        status: 400,
        body: reply.into(),
    };
    assert_eq!(c.batch_get(None, &[doc("a")]).await, Err(http.clone()));
    assert_eq!(c.run_query(DB, json!({}), None).await, Err(http.clone()));
    assert_eq!(c.commit(None, Vec::new()).await, Err(http));
    assert!(matches!(
        c.batch_get(Some("tx"), &[doc("a")]).await,
        Err(FirestoreError::Aborted { status: 400, .. })
    ));
    assert!(matches!(
        c.run_query(DB, json!({}), Some("tx")).await,
        Err(FirestoreError::Aborted { status: 400, .. })
    ));
}

#[tokio::test]
async fn delete_writes_remove_documents() {
    let fake = fake::start();
    let c = client(&fake);
    c.commit(None, vec![put("a", "1"), put("b", "2")])
        .await
        .unwrap();
    c.commit(
        None,
        vec![json!({"delete": doc("a")}), json!({"delete": doc("zz")})],
    )
    .await
    .unwrap();
    let got = c.batch_get(None, &[doc("a"), doc("b")]).await.unwrap();
    assert!(got[0].is_none());
    assert_eq!(v(&got[1]), "2");
}

#[tokio::test]
async fn a_rollback_ends_the_transaction() {
    let fake = fake::start();
    let c = client(&fake);
    let tx = c.begin().await.unwrap();
    c.rollback(&tx).await;
    let reqs = fake.requests.lock().unwrap();
    let rb = reqs.iter().find(|r| r.path.ends_with(":rollback")).unwrap();
    assert_eq!(rb.json(), json!({"transaction": tx}));
    assert!(fake.state.lock().unwrap().txs.is_empty());
}

#[tokio::test]
async fn batch_get_reads_at_most_100_documents_per_request() {
    let fake = fake::start();
    let c = client(&fake);
    let wanted: Vec<String> = (0..101).map(|i| doc(&i.to_string())).collect();
    let got = c.batch_get(None, &wanted).await.unwrap();
    assert_eq!(got.len(), 101);
    let reqs = fake.requests.lock().unwrap();
    let sizes: Vec<usize> = reqs
        .iter()
        .filter(|r| r.path.ends_with(":batchGet"))
        .map(|r| r.json()["documents"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, [100, 1]);
}

#[tokio::test]
async fn run_query_orders_limits_and_selects_by_name() {
    let fake = fake::start();
    let c = client(&fake);
    c.commit(None, ["1", "2", "3"].map(|id| put(id, id)).to_vec())
        .await
        .unwrap();
    let order = |dir: &str| json!([{"field": {"fieldPath": "__name__"}, "direction": dir}]);
    let asc = json!({"from": [{"collectionId": "c"}], "orderBy": order("ASCENDING")});
    assert_eq!(
        names(c.run_query(DB, asc, None).await.unwrap()),
        [doc("1"), doc("2"), doc("3")]
    );
    let cursor = |before: bool| json!({"values": [{"referenceValue": doc("2")}], "before": before});
    let from2 = json!({"from": [{"collectionId": "c"}], "orderBy": order("ASCENDING"),
                       "startAt": cursor(true), "limit": 2});
    assert_eq!(
        names(c.run_query(DB, from2, None).await.unwrap()),
        [doc("2"), doc("3")]
    );
    let after2 = json!({"from": [{"collectionId": "c"}], "orderBy": order("ASCENDING"),
                        "startAt": cursor(false)});
    assert_eq!(
        names(c.run_query(DB, after2, None).await.unwrap()),
        [doc("3")]
    );
    let first1 =
        json!({"from": [{"collectionId": "c"}], "orderBy": order("ASCENDING"), "limit": 1});
    assert_eq!(
        names(c.run_query(DB, first1, None).await.unwrap()),
        [doc("1")]
    );
    let only =
        json!({"select": {"fields": [{"fieldPath": "__name__"}]}, "from": [{"collectionId": "c"}]});
    let got = c.run_query(DB, only, None).await.unwrap();
    assert_eq!(got.len(), 3);
    assert!(got.iter().all(|d| d.fields.is_empty()), "{got:?}");
    let full = c
        .run_query(DB, json!({"from": [{"collectionId": "c"}]}), None)
        .await
        .unwrap();
    assert_eq!(get_string(&full[0].fields, "v").unwrap(), "1");
}

#[tokio::test]
async fn run_query_percent_encodes_document_path_segments_and_sends_the_transaction() {
    let fake = fake::start();
    let c = client(&fake);
    let parent = format!("{DB}/c/a%2Fb c#?");
    c.commit(
        None,
        vec![json!({"update": {"name": format!("{parent}/d/x"), "fields": {}}})],
    )
    .await
    .unwrap();
    let tx = c.begin().await.unwrap();
    let got = c
        .run_query(&parent, json!({"from": [{"collectionId": "d"}]}), Some(&tx))
        .await
        .unwrap();
    assert_eq!(names(got), [format!("{parent}/d/x")]);
    let reqs = fake.requests.lock().unwrap();
    let q = reqs.iter().find(|r| r.path.ends_with(":runQuery")).unwrap();
    assert_eq!(
        q.path,
        "/v1/projects/proj/databases/(default)/documents/c/a%252Fb%20c%23%3F:runQuery"
    );
    assert_eq!(q.json()["transaction"], json!(tx));
    assert_eq!(
        q.json()["structuredQuery"],
        json!({"from": [{"collectionId": "d"}]})
    );
}

#[tokio::test]
async fn a_malformed_batch_get_reply_is_decode() {
    let server = gadk_model::rest::test_util::FakeServer::json("{}");
    let c = Client::new(&FirestoreConfig {
        project: "proj".into(),
        endpoint: Some(server.url()),
        env: Arc::new(MapEnv(HashMap::new())),
        ..FirestoreConfig::default()
    })
    .unwrap();
    assert_eq!(
        c.batch_get(None, &[doc("a")]).await,
        Err(FirestoreError::Decode(
            "batchGet: response is not an array".into()
        ))
    );
    let server = gadk_model::rest::test_util::FakeServer::json("[]");
    let c = Client::new(&FirestoreConfig {
        project: "proj".into(),
        endpoint: Some(server.url()),
        env: Arc::new(MapEnv(HashMap::new())),
        ..FirestoreConfig::default()
    })
    .unwrap();
    assert_eq!(
        c.batch_get(None, &[doc("a")]).await,
        Err(FirestoreError::Decode(format!(
            "batchGet: no found or missing item for {}",
            doc("a")
        )))
    );
}

#[tokio::test]
async fn run_query_ordered_by_name_descending_needs_an_index() {
    let fake = fake::start();
    let c = client(&fake);
    let desc = json!({"from": [{"collectionId": "c"}],
                      "orderBy": [{"field": {"fieldPath": "__name__"}, "direction": "DESCENDING"}]});
    let e = c.run_query(DB, desc, None).await.unwrap_err();
    // Outside a transaction a query's error is unclassified: `Http`, status and body kept.
    let FirestoreError::Http { status, body } = &e else {
        panic!("{e:?}")
    };
    assert_eq!(*status, 400);
    assert!(
        body.contains("FAILED_PRECONDITION") && body.contains("The query requires an index"),
        "{body}"
    );
}
