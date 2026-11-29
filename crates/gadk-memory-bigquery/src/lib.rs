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

//! gadk-memory-bigquery: long-term memory for gadk agents in a BigQuery table, searched by
//! meaning with embeddings and `VECTOR_SEARCH`.
//!
//! [`BigQueryMemoryService`] stores the memories; [`BigQueryMemoryConfig`] names the table and
//! the [`EmbeddingSource`]: an [`Embedder`] that gadk calls, such as [`VertexEmbedder`], or a
//! BigQuery ML remote model that BigQuery calls in SQL.

// Search, which reads the remaining settings, rows and SQL texts, is added to `service.rs` next.
#[allow(dead_code)]
mod config;
mod embed;
#[allow(dead_code)]
mod rows;
mod service;
#[allow(dead_code)]
mod sql;
mod vertex;

pub use config::{BigQueryMemoryConfig, EmbeddingSource};
pub use embed::{EmbedError, EmbedTask, Embedder};
pub use service::BigQueryMemoryService;
pub use vertex::VertexEmbedder;
