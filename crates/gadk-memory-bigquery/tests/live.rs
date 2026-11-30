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

//! Live test of both embedding modes against BigQuery and Vertex AI.
//!
//! ```sh
//! GADK_MEMORY_BQ_PROJECT=<project> [GADK_MEMORY_BQ_LOCATION=US] \
//!   [GADK_MEMORY_BQ_MODEL=<project.dataset.model>] [GOOGLE_CLOUD_EMBEDDING_LOCATION=us-central1] \
//!   cargo test -p gadk-memory-bigquery --test live -- --ignored --nocapture
//! ```
//!
//! Uses Application Default Credentials (BigQuery Data Editor and Job User on the project,
//! Vertex AI User). It creates the dataset `gadk_live_memory_{unix seconds}` in
//! `GADK_MEMORY_BQ_LOCATION` (default `US`) and drops it at the end, also when a step fails.
//! The `Embedder` mode uses `VertexEmbedder` at `GOOGLE_CLOUD_EMBEDDING_LOCATION` (default
//! `us-central1`); the `BigQueryModel` mode runs only when `GADK_MEMORY_BQ_MODEL` names an
//! existing remote model in that location.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::FutureExt;
use gadk_bigquery::{BigQueryClient, BigQueryError, QueryOptions};
use gadk_genai::Content;
use gadk_memory::{AddEventsRequest, EventAdder, MemoryService, SearchRequest};
use gadk_memory_bigquery::{
    BigQueryMemoryConfig, BigQueryMemoryService, EmbeddingSource, VertexEmbedder,
};
use gadk_session::Event;
use serde_json::{Map, Value};

use common::{event, session};

/// The vector dimension both modes use.
const DIMENSIONS: u32 = 768;

struct Live {
    project: String,
    location: String,
    client: BigQueryClient,
}

impl Live {
    async fn run(&self, sql: &str) -> Result<Vec<Map<String, Value>>, String> {
        let opts = QueryOptions::new().with_location(self.location.clone());
        self.client
            .query(&self.project, sql, &opts)
            .await
            .map(|r| r.rows)
            .map_err(|e| format!("{sql}: {e}"))
    }

    async fn count(&self, table: &str) -> Result<i64, String> {
        let rows = self
            .run(&format!("SELECT COUNT(*) AS n FROM `{table}`"))
            .await?;
        rows.first()
            .and_then(|r| r.get("n"))
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("no row count for {table}"))
    }

    /// Fails, naming the observed count, unless `table` holds `want` rows.
    async fn expect_rows(&self, table: &str, want: i64, when: &str) -> Result<(), String> {
        let got = self.count(table).await?;
        check(
            got == want,
            &format!("expected {want} rows {when}, got {got}"),
        )
    }
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what.to_owned()) }
}

fn search(user: &str) -> SearchRequest {
    SearchRequest {
        query: "Which temple did I visit in Tokyo?".into(),
        user_id: user.into(),
        app_name: "live".into(),
    }
}

/// `ensure_table`, two sessions, a ranked search, an idempotent re-add, `add_events` (one event
/// at the zero time) and another user's empty search, on `table`.
async fn exercise(live: &Live, table: &str, config: BigQueryMemoryConfig) -> Result<(), String> {
    let svc = BigQueryMemoryService::new(config).map_err(|e| e.to_string())?;
    svc.ensure_table().await.map_err(|e| e.to_string())?;
    svc.ensure_table().await.map_err(|e| e.to_string())?;

    let trip = session(
        "live",
        "u1",
        "trip",
        vec![
            event(
                "t0",
                "user",
                "I visited the Senso-ji temple in Asakusa during my trip to Tokyo.",
            ),
            event(
                "t1",
                "model",
                "Senso-ji is the oldest Buddhist temple in Tokyo.",
            ),
        ],
    );
    let garden = session(
        "live",
        "u1",
        "garden",
        vec![
            event(
                "g0",
                "user",
                "The tomatoes in my vegetable garden need more water this summer.",
            ),
            event(
                "g1",
                "model",
                "Water tomato plants deeply two or three times a week.",
            ),
        ],
    );
    svc.add_session_to_memory(&trip)
        .await
        .map_err(|e| e.to_string())?;
    svc.add_session_to_memory(&garden)
        .await
        .map_err(|e| e.to_string())?;
    live.expect_rows(table, 4, "after two sessions").await?;

    let found = svc
        .search_memory(search("u1"))
        .await
        .map_err(|e| e.to_string())?;
    println!("{table}: {:?}", found.memories);
    let first = found.memories.first().ok_or("the search found nothing")?;
    check(
        first.custom_metadata.get("session_id") == Some(&Value::from("trip")),
        "the trip session ranks first",
    )?;

    svc.add_session_to_memory(&trip)
        .await
        .map_err(|e| e.to_string())?;
    live.expect_rows(table, 4, "after re-adding a session")
        .await?;

    let mut late = Event {
        id: "t2".into(),
        author: "user".into(),
        ..Default::default()
    };
    late.response.content = Some(Content::from_text("I also ate ramen in Shinjuku.", "user"));
    svc.add_events(AddEventsRequest {
        app_name: "live".into(),
        user_id: "u1".into(),
        session_id: "trip".into(),
        events: vec![late, event("t0", "user", "a repeated ID is skipped")],
        custom_metadata: Map::new(),
    })
    .await
    .map_err(|e| e.to_string())?;
    live.expect_rows(table, 5, "after add_events with one new event")
        .await?;

    let other = svc
        .search_memory(search("u2"))
        .await
        .map_err(|e| e.to_string())?;
    check(
        other.memories.is_empty(),
        "another user's search finds nothing",
    )
}

#[tokio::test]
#[ignore = "needs GADK_MEMORY_BQ_PROJECT (real project, ADC); run with -- --ignored"]
async fn both_modes_against_bigquery() {
    let project = std::env::var("GADK_MEMORY_BQ_PROJECT")
        .expect("set GADK_MEMORY_BQ_PROJECT to a real Google Cloud project");
    let location = std::env::var("GADK_MEMORY_BQ_LOCATION").unwrap_or_else(|_| "US".to_owned());
    assert!(
        !location.is_empty()
            && location
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "GADK_MEMORY_BQ_LOCATION {location:?} is not a location"
    );
    let embedding_location = std::env::var("GOOGLE_CLOUD_EMBEDDING_LOCATION")
        .unwrap_or_else(|_| "us-central1".to_owned());
    let model = std::env::var("GADK_MEMORY_BQ_MODEL")
        .ok()
        .filter(|m| !m.is_empty());
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let dataset = format!("gadk_live_memory_{secs}");
    let live = Live {
        project: project.clone(),
        location: location.clone(),
        client: BigQueryClient::new(),
    };
    live.run(&format!(
        "CREATE SCHEMA `{project}.{dataset}` OPTIONS (location = '{location}')"
    ))
    .await
    .unwrap();

    // The work runs under `catch_unwind`, so the dataset is dropped also when it panics.
    let outcome = std::panic::AssertUnwindSafe(async {
        let embedder =
            VertexEmbedder::new(project.clone(), embedding_location).with_dimensions(DIMENSIONS);
        let table = format!("{project}.{dataset}.memories_embedder");
        let config =
            BigQueryMemoryConfig::new(table.clone(), EmbeddingSource::Embedder(Arc::new(embedder)))
                .with_location(location.clone());
        exercise(&live, &table, config)
            .await
            .map_err(|e| format!("Embedder mode: {e}"))?;
        match &model {
            Some(model) => {
                let table = format!("{project}.{dataset}.memories_model");
                let config = BigQueryMemoryConfig::new(
                    table.clone(),
                    EmbeddingSource::BigQueryModel(model.clone()),
                )
                .with_location(location.clone())
                .with_output_dimensionality(DIMENSIONS);
                exercise(&live, &table, config)
                    .await
                    .map_err(|e| format!("BigQueryModel mode: {e}"))?;
            }
            None => println!("GADK_MEMORY_BQ_MODEL is not set: the BigQueryModel mode is skipped"),
        }
        Ok::<(), String>(())
    })
    .catch_unwind()
    .await;

    let dropped = live
        .run(&format!("DROP SCHEMA `{project}.{dataset}` CASCADE"))
        .await;
    if let Err(e) = &dropped {
        eprintln!("dropping {project}.{dataset} failed: {e}");
    }
    match outcome {
        Err(panic) => std::panic::resume_unwind(panic),
        Ok(Err(e)) => panic!("{e} (dataset dropped: {})", dropped.is_ok()),
        Ok(Ok(())) => {}
    }
    dropped.unwrap();
    let gone = live.client.get_dataset(&project, &dataset).await;
    assert!(
        matches!(gone, Err(BigQueryError::Api { status: 404, .. })),
        "the dataset still exists: {gone:?}"
    );
}
