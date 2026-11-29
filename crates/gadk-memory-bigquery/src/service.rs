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

//! [`BigQueryMemoryService`]: memories as rows of a BigQuery table, written with `MERGE` and
//! searched with `VECTOR_SEARCH`.

use std::fmt;

use async_trait::async_trait;
use gadk_bigquery::{QueryOptions, QueryResult};
use gadk_memory::{AddEventsRequest, EventAdder, MemoryError};
use gadk_session::Event;
use serde_json::{Map, Value};

use crate::config::{BigQueryMemoryConfig, Embedding, Settings};
use crate::embed::{EmbedError, EmbedTask};
use crate::rows::{MAX_PARAM_BYTES, collect_rows, rows_parameter, split_rows};
use crate::sql;

/// A memory service on a BigQuery table.
///
/// Each event with text becomes one row (`app_name`, `user_id`, `session_id`, `event_id`,
/// `author`, `timestamp`, `text`, `content` and `custom_metadata` as JSON, and the `embedding`).
/// Rows are written with `MERGE … WHEN NOT MATCHED THEN INSERT` on the app, user and event ID,
/// so adding the same events again changes nothing. Embeddings come from the configured
/// [`EmbeddingSource`](crate::EmbeddingSource).
///
/// [`ensure_table`](Self::ensure_table) creates the table. Concurrent ingest of one table can
/// fail with BigQuery's concurrent-update error; adding again is safe.
#[non_exhaustive]
pub struct BigQueryMemoryService {
    settings: Settings,
}

impl fmt::Debug for BigQueryMemoryService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BigQueryMemoryService")
            .field("table", &self.settings.table.to_string())
            .field("compute_project", &self.settings.compute_project)
            .field("top_k", &self.settings.top_k)
            .finish_non_exhaustive()
    }
}

impl BigQueryMemoryService {
    /// A service as `config` says. Nothing is sent; call [`ensure_table`](Self::ensure_table)
    /// to create the table.
    ///
    /// # Errors
    ///
    /// [`MemoryError::InvalidRequest`] when the table is not `project.dataset.table`, the
    /// BigQuery model is not `project.dataset.model`, `top_k` is 0, or the compute project is
    /// not a valid project id.
    pub fn new(config: BigQueryMemoryConfig) -> Result<Self, MemoryError> {
        Ok(Self {
            settings: config.validate()?,
        })
    }

    /// Creates the memory table when it does not exist: one `CREATE TABLE IF NOT EXISTS` with
    /// the columns `app_name STRING NOT NULL, user_id STRING NOT NULL, session_id STRING,
    /// event_id STRING NOT NULL, author STRING, timestamp TIMESTAMP, text STRING NOT NULL,
    /// content JSON, custom_metadata JSON, embedding ARRAY<FLOAT64>`, clustered by `app_name,
    /// user_id`. The dataset must exist.
    ///
    /// # Errors
    ///
    /// [`MemoryError::Backend`] with the BigQuery error, such as a missing dataset.
    pub async fn ensure_table(&self) -> Result<(), MemoryError> {
        self.run(&sql::create_table(&self.settings.table), Vec::new(), None)
            .await?;
        Ok(())
    }

    /// Runs `sql` with `params` in the compute project, the job location and labels.
    async fn run(
        &self,
        sql: &str,
        params: Vec<Value>,
        max_rows: Option<u32>,
    ) -> Result<QueryResult, MemoryError> {
        let s = &self.settings;
        let mut opts = QueryOptions::new()
            .with_labels(s.labels.clone())
            .with_query_parameters(params);
        if let Some(location) = &s.location {
            opts = opts.with_location(location.clone());
        }
        if let Some(n) = max_rows {
            opts = opts.with_max_rows(n);
        }
        s.client
            .query(&s.compute_project, sql, &opts)
            .await
            .map_err(backend)
    }

    /// Writes the rows of `events` for one app, user and session: embeds them (`Embedder`
    /// mode), then runs one statement per split, in order. A failing statement stops the call;
    /// the statements before it stay applied.
    async fn ingest(
        &self,
        app_name: &str,
        user_id: &str,
        session_id: &str,
        events: Vec<Event>,
        metadata: &Map<String, Value>,
    ) -> Result<(), MemoryError> {
        require_scope(app_name, user_id)?;
        let mut rows = collect_rows(app_name, user_id, session_id, events, metadata);
        if rows.is_empty() {
            return Ok(());
        }
        let s = &self.settings;
        let (statement, with_embedding) = match &s.embedding {
            Embedding::Embedder(embedder) => {
                let texts: Vec<String> = rows.iter().map(|r| r.text.clone()).collect();
                let vectors = embedder
                    .embed(&texts, EmbedTask::Document)
                    .await
                    .map_err(backend)?;
                if vectors.len() != texts.len() {
                    return Err(backend(EmbedError::Count {
                        expected: texts.len(),
                        got: vectors.len(),
                    }));
                }
                if let Some(i) = vectors
                    .iter()
                    .position(|v| v.iter().any(|x| !x.is_finite()))
                {
                    return Err(backend(EmbedError::Decode(format!(
                        "vector {i} has a non-finite value"
                    ))));
                }
                for (row, vector) in rows.iter_mut().zip(vectors) {
                    row.embedding = Some(vector);
                }
                // `row_value` sends a missing embedding as an empty array; the count check
                // above guarantees every row has one.
                debug_assert!(rows.iter().all(|r| r.embedding.is_some()));
                (sql::merge_rows(&s.table), true)
            }
            Embedding::Model(model) => (
                sql::merge_model(&s.table, model, s.output_dimensionality),
                false,
            ),
        };
        for chunk in split_rows(
            rows,
            s.max_rows_per_statement,
            MAX_PARAM_BYTES,
            with_embedding,
        ) {
            self.run(
                &statement,
                vec![rows_parameter(&chunk, with_embedding)],
                None,
            )
            .await?;
        }
        Ok(())
    }
}

/// [`MemoryError::InvalidRequest`] unless both the app name and the user id are set.
fn require_scope(app_name: &str, user_id: &str) -> Result<(), MemoryError> {
    if app_name.is_empty() || user_id.is_empty() {
        return Err(MemoryError::InvalidRequest(format!(
            "BigQuery memory: app name {app_name:?} and user id {user_id:?} must be non-empty"
        )));
    }
    Ok(())
}

/// `e` as [`MemoryError::Backend`]; its text is kept as it is.
fn backend(e: impl std::error::Error + Send + Sync + 'static) -> MemoryError {
    MemoryError::Backend(Box::new(e))
}

#[async_trait]
impl EventAdder for BigQueryMemoryService {
    /// Adds one row per event of `req.events` that has text, for `req.app_name`,
    /// `req.user_id` and `req.session_id`: thought parts are dropped, the text is the text parts
    /// joined by `" "`, `custom_metadata` is `req.custom_metadata` with the event's metadata
    /// merged over it, and an event without an ID gets `{session_id}:{index}` (its position in
    /// `req.events`). An event whose ID is already stored for the app and user, or repeats an
    /// earlier event of the call, is skipped. No event with text sends nothing.
    ///
    /// # Errors
    ///
    /// [`MemoryError::InvalidRequest`] when the app name or user id is empty (nothing is sent);
    /// [`MemoryError::Backend`] with the embedder's or BigQuery's error, such as
    /// `embedding failed: <status>` from a BigQuery ML row, or an [`EmbedError`] when the
    /// embedder returns a vector count other than one per text or a NaN or infinite value
    /// (nothing is sent then).
    async fn add_events(&self, req: AddEventsRequest) -> Result<(), MemoryError> {
        self.ingest(
            &req.app_name,
            &req.user_id,
            &req.session_id,
            req.events,
            &req.custom_metadata,
        )
        .await
    }
}
